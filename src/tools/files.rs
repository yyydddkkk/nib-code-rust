//! Workspace file services. The caller supplies authority, cancellation and Run/Turn lifetime.
mod diff;
pub mod inspection;
mod path;
mod read;
mod view;
pub use diff::Change;
pub use path::WorkspacePaths;
pub use read::{Page, ReadOptions};
pub use view::PreparedView;

use crate::tools::undo::UndoTurn;
use anyhow::{Result, bail, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, Metadata, OpenOptions, TryLockError},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};
pub const FILE_LIMIT: u64 = 16 * 1024 * 1024;
pub const READ_LIMIT: u64 = FILE_LIMIT + 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64),
}
impl Version {
    fn of(m: &Metadata) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            size: m.len(),
            modified: m.modified()?,
            #[cfg(unix)]
            identity: (m.dev(), m.ino()),
        })
    }
}
pub type Observations = HashMap<PathBuf, Version>;

pub struct Workspace {
    paths: WorkspacePaths,
    locks: PathBuf,
    seen: Mutex<Observations>,
}
impl Workspace {
    /// State directory is explicitly authorized for internal lock files, not user file access.
    pub fn new(root: &Path, state: &Path, denied: &[PathBuf]) -> Result<Arc<Self>> {
        ensure!(state.is_absolute(), "state directory must be absolute");
        fs::create_dir_all(state)?;
        let state = state.canonicalize()?;
        let mut denied = denied.to_vec();
        denied.push(state.clone());
        ensure!(
            !root.canonicalize()?.starts_with(&state),
            "state directory contains workspace"
        );
        Self::with_locks(root, &state.join("locks"), &denied, &[])
    }

    pub fn with_locks(
        root: &Path,
        locks: &Path,
        denied: &[PathBuf],
        extra: &[PathBuf],
    ) -> Result<Arc<Self>> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(locks)?;
        let resolved = locks.canonicalize()?;
        ensure!(
            fs::symlink_metadata(locks)?.is_dir()
                && resolved
                    == locks
                        .parent()
                        .ok_or_else(|| anyhow::anyhow!("missing lock parent"))?
                        .canonicalize()?
                        .join(
                            locks
                                .file_name()
                                .ok_or_else(|| anyhow::anyhow!("invalid lock directory"))?
                        ),
            "invalid lock directory"
        );
        let locks = resolved;
        let mut denied = denied.to_vec();
        denied.push(locks.clone());
        let paths = WorkspacePaths::with_roots(root, &denied, extra)?;
        Ok(Arc::new(Self {
            paths,
            locks,
            seen: Mutex::default(),
        }))
    }

    pub fn clear_observations(&self) {
        self.seen.lock().unwrap().clear();
    }
    pub fn paths(&self) -> &WorkspacePaths {
        &self.paths
    }
    pub fn export_observations(&self) -> Observations {
        self.seen.lock().unwrap().clone()
    }
    /// Owned snapshot from another authorized Run; does not access the filesystem.
    pub fn import_observations(&self, observations: Observations) {
        self.seen.lock().unwrap().extend(observations);
    }
    pub fn run(self: &Arc<Self>, cwd: &Path, cancel: Arc<AtomicBool>) -> Result<RunFiles> {
        let cwd = self.paths.directory(self.paths.root(), cwd)?;
        Ok(RunFiles {
            workspace: self.clone(),
            cwd,
            cancel,
            coverage: Mutex::default(),
            changes: Mutex::default(),
            output_directory: None,
        })
    }
    pub(crate) fn lock(&self, path: &Path, cancel: &AtomicBool) -> Result<File> {
        check_cancel(cancel)?;
        let name = format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()));
        let lock_path = self.locks.join(name);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if let Ok(m) = fs::symlink_metadata(&lock_path) {
            ensure!(m.is_file() && !m.is_symlink(), "invalid lock file");
        }
        let file = options.open(lock_path)?;
        loop {
            check_cancel(cancel)?;
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        check_cancel(cancel)?;
        Ok(file)
    }
    pub(crate) fn remember(&self, path: &Path, version: Version) {
        self.seen.lock().unwrap().insert(path.to_owned(), version);
    }
    pub(crate) fn forget(&self, path: &Path) {
        self.seen.lock().unwrap().remove(path);
    }
    fn changed(&self, path: &Path, version: &Version) -> bool {
        self.seen
            .lock()
            .unwrap()
            .get(path)
            .is_some_and(|v| v != version)
    }
}
pub(crate) fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "canceled");
    Ok(())
}
pub(crate) fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            ensure!(
                m.is_file() && !m.is_symlink(),
                "not a regular file: {}",
                path.display()
            );
            Ok(Some(m))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
