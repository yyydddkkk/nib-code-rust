use anyhow::{Result, bail, ensure};
use std::{
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

/// Resolve existing links before processing '..', including dangling links.
pub(super) fn canonical(path: &Path) -> Result<PathBuf> {
    fn visit(path: &Path, mut base: PathBuf, links: &mut usize) -> Result<PathBuf> {
        for part in path.components() {
            if let Ok(m) = fs::metadata(&base) {
                ensure!(m.is_dir(), "not a directory: {}", base.display());
            }
            match part {
                Component::Prefix(_) | Component::RootDir => base.push(part),
                Component::CurDir => {}
                Component::ParentDir => {
                    base.pop();
                }
                Component::Normal(name) => {
                    base.push(name);
                    match fs::symlink_metadata(&base) {
                        Ok(m) if m.is_symlink() => {
                            *links += 1;
                            ensure!(*links <= 40, "symlink loop");
                            let target = fs::read_link(&base)?;
                            base.pop();
                            base = visit(&target, base, links)?;
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }
        Ok(base)
    }
    ensure!(path.is_absolute(), "absolute path required");
    visit(path, PathBuf::new(), &mut 0)
}

/// Explicit authority, never inferred from HOME or process cwd.
/// Canonical checks are advisory, not an OS sandbox against concurrent path changes.
#[derive(Clone, Debug)]
pub struct WorkspacePaths {
    root: PathBuf,
    roots: Vec<PathBuf>,
    denied: Vec<PathBuf>,
}
impl WorkspacePaths {
    pub fn new(root: &Path, denied: &[PathBuf]) -> Result<Self> {
        Self::with_roots(root, denied, &[])
    }
    pub fn with_roots(root: &Path, denied: &[PathBuf], extra: &[PathBuf]) -> Result<Self> {
        let root = root.canonicalize()?;
        ensure!(root.is_dir(), "workspace must be a directory");
        let mut roots = vec![root.clone()];
        for path in extra {
            let path = path.canonicalize()?;
            ensure!(path.is_dir(), "writable root must be a directory");
            if !roots.contains(&path) {
                roots.push(path);
            }
        }
        let mut exclusions = Vec::new();
        for path in denied {
            let full = root.join(path);
            exclusions.push(full.clone());
            exclusions.push(canonical(&full)?);
        }
        Ok(Self {
            root,
            roots,
            denied: exclusions,
        })
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }
    pub fn denied(&self) -> &[PathBuf] {
        &self.denied
    }
    pub fn resolve(&self, cwd: &Path, path: &Path) -> Result<PathBuf> {
        ensure!(!path.as_os_str().is_empty(), "invalid path");
        let requested = cwd.join(path);
        self.check(&requested)?;
        let resolved = canonical(&requested)?;
        self.check(&resolved)?;
        Ok(resolved)
    }
    fn check(&self, path: &Path) -> Result<()> {
        if !self.roots.iter().any(|root| path.starts_with(root))
            || self.denied.iter().any(|p| path.starts_with(p))
        {
            bail!(
                "path outside authorized workspace or denied: {}",
                path.display()
            );
        }
        Ok(())
    }
    pub fn directory(&self, base: &Path, path: &Path) -> Result<PathBuf> {
        let path = self.resolve(base, path)?;
        ensure!(path.is_dir(), "not a directory: {}", path.display());
        Ok(path)
    }
}
