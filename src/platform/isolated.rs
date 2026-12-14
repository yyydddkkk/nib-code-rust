//! Private native, fail-closed backend for trusted local hooks and approved direct commands.
//! No unrestricted shell dispatch and no ambient environment inheritance.
use crate::tools::files::WorkspacePaths;
use anyhow::Result;
#[cfg(target_os = "linux")]
use anyhow::ensure;
use std::{path::Path, sync::atomic::AtomicBool, time::Duration};

pub(super) struct Output {
    pub code: i32,
    pub text: String,
    pub timed_out: bool,
    pub elapsed_ms: u64,
}

#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(super) struct Program<'a> {
    pub argv: &'a [String],
    pub rust_toolchain: Option<&'a Path>,
}

pub(super) fn run(
    paths: &WorkspacePaths,
    user_home: Option<&Path>,
    command: &str,
    env: &[(&str, &str)],
    timeout: Duration,
    cancel: &AtomicBool,
    rust_toolchain: Option<&Path>,
) -> Result<Output> {
    run_argv(
        paths,
        user_home,
        paths.root(),
        Program {
            argv: &["/bin/sh".to_owned(), "-c".to_owned(), command.to_owned()],
            rust_toolchain,
        },
        env,
        timeout,
        cancel,
    )
}

#[cfg(target_os = "linux")]
pub(super) fn run_argv(
    paths: &WorkspacePaths,
    user_home: Option<&Path>,
    cwd: &Path,
    program: Program<'_>,
    env: &[(&str, &str)],
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Output> {
    use std::{fs, process::Command};
    // The hook is explicit user configuration, but its process sees only
    // authorized project roots, trusted system executables and private temp.
    let root = paths.root();
    let canonical_home =
        user_home.map(|home| home.canonicalize().unwrap_or_else(|_| home.to_owned()));
    ensure!(
        root.parent().is_some()
            && !canonical_home
                .as_deref()
                .is_some_and(|home| home.starts_with(root)),
        "Isolated hook requires a dedicated workspace"
    );
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.env_clear().args([
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--clearenv",
    ]);
    for directory in ["/usr", "/bin", "/lib", "/lib64", "/sbin"] {
        if Path::new(directory).is_dir() {
            cmd.args(["--ro-bind", directory, directory]);
        }
    }
    cmd.args([
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--tmpfs",
        "/tmp/home",
        "--tmpfs",
        "/tmp/nib-temp",
        "--dir",
        "/etc",
    ]);
    if Path::new("/etc/ld.so.cache").is_file() {
        cmd.args(["--ro-bind", "/etc/ld.so.cache", "/etc/ld.so.cache"]);
    }
    for root in paths.roots() {
        ensure!(
            root.parent().is_some()
                && !paths.denied().iter().any(|path| root.starts_with(path))
                && ![
                    "/usr", "/bin", "/lib", "/lib64", "/sbin", "/etc", "/proc", "/sys", "/dev",
                    "/boot", "/root"
                ]
                .iter()
                .any(|p| root.starts_with(p)),
            "Isolated hook requires a local authorized project root"
        );
        cmd.arg("--bind").arg(root).arg(root);
    }
    // Exclusions within mounted roots remain invisible to the child. Never
    // mount an ambient home or state directory merely to run a configured hook.
    let mut hidden = Vec::<std::path::PathBuf>::new();
    for path in paths.denied() {
        if !paths.roots().iter().any(|root| path.starts_with(root)) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if meta.is_symlink() {
            continue;
        }
        if hidden.iter().any(|previous| path.starts_with(previous)) {
            continue;
        }
        hidden.push(path.clone());
        if meta.is_dir() {
            cmd.arg("--tmpfs").arg(path);
        } else if meta.is_file() {
            cmd.args(["--ro-bind", "/dev/null"]).arg(path);
        }
    }
    cmd.args([
        "--setenv",
        "PATH",
        "/usr/bin:/bin",
        "--setenv",
        "HOME",
        "/tmp/home",
        "--setenv",
        "TMPDIR",
        "/tmp/nib-temp",
        "--setenv",
        "LANG",
        "C.UTF-8",
    ]);
    for (name, value) in env {
        cmd.args(["--setenv", name, value]);
    }
    if let Some(toolchain) = program.rust_toolchain {
        cmd.arg("--ro-bind")
            .arg(toolchain)
            .arg("/opt/nib-rust-toolchain");
        cmd.args([
            "--setenv",
            "PATH",
            "/opt/nib-rust-toolchain/bin:/usr/bin:/bin",
            "--setenv",
            "CARGO_HOME",
            "/tmp/nib-temp/cargo",
        ]);
    }
    cmd.args(["--remount-ro", "/tmp", "--remount-ro", "/"]);
    let cwd = paths.directory(root, cwd)?;
    cmd.arg("--chdir").arg(cwd).arg("--").args(program.argv);
    capture(cmd, timeout, cancel)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn capture(
    mut cmd: std::process::Command,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Output> {
    use std::{
        io::Read,
        process::{Child, Stdio},
        sync::atomic::Ordering,
        thread,
        time::Instant,
    };
    let (read, write) = std::io::pipe()?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(write.try_clone()?))
        .stderr(Stdio::from(write));
    struct Owned(Child);
    impl Drop for Owned {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let mut child = Owned(
        cmd.spawn()
            .map_err(|_| anyhow::anyhow!("Isolated hook unavailable"))?,
    );
    drop(cmd);
    let reader = thread::spawn(move || -> std::io::Result<String> {
        const LIMIT: usize = 64 * 1024;
        let mut read = read;
        let mut buffer = [0u8; 8192];
        let mut output = Vec::new();
        let mut total = 0usize;
        loop {
            let n = match read.read(&mut buffer) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if n == 0 {
                break;
            }
            total = total.saturating_add(n);
            let keep = n.min(LIMIT - output.len());
            output.extend_from_slice(&buffer[..keep]);
        }
        let mut text = String::from_utf8_lossy(&output).into_owned();
        if total > output.len() {
            text.push_str(&format!("\n[{} bytes omitted]", total - output.len()));
        }
        Ok(text)
    });
    let start = Instant::now();
    let status = (|| -> Result<(i32, bool)> {
        loop {
            if let Some(status) = child.0.try_wait()? {
                return Ok((status.code().unwrap_or(1), false));
            }
            if cancel.load(Ordering::Acquire) || !timeout.is_zero() && start.elapsed() >= timeout {
                child.0.kill().ok();
                child.0.wait()?;
                return Ok((124, true));
            }
            thread::sleep(Duration::from_millis(10));
        }
    })();
    if status.is_err() {
        let _ = child.0.kill();
        let _ = child.0.wait();
    }
    let text = reader
        .join()
        .map_err(|_| anyhow::anyhow!("Isolated hook output failed"))??;
    let (code, timed_out) = status?;
    Ok(Output {
        code,
        text,
        timed_out,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

#[cfg(target_os = "macos")]
pub(super) use super::macos::run_argv;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn run_argv(
    _: &WorkspacePaths,
    _: Option<&Path>,
    _: &Path,
    _: Program<'_>,
    _: &[(&str, &str)],
    _: Duration,
    _: &AtomicBool,
) -> Result<Output> {
    anyhow::bail!("Isolated hooks unavailable on this platform")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::{Arc, atomic::Ordering},
        time::Instant,
    };

    #[test]
    fn actual_isolated_owned_process_merges_output_and_preserves_exit_status() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        fs::create_dir(&project).unwrap();
        let paths = WorkspacePaths::new(&project, &[]).unwrap();
        let cancel = AtomicBool::new(false);
        let result = run(
            &paths,
            Some(temp.path()),
            "printf 'one\n'; printf 'two\n' >&2; exit 7",
            &[],
            Duration::from_secs(3),
            &cancel,
            None,
        )
        .unwrap();
        assert_eq!(result.code, 7, "{}", result.text);
        assert_eq!(result.text, "one\ntwo\n");
        let result = run(
            &paths,
            Some(temp.path()),
            "printf '%070000d' 0",
            &[],
            Duration::from_secs(3),
            &cancel,
            None,
        )
        .unwrap();
        assert_eq!(result.code, 0);
        assert!(result.text.ends_with("[4464 bytes omitted]"));
        assert!(result.text.len() < 66 * 1024);
    }

    #[test]
    fn isolation_reaps_descendants_on_normal_exit_timeout_and_cancel() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        fs::create_dir(&project).unwrap();
        let paths = WorkspacePaths::new(&project, &[]).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        // Benign fixtures: delayed marker files must never appear after the
        // owned command exits, times out or observes cancellation.
        let markers = [
            (
                "normal",
                "(sleep 0.8; touch normal) & exit 0",
                Duration::from_secs(3),
            ),
            (
                "timeout",
                "(sleep 0.8; touch timeout) & wait",
                Duration::from_millis(100),
            ),
            (
                "cancelled",
                "(sleep 0.8; touch cancelled) & wait",
                Duration::ZERO,
            ),
        ];
        for (i, (marker, command, timeout)) in markers.into_iter().enumerate() {
            let signal = if i == 2 {
                let cancel = cancel.clone();
                Some(std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(100));
                    cancel.store(true, Ordering::Release);
                }))
            } else {
                None
            };
            let start = Instant::now();
            let result = run(
                &paths,
                Some(temp.path()),
                command,
                &[],
                timeout,
                &cancel,
                None,
            )
            .unwrap();
            if let Some(signal) = signal {
                signal.join().unwrap();
            }
            assert_eq!(result.code, if i == 0 { 0 } else { 124 }, "{}", result.text);
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(900));
            assert!(!project.join(marker).exists());
        }
    }
}
