use super::{TEXT_LIMIT, entries, read_text};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub location: PathBuf,
    pub disabled: bool,
    pub plugin_root: Option<PathBuf>,
    pub command: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Diagnostic {
    pub path: PathBuf,
    pub reason: String,
}

fn scalar(raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.starts_with('"') || raw.starts_with('\'') {
        let quote = raw.as_bytes()[0];
        let bytes = raw.as_bytes();
        let mut i = 1;
        while i < bytes.len() {
            if quote == b'"' && bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == quote {
                if quote == b'\'' && bytes.get(i + 1) == Some(&quote) {
                    i += 2;
                    continue;
                }
                let tail = raw[i + 1..].trim();
                ensure!(tail.is_empty() || tail.starts_with('#'), "InvalidScalar");
                return if quote == b'"' {
                    serde_json::from_str(&raw[..=i]).map_err(|_| anyhow::anyhow!("InvalidScalar"))
                } else {
                    Ok(raw[1..i].replace("''", "'"))
                };
            }
            i += 1;
        }
        bail!("InvalidScalar");
    }
    Ok(raw
        .split_once(" #")
        .map_or(raw, |(value, _)| value)
        .trim()
        .into())
}

pub(super) fn parse(text: &str, fallback: &str, path: &Path) -> Result<Skill> {
    let mut lines = text.lines().peekable();
    ensure!(lines.next() == Some("---"), "MissingFrontmatter");
    let mut skill = Skill {
        name: fallback.into(),
        description: String::new(),
        location: path.into(),
        disabled: false,
        plugin_root: None,
        command: false,
    };
    let mut closed = false;
    while let Some(line) = lines.next() {
        if line == "---" {
            closed = true;
            break;
        }
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key {
            "description" if value.starts_with(['|', '>']) => {
                let mut indent = None;
                let mut block = Vec::new();
                while let Some(next) = lines.peek() {
                    let spaces = next.len() - next.trim_start_matches(' ').len();
                    if !next.trim().is_empty()
                        && (spaces == 0 || indent.is_some_and(|i| spaces < i))
                    {
                        break;
                    }
                    let next = lines.next().unwrap();
                    if next.trim().is_empty() {
                        block.push("");
                    } else {
                        block.push(&next[*indent.get_or_insert(spaces)..]);
                    }
                }
                skill.description = block
                    .join(if value.starts_with('>') { " " } else { "\n" })
                    .trim()
                    .into();
            }
            "description" => skill.description = scalar(value)?,
            "name" => {
                let name = scalar(value)?;
                if !name.is_empty() {
                    skill.name = name;
                }
            }
            "disable-model-invocation" => skill.disabled = scalar(value)? == "true",
            _ => {}
        }
    }
    ensure!(closed, "MissingFrontmatter");
    ensure!(!skill.description.trim().is_empty(), "MissingDescription");
    skill.description = skill.description.chars().take(1024).collect();
    Ok(skill)
}

/// Strip optional frontmatter without rewriting body bytes.
pub(super) fn body(text: &str) -> &str {
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return text;
    };
    if first.trim_end_matches(['\r', '\n']) != "---" {
        return text;
    }
    let mut offset = first.len();
    for line in lines {
        offset += line.len();
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return text[offset..].trim_matches(['\r', '\n']);
        }
    }
    ""
}

pub(super) fn discover(roots: &[PathBuf]) -> Result<(BTreeMap<String, Skill>, Vec<Diagnostic>)> {
    let mut skills = BTreeMap::new();
    let mut skipped = Vec::new();
    for root in roots {
        let children = match entries(root) {
            Ok(children) => children,
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(e) => {
                skipped.push(Diagnostic {
                    path: root.clone(),
                    reason: e.to_string(),
                });
                continue;
            }
        };
        for child in children {
            let name = child.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') || !child.path().is_dir() {
                continue;
            }
            let path = child.path().join("SKILL.md");
            match read_text(&path, TEXT_LIMIT).and_then(|text| parse(&text, name, &path)) {
                Ok(skill) => {
                    skills.insert(skill.name.clone(), skill);
                }
                Err(e) => skipped.push(Diagnostic {
                    path,
                    reason: e.to_string(),
                }),
            }
        }
    }
    Ok((skills, skipped))
}
