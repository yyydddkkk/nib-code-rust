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
    marker: PathBuf,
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
        let directory = fs::symlink_metadata(state)
            .ok()
            .filter(|m| m.is_dir() && !m.is_symlink())
            .and_then(|_| builder.tempdir_in(state).ok());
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
        let prior = self.entries.iter().position(|entry| entry.path == path);
        if prior.is_none() && before == Some(after) {
            return;
        }
        if after.len() as u64 > FILE_LIMIT {
            self.mark_incomplete("file exceeds undo limit (16 MiB)");
            return;
        }
        if let Some(index) = prior {
            let entry = &self.entries[index];
            if before.map(hash) != Some(entry.after) {
                self.mark_incomplete("external change or incomplete snapshot");
                return;
            }
            if !fs::symlink_metadata(&entry.marker).is_ok_and(|m| m.is_file()) {
                self.mark_incomplete("undo snapshot could not be read or saved");
                return;
            }
            self.entries[index].after = hash(after);
            return;
        }
        let n = before.map_or(0, |bytes| bytes.len());
        if n as u64 > FILE_LIMIT {
            self.mark_incomplete("undo snapshot could not be read or saved");
            return;
        }
        if self.entries.len() == PATH_LIMIT {
            self.mark_incomplete("Turn exceeds undo path limit (256 files)");
            return;
        }
        if self.bytes + n > TURN_LIMIT {
            self.mark_incomplete("Turn exceeds undo snapshot limit (64 MiB)");
            return;
        }
        // Created files also need a private tracking marker.
        let marker = (|| -> Result<PathBuf> {
            let dir = self.directory.as_ref().unwrap().path();
            ensure!(
                fs::symlink_metadata(dir)?.is_dir(),
                "undo directory unavailable"
            );
            let path = dir.join(format!("{}.meta", self.entries.len()));
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            use std::io::Write;
            options.open(&path)?.write_all(b"tracked\n")?;
            Ok(path)
        })();
        let Ok(marker) = marker else {
            self.mark_incomplete("undo snapshot could not be read or saved");
            return;
        };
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
            marker,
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
    pub fn finish(&mut self, turn: UndoTurn) -> bool {
        if !turn.dirty {
            return false;
        }
        let incomplete = turn.incomplete.is_some();
        self.turns.push(turn);
        if self.turns.len() > HISTORY_LIMIT {
            self.turns.remove(0);
        }
        incomplete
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
                    fs::symlink_metadata(&entry.marker)?.is_file(),
                    "undo metadata missing"
                );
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
        let mut failed = false;
        for (entry, snapshot) in turn.entries.drain(..).zip(snapshots) {
            if failed {
                keep.push(entry);
                continue;
            }
            let restored = (|| -> Result<()> {
                if let Some(data) = snapshot {
                    let current =
                        metadata(&entry.path)?.ok_or_else(|| anyhow::anyhow!("file missing"))?;
                    let version = replace(&entry.path, &data, Some(&current))?;
                    workspace.remember(&entry.path, version);
                    result.restored.push(entry.path.clone());
                } else {
                    fs::remove_file(&entry.path)?;
                    workspace.forget(&entry.path);
                    result.deleted.push(entry.path.clone());
                }
                Ok(())
            })();
            if restored.is_err() {
                failed = true;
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_byte_limit_keeps_exact_64_mib_boundary() {
        let state = tempfile::tempdir().unwrap();
        let original = vec![b'x'; FILE_LIMIT as usize];
        let mut turn = UndoTurn::new(state.path());
        for i in 0..4 {
            turn.record(Path::new(&format!("file-{i}")), Some(&original), b"new");
        }
        assert_eq!(turn.bytes, TURN_LIMIT);
        assert!(turn.incomplete_reason().is_none());
        turn.record(Path::new("overflow"), Some(b"x"), b"new");
        assert_eq!(
            turn.incomplete_reason(),
            Some("Turn exceeds undo snapshot limit (64 MiB)")
        );
    }

    #[test]
    fn oversized_new_content_is_an_explicit_undo_barrier() {
        let state = tempfile::tempdir().unwrap();
        let mut turn = UndoTurn::new(state.path());
        let oversized = vec![b'x'; FILE_LIMIT as usize + 1];
        turn.record(Path::new("file"), Some(b"old"), &oversized);
        assert_eq!(
            turn.incomplete_reason(),
            Some("file exceeds undo limit (16 MiB)")
        );
    }
}