pub(crate) fn bounded_read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let m = metadata(path)?.ok_or_else(|| anyhow::anyhow!("file not found: {}", path.display()))?;
    ensure!(m.len() <= limit, "StreamTooLong");
    let file = File::open(path)?;
    let before = Version::of(&file.metadata()?)?;
    let mut out = Vec::new();
    (&file).take(limit + 1).read_to_end(&mut out)?;
    ensure!(out.len() as u64 <= limit, "StreamTooLong");
    verify_unchanged(&file, path, &before)?;
    Ok(out)
}
fn verify_unchanged(file: &File, path: &Path, before: &Version) -> Result<()> {
    ensure!(
        Version::of(&file.metadata()?)? == *before && Version::of(&fs::metadata(path)?)? == *before,
        "FileChangedDuringRead"
    );
    Ok(())
}
pub(crate) fn replace(path: &Path, data: &[u8], current: Option<&Metadata>) -> Result<Version> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing parent"))?;
    fs::create_dir_all(parent)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(".nib-");
    #[cfg(unix)]
    if current.is_none() {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut tmp = builder.tempfile_in(parent)?;
    tmp.write_all(data)?;
    if let Some(m) = current {
        tmp.as_file().set_permissions(m.permissions())?;
    }
    let version = Version::of(&tmp.as_file().metadata()?)?;
    tmp.persist(path)?;
    Ok(version)
}

