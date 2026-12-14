//! Seatbelt adapter for leaf utilities only. No fork, shell, network, writes,
//! ambient environment, or executable search. sandbox-exec replaces itself
//! with the utility, so the owned child is the entire job.
use super::isolated::{Output, Program, capture};
use crate::tools::files::WorkspacePaths;
use anyhow::{Result, bail, ensure};
use std::{
    fs,
    path::Path,
    process::Command,
    sync::{OnceLock, atomic::AtomicBool},
    time::Duration,
};

const BACKEND: &str = "/usr/bin/sandbox-exec";

// This is a subset of developer_argv, not an alternative approval path.
// Compilers, interpreters and git may execute workspace-controlled code.
const LEAVES: &[&str] = &[
    "/bin/pwd",
    "/bin/echo",
    "/bin/ls",
    "/bin/cat",
    "/bin/test",
    "/bin/sleep",
    "/usr/bin/printf",
    "/usr/bin/head",
    "/usr/bin/tail",
    "/usr/bin/wc",
    "/usr/bin/stat",
    "/usr/bin/true",
    "/usr/bin/false",
];

pub(super) fn executable(approved: &str) -> Result<&'static str> {
    let name = Path::new(approved).file_name();
    LEAVES
        .iter()
        .copied()
        .find(|path| Path::new(path).file_name() == name)
        .ok_or_else(|| anyhow::anyhow!("Approved developer executable is unavailable on macOS"))
}

pub(super) fn run_argv(
    paths: &WorkspacePaths,
    user_home: Option<&Path>,
    cwd: &Path,
    program: Program<'_>,
    env: &[(&str, &str)],
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Output> {
    ensure!(
        env.is_empty()
            && program.rust_toolchain.is_none()
            && program
                .argv
                .first()
                .is_some_and(|arg| LEAVES.contains(&arg.as_str())),
        "Isolated command unavailable"
    );
    let Some(home) = user_home.and_then(|path| path.canonicalize().ok()) else {
        bail!("Isolated command requires a user home")
    };
    for root in paths.roots() {
        ensure!(
            super::workspace_root_allowed(root)
                && !home.starts_with(root)
                && ![".nib", ".codex", ".ssh", ".gnupg", ".aws"]
                    .iter()
                    .any(|name| root.starts_with(home.join(name)))
                && root.canonicalize().as_ref().ok() == Some(root)
                && root.is_dir()
                && !paths.denied().iter().any(|path| root.starts_with(path)),
            "Isolated command requires a dedicated workspace"
        );
    }
    ensure!(available(), "Isolated command unavailable");
    let cwd = paths.directory(paths.root(), cwd)?;
    capture(command(paths, &cwd, program.argv)?, timeout, cancel)
}

fn command(paths: &WorkspacePaths, cwd: &Path, argv: &[String]) -> Result<Command> {
    let mut cmd = Command::new(BACKEND);
    cmd.current_dir(cwd)
        .env_clear()
        .args(["-D", &format!("EXEC={}", argv[0])]);
    // dyld needs to open / as an openat base. Do not allow metadata on /
    // or grant a subpath there. Only generated parameter names enter SBPL.
    let mut profile = String::from(
        r#"(version 1)(deny default)
        (allow process-exec (literal (param "EXEC")))
        (allow file-read-data (literal "/"))"#,
    );
    for (index, path) in paths.roots().iter().chain(paths.denied()).enumerate() {
        let access = if index < paths.roots().len() {
            "allow"
        } else {
            "deny"
        };
        let path = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Unsupported workspace path"))?;
        cmd.arg("-D").arg(format!("P{index}={path}"));
        profile.push_str(&format!(
            r#"({access} file-read* (subpath (param "P{index}")))"#
        ));
    }
    cmd.arg("-p").arg(profile).args(argv);
    Ok(cmd)
}

pub(super) fn available() -> bool {
    static VERIFIED: OnceLock<bool> = OnceLock::new();
    *VERIFIED.get_or_init(|| probe().is_ok())
}

fn probe() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("project");
    fs::create_dir(&root)?;
    fs::write(root.join("inside"), "allowed")?;
    fs::write(temp.path().join("outside"), "forbidden")?;
    let protected = root.join("protected");
    fs::write(&protected, "private")?;
    let paths = WorkspacePaths::new(&root, &[protected])?;
    let run = |file: &str| {
        let argv = ["/bin/cat".into(), file.into()];
        capture(
            command(&paths, paths.root(), &argv)?,
            Duration::from_secs(3),
            &AtomicBool::new(false),
        )
    };
    let allowed = run("inside")?;
    ensure!(
        allowed.code == 0 && allowed.text == "allowed",
        "Sandbox probe failed"
    );
    for file in ["../outside", "protected"] {
        let denied = run(file)?;
        ensure!(
            denied.code == 1 && denied.text == format!("cat: {file}: Operation not permitted\n"),
            "Sandbox denial failed"
        );
    }
    temp.close()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_profile_denies_writes_even_inside_grants() {
        probe().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir(&root).unwrap();
        let paths = WorkspacePaths::new(&root, &[]).unwrap();
        // Test the profile itself, not just the production leaf whitelist.
        assert!(executable("/usr/bin/touch").is_err());
        for file in ["marker", "../marker"] {
            let argv = ["/usr/bin/touch".into(), file.into()];
            let output = capture(
                command(&paths, paths.root(), &argv).unwrap(),
                Duration::from_secs(3),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(output.code, 1, "{}", output.text);
            assert!(
                output.text.contains("Operation not permitted"),
                "{}",
                output.text
            );
            assert!(!root.join(file).exists());
        }
        temp.close().unwrap();
    }

    #[test]
    fn native_output_is_bounded_and_merged() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("large"), vec![b'x'; 70_000]).unwrap();
        let paths = WorkspacePaths::new(&root, &[]).unwrap();
        let run = |args: &[&str]| {
            run_argv(
                &paths,
                Some(temp.path()),
                paths.root(),
                Program {
                    argv: &args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>(),
                    rust_toolchain: None,
                },
                &[],
                Duration::from_secs(3),
                &AtomicBool::new(false),
            )
            .unwrap()
        };
        let output = run(&["/bin/cat", "large"]);
        assert_eq!(output.code, 0);
        assert!(output.text.ends_with("[4464 bytes omitted]"));
        assert!(output.text.len() < 66 * 1024);
        fs::write(root.join("small"), "merged\n").unwrap();
        let output = run(&["/bin/cat", "small", "missing"]);
        assert_eq!(output.code, 1);
        assert!(
            output.text.starts_with("merged\ncat: missing: "),
            "{}",
            output.text
        );
        temp.close().unwrap();
    }
}
