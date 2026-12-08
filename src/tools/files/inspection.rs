//! Read-only inspection of explicitly selected files in a trusted, stable workspace.
//! No Run, lock directory, observation history, or mutation authority is needed.
use super::{Page, ReadOptions, WorkspacePaths, bounded_read, diff, read};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::path::{Component, Path};

/// Smaller than the Run file limit: bound both snapshot memory and serialized page size.
pub const TEXT_LIMIT: u64 = 256 * 1024;

fn snapshot(paths: &WorkspacePaths, file: &Path) -> Result<Vec<u8>> {
    ensure!(
        !file.as_os_str().is_empty()
            && file
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "expected a workspace-relative file path without '..'"
    );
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
    Ok(read::page(bytes.as_slice(), options)?.0)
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
    let before = snapshot(paths, before)?;
    let after = snapshot(paths, after)?;
    let (added, removed, diff) = diff::preview(&before, &after);
    Ok(DiffPreview {
        identical: before == after,
        before_trailing_newlines: trailing_newlines(&before),
        after_trailing_newlines: trailing_newlines(&after),
        added,
        removed,
        diff,
    })
}
