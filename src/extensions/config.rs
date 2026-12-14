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
    pub(crate) fn validate(&self) -> Result<()> {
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
    pub fn parse(text: &str) -> Result<Self> {
        let file = crate::config::FileConfig::parse(text)?;
        let enabled = |values: BTreeMap<String, bool>| -> Result<BTreeSet<String>> {
            ensure!(values.keys().all(|key| bare_name(key)), "Expected bare key");
            Ok(values
                .into_iter()
                .filter_map(|(key, on)| on.then_some(key))
                .collect())
        };
        let skills = enabled(file.skills)?;
        let plugins = enabled(file.plugins)?;
        ensure!(
            plugins.iter().all(|n| valid_package_name(n)),
            "InvalidPluginName"
        );
        let mut servers = file.mcp_servers;
        servers.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(Self {
            skills,
            plugins,
            servers,
        })
    }
}

impl Server {
    pub(crate) fn set_config_field(&mut self, key: &str, value: &toml_edit::Value) -> Result<()> {
        let string = || -> Result<String> {
            Ok(value
                .as_str()
                .filter(|s| !s.is_empty())
                .context("Expected nonempty string")?
                .into())
        };
        let array = || -> Result<Vec<String>> {
            value
                .as_array()
                .context("Expected string array")?
                .iter()
                .map(|v| Ok(v.as_str().context("Expected string")?.into()))
                .collect()
        };
        match key {
            "command" => self.command = Some(string()?),
            "url" => self.url = Some(string()?),
            "header_env" => self.header_env = Some(string()?),
            "args" => self.args = array()?,
            "env" => self.env = array()?,
            _ => bail!("Unknown MCP key"),
        }
        Ok(())
    }
}
