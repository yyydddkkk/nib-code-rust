use std::{
    fmt, fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

/// A trusted caller must explicitly select one of the fixed, leaf-only fixtures.
/// There is no executable path, argument list, shell, or environment input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fixture {
    Complete,
    Wait,
    CheckMarker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessError {
    InvalidWorkspace,
    InvalidDirectory,
    OutsideWorkspace,
    UnsupportedPlatform,
    SpawnFailed,
    CleanupFailed,
    StatusFailed,
}

impl fmt::Display for ProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidWorkspace => "Invalid fixture workspace",
            Self::InvalidDirectory => "Invalid fixture working directory",
            Self::OutsideWorkspace => "Fixture working directory is outside workspace",
            Self::UnsupportedPlatform => "Process fixtures are unavailable on this platform",
            Self::SpawnFailed => "Cannot start fixture",
            Self::CleanupFailed => "Cannot stop and reap fixture",
            Self::StatusFailed => "Cannot determine fixture status",
        })
    }
}

impl std::error::Error for ProcessError {}

/// Directory selection only, not an OS filesystem sandbox.
/// Assumes a trusted fixture directory; does not defend against concurrent
/// filesystem replacement between canonicalization and spawn.
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn new(root: &Path) -> Result<Self, ProcessError> {
        if !root.is_absolute() {
            return Err(ProcessError::InvalidWorkspace);
        }
        let root = fs::canonicalize(root).map_err(|_| ProcessError::InvalidWorkspace)?;
        if !root.is_dir() {
            return Err(ProcessError::InvalidWorkspace);
        }
        Ok(Self { root })
    }

    fn directory(&self, cwd: &Path) -> Result<PathBuf, ProcessError> {
        if fs::canonicalize(&self.root).ok().as_ref() != Some(&self.root) {
            return Err(ProcessError::InvalidWorkspace);
        }
        let path = self.root.join(cwd);
        let path = fs::canonicalize(path).map_err(|_| ProcessError::InvalidDirectory)?;
        if !path.starts_with(&self.root) {
            return Err(ProcessError::OutsideWorkspace);
        }
        if !path.is_dir() {
            return Err(ProcessError::InvalidDirectory);
        }
        Ok(path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessOutcome {
    Exited(Option<i32>),
    TimedOut,
    Cancelled,
    Stopped,
}

/// Sole owner of one explicitly selected leaf child. No detaching, output
/// forwarding, descendant handling, or access to process IDs outside tests.
/// A terminal outcome is cached only after the child has been joined.
pub struct FixtureOwner {
    child: Child,
    outcome: Option<ProcessOutcome>,
}

impl FixtureOwner {
    pub fn spawn(
        workspace: &Workspace,
        cwd: &Path,
        fixture: Fixture,
    ) -> Result<Self, ProcessError> {
        let directory = workspace.directory(cwd)?;
        let child = fixture_command(fixture)?
            .current_dir(directory)
            // Do not inherit ANY credentials (including custom variable names).
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| ProcessError::SpawnFailed)?;
        Ok(Self {
            child,
            outcome: None,
        })
    }

    pub fn poll(&mut self) -> Result<Option<ProcessOutcome>, ProcessError> {
        if self.outcome.is_none() {
            match self.child.try_wait() {
                Ok(Some(status)) => self.outcome = Some(ProcessOutcome::Exited(status.code())),
                Ok(None) => {}
                Err(_) => return Err(ProcessError::StatusFailed),
            }
        }
        Ok(self.outcome)
    }

    /// Wait up to a caller-provided duration. A zero duration is an immediate
    /// deadline. Observe already-completed children before cancellation.
    pub fn wait(
        &mut self,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<ProcessOutcome, ProcessError> {
        let started = Instant::now();
        loop {
            if let Some(outcome) = self.poll()? {
                return Ok(outcome);
            }
            if cancel.load(Ordering::Acquire) {
                return self.stop_as(ProcessOutcome::Cancelled);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return self.stop_as(ProcessOutcome::TimedOut);
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }

    pub fn stop(&mut self) -> Result<ProcessOutcome, ProcessError> {
        self.stop_as(ProcessOutcome::Stopped)
    }

    fn stop_as(&mut self, reason: ProcessOutcome) -> Result<ProcessOutcome, ProcessError> {
        if let Some(outcome) = self.poll()? {
            return Ok(outcome);
        }
        if self.child.kill().is_err() {
            // A natural exit between poll and kill is not a cleanup failure.
            return self.poll()?.ok_or(ProcessError::CleanupFailed);
        }
        self.child.wait().map_err(|_| ProcessError::CleanupFailed)?;
        self.outcome = Some(reason);
        Ok(reason)
    }
}

impl Drop for FixtureOwner {
    fn drop(&mut self) {
        // Explicit stop/wait reports cleanup errors. Drop has no error channel.
        if self.outcome.is_none() {
            let _ = self.stop();
        }
    }
}

#[cfg(unix)]
fn fixture_command(fixture: Fixture) -> Result<Command, ProcessError> {
    let command = match fixture {
        Fixture::Complete => {
            let mut command = Command::new("/bin/sleep");
            command.arg("0");
            command
        }
        Fixture::Wait => {
            let mut command = Command::new("/bin/sleep");
            command.arg("5");
            command
        }
        Fixture::CheckMarker => {
            let mut command = Command::new("/bin/test");
            command.args(["-f", ".nib-platform-fixture"]);
            command
        }
    };
    Ok(command)
}

#[cfg(not(unix))]
fn fixture_command(_: Fixture) -> Result<Command, ProcessError> {
    Err(ProcessError::UnsupportedPlatform)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_rejects_invalid_and_outside_directories_without_echoing_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        let other = temp.path().join("workspace-synthetic-secret");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(root.join("file"), "").unwrap();
        let workspace = Workspace::new(&root).unwrap();
        assert_eq!(
            Workspace::new(Path::new(".")).err(),
            Some(ProcessError::InvalidWorkspace)
        );
        assert_eq!(
            Workspace::new(&root.join("file")).err(),
            Some(ProcessError::InvalidWorkspace)
        );
        assert_eq!(
            workspace.directory(Path::new("file")),
            Err(ProcessError::InvalidDirectory)
        );
        assert_eq!(
            workspace.directory(Path::new("missing")),
            Err(ProcessError::InvalidDirectory)
        );
        assert_eq!(
            workspace.directory(&other),
            Err(ProcessError::OutsideWorkspace)
        );
        assert_eq!(
            workspace.directory(Path::new("../workspace-synthetic-secret")),
            Err(ProcessError::OutsideWorkspace)
        );
        let error = FixtureOwner::spawn(&workspace, &other, Fixture::Complete)
            .err()
            .unwrap();
        assert!(!format!("{error:?} {error}").contains("synthetic-secret"));
    }

    #[cfg(unix)]
    #[test]
    fn canonical_directory_and_actual_child_cwd() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        let sub = root.join("a b");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join(".nib-platform-fixture"), "").unwrap();
        symlink(&sub, root.join("inside")).unwrap();
        symlink(temp.path(), root.join("outside")).unwrap();
        let workspace = Workspace::new(&root).unwrap();
        assert_eq!(
            workspace.directory(Path::new("outside")),
            Err(ProcessError::OutsideWorkspace)
        );
        assert_eq!(
            FixtureOwner::spawn(&workspace, Path::new("outside"), Fixture::CheckMarker).err(),
            Some(ProcessError::OutsideWorkspace)
        );
        for (cwd, code) in [
            (Path::new("."), 1),
            (Path::new("inside"), 0),
            (sub.as_path(), 0),
        ] {
            let mut child = FixtureOwner::spawn(&workspace, cwd, Fixture::CheckMarker).unwrap();
            assert_eq!(
                child
                    .wait(Duration::from_secs(2), &AtomicBool::new(false))
                    .unwrap(),
                ProcessOutcome::Exited(Some(code))
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn completion_timeout_cancel_stop_and_drop_reap_owned_child() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        let cancel = AtomicBool::new(false);
        let spawn = |fixture| FixtureOwner::spawn(&workspace, Path::new("."), fixture).unwrap();

        let mut complete = spawn(Fixture::Complete);
        assert_eq!(
            complete.wait(Duration::from_secs(2), &cancel).unwrap(),
            ProcessOutcome::Exited(Some(0))
        );
        assert_eq!(complete.stop().unwrap(), ProcessOutcome::Exited(Some(0)));
        assert_reaped(complete.child.id());

        let mut timeout = spawn(Fixture::Wait);
        assert_eq!(
            timeout.wait(Duration::ZERO, &cancel).unwrap(),
            ProcessOutcome::TimedOut
        );
        assert_eq!(timeout.poll().unwrap(), Some(ProcessOutcome::TimedOut));
        assert_reaped(timeout.child.id());

        let mut cancelled = spawn(Fixture::Wait);
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(20));
                cancel.store(true, Ordering::Release);
            });
            assert_eq!(
                cancelled.wait(Duration::from_secs(2), &cancel).unwrap(),
                ProcessOutcome::Cancelled
            );
        });
        assert_reaped(cancelled.child.id());

        let mut stopped = spawn(Fixture::Wait);
        assert_eq!(stopped.stop().unwrap(), ProcessOutcome::Stopped);
        assert_eq!(stopped.stop().unwrap(), ProcessOutcome::Stopped);
        assert_reaped(stopped.child.id());

        let dropped = spawn(Fixture::Wait);
        let id = dropped.child.id();
        drop(dropped);
        assert_reaped(id);
    }

    #[cfg(unix)]
    fn assert_reaped(id: u32) {
        // Test only: query our own child's PID without signaling any process.
        // WNOHANG cannot block; a reaped child is no longer waitable.
        let mut status = 0;
        let pid = i32::try_from(id).unwrap();
        let result = unsafe { nix::libc::waitpid(pid, &mut status, nix::libc::WNOHANG) };
        assert_eq!(result, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(nix::libc::ECHILD)
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn unsupported_platform_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        assert_eq!(
            FixtureOwner::spawn(&workspace, Path::new("."), Fixture::Complete).err(),
            Some(ProcessError::UnsupportedPlatform)
        );
    }
}
