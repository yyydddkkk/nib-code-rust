//! Constrained local developer commands. No model-created shell, network or
//! arbitrary executable path. Explicit workspace mode is required by caller.
use crate::tools::files::WorkspacePaths;
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Duration,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalArgs {
    command: String,
    cwd: Option<PathBuf>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    detached: bool,
}

#[derive(Serialize)]
pub struct LocalResult {
    pub exit_code: Option<i32>,
    pub output: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

fn developer_argv(command: &str) -> Result<Vec<String>> {
    let mut argv = shlex::split(command)
        .ok_or_else(|| anyhow::anyhow!("Expected a direct command with quoted arguments"))?;
    ensure!(
        !argv.is_empty() && argv.len() <= 256,
        "Expected 1..256 command arguments"
    );
    let name = &argv[0];
    let allowed = match name.as_str() {
        "pwd" | "printf" | "echo" | "ls" | "cat" | "head" | "tail" | "wc" | "stat" | "test"
        | "true" | "false" | "sleep" | "uname" => true,
        "git" => argv.get(1).is_some_and(|s| {
            matches!(
                s.as_str(),
                "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files"
            )
        }),
        "cargo" => argv
            .get(1)
            .is_some_and(|s| matches!(s.as_str(), "build" | "check" | "test" | "fmt" | "clippy")),
        "make" | "cmake" | "ninja" | "rustc" | "cc" | "gcc" | "clang" | "c++" => true,
        "python3" => {
            argv.get(1).is_some_and(|s| s == "-m")
                && argv
                    .get(2)
                    .is_some_and(|s| matches!(s.as_str(), "unittest" | "pytest"))
        }
        _ => false,
    };
    if !allowed {
        bail!(
            "refused by nib: command is not an approved local development operation. Use file tools or ask the user to run other commands."
        )
    }
    argv[0] = format!("/usr/bin/{name}");
    Ok(argv)
}

pub(super) fn validated_toolchain(
    paths: &WorkspacePaths,
    user_home: Option<&Path>,
    configured: &Path,
) -> Result<PathBuf> {
    let path = configured
        .canonicalize()
        .map_err(|_| anyhow::anyhow!("Configured local Rust toolchain is unavailable"))?;
    ensure!(
        path.parent().is_some()
            && !user_home.is_some_and(|home| home.starts_with(&path)
                || [".nib", ".codex", ".ssh", ".gnupg", ".aws"]
                    .iter()
                    .any(|name| path.starts_with(home.join(name))))
            && !paths
                .denied()
                .iter()
                .any(|denied| path.starts_with(denied) || denied.starts_with(&path))
            && path.join("bin/cargo").is_file()
            && path.join("bin/rustc").is_file()
            && path.join("lib/rustlib").is_dir(),
        "Expected an explicit installed Rust toolchain directory"
    );
    Ok(path)
}

pub struct Prepared {
    argv: Vec<String>,
    cwd: PathBuf,
    timeout: Duration,
    rust_toolchain: Option<PathBuf>,
}

pub fn prepare(
    paths: &WorkspacePaths,
    user_home: Option<&Path>,
    base: &Path,
    args: LocalArgs,
    configured_toolchain: Option<&Path>,
) -> Result<Prepared> {
    ensure!(!args.detached, "Detached execution is not available");
    let mut argv = developer_argv(&args.command)?;
    #[cfg(target_os = "macos")]
    let rust_toolchain = {
        let _ = (user_home, configured_toolchain);
        argv[0] = super::macos::executable(&argv[0])?.to_owned();
        None
    };
    #[cfg(not(target_os = "macos"))]
    let mut rust_toolchain = None;
    #[cfg(not(target_os = "macos"))]
    if matches!(
        Path::new(&argv[0]).file_name().and_then(|n| n.to_str()),
        Some("cargo" | "rustc")
    ) && let Some(configured) = configured_toolchain
    {
        let path = validated_toolchain(paths, user_home, configured)?;
        let name = Path::new(&argv[0]).file_name().unwrap().to_string_lossy();
        argv[0] = format!("/opt/nib-rust-toolchain/bin/{name}");
        rust_toolchain = Some(path);
    } else {
        let executable = Path::new(&argv[0])
            .canonicalize()
            .map_err(|_| anyhow::anyhow!("Approved developer executable is unavailable"))?;
        ensure!(
            executable.starts_with("/usr") && executable.is_file(),
            "Approved developer executable is outside the trusted system toolchain"
        );
        if executable.file_name().is_none_or(|name| name != "rustup") {
            argv[0] = executable.to_string_lossy().into_owned();
        }
    }
    let cwd = paths.directory(base, args.cwd.as_deref().unwrap_or(Path::new(".")))?;
    let timeout = args.timeout_ms.unwrap_or(120_000);
    ensure!(
        (1..=1_800_000).contains(&timeout),
        "timeout_ms must be between 1 and 1800000"
    );
    Ok(Prepared {
        argv,
        cwd,
        timeout: Duration::from_millis(timeout),
        rust_toolchain,
    })
}

pub fn execute_prepared(
    paths: &WorkspacePaths,
    user_home: Option<&Path>,
    prepared: Prepared,
    cancel: &AtomicBool,
) -> Result<LocalResult> {
    let result = super::isolated::run_argv(
        paths,
        user_home,
        &prepared.cwd,
        super::isolated::Program {
            argv: &prepared.argv,
            rust_toolchain: prepared.rust_toolchain.as_deref(),
        },
        &[],
        prepared.timeout,
        cancel,
    )?;
    let output =
        crate::sandbox::redaction::mask(&result.text, crate::sandbox::redaction::Text::Plain)
            .into_owned();
    Ok(LocalResult {
        exit_code: (!result.timed_out).then_some(result.code),
        output,
        timed_out: result.timed_out,
        elapsed_ms: result.timed_out.then_some(result.elapsed_ms),
    })
}

pub fn available() -> bool {
    #[cfg(target_os = "linux")]
    {
        static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *AVAILABLE.get_or_init(|| {
            let mut command = std::process::Command::new("/usr/bin/bwrap");
            command.env_clear().args([
                "--unshare-all",
                "--die-with-parent",
                "--new-session",
                "--cap-drop",
                "ALL",
            ]);
            for dir in ["/usr", "/bin", "/lib", "/lib64"] {
                if Path::new(dir).is_dir() {
                    command.args(["--ro-bind", dir, dir]);
                }
            }
            command
                .args(["--", "/bin/true"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
    }
    #[cfg(target_os = "macos")]
    {
        super::macos::available()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn direct_developer_commands_allow_ordinary_argv_and_deny_dangerous_commands() {
        assert_eq!(
            developer_argv("printf '%s' 'hello world'").unwrap(),
            ["/usr/bin/printf", "%s", "hello world"]
        );
        assert!(developer_argv("cargo test --locked").is_ok());
        assert!(developer_argv("git status --short").is_ok());
        for command in [
            "rm fixture",
            "sudo true",
            "sh",
            "git push",
            "python3 -c 'print(1)'",
        ] {
            assert!(developer_argv(command).is_err());
        }
    }
}