struct Coverage {
    version: Version,
    spans: Vec<(usize, usize)>,
}
impl Coverage {
    fn add(&mut self, start: usize, end: usize) {
        if start == end {
            return;
        }
        self.spans.push((start, end));
        self.spans.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (s, e) in self.spans.drain(..) {
            if let Some(last) = merged.last_mut().filter(|last| last.1 >= s) {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }
        self.spans = merged;
    }
    fn complete(&self) -> bool {
        self.spans.first() == Some(&(1, usize::MAX))
    }
}

#[derive(Debug, Serialize)]
pub struct WriteResult {
    pub bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<&'static str>,
}
#[derive(Debug, Serialize)]
pub struct EditResult {
    pub replaced: usize,
}

pub struct RunFiles {
    workspace: Arc<Workspace>,
    cwd: PathBuf,
    cancel: Arc<AtomicBool>,
    coverage: Mutex<HashMap<PathBuf, Coverage>>,
    changes: Mutex<diff::Tracker>,
    output_directory: Option<PathBuf>,
}
impl RunFiles {
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }
    pub fn paths(&self) -> &WorkspacePaths {
        self.workspace.paths()
    }
    pub fn cancellation(&self) -> &AtomicBool {
        &self.cancel
    }
    pub(crate) fn set_output_directory(&mut self, directory: Option<PathBuf>) {
        self.output_directory = directory;
    }
    pub fn take_changes(&self) -> Vec<Change> {
        self.changes
            .lock()
            .unwrap()
            .take(self.workspace.paths.root())
    }
    fn resolve(&self, path: &Path) -> Result<PathBuf> {
        self.paths().resolve(&self.cwd, path)
    }
    fn resolve_read(&self, path: &Path) -> Result<PathBuf> {
        if let Some(dir) = &self.output_directory
            && path.is_absolute()
            && path.parent() == Some(dir.as_path())
            && path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_suffix(".txt"))
                .is_some_and(|name| name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            let resolved = path.canonicalize()?;
            ensure!(resolved == path, "invalid recorded output path");
            ensure!(metadata(&resolved)?.is_some(), "recorded output missing");
            return Ok(resolved);
        }
        self.resolve(path)
    }
    pub fn read(&self, path: &Path, options: ReadOptions) -> Result<Page> {
        let path = self.resolve_read(path)?;
        let _lock = self.workspace.lock(&path, &self.cancel)?;
        ensure!(
            self.resolve_read(&path)? == path,
            "path changed while waiting for lock"
        );
        ensure!(metadata(&path)?.is_some(), "file not found");
        let file = File::open(&path)?;
        let before = Version::of(&file.metadata()?)?;
        ensure!(before.size <= READ_LIMIT, "StreamTooLong");
        let (page, first) = read::page(&file, options, before.size != 0)?;
        verify_unchanged(&file, &path, &before)?;
        self.workspace.remember(&path, before.clone());
        let mut coverage = self.coverage.lock().unwrap();
        let entry = coverage.entry(path).or_insert_with(|| Coverage {
            version: before.clone(),
            spans: vec![],
        });
        if entry.version != before {
            *entry = Coverage {
                version: before,
                spans: vec![],
            };
        }
        entry.add(first, page.next_offset.unwrap_or(usize::MAX));
        Ok(page)
    }
    pub fn edit(
        &self,
        path: &Path,
        old: &str,
        new: &str,
        all: bool,
        undo: Option<&Mutex<UndoTurn>>,
    ) -> Result<EditResult> {
        ensure!(
            !old.is_empty(),
            "old_text is empty; use write to create a file"
        );
        let path = self.resolve(path)?;
        let _lock = self.workspace.lock(&path, &self.cancel)?;
        ensure!(
            self.resolve(&path)? == path,
            "path changed while waiting for lock"
        );
        let current = metadata(&path)?.ok_or_else(|| anyhow::anyhow!("file not found"))?;
        let version = Version::of(&current)?;
        let before = bounded_read(&path, READ_LIMIT)?;
        let finder = memchr::memmem::Finder::new(old.as_bytes());
        let count = finder.find_iter(&before).count();
        if count == 0 {
            let changed = if self.workspace.changed(&path, &version) {
                "; file changed since last read/write"
            } else {
                ""
            };
            let closest = closest_line(&String::from_utf8_lossy(&before), old)
                .map_or(String::new(), |n| format!("; closest line: L{n}"));
            bail!("old_text not found in {}{changed}{closest}", path.display());
        }
        ensure!(
            count == 1 || all,
            "old_text matches {count} times in {}; include more surrounding text or pass all: true",
            path.display()
        );
        let mut after = Vec::new();
        let mut last = 0;
        for i in finder.find_iter(&before) {
            after.extend_from_slice(&before[last..i]);
            after.extend_from_slice(new.as_bytes());
            last = i + old.len();
        }
        after.extend_from_slice(&before[last..]);
        ensure!(
            metadata(&path)?.as_ref().map(Version::of).transpose()? == Some(version),
            "FileChangedDuringRead"
        );
        check_cancel(&self.cancel)?;
        let written = replace(&path, &after, Some(&current))?;
        self.record(&path, Some(&before), &after, undo, true, written);
        Ok(EditResult { replaced: count })
    }
    pub fn write(
        &self,
        path: &Path,
        content: &str,
        undo: Option<&Mutex<UndoTurn>>,
    ) -> Result<WriteResult> {
        let path = self.resolve(path)?;
        let _lock = self.workspace.lock(&path, &self.cancel)?;
        ensure!(
            self.resolve(&path)? == path,
            "path changed while waiting for lock"
        );
        let current = metadata(&path)?;
        let version = current.as_ref().map(Version::of).transpose()?;
        if let Some(v) = &version {
            ensure!(
                !self.workspace.changed(&path, v),
                "{} changed since this session last read or wrote it; read it again before overwriting",
                path.display()
            );
        } else {
            ensure!(
                !self.workspace.seen.lock().unwrap().contains_key(&path),
                "{} changed since this session last read or wrote it; read it again before overwriting",
                path.display()
            );
        }
        let before = current
            .as_ref()
            .map(|_| bounded_read(&path, READ_LIMIT))
            .transpose();
        let warning = if before.as_ref().ok().and_then(|b| b.as_deref()) != Some(content.as_bytes())
            && version.as_ref().is_some_and(|v| {
                self.coverage
                    .lock()
                    .unwrap()
                    .get(&path)
                    .is_some_and(|c| &c.version == v && !c.complete())
            }) {
            Some(
                "Overwrote a file not fully read in this Run; unread content may have been lost. Use tools.edit or read all pages from line 1.",
            )
        } else {
            None
        };
        ensure!(
            metadata(&path)?.as_ref().map(Version::of).transpose()? == version,
            "FileChangedDuringRead"
        );
        check_cancel(&self.cancel)?;
        let written = replace(&path, content.as_bytes(), current.as_ref())?;
        let track = before.is_ok();
        self.record(
            &path,
            before.ok().flatten().as_deref(),
            content.as_bytes(),
            undo,
            track,
            written,
        );
        Ok(WriteResult {
            bytes: content.len(),
            warning,
        })
    }
    fn record(
        &self,
        path: &Path,
        before: Option<&[u8]>,
        after: &[u8],
        undo: Option<&Mutex<UndoTurn>>,
        track: bool,
        written: Version,
    ) {
        if let Some(turn) = undo {
            let mut turn = turn.lock().unwrap();
            if track {
                turn.record(path, before, after);
            } else {
                turn.mark_incomplete("undo snapshot could not be read or saved");
            }
        }
        if track {
            self.changes.lock().unwrap().record(path, before, after);
        }
        self.workspace.remember(path, written);
        self.coverage.lock().unwrap().remove(path);
    }
}
fn closest_line(data: &str, old: &str) -> Option<usize> {
    let needle = old
        .lines()
        .map(|l| l.trim_matches([' ', '\t', '\r']))
        .find(|l| !l.is_empty())?;
    let mut partial = None;
    for (i, line) in data.lines().enumerate() {
        let line = line.trim_matches([' ', '\t', '\r']);
        if line == needle {
            return Some(i + 1);
        }
        if partial.is_none() && needle.len() >= 8 && line.contains(needle) {
            partial = Some(i + 1);
        }
    }
    partial
}

#[cfg(test)]
mod consistency_tests {
    use super::*;
    #[test]
    fn read_verification_detects_growth_truncation_and_same_size_changes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        for after in [b"more data".as_slice(), b"x", b"same"] {
            fs::write(&path, b"data").unwrap();
            let file = File::open(&path).unwrap();
            let before = Version::of(&file.metadata().unwrap()).unwrap();
            fs::write(&path, after).unwrap();
            let writer = OpenOptions::new().write(true).open(&path).unwrap();
            writer
                .set_times(
                    fs::FileTimes::new().set_modified(before.modified + Duration::from_secs(1)),
                )
                .unwrap();
            assert!(
                verify_unchanged(&file, &path, &before)
                    .unwrap_err()
                    .to_string()
                    .contains("FileChangedDuringRead")
            );
        }
    }
}
