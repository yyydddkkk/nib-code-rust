//! In-process Turn history; caller owns lifetime and shares the active Turn across Runs.
use super::files::{FILE_LIMIT, Workspace, bounded_read, check_cancel, metadata, replace};
use anyhow::{Result, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
const PATH_LIMIT: usize = 256;
const TURN_LIMIT: usize = 64 * 1024 * 1024;
const HISTORY_LIMIT: usize = 8;

struct Entry {
    path: PathBuf,
    before: Option<(PathBuf, [u8; 32])>,
    after: [u8; 32],
}
fn hash(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub struct UndoTurn {
    directory: Option<tempfile::TempDir>,
    entries: Vec<Entry>,
    bytes: usize,
    incomplete: Option<&'static str>,
    dirty: bool,
}
impl UndoTurn {
    /// The state directory is trusted caller-owned storage, not model input.
    pub fn new(state: &Path) -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("turn-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir_in(state).ok();
        let incomplete = directory
            .is_none()
            .then_some("undo snapshot could not be read or saved");
        Self {
            directory,
            entries: vec![],
            bytes: 0,
            incomplete,
            dirty: false,
        }
    }
    pub fn incomplete_reason(&self) -> Option<&'static str> {
        self.incomplete
    }
    pub fn mark_incomplete(&mut self, reason: &'static str) {
        self.dirty = true;
        self.incomplete.get_or_insert(reason);
    }
    pub(crate) fn record(&mut self, path: &Path, before: Option<&[u8]>, after: &[u8]) {
        self.dirty |= before != Some(after);
        if self.incomplete.is_some() {
            return;
        }
        if let Some(entry) = self.entries.iter_mut().find(|e| e.path == path) {
            if before.map(hash) != Some(entry.after) || after.len() as u64 > FILE_LIMIT {
                self.mark_incomplete("external change or incomplete snapshot");
                return;
            }
            entry.after = hash(after);
            return;
        }
        if before == Some(after) {
            return;
        }
        let n = before.map_or(0, |b| b.len());
        if n as u64 > FILE_LIMIT || after.len() as u64 > FILE_LIMIT {
            self.mark_incomplete("undo snapshot could not be read or saved");
            return;
        }
        if self.entries.len() == PATH_LIMIT || self.bytes + n > TURN_LIMIT {
            self.mark_incomplete("undo snapshot limit exceeded");
            return;
        }
        let snapshot = if let Some(data) = before {
            let result = (|| -> Result<PathBuf> {
                let dir = self.directory.as_ref().unwrap();
                let file = dir.path().join(format!("{}.before", self.entries.len()));
                let mut opts = fs::OpenOptions::new();
                opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600);
                }
                use std::io::Write;
                opts.open(&file)?.write_all(data)?;
                Ok(file)
            })();
            match result {
                Ok(p) => Some((p, hash(data))),
                Err(_) => {
                    self.mark_incomplete("undo snapshot could not be read or saved");
                    return;
                }
            }
        } else {
            None
        };
        self.bytes += n;
        self.entries.push(Entry {
            path: path.to_owned(),
            before: snapshot,
            after: hash(after),
        });
    }
}

#[derive(Debug, Default, Serialize)]
pub struct UndoResult {
    pub restored: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>,
    pub failed: Vec<PathBuf>,
    pub reason: Option<&'static str>,
}

#[derive(Default)]
pub struct UndoHistory {
    turns: Vec<UndoTurn>,
}
impl UndoHistory {
    pub fn finish(&mut self, turn: UndoTurn) {
        if !turn.dirty {
            return;
        }
        self.turns.push(turn);
        if self.turns.len() > HISTORY_LIMIT {
            self.turns.remove(0);
        }
    }
    pub fn undo(&mut self, workspace: &Workspace, cancel: &AtomicBool) -> Result<UndoResult> {
        let mut result = UndoResult::default();
        let Some(turn) = self.turns.last_mut() else {
            result.reason = Some(
                "Nothing to undo in this process. Restored sessions cannot undo earlier Turns.",
            );
            return Ok(result);
        };
        if let Some(reason) = turn.incomplete {
            result.reason = Some(reason);
            return Ok(result);
        }
        let mut paths: Vec<_> = turn.entries.iter().map(|e| e.path.clone()).collect();
        paths.sort();
        let mut locks = Vec::new();
        for path in &paths {
            if workspace
                .paths()
                .resolve(workspace.paths().root(), path)
                .ok()
                .as_ref()
                != Some(path)
            {
                result.skipped.push(path.clone());
                continue;
            }
            locks.push(workspace.lock(path, cancel)?);
        }
        let mut snapshots = Vec::new();
        for entry in &turn.entries {
            check_cancel(cancel)?;
            if result.skipped.contains(&entry.path) {
                continue;
            }
            let check = (|| -> Result<Option<Vec<u8>>> {
                ensure!(
                    workspace
                        .paths()
                        .resolve(workspace.paths().root(), &entry.path)?
                        == entry.path,
                    "path changed"
                );
                ensure!(
                    hash(&bounded_read(&entry.path, FILE_LIMIT)?) == entry.after,
                    "external change"
                );
                entry
                    .before
                    .as_ref()
                    .map(|(p, expected)| {
                        let data = bounded_read(p, FILE_LIMIT)?;
                        ensure!(hash(&data) == *expected, "snapshot changed");
                        Ok(data)
                    })
                    .transpose()
            })();
            match check {
                Ok(snapshot) => snapshots.push(snapshot),
                Err(_) => result.skipped.push(entry.path.clone()),
            }
        }
        if !result.skipped.is_empty() {
            result.reason = Some("external change or incomplete snapshot; no files changed");
            return Ok(result);
        }
        check_cancel(cancel)?;
        let mut keep = Vec::new();
        for (entry, snapshot) in turn.entries.drain(..).zip(snapshots) {
            let restored = (|| -> Result<()> {
                if let Some(data) = snapshot {
                    let current =
                        metadata(&entry.path)?.ok_or_else(|| anyhow::anyhow!("file missing"))?;
                    replace(&entry.path, &data, Some(&current))?;
                    result.restored.push(entry.path.clone());
                } else {
                    fs::remove_file(&entry.path)?;
                    result.deleted.push(entry.path.clone());
                }
                workspace.forget(&entry.path);
                Ok(())
            })();
            if restored.is_err() {
                result.failed.push(entry.path.clone());
                keep.push(entry);
            } else if let Some((p, _)) = entry.before {
                let _ = fs::remove_file(p);
            }
        }
        turn.entries = keep;
        if turn.entries.is_empty() {
            self.turns.pop();
        }
        Ok(result)
    }
}
