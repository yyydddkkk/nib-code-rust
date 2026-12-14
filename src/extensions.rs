//! Local metadata and explicit Session MCP support. Snapshot discovery itself
//! never contacts a server or starts a process.
mod config;
pub mod mcp;
mod plugin;
mod skills;
#[cfg(test)]
mod tests;
mod validation;

pub use config::{Server, Settings};
pub use plugin::{Package, set_plugin_enabled, switch_home};

pub use skills::{Diagnostic, Skill};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const TEXT_LIMIT: usize = 64 * 1024;
const JSON_LIMIT: usize = 1024 * 1024;
const ENTRY_LIMIT: usize = 10_000;

fn read_text(path: &Path, cap: usize) -> Result<String> {
    ensure!(fs::metadata(path)?.is_file(), "Not a regular file");
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((cap + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= cap, "FileTooLarge");
    String::from_utf8(bytes).context("InvalidUtf8")
}

fn entries(path: &Path) -> Result<Vec<fs::DirEntry>> {
    let mut result = Vec::new();
    for entry in fs::read_dir(path)? {
        ensure!(result.len() < ENTRY_LIMIT, "TooManyEntries");
        result.push(entry?);
    }
    result.sort_by_key(|entry| entry.file_name());
    Ok(result)
}

fn bare_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn valid_package_name(name: &str) -> bool {
    bare_name(name) && name.len() <= 100 && name.as_bytes()[0].is_ascii_alphanumeric()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "validation::Wire")]
pub struct Snapshot {
    /// All native skills and only enabled package entries (including manual-only entries).
    pub skills: Vec<Skill>,
    pub indexed: Vec<String>,
    pub skipped: Vec<Diagnostic>,
    pub missing: Vec<String>,
    pub installed: Vec<String>,
    pub enabled_plugins: Vec<Package>,
    /// Declarations only. No connections or schemas have been discovered.
    pub servers: Vec<Server>,
}

fn native_roots(home: &Path, user_home: Option<&Path>, project: &Path) -> Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    if let Some(user_home) = user_home {
        roots.push(std::path::absolute(user_home)?.join(".agents/skills"));
    }
    roots.extend([
        home.join("skills"),
        project.join(".agents/skills"),
        project.join(".nib/skills"),
    ]);
    Ok(roots)
}

/// Live native inventory for switches, independent of installed packages and frozen logs.
pub fn native_skills(
    home: &Path,
    user_home: Option<&Path>,
    cwd: &Path,
) -> Result<Vec<(Skill, &'static str)>> {
    let mut project = cwd;
    for ancestor in cwd.ancestors() {
        if ancestor.join(".git").try_exists()? {
            project = ancestor;
            break;
        }
    }
    let roots = native_roots(&std::path::absolute(home)?, user_home, project)?;
    let (skills, _) = skills::discover(&roots)?;
    let mut inventory = Vec::with_capacity(skills.len());
    for skill in skills.into_values() {
        let source = roots
            .iter()
            .rev()
            .zip([
                ".nib/skills",
                ".agents/skills",
                "$NIB_HOME/skills",
                "~/.agents/skills",
            ])
            .find(|(dir, _)| skill.location.starts_with(dir))
            .context("Unknown skill source")?
            .1;
        inventory.push((skill, source));
    }
    Ok(inventory)
}

impl Snapshot {
    /// Paths are deliberately explicit; the extension service never looks up HOME.
    pub fn load(home: &Path, user_home: &Path, project: &Path) -> Result<Self> {
        Self::load_optional_user_home(home, Some(user_home), project)
    }

