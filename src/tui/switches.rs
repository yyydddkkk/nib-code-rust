//! Local switch menus read declarations, never the running Session or a transport.
use super::{Menu, model::safe_name};
use anyhow::{Result, bail, ensure};
use crossterm::event::KeyCode;
use nib::{config, extensions};
use std::path::Path;

#[derive(Clone, Copy)]
enum Kind {
    Skills,
    Mcp,
    Plugins,
}

struct Row {
    name: String,
    enabled: bool,
    disabled: bool,
    missing: bool,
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
        "/skills" => Kind::Skills,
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
                Kind::Skills => "usage: /skills [on|off <name>]",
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

fn native_skills(home: &Path) -> Result<Vec<(extensions::Skill, &'static str)>> {
    let user_home = if cfg!(windows) {
        std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
    } else {
        std::env::var_os("HOME")
    }
    .filter(|p| !p.is_empty())
    .map(std::path::PathBuf::from);
    extensions::native_skills(home, user_home.as_deref(), &std::env::current_dir()?)
}

impl Kind {
    fn save(self, name: &str, enabled: bool) -> Result<Vec<String>> {
        let home = extensions::switch_home()?;
        let action = if enabled { "on" } else { "off" };
        match self {
            Self::Skills => {
                if enabled {
                    let found = native_skills(&home)?;
                    let Some((skill, _)) = found.iter().find(|(s, _)| s.name == name) else {
                        bail!("skill not found: {name}");
                    };
                    ensure!(!skill.disabled, "skill disables model invocation: {name}");
                }
                config::save_skill(&home, name, enabled)
                    .map_err(|_| anyhow::anyhow!("could not save skills"))?;
                Ok(vec![format!("{name}: {action} · Applies to new sessions.")])
            }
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
            Self::Skills => {
                let mut saved = settings.skills;
                let mut rows = Vec::new();
                for (skill, source) in native_skills(&home)? {
                    let name = skill.name;
                    let enabled = saved.remove(&name) == Some(true) && !skill.disabled;
                    let summary = if skill.disabled {
                        "model invocation disabled"
                    } else {
                        skill.description.lines().next().unwrap_or_default()
                    };
                    rows.push(Row {
                        name,
                        enabled,
                        disabled: skill.disabled,
                        missing: false,
                        detail: format!("{source} · {}", safe_name(summary)),
                    });
                }
                rows.extend(
                    saved
                        .into_iter()
                        .filter(|(_, on)| *on)
                        .map(|(name, enabled)| Row {
                            name,
                            enabled,
                            disabled: false,
                            missing: true,
                            detail: "missing".into(),
                        }),
                );
                rows
            }
            Self::Mcp => settings
                .mcp_servers
                .into_iter()
                .map(|s| Row {
                    name: s.id,
                    enabled: s.enabled,
                    disabled: false,
                    missing: false,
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
                        missing: false,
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
                Kind::Skills => "No skills found.",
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
        format!("{mark} {}  {}", safe_name(&row.name), row.detail)
    }

    pub(super) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub(super) fn hint(&self) -> String {
        let cmd = match self.kind {
            Kind::Skills => "/skills",
            Kind::Mcp => "/mcp",
            Kind::Plugins => "/plugins",
        };
        let on = self.rows.iter().filter(|r| r.enabled).count();
        let hint = if matches!(self.kind, Kind::Skills) {
            "Space toggle · Enter insert · New sessions"
        } else {
            "Space toggle · Applies to new sessions"
        };
        format!(
            " {cmd} · {on}/{} on · {hint}  {}",
            self.rows.len(),
            self.query
        )
    }

    pub(super) fn key(&mut self, code: KeyCode, selected: &mut usize) -> Option<String> {
        match code {
            KeyCode::Up | KeyCode::Down if self.len() > 0 => {
                let step = if code == KeyCode::Up {
                    self.len() - 1
                } else {
                    1
                };
                *selected = (*selected + step) % self.len();
                return None;
            }
            KeyCode::Enter | KeyCode::Tab if matches!(self.kind, Kind::Skills) => {
                let row = &self.rows[*self.hits.get(*selected)?];
                if row.missing {
                    self.notice = Some(format!("skill not found: {}", safe_name(&row.name)));
                    return None;
                }
                return Some(format!("${} ", safe_name(&row.name)));
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let row = &self.rows[*self.hits.get(*selected)?];
                if row.disabled {
                    return None;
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
            _ => return None,
        }
        let query = self.query.to_ascii_lowercase();
        self.hits = (0..self.rows.len())
            .filter(|&i| self.rows[i].name.to_ascii_lowercase().contains(&query))
            .collect();
        *selected = (*selected).min(self.len().saturating_sub(1));
        None
    }
}
