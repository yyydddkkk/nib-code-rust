//! Identify the build that created a Session without invoking git at runtime.
use std::{path::Path, process::Command};

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()
        .ok()?;
    output.status.success().then_some(())?;
    let value = String::from_utf8(output.stdout).ok()?;
    let value = value.trim();
    (!value.is_empty() && !value.contains(['\n', '\r'])).then(|| value.into())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let mut version = env!("CARGO_PKG_VERSION").to_owned();
    // Do not identify a source tarball by an unrelated ancestor repository.
    if Path::new(".git").exists() {
        for name in [
            Some("HEAD".to_owned()),
            git(&["symbolic-ref", "-q", "HEAD"]),
            Some("packed-refs".to_owned()),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(path) = git(&["rev-parse", "--git-path", &name])
                && Path::new(&path).is_file()
            {
                println!("cargo:rerun-if-changed={path}");
            }
        }
        if let Some(id) = git(&["rev-parse", "--short", "HEAD"])
            && (4..=64).contains(&id.len())
            && id.bytes().all(|b| b.is_ascii_hexdigit())
        {
            version.push('+');
            version.push_str(&id);
        }
    }
    println!("cargo:rustc-env=NIB_BUILD_VERSION={version}");
}