    pub fn load_optional_user_home(
        home: &Path,
        user_home: Option<&Path>,
        project: &Path,
    ) -> Result<Self> {
        let home = std::path::absolute(home)?;
        let project = std::path::absolute(project)?;
        let settings = load_settings(&home)?;
        let roots = native_roots(&home, user_home, &project)?;
        let (mut skills, mut skipped) = skills::discover(&roots)?;
        let installed = plugin::installed_names(&home)?;
        let mut enabled_plugins = Vec::new();
        // Disabled declarations still reserve their IDs against plugin servers.
        let mut servers = settings.servers;
        let mut server_ids = BTreeSet::new();
        for server in &servers {
            ensure!(server_ids.insert(server.id.clone()), "Duplicate MCP server");
        }

        for name in &settings.plugins {
            let package = plugin::registered(&home, name)
                .with_context(|| format!("Plugin {name} unavailable"))?;
            for skill in &package.skills {
                ensure!(!skills.contains_key(&skill.name), "PluginSkillNameConflict");
                skills.insert(skill.name.clone(), skill.clone());
            }
            for server in &package.servers {
                ensure!(
                    server_ids.insert(server.id.clone()),
                    "PluginMcpNameConflict"
                );
                servers.push(server.clone());
            }
            enabled_plugins.push(package);
        }
        let indexed = skills
            .values()
            .filter(|s| {
                !s.disabled && (s.plugin_root.is_some() || settings.skills.contains(&s.name))
            })
            .map(|s| s.name.clone())
            .collect();
        let missing = settings
            .skills
            .iter()
            .filter(|name| !skills.contains_key(*name))
            .cloned()
            .collect();
        for skill in skills
            .values()
            .filter(|s| s.disabled && s.plugin_root.is_none())
        {
            skipped.push(Diagnostic {
                path: skill.location.clone(),
                reason: "disable-model-invocation".into(),
            });
        }
        let snapshot = Self {
            skills: skills.into_values().collect(),
            indexed,
            skipped,
            missing,
            installed,
            enabled_plugins,
            servers: servers.into_iter().filter(|s| s.enabled).collect(),
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Pure rendering of frozen metadata. Does not read skill bodies.
    pub fn append_index(&self, base: &str) -> String {
        if self.indexed.is_empty() {
            return base.into();
        }
        let selected: BTreeSet<_> = self.indexed.iter().collect();
        let mut out = format!(
            "{base}\n\nThe following skill descriptions are selected by the user. \
             An explicit $name mention or enabled package command may include the skill body in the user message.\n\
             If a task matches and the body is missing, use tools.read when available to read the listed SKILL.md only if workspace permissions allow it.\n\
             Resolve relative paths against the skill's directory (parent of SKILL.md). \
             Listing a skill grants no access to paths outside authorized roots and does not execute plugins.\n\n<available_skills>\n"
        );
        for skill in self.skills.iter().filter(|s| selected.contains(&s.name)) {
            use std::fmt::Write;
            let _ = write!(
                out,
                "  <skill>\n    <name>{}</name>\n    <description>{}</description>\n    <location>{}</location>\n",
                escape(&skill.name),
                escape(&skill.description),
                escape(&skill.location.to_string_lossy())
            );
            if let Some(root) = &skill.plugin_root {
                let _ = writeln!(
                    out,
                    "    <plugin_root>{}</plugin_root>",
                    escape(&root.to_string_lossy())
                );
            }
            out.push_str("  </skill>\n");
        }
        out.push_str("</available_skills>");
        out
    }

    /// Identify explicit, exact mentions without reading or executing anything.
    pub fn mentioned(&self, text: &str) -> Vec<&Skill> {
        let mut seen = BTreeSet::new();
        let mut result = Vec::new();
        for (i, c) in text.char_indices() {
            if c != '$' || (i != 0 && !text[..i].ends_with(char::is_whitespace)) {
                continue;
            }
            let name: String = text[i + 1..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':'))
                .collect();
            if seen.insert(name.clone())
                && let Some(skill) = self.skills.iter().find(|s| s.name == name)
            {
                result.push(skill);
            }
        }
        result
    }

    /// Expand only explicit user selections, never the index or model output.
    /// Missing or invalid files are skipped; committed expanded messages are
    /// replayed verbatim by Session, not expanded a second time.
    pub fn expand(&self, text: &str) -> String {
        use std::fmt::Write;
        let invoked = self.command(text);
        let mut used = self.mentioned(text);
        if let Some(skill) = invoked
            && !used.contains(&skill)
        {
            used.insert(0, skill);
        }
        let mut out = text.to_owned();
        for skill in used {
            // A package entry must still resolve to its original stored path.
            // Never follow a replacement link into a different package or file.
            if let Some(root) = &skill.plugin_root
                && (!skill.location.starts_with(root)
                    || plugin::no_links(&skill.location).is_err()
                    || fs::canonicalize(&skill.location).ok().as_ref() != Some(&skill.location))
            {
                continue;
            }
            let Ok(raw) = read_text(&skill.location, TEXT_LIMIT) else {
                continue;
            };
            if !skill.command && skills::parse(&raw, &skill.name, &skill.location).is_err() {
                continue;
            }
            let mut body = skills::body(&raw).to_owned();
            if let Some(root) = &skill.plugin_root {
                body = body.replace("${CLAUDE_PLUGIN_ROOT}", &root.to_string_lossy());
            }
            if invoked == Some(skill) {
                let args = text
                    .find(char::is_whitespace)
                    .map_or("", |i| text[i..].trim());
                body = body.replace("$ARGUMENTS", args);
            }
            if out.len() == text.len() {
                out.push_str("\n\nSkills explicitly named in this message; relative paths resolve against the skill's directory (parent of SKILL.md).");
            }
            let _ = write!(
                out,
                "\n\n<skill name=\"{}\" location=\"{}\">\n{}\n</skill>",
                escape(&skill.name),
                escape(&skill.location.to_string_lossy()),
                body
            );
        }
        out
    }

    pub fn command(&self, text: &str) -> Option<&Skill> {
        // The command name must start immediately after the slash.
        let name = text.strip_prefix('/')?.split([' ', '\t', '\n']).next()?;
        self.skills
            .iter()
            .find(|s| s.plugin_root.is_some() && s.name == name)
    }
}

/// Local inventory only. Keep unavailable installations visible for recovery.
pub fn installed_plugins(home: &Path) -> Result<impl Iterator<Item = (String, Result<Package>)>> {
    Ok(plugin::installed_names(home)?.into_iter().map(|name| {
        let package = plugin::registered(home, &name);
        (name, package)
    }))
}

fn load_settings(home: &Path) -> Result<Settings> {
    match read_text(&home.join("config.toml"), JSON_LIMIT) {
        Ok(text) => Settings::parse(&text),
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(Settings::default())
        }
        Err(e) => Err(e),
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Explicit diagnostic entry point, separate from Session/model startup.
pub fn cli(args: &[String]) -> Result<()> {
    match args {
        [cmd, rest @ ..] if cmd == "plugin" => plugin::cli(rest)?,
        [cmd, home, user_home, project] if cmd == "snapshot" => {
            let absolute = |p: &str| -> Result<PathBuf> { Ok(fs::canonicalize(p)?) };
            let snapshot =
                Snapshot::load(&absolute(home)?, &absolute(user_home)?, &absolute(project)?)?;
            println!("{}", serde_json::to_string(&snapshot)?);
        }
        [cmd, path] if cmd == "manifest" => println!(
            "{}",
            serde_json::to_string(&Package::load(Path::new(path))?)?
        ),
        [cmd, home] if cmd == "catalog" => {
            print!("{}", plugin::catalog(&fs::canonicalize(home)?, true)?);
        }
        [cmd, path] if cmd == "validate" => {
            // A standalone frozen snapshot may outlive every source file.
            let text = read_text(Path::new(path), 16 * JSON_LIMIT)?;
            let snapshot: Snapshot =
                serde_json::from_str(&text).context("Invalid extension snapshot")?;
            println!("{}", snapshot.summary());
        }
        _ => anyhow::bail!(
            "Usage: nib extensions snapshot <nib-home> <user-home> <project> | manifest <directory> | catalog <nib-home> | validate <snapshot.json>"
        ),
    }
    Ok(())
}
