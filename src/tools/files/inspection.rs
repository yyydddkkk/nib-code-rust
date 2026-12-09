//! Explicit user-selected text snapshots in a trusted, stable workspace.
//! Inspection is read-only; replacement requires a separate explicit caller decision.
//! No model binding or OS sandbox is provided.
use super::{Page, ReadOptions, WorkspacePaths, bounded_read, diff, read};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::{
    fs::Metadata,
    path::{Component, Path, PathBuf},
};

/// Smaller than the Run file limit: bound both snapshot memory and serialized page size.
pub const TEXT_LIMIT: u64 = 256 * 1024;

fn relative(file: &Path) -> Result<()> {
    ensure!(
        !file.as_os_str().is_empty()
            && file
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "expected a workspace-relative file path without '..'"
    );
    Ok(())
}

fn snapshot(paths: &WorkspacePaths, file: &Path) -> Result<Vec<u8>> {
    relative(file)?;
    let resolved = paths.resolve(paths.root(), file)?;
    let bytes = bounded_read(&resolved, TEXT_LIMIT)?;
    ensure!(
        !bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok(),
        "expected UTF-8 text without NUL bytes"
    );
    Ok(bytes)
}

/// Return an exact text page, using the existing file service pagination contract.
pub fn read_page(paths: &WorkspacePaths, file: &Path, options: ReadOptions) -> Result<Page> {
    ensure!(options.offset != Some(0), "offset must be positive");
    ensure!(
        options.limit.is_none_or(|n| (1..=2000).contains(&n)),
        "limit must be between 1 and 2000"
    );
    ensure!(
        options.tail.is_none_or(|n| (1..=2000).contains(&n)),
        "tail must be between 1 and 2000"
    );
    ensure!(
        options.tail.is_none() || (options.offset.is_none() && options.limit.is_none()),
        "tail cannot be combined with offset or limit"
    );
    let bytes = snapshot(paths, file)?;
    Ok(read::page(bytes.as_slice(), options, true)?.0)
}

#[derive(Debug, Serialize)]
pub struct DiffPreview {
    /// Unlike the line comparison, this includes every trailing newline.
    pub identical: bool,
    pub before_trailing_newlines: usize,
    pub after_trailing_newlines: usize,
    pub added: usize,
    pub removed: usize,
    pub diff: String,
}

fn trailing_newlines(bytes: &[u8]) -> usize {
    bytes.iter().rev().take_while(|&&b| b == b'\n').count()
}

/// Compare two existing text snapshots. The preview is for display, not a patch.
pub fn diff_preview(paths: &WorkspacePaths, before: &Path, after: &Path) -> Result<DiffPreview> {
    Ok(compare(&snapshot(paths, before)?, &snapshot(paths, after)?))
}

fn compare(before: &[u8], after: &[u8]) -> DiffPreview {
    let (added, removed, diff) = diff::preview(before, after);
    DiffPreview {
        identical: before == after,
        before_trailing_newlines: trailing_newlines(before),
        after_trailing_newlines: trailing_newlines(after),
        added,
        removed,
        diff,
    }
}

/// User-authorized replacement of an existing text file. The exact approved
/// bytes are retained, not re-read from the candidate after confirmation.
/// Revalidation detects ordinary intervening edits, not adversarial races.
pub struct Replacement<'a> {
    paths: &'a WorkspacePaths,
    target: PathBuf,
    before: Vec<u8>,
    after: Vec<u8>,
    version: super::Version,
}

pub struct AppliedReplacement<'a> {
    replacement: Replacement<'a>,
    version: super::Version,
}

fn target_metadata(paths: &WorkspacePaths, target: &Path) -> Result<Metadata> {
    relative(target)?;
    let resolved = paths.resolve(paths.root(), target)?;
    // Refuse aliases for mutations; read-only inspection permits in-root links.
    ensure!(
        resolved == paths.root().join(target),
        "replacement target must not be a symlink"
    );
    let m = super::metadata(&resolved)?.ok_or_else(|| anyhow::anyhow!("file not found"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            m.nlink() == 1,
            "replacement target must not have hard links"
        );
    }
    Ok(m)
}

impl<'a> Replacement<'a> {
    pub fn prepare(paths: &'a WorkspacePaths, target: &Path, candidate: &Path) -> Result<Self> {
        let version = super::Version::of(&target_metadata(paths, target)?)?;
        let before = snapshot(paths, target)?;
        let after = snapshot(paths, candidate)?;
        ensure!(
            super::Version::of(&target_metadata(paths, target)?)? == version,
            "target changed during preview"
        );
        Ok(Self {
            paths,
            target: target.to_owned(),
            before,
            after,
            version,
        })
    }

    pub fn preview(&self) -> DiffPreview {
        compare(&self.before, &self.after)
    }

    pub fn apply(self) -> Result<AppliedReplacement<'a>> {
        ensure!(self.before != self.after, "replacement is identical");
        let version = self.checked_replace(&self.before, &self.after, &self.version)?;
        Ok(AppliedReplacement {
            replacement: self,
            version,
        })
    }

    fn checked_replace(
        &self,
        expected: &[u8],
        content: &[u8],
        version: &super::Version,
    ) -> Result<super::Version> {
        let current = target_metadata(self.paths, &self.target)?;
        ensure!(
            super::Version::of(&current)? == *version
                && snapshot(self.paths, &self.target)? == expected
                && super::Version::of(&target_metadata(self.paths, &self.target)?)? == *version,
            "target changed since preview; no replacement made"
        );
        super::replace(
            &self.paths.root().join(&self.target),
            content,
            Some(&current),
        )
    }
}

impl AppliedReplacement<'_> {
    pub fn rollback(self) -> Result<()> {
        let r = self.replacement;
        r.checked_replace(&r.after, &r.before, &self.version)?;
        Ok(())
    }
}
