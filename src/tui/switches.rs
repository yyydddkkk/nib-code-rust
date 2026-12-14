//! Local switch menus read declarations, never the running Session or a transport.
use super::{Menu, model::safe_name};
use anyhow::{Result, bail, ensure};
use crossterm::event::KeyCode;
use nib::{config, extensions};
use std::path::Path;

#[derive(Clone, Copy)]
enum Kind {
    Mcp,
    Plugins,
}

struct Row {
    name: String,
    enabled: bool,
    disabled: bool,
    detail: String,
}

pub(super) struct Switches {
    kind: Kind,
    rows: Vec<Row>,
    query: String,
    hits: Vec<usize>,
    notice: Option<String>,
}

pub(super) fn command(text: &str) -> Option<Menu> {
    let mut words = text.split_whitespace();
    let kind = match words.next()? {
        "/mcp" => Kind::Mcp,
        "/plugins" => Kind::Plugins,
        _ => return None,
    };
    let result = match (words.next(), words.next(), words.next()) {
        (None, None, None) => Switches::open(kind),
        (Some(action @ ("on" | "off")), Some(name), None) => {
            kind.save(name, action == "on").map(Menu::Panel)
        }
        _ => Ok(Menu::Panel(vec![
            match kind {
                Kind::Mcp => "usage: /mcp [on|off <id>]",
                Kind::Plugins => "usage: /plugins [on|off <name>]",
            }
            .into(),
        ])),
    };
    Some(result.unwrap_or_else(|e| Menu::Panel(vec![safe_name(&e.to_string())])))
}

fn settings(home: &Path) -> Result<config::FileConfig> {
    // Parser diagnostics can include raw config lines.
    // FileConfig retains declaration order; snapshot Settings sorts by ID.
    config::FileConfig::load(home).map_err(|_| anyhow::anyhow!("Could not load extension settings"))
}

fn plugin_error(e: &anyhow::Error) -> String {
    if e.downcast_ref::<std::io::Error>()
        .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    {
        "FileNotFound".into()
    } else {
        safe_name(&e.to_string())
    }
}

impl Kind {
    fn save(self, name: &str, enabled: bool) -> Result<Vec<String>> {
        let home = extensions::switch_home()?;
        let action = if enabled { "on" } else { "off" };
        match self {
            Self::Mcp => {
                ensure!(
                    settings(&home)?.mcp_servers.iter().any(|s| s.id == name),
                    "MCP server not found: {name}"
                );
                config::save_mcp(&home, name, enabled)
                    .map_err(|_| anyhow::anyhow!("could not save MCP settings"))?;
                Ok(vec![format!("{name}: {action} · Applies to new sessions.")])
            }
            Self::Plugins => {
                settings(&home)?;
                let package = extensions::set_plugin_enabled(&home, name, enabled)
                    .map_err(|e| anyhow::anyhow!("{name}: {}", plugin_error(&e)))?;
                let mut lines = vec![format!("{name} · {action}")];
                if let Some(package) = package {
                    lines.extend(
                        package
                            .unsupported
                            .iter()
                            .map(|s| format!("Unsupported: {}", safe_name(s))),
                    );
                }
                lines.push("Applies to new sessions.".into());
                Ok(lines)
            }
        }
    }

    fn rows(self) -> Result<Vec<Row>> {
        let home = extensions::switch_home()?;
        let settings = settings(&home)?;
        Ok(match self {
            Self::Mcp => settings
                .mcp_servers
                .into_iter()
                .map(|s| Row {
                    name: s.id,
                    enabled: s.enabled,
                    disabled: false,
                    detail: String::new(),
                })
                .collect(),
            Self::Plugins => extensions::installed_plugins(&home)?
                .map(|(name, package)| {
                    let enabled = settings.plugins.get(&name) == Some(&true);
                    let disabled = !enabled && package.is_err();
                    let detail = match package {
                        Ok(p) if p.unsupported.is_empty() => p.summary(),
                        Ok(p) => format!(
                            "{} · Unsupported: {}",
                            p.summary(),
                            p.unsupported.join(", ")
                        ),
                        Err(e) => format!("unavailable: {}", plugin_error(&e)),
                    };
                    Row {
                        name,
                        enabled,
                        disabled,
                        detail: safe_name(&detail),
                    }
                })
                .collect(),
        })
    }
}

impl Switches {
    fn open(kind: Kind) -> Result<Menu> {
        let rows = kind.rows()?;
        if rows.is_empty() {
            bail!(match kind {
                Kind::Mcp => "No MCP servers configured.",
                Kind::Plugins => "No plugins installed.",
            });
        }
        Ok(Menu::Switches(Self {
            kind,
            hits: (0..rows.len()).collect(),
            rows,
            query: String::new(),
            notice: None,
        }))
    }

    pub(super) fn len(&self) -> usize {
        self.hits.len()
    }

    pub(super) fn label(&self, index: usize) -> String {
        let Some(&i) = self.hits.get(index) else {
            return "No matches".into();
        };
        let row = &self.rows[i];
        let mark = if row.enabled { "[✓]" } else { "[ ]" };
        format!("{mark} {}  {}", row.name, row.detail)
    }

    pub(super) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub(super) fn hint(&self) -> String {
        let cmd = match self.kind {
            Kind::Mcp => "/mcp",
            Kind::Plugins => "/plugins",
        };
        let on = self.rows.iter().filter(|r| r.enabled).count();
        format!(
            " {cmd} · {on}/{} on · Space toggle · Applies to new sessions  {}",
            self.rows.len(),
            self.query
        )
    }

    pub(super) fn key(&mut self, code: KeyCode, selected: &mut usize) {
        match code {
            KeyCode::Up | KeyCode::Down if self.len() > 0 => {
                let step = if code == KeyCode::Up {
                    self.len() - 1
                } else {
                    1
                };
                *selected = (*selected + step) % self.len();
                return;
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let Some(&i) = self.hits.get(*selected) else {
                    return;
                };
                let row = &self.rows[i];
                if row.disabled {
                    return;
                }
                // Like pinnedKey, keep warnings/errors and refresh even on a
                // failed save (an installation can disappear while browsing).
                self.notice = match self.kind.save(&row.name, !row.enabled) {
                    Ok(lines) if lines.iter().any(|l| l.starts_with("Unsupported:")) => {
                        Some(lines.join(" · "))
                    }
                    Ok(_) => None,
                    Err(e) => Some(safe_name(&e.to_string())),
                };
                match self.kind.rows() {
                    Ok(rows) => self.rows = rows,
                    Err(e) => self.notice = Some(safe_name(&e.to_string())),
                }
            }
            KeyCode::Char(c) if !c.is_control() && self.query.len() + c.len_utf8() <= 256 => {
                self.query.push(c);
                *selected = 0;
            }
            KeyCode::Backspace => {
                self.query.pop();
                *selected = 0;
            }
            _ => return,
        }
        let query = self.query.to_ascii_lowercase();
        self.hits = (0..self.rows.len())
            .filter(|&i| self.rows[i].name.to_ascii_lowercase().contains(&query))
            .collect();
        *selected = (*selected).min(self.len().saturating_sub(1));
    }
}
