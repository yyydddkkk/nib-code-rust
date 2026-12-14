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
    // Config parsing checks individual values at their source lines. Frozen
    // servers need the same checks even when no source document exists.
    fn check_command(command: &str) -> Result<()> {
        ensure!(
            !command.trim().is_empty() && !command.starts_with('-') && !command.contains('\0'),
            "Invalid MCP command"
        );
        Ok(())
    }

    fn check_url(url: &str) -> Result<()> {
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
        Ok(())
    }

    fn check_env(name: &str) -> Result<()> {
        ensure!(env_name(name), "Invalid environment variable name");
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if let Some(command) = &self.command {
            Self::check_command(command)?;
        }
        if let Some(url) = &self.url {
            Self::check_url(url)?;
        }
        for name in self.env.iter().chain(&self.header_env) {
            Self::check_env(name)?;
        }
        for (name, value) in &self.env_bindings {
            Self::check_env(name)?;
            template(value)?;
        }
        self.validate_transport()
    }

    pub(crate) fn validate_transport(&self) -> Result<()> {
        ensure!(
            self.command.is_some() != self.url.is_some(),
            "MCP server requires exactly one of command or url"
        );
        if self.command.is_some() {
            ensure!(self.header_env.is_none(), "header_env requires url");
        }
        if self.url.is_some() {
            ensure!(
                self.args.is_empty() && self.env.is_empty() && self.env_bindings.is_empty(),
                "args and env require command"
            );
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
        Ok(Self {
            skills,
            plugins,
            servers: file.mcp_servers,
        })
    }
}

impl Server {
    pub(crate) fn set_config_field(&mut self, key: &str, value: &toml_edit::Value) -> Result<()> {
        let string = |check: fn(&str) -> Result<()>| -> Result<String> {
            let input = value
                .as_str()
                .filter(|s| !s.is_empty())
                .context("Expected nonempty string")?;
            check(input)?;
            Ok(input.into())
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
            "command" => self.command = Some(string(Self::check_command)?),
            "url" => self.url = Some(string(Self::check_url)?),
            "header_env" => self.header_env = Some(string(Self::check_env)?),
            "args" => self.args = array()?,
            "env" => {
                self.env = array()?;
                for name in &self.env {
                    Self::check_env(name)?;
                }
            }
            _ => bail!("Unknown MCP key"),
        }
        Ok(())
    }
}
