use super::{bare_name, valid_package_name};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub id: String,
    pub command: Option<String>,
    pub url: Option<String>,
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub env_bindings: BTreeMap<String, String>,
    pub header_env: Option<String>,
    pub enabled: bool,
}

pub(super) fn env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, c)| c.is_ascii_alphabetic() || c == b'_' || (i > 0 && c.is_ascii_digit()))
}

pub(super) fn template(value: &str) -> Result<()> {
    let mut rest = value;
    while let Some((_, tail)) = rest.split_once("${") {
        let (name, next) = tail.split_once('}').context("InvalidEnvironmentTemplate")?;
        ensure!(env_name(name), "InvalidEnvironmentTemplate");
        rest = next;
    }
    Ok(())
}

impl Server {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.command.is_some() != self.url.is_some(),
            "MCP server requires exactly one of command or url"
        );
        if let Some(command) = &self.command {
            ensure!(
                !command.trim().is_empty() && !command.starts_with('-') && !command.contains('\0'),
                "Invalid MCP command"
            );
            ensure!(self.header_env.is_none(), "header_env requires url");
        }
        if let Some(url) = &self.url {
            let parsed = url::Url::parse(url).map_err(|_| anyhow::anyhow!("Invalid MCP URL"))?;
            ensure!(
                matches!(parsed.scheme(), "http" | "https")
                    && parsed.host_str().is_some()
                    && parsed.username().is_empty()
                    && parsed.password().is_none()
                    && url.split_once("://").is_some_and(|(_, tail)| {
                        !tail
                            .split(['/', '?', '#'])
                            .next()
                            .unwrap_or("")
                            .contains('@')
                    }),
                "MCP URL must be HTTP(S) without credentials"
            );
            ensure!(
                self.args.is_empty() && self.env.is_empty() && self.env_bindings.is_empty(),
                "args and env require command"
            );
        }
        ensure!(
            self.env.iter().all(|n| env_name(n))
                && self.header_env.as_ref().is_none_or(|n| env_name(n)),
            "Invalid environment variable name"
        );
        for (name, value) in &self.env_bindings {
            ensure!(env_name(name), "Invalid environment variable name");
            template(value)?;
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct Settings {
    pub skills: BTreeSet<String>,
    pub plugins: BTreeSet<String>,
    pub servers: Vec<Server>,
}

impl Settings {
    /// The pinned config syntax permits [mcp] switches and [mcp.id]
    /// definitions with the same key. Parse extension sections separately,
    /// rather than forcing those two namespaces into one TOML table.
    pub fn parse(text: &str) -> Result<Self> {
        // For ordinary TOML use its actual table structure. A section-looking
        // line in unrelated string data must never enable extensions.
        if let Ok(table) = toml::from_str::<toml::Table>(text) {
            let mut sections = BTreeMap::new();
            for (name, value) in table {
                match name.as_str() {
                    "skills" | "plugins" => {
                        sections.insert(
                            name,
                            value
                                .as_table()
                                .context("Expected extension table")?
                                .clone(),
                        );
                    }
                    "mcp" => {
                        let mut switches = toml::Table::new();
                        for (id, value) in value.as_table().context("Expected MCP table")? {
                            if let Some(definition) = value.as_table() {
                                sections.insert(format!("mcp.{id}"), definition.clone());
                            } else {
                                switches.insert(id.clone(), value.clone());
                            }
                        }
                        sections.insert(name, switches);
                    }
                    "mcp_dynamic" => bail!("Invalid MCP section"),
                    _ => {}
                }
            }
            return Self::from_sections(sections);
        }
        // Compatibility with the pinned MCP syntax, which permits a switch
        // and a definition with the same key (not valid standard TOML).
        let mut sections = BTreeMap::<String, toml::Table>::new();
        let mut current = None;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(section_header) = line.strip_prefix('[') {
                let (name, tail) = section_header
                    .split_once(']')
                    .context("Unterminated config section")?;
                let name = name.trim();
                current = None;
                if matches!(name, "skills" | "plugins" | "mcp") || name.starts_with("mcp.") {
                    ensure!(
                        tail.trim().is_empty() || tail.trim_start().starts_with('#'),
                        "Unexpected text after section"
                    );
                    ensure!(!sections.contains_key(name), "Duplicate extension section");
                    sections.insert(name.into(), toml::Table::new());
                    current = Some(name.to_owned());
                } else if name == "mcp_dynamic" {
                    bail!("Invalid MCP section");
                }
            } else if let Some(section) = &current {
                let (key, _) = line.split_once('=').context("Expected key = value")?;
                let key = key.trim();
                ensure!(bare_name(key), "Expected bare key");
                let value: toml::Table =
                    toml::from_str(line).map_err(|_| anyhow::anyhow!("Invalid extension value"))?;
                ensure!(value.len() == 1, "Expected one extension value");
                let table = sections.get_mut(section).unwrap();
                ensure!(!table.contains_key(key), "Duplicate extension key");
                table.insert(
                    key.into(),
                    value.get(key).context("Invalid extension key")?.clone(),
                );
            }
        }
        Self::from_sections(sections)
    }

    fn from_sections(sections: BTreeMap<String, toml::Table>) -> Result<Self> {
        for table in sections.values() {
            ensure!(table.keys().all(|key| bare_name(key)), "Expected bare key");
        }
        let switches = |section: &str| -> Result<BTreeSet<String>> {
            let mut result = BTreeSet::new();
            if let Some(table) = sections.get(section) {
                for (key, value) in table {
                    if value.as_bool().context("Enablement must be a boolean")? {
                        result.insert(key.clone());
                    }
                }
            }
            Ok(result)
        };
        let skills = switches("skills")?;
        let plugins = switches("plugins")?;
        ensure!(
            plugins.iter().all(|n| valid_package_name(n)),
            "InvalidPluginName"
        );
        let enabled = switches("mcp")?;
        let mut servers = Vec::new();
        for (section, table) in &sections {
            let Some(id) = section.strip_prefix("mcp.") else {
                continue;
            };
            ensure!(
                bare_name(id)
                    && id != "custom"
                    && !crate::config::catalog::DEFINITIONS
                        .iter()
                        .any(|d| d.id == id),
                "Invalid MCP server id"
            );
            let mut server = Server {
                id: id.into(),
                enabled: enabled.contains(id),
                ..Default::default()
            };
            let string = |value: &toml::Value| -> Result<String> {
                Ok(value
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("Expected nonempty string")?
                    .into())
            };
            let array = |value: &toml::Value| -> Result<Vec<String>> {
                value
                    .as_array()
                    .context("Expected string array")?
                    .iter()
                    .map(|v| Ok(v.as_str().context("Expected string")?.into()))
                    .collect()
            };
            for (key, value) in table {
                match key.as_str() {
                    "command" => server.command = Some(string(value)?),
                    "url" => server.url = Some(string(value)?),
                    "header_env" => server.header_env = Some(string(value)?),
                    "args" => server.args = array(value)?,
                    "env" => server.env = array(value)?,
                    _ => bail!("Unknown MCP key"),
                }
            }
            ensure!(
                server.url.is_none() || (!table.contains_key("args") && !table.contains_key("env")),
                "args and env require command"
            );
            server.validate()?;
            servers.push(server);
        }
        Ok(Self {
            skills,
            plugins,
            servers,
        })
    }
}
