//! Resolve only explicitly authorized local directories; cwd never widens them.
use anyhow::{Result, ensure};
use std::path::{Path, PathBuf};

pub fn workspace_root_allowed(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    if [
        "/System",
        "/Library",
        "/Applications",
        "/private/etc",
        "/private/var/db",
        "/private/var/log",
        "/private/var/root",
        "/private/var/lib",
        "/cores",
    ]
    .iter()
    .any(|system| path.starts_with(system))
        || [
            "/Users",
            "/Volumes",
            "/private",
            "/private/tmp",
            "/private/var",
            "/private/var/tmp",
            "/private/var/folders",
        ]
        .iter()
        .any(|broad| path == Path::new(broad))
    {
        return false;
    }
    path.parent().is_some()
        && ![
            "/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/proc", "/sys", "/dev", "/boot",
            "/var/log", "/var/lib",
        ]
        .iter()
        .any(|system| path.starts_with(system))
}

pub fn explicit_roots(
    project: &Path,
    requested: &[String],
    user_home: Option<&Path>,
    state: &Path,
) -> Result<Vec<PathBuf>> {
    let canonical_home =
        user_home.map(|home| home.canonicalize().unwrap_or_else(|_| home.to_owned()));
    let user_home = canonical_home.as_deref();
    let state = state.canonicalize().unwrap_or_else(|_| state.to_owned());
    let mut roots = Vec::new();
    for requested in requested {
        let path = Path::new(requested);
        ensure!(path.is_absolute(), "Writable roots must be absolute");
        let Ok(path) = path.canonicalize() else {
            continue;
        };
        ensure!(path.is_dir(), "Writable root must be a directory");
        let unsafe_root = !workspace_root_allowed(&path)
            || user_home.is_some_and(|home| home.starts_with(&path))
            || state.starts_with(&path)
            || path.starts_with(&state)
            || user_home.is_some_and(|home| {
                [".nib", ".codex", ".ssh", ".gnupg", ".aws"]
                    .iter()
                    .any(|name| path.starts_with(home.join(name)))
            })
            || [
                "/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/proc", "/sys", "/dev",
                "/boot", "/root",
            ]
            .iter()
            .any(|system| path.starts_with(Path::new(system)));
        ensure!(!unsafe_root, "Writable root is too broad or system-owned");
        if path != project && !roots.contains(&path) {
            roots.push(path);
        }
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_roots_are_canonical_existing_and_never_broad() {
        assert!(!workspace_root_allowed(Path::new("/")));
        assert!(!workspace_root_allowed(Path::new("/usr/local")));
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let home = temp.path().join("home");
        let state = home.join("state");
        let extra = temp.path().join("extra");
        for dir in [&project, &state, &extra] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let requested = vec![
            extra.display().to_string(),
            extra.display().to_string(),
            temp.path().join("missing").display().to_string(),
        ];
        assert_eq!(
            explicit_roots(&project, &requested, Some(&home), &state).unwrap(),
            [extra.canonicalize().unwrap()]
        );
        for broad in [temp.path(), home.as_path()] {
            assert!(
                explicit_roots(
                    &project,
                    &[broad.display().to_string()],
                    Some(&home),
                    &state
                )
                .is_err()
            );
        }
        let protected = home.join(".codex");
        std::fs::create_dir(&protected).unwrap();
        assert!(
            explicit_roots(
                &project,
                &[protected.display().to_string()],
                Some(&home),
                &state
            )
            .is_err()
        );
    }
}
