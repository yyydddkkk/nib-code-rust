//! Deterministic ignore-aware search over explicitly authorized workspaces.
pub mod web;

use super::files::{FILE_LIMIT, RunFiles, bounded_read, check_cancel};
use anyhow::{Result, anyhow};
use globset::{GlobBuilder, GlobMatcher};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::RegexBuilder;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

fn matcher(pattern: &str) -> Result<GlobMatcher> {
    let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
    Ok(GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(true)
        .build()?
        .compile_matcher())
}
fn matches(m: &GlobMatcher, pattern: &str, path: &Path) -> bool {
    if pattern.strip_prefix("./").unwrap_or(pattern).contains('/') {
        m.is_match(path)
    } else {
        path.file_name().is_some_and(|n| m.is_match(n))
    }
}
fn load_ignore(run: &RunFiles, dir: &Path) -> Option<Gitignore> {
    let path = dir.join(".gitignore");
    if run.paths().resolve(run.cwd(), &path).ok().as_ref() != Some(&path) {
        return None;
    }
    let bytes = bounded_read(&path, 1 << 20).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let mut builder = GitignoreBuilder::new(dir);
    for line in text.lines() {
        let _ = builder.add_line(None, line);
    }
    builder.build().ok()
}
struct Walk<'a> {
    run: &'a RunFiles,
    root: &'a Path,
    requested: &'a Path,
    filter: Option<(&'a GlobMatcher, &'a str)>,
    rules: Vec<Gitignore>,
    out: Vec<(PathBuf, PathBuf)>,
    max: usize,
}
impl Walk<'_> {
    fn visit(&mut self, dir: &Path) -> Result<()> {
        check_cancel(self.run.cancellation())?;
        let restore = self.rules.len();
        if let Some(rule) = load_ignore(self.run, dir) {
            self.rules.push(rule);
        }
        let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            check_cancel(self.run.cancellation())?;
            if self.out.len() > self.max {
                break;
            }
            let path = entry.path();
            let kind = entry.file_type()?;
            if entry.file_name() == ".git" || (!kind.is_dir() && !kind.is_file()) {
                continue;
            }
            if self
                .run
                .paths()
                .resolve(self.run.cwd(), &path)
                .ok()
                .as_ref()
                != Some(&path)
            {
                continue;
            }
            if self
                .rules
                .iter()
                .rev()
                .find_map(|r| {
                    let m = r.matched(&path, kind.is_dir());
                    (!m.is_none()).then(|| m.is_ignore())
                })
                .unwrap_or(false)
            {
                continue;
            }
            if kind.is_dir() {
                self.visit(&path)?;
            } else {
                let rel = path.strip_prefix(self.root)?;
                if self.filter.is_some_and(|(m, p)| !matches(m, p, rel)) {
                    continue;
                }
                let shown = if self.requested == Path::new(".") {
                    rel.to_owned()
                } else {
                    self.requested.join(rel)
                };
                self.out.push((shown, path));
            }
        }
        self.rules.truncate(restore);
        Ok(())
    }
}
fn files(
    run: &RunFiles,
    requested: &Path,
    filter: Option<&str>,
    max: usize,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let root = run.paths().resolve(run.cwd(), requested)?;
    if root.is_file() {
        return Ok(vec![(requested.to_owned(), root)]);
    }
    let compiled = filter.map(matcher).transpose()?;
    let mut walk = Walk {
        run,
        root: &root,
        requested,
        filter: compiled.as_ref().zip(filter),
        rules: vec![],
        out: vec![],
        max,
    };
    let ancestors = root
        .ancestors()
        .skip(1)
        .take_while(|p| p.starts_with(run.paths().root()))
        .collect::<Vec<_>>();
    for dir in ancestors.into_iter().rev() {
        if let Some(rule) = load_ignore(run, dir) {
            walk.rules.push(rule);
        }
    }
    walk.visit(&root)?;
    Ok(walk.out)
}
#[derive(Debug, Serialize)]
pub struct GlobResult {
    pub paths: Vec<PathBuf>,
    pub truncated: bool,
}
pub fn glob(run: &RunFiles, pattern: &str, path: &Path, limit: usize) -> Result<GlobResult> {
    let all = files(run, path, Some(pattern), limit)?;
    Ok(GlobResult {
        truncated: all.len() > limit,
        paths: all.into_iter().take(limit).map(|(p, _)| p).collect(),
    })
}

#[derive(Debug)]
pub struct GrepOptions<'a> {
    pub pattern: &'a str,
    pub path: &'a Path,
    pub glob: Option<&'a str>,
    pub ignore_case: bool,
    pub literal: bool,
    pub context: usize,
    pub limit: usize,
}
#[derive(Debug, Serialize)]
pub struct Match {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Vec<String>>,
}
#[derive(Debug, Serialize)]
pub struct GrepResult {
    pub matches: Vec<Match>,
    pub truncated: bool,
}
fn clip(line: &str, at: usize) -> String {
    if line.len() <= 500 {
        return line.to_owned();
    }
    // Leave space for UTF-8 omission markers and center around the first match.
    let start = line.ceil_char_boundary(at.saturating_sub(250).min(line.len() - 497));
    let available = 500 - if start > 0 { 3 } else { 0 };
    let mut end = (start + available).min(line.len());
    if end < line.len() {
        end -= 3;
    }
    let end = line.floor_char_boundary(end);
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        &line[start..end],
        if end < line.len() { "…" } else { "" }
    )
}
pub fn grep(run: &RunFiles, options: GrepOptions<'_>) -> Result<GrepResult> {
    let pattern = if options.literal {
        regex::escape(options.pattern)
    } else {
        options.pattern.to_owned()
    };
    let regex = RegexBuilder::new(&pattern)
        .case_insensitive(options.ignore_case)
        .multi_line(true)
        .size_limit(4 * 1024 * 1024)
        .build()
        .map_err(|error| {
            let reason = error.to_string();
            anyhow!(
                "invalid pattern {}: {}",
                serde_json::json!(
                    &options.pattern[..options
                        .pattern
                        .floor_char_boundary(options.pattern.len().min(200))]
                ),
                &reason[..reason.floor_char_boundary(reason.len().min(128))]
            )
        })?;
    let mut result = GrepResult {
        matches: vec![],
        truncated: false,
    };
    let limit = options.limit.max(1);
    for (rel, path) in files(run, options.path, options.glob, usize::MAX)? {
        check_cancel(run.cancellation())?;
        let Ok(bytes) = bounded_read(&path, FILE_LIMIT) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let lines: Vec<_> = text
            .split_terminator('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        for (i, line) in lines.iter().enumerate() {
            check_cancel(run.cancellation())?;
            let Some(m) = regex.find(line) else {
                continue;
            };
            if result.matches.len() == limit {
                result.truncated = true;
                return Ok(result);
            }
            let ctx = options.context;
            result.matches.push(Match {
                path: rel.clone(),
                line: i + 1,
                column: m.start() + 1,
                text: clip(line, m.start()),
                before: (ctx > 0).then(|| {
                    lines[i.saturating_sub(ctx)..i]
                        .iter()
                        .map(|l| clip(l, 0))
                        .collect()
                }),
                after: (ctx > 0).then(|| {
                    lines[i + 1..i.saturating_add(1).saturating_add(ctx).min(lines.len())]
                        .iter()
                        .map(|l| clip(l, 0))
                        .collect()
                }),
            });
        }
    }
    Ok(result)
}
