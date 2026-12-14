mod install;
use super::{
    JSON_LIMIT, Server, Skill, TEXT_LIMIT, entries, read_text, skills, valid_package_name,
};
use anyhow::{Context, Result, bail, ensure};
pub(super) use install::cli;
pub use install::{set_plugin_enabled, switch_home};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub root: PathBuf,
    pub skills: Vec<Skill>,
    pub servers: Vec<Server>,
    pub unsupported: Vec<String>,
}

fn string(value: &Value) -> Result<&str> {
    value.as_str().context("InvalidPluginManifest")
}

fn json(path: &Path) -> Result<Value> {
    serde_json::from_str(&read_text(path, JSON_LIMIT)?)
        .map_err(|_| anyhow::anyhow!("InvalidPluginJson"))
}

// Check each prefix before looking below it, including dangling links.
pub(super) fn no_links(path: &Path) -> Result<()> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        match prefix.symlink_metadata() {
            Ok(meta) => ensure!(!meta.is_symlink(), "InvalidPluginPath"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn child(root: &Path, relative: &Path) -> Result<PathBuf> {
    ensure!(!relative.is_absolute(), "InvalidPluginPath");
    // Reject lexical escape even when the eventual target resolves back inside.
    let mut depth = 0usize;
    for part in relative.components() {
        match part {
            std::path::Component::Normal(_) => depth += 1,
            std::path::Component::CurDir => (),
            std::path::Component::ParentDir if depth > 0 => depth -= 1,
            _ => bail!("InvalidPluginPath"),
        }
    }
    let path = root.join(relative);
    no_links(&path)?;
    let path = fs::canonicalize(path)?;
    ensure!(path != root && path.starts_with(root), "InvalidPluginPath");
    Ok(path)
}

fn optional(root: &Path, relative: &Path) -> Result<Option<PathBuf>> {
    match child(root, relative) {
        Ok(path) => Ok(Some(path)),
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

struct Loader {
    root: PathBuf,
    name: String,
    skills: BTreeMap<String, Skill>,
    servers: BTreeMap<String, Server>,
    unsupported: BTreeSet<String>,
    seen: BTreeSet<PathBuf>,
    mcp_files: BTreeMap<PathBuf, bool>,
}

impl Loader {
    fn add(&mut self, file: PathBuf, command: bool) -> Result<()> {
        if !self.seen.insert(file.clone()) {
            return Ok(());
        }
        let fallback = if command {
            file.file_stem()
        } else {
            file.parent().and_then(Path::file_name)
        }
        .and_then(|s| s.to_str())
        .context("InvalidPluginSkillName")?;
        let text = read_text(&file, TEXT_LIMIT)?;
        let mut skill = match skills::parse(&text, fallback, &file) {
            Ok(skill) => skill,
            Err(e)
                if command
                    && matches!(
                        e.to_string().as_str(),
                        "MissingFrontmatter" | "MissingDescription"
                    ) =>
            {
                Skill {
                    name: fallback.into(),
                    description: fallback.into(),
                    location: file.clone(),
                    disabled: true,
                    plugin_root: None,
                    command: true,
                }
            }
            Err(e) => return Err(e),
        };
        ensure!(valid_package_name(&skill.name), "InvalidPluginSkillName");
        skill.name = format!("{}:{}", self.name, skill.name);
        skill.plugin_root = Some(self.root.clone());
        skill.command = command;
        skill.disabled |= command;
        for marker in [
            "allowed-tools:",
            "context:",
            "agent:",
            "model:",
            "hooks:",
            "!`",
        ] {
            if text.contains(marker) {
                self.unsupported.insert(format!("{}: {marker}", skill.name));
            }
        }
        ensure!(
            self.skills.insert(skill.name.clone(), skill).is_none(),
            "PluginSkillNameConflict"
        );
        Ok(())
    }

    fn scan(&mut self, relative: &Path, command: bool, default: bool) -> Result<()> {
        let Some(full) = optional(&self.root, relative)? else {
            ensure!(default, "InvalidPluginPath");
            return Ok(());
        };
        if full.is_file() {
            ensure!(
                if command {
                    full.extension().is_some_and(|s| s == "md")
                } else {
                    full.file_name().is_some_and(|s| s == "SKILL.md")
                },
                "InvalidPluginPath"
            );
            return self.add(full, command);
        }
        ensure!(full.is_dir(), "InvalidPluginPath");
        if !command && let Some(file) = optional(&self.root, &relative.join("SKILL.md"))? {
            return self.add(file, false);
        }
        for entry in entries(&full)? {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let kind = entry.file_type()?;
            if command && kind.is_file() && entry.path().extension().is_some_and(|s| s == "md") {
                self.add(child(&self.root, &relative.join(entry.file_name()))?, true)?;
            } else if !command && kind.is_dir() {
                self.add(
                    child(
                        &self.root,
                        &relative.join(entry.file_name()).join("SKILL.md"),
                    )?,
                    false,
                )?;
            }
        }
        Ok(())
    }

    fn paths(&mut self, value: &Value, command: bool) -> Result<()> {
        match value {
            Value::String(path) => self.scan(Path::new(path), command, false),
            Value::Array(paths) => {
                for path in paths {
                    self.scan(Path::new(string(path)?), command, false)?;
                }
                Ok(())
            }
            _ => {
                self.unsupported.insert(
                    if command {
                        "inline commands"
                    } else {
                        "inline skills"
                    }
                    .into(),
                );
                Ok(())
            }
        }
    }

    fn server(&self, name: &str, value: &Value) -> Result<Server> {
        ensure!(valid_package_name(name), "InvalidPluginMcp");
        let fields = value.as_object().context("InvalidPluginMcp")?;
        let mut server = Server {
            id: format!("{}__{name}", self.name),
            enabled: true,
            ..Default::default()
        };
        let root = self.root.to_str().context("InvalidPluginPath")?;
        let expand = |value: &Value| -> Result<String> {
            let value = string(value)?.replace("${CLAUDE_PLUGIN_ROOT}", root);
            ensure!(!value.contains("${"), "UnsupportedPluginVariable");
            Ok(value)
        };
        for (key, value) in fields {
            match key.as_str() {
                "command" => server.command = Some(expand(value)?),
                "url" => server.url = Some(expand(value)?),
                "args" => {
                    server.args = value
                        .as_array()
                        .context("InvalidPluginMcp")?
                        .iter()
                        .map(expand)
                        .collect::<Result<_>>()?
                }
                "env" => {
                    for (name, value) in value.as_object().context("InvalidPluginMcp")? {
                        server.env_bindings.insert(
                            name.clone(),
                            string(value)?.replace("${CLAUDE_PLUGIN_ROOT}", root),
                        );
                    }
                }
                "type" => {
                    let kind = string(value)?;
                    ensure!(
                        matches!(kind, "http" | "stdio"),
                        "UnsupportedPluginMcpTransport"
                    );
                    ensure!(
                        (kind == "http") == fields.contains_key("url"),
                        "InvalidPluginMcp"
                    );
                }
                _ => bail!("UnsupportedPluginMcpField"),
            }
        }
        ensure!(
            server.url.is_none() || (!fields.contains_key("args") && !fields.contains_key("env")),
            "InvalidPluginMcp"
        );
        server.validate()?;
        Ok(server)
    }

    fn mcp(&mut self, value: &Value, depth: usize) -> Result<()> {
        ensure!(
            depth <= 16 && self.mcp_files.len() <= 1024,
            "PluginMcpNesting"
        );
        match value {
            Value::String(relative) => {
                let full = child(&self.root, Path::new(relative))?;
                if let Some(loaded) = self.mcp_files.get(&full) {
                    ensure!(*loaded, "PluginMcpNesting");
                    return Ok(());
                }
                self.mcp_files.insert(full.clone(), false);
                self.mcp(&json(&full)?, depth + 1)?;
                self.mcp_files.insert(full, true);
            }
            Value::Array(values) => {
                for v in values {
                    self.mcp(v, depth + 1)?;
                }
            }
            _ => {
                let servers = value
                    .get("mcpServers")
                    .unwrap_or(value)
                    .as_object()
                    .context("InvalidPluginMcp")?;
                for (name, value) in servers {
                    match self.server(name, value) {
                        Ok(server) => ensure!(
                            self.servers.insert(server.id.clone(), server).is_none(),
                            "PluginMcpNameConflict"
                        ),
                        Err(e) => {
                            self.unsupported.insert(format!("MCP {name}: {e}"));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl Package {
    pub fn summary(&self) -> String {
        let commands = self.skills.iter().filter(|s| s.command).count();
        let skills = self.skills.len() - commands;
        let servers = self.servers.len();
        let plural = |n| if n == 1 { "" } else { "s" };
        format!(
            "{skills} skill{} · {commands} command{} · {servers} MCP server{}",
            plural(skills),
            plural(commands),
            plural(servers)
        )
    }

    fn description(&self, indent: &str) -> String {
        let mut out = format!("{}\n", self.summary());
        for item in &self.unsupported {
            out.push_str(&format!("{indent}Unsupported: {}\n", display(item)));
        }
        out
    }

    pub fn load(directory: &Path) -> Result<Self> {
        no_links(directory)?;
        let root = fs::canonicalize(directory)?;
        let manifest = json(&child(&root, Path::new(".claude-plugin/plugin.json"))?)?;
        let fields = manifest.as_object().context("InvalidPluginManifest")?;
        let name = string(fields.get("name").context("InvalidPluginManifest")?)?;
        ensure!(valid_package_name(name), "InvalidPluginName");
        let mut l = Loader {
            root,
            name: name.into(),
            skills: BTreeMap::new(),
            servers: BTreeMap::new(),
            unsupported: BTreeSet::new(),
            seen: BTreeSet::new(),
            mcp_files: BTreeMap::new(),
        };
        l.scan(Path::new("skills"), false, true)?;
        l.scan(Path::new("commands"), true, true)?;
        for (key, command) in [("skills", false), ("commands", true)] {
            if let Some(value) = fields.get(key) {
                l.paths(value, command)?;
            }
        }
        if optional(&l.root, Path::new(".mcp.json"))?.is_some() {
            l.mcp(&Value::String(".mcp.json".into()), 0)?;
        }
        if let Some(value) = fields.get("mcpServers") {
            l.mcp(value, 0)?;
        }
        for key in fields.keys() {
            if ![
                "$schema",
                "name",
                "version",
                "description",
                "author",
                "homepage",
                "repository",
                "license",
                "keywords",
                "metadata",
                "displayName",
                "icon",
                "documentationUrl",
                "supportUrl",
                "privacyPolicyUrl",
                "termsOfServiceUrl",
                "defaultEnabled",
                "skills",
                "commands",
                "mcpServers",
            ]
            .contains(&key.as_str())
            {
                l.unsupported.insert(key.clone());
            }
        }
        for entry in [
            "agents",
            "hooks",
            ".lsp.json",
            "output-styles",
            "workflows",
            "themes",
            "monitors",
            "bin",
        ] {
            if l.root.join(entry).symlink_metadata().is_ok() {
                l.unsupported.insert(entry.into());
            }
        }
        Ok(Self {
            name: l.name,
            root: l.root,
            skills: l.skills.into_values().collect(),
            servers: l.servers.into_values().collect(),
            unsupported: l.unsupported.into_iter().collect(),
        })
    }
}

/// Explicit, read-only inventory, including unavailable and disabled packages.
pub(super) fn catalog(home: &Path, diagnostic: bool) -> Result<String> {
    use std::fmt::Write;
    let settings = super::load_settings(home)?;
    let mut names: BTreeSet<_> = installed_names(home)?.into_iter().collect();
    if diagnostic {
        names.extend(settings.plugins.iter().cloned());
    }
    if names.is_empty() {
        return Ok("No plugins installed.\n".into());
    }
    let mut out = String::new();
    for name in names {
        let state = if settings.plugins.contains(&name) {
            "on"
        } else {
            "off"
        };
        match registered(home, &name) {
            Ok(package) => {
                let _ = write!(out, "{name} · {state} · {}", package.description("  "));
            }
            Err(e) => {
                let _ = writeln!(
                    out,
                    "{name} · {state} · unavailable: {}",
                    display(&e.to_string())
                );
            }
        }
    }
    out.push_str(if diagnostic {
        "Applies to new sessions. MCP declarations only.\n"
    } else {
        "Applies to new sessions.\n"
    });
    Ok(out)
}

// Manifest field names are untrusted terminal text.
fn display(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

pub(super) fn installed_names(home: &Path) -> Result<Vec<String>> {
    let directory = home.join("plugins/installed");
    // Session callers may supply an aliased user home (e.g. macOS /var).
    // Treat that base as given, but never follow a redirected catalog below it.
    for path in [home.join("plugins"), directory.clone()] {
        match path.symlink_metadata() {
            Ok(meta) => ensure!(meta.is_dir(), "InvalidPluginPath"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        }
    }
    let list = match entries(&directory) {
        Ok(list) => list,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(vec![]);
        }
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    for entry in list {
        if entry.file_type()?.is_file()
            && let Ok(name) = entry.file_name().into_string()
            && valid_package_name(&name)
        {
            names.push(name);
        }
    }
    Ok(names)
}

fn installed_root(home: &Path, name: &str) -> Result<PathBuf> {
    ensure!(valid_package_name(name), "InvalidPluginName");
    let record = home.join("plugins/installed").join(name);
    no_links(&record)?;
    ensure!(record.symlink_metadata()?.is_file(), "InvalidPluginPath");
    let text = read_text(&record, 4096)?;
    let root = Path::new(text.trim_end_matches(['\r', '\n']));
    let store = home.join("plugins/store");
    let id = root
        .file_name()
        .and_then(|s| s.to_str())
        .context("InvalidPluginPath")?;
    ensure!(
        root.as_os_str() == store.join(id).as_os_str()
            && id.len() == 32
            && id
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
        "InvalidPluginPath"
    );
    Ok(root.to_owned())
}

pub(super) fn registered(home: &Path, name: &str) -> Result<Package> {
    let root = installed_root(home, name)?;
    no_links(&root)?;
    ensure!(fs::canonicalize(&root)? == root, "InvalidPluginPath");
    let package = Package::load(&root)?;
    ensure!(package.name == name, "InvalidPluginName");
    Ok(package)
}
