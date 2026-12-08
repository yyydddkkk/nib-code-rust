//! Structural validation of frozen metadata. Never consults the filesystem.
use super::*;
use std::path::Component;

// Keep the persisted field names unchanged. All deserialization, including
// Session restore, goes through the same validation as the explicit CLI.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Wire {
    skills: Vec<Skill>,
    indexed: Vec<String>,
    skipped: Vec<Diagnostic>,
    missing: Vec<String>,
    installed: Vec<String>,
    enabled_plugins: Vec<Package>,
    servers: Vec<Server>,
}

impl TryFrom<Wire> for Snapshot {
    type Error = anyhow::Error;

    fn try_from(wire: Wire) -> Result<Self> {
        let snapshot = Self {
            skills: wire.skills,
            indexed: wire.indexed,
            skipped: wire.skipped,
            missing: wire.missing,
            installed: wire.installed,
            enabled_plugins: wire.enabled_plugins,
            servers: wire.servers,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }
}

fn absolute(path: &Path) -> bool {
    path.is_absolute() && !path.as_os_str().as_encoded_bytes().contains(&0)
}

fn confined(path: &Path, root: &Path) -> bool {
    absolute(path)
        && path != root
        && path.starts_with(root)
        && !path.components().any(|part| part == Component::ParentDir)
}

fn store_root(root: &Path) -> bool {
    absolute(root)
        && !root.components().any(|part| part == Component::ParentDir)
        && root.parent().is_some_and(|p| p.ends_with("plugins/store"))
        && root.file_name().and_then(|p| p.to_str()).is_some_and(|id| {
            id.len() == 32
                && id
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        })
}

impl Snapshot {
    /// Validate consistency, not on-disk existence, content or authenticity.
    /// In particular an old package registration need not still exist.
    pub fn validate(&self) -> Result<()> {
        let mut skills = BTreeMap::new();
        for skill in &self.skills {
            ensure!(
                !skill.name.is_empty()
                    && !skill.name.contains('\0')
                    && !skill.description.trim().is_empty()
                    && skill.description.chars().count() <= 1024
                    && absolute(&skill.location)
                    && (!skill.command || (skill.disabled && skill.plugin_root.is_some())),
                "Invalid frozen skill"
            );
            ensure!(
                skills.insert(skill.name.as_str(), skill).is_none(),
                "Duplicate frozen skill"
            );
        }
        let mut indexed = BTreeSet::new();
        for name in &self.indexed {
            ensure!(indexed.insert(name.as_str()), "Duplicate indexed skill");
            ensure!(
                skills.get(name.as_str()).is_some_and(|s| !s.disabled),
                "Invalid indexed skill"
            );
        }
        let mut missing = BTreeSet::new();
        for name in &self.missing {
            ensure!(
                bare_name(name) && missing.insert(name) && !skills.contains_key(name.as_str()),
                "Invalid missing skill"
            );
        }
        for diagnostic in &self.skipped {
            ensure!(
                absolute(&diagnostic.path) && !diagnostic.reason.is_empty(),
                "Invalid skill diagnostic"
            );
        }

        let mut installed = BTreeSet::new();
        for name in &self.installed {
            ensure!(
                valid_package_name(name) && installed.insert(name.as_str()),
                "Invalid installed plugin"
            );
        }
        let mut servers = BTreeMap::new();
        for server in &self.servers {
            ensure!(
                server.enabled && bare_name(&server.id),
                "Invalid frozen server"
            );
            server.validate().context("Invalid frozen server")?;
            ensure!(
                servers.insert(server.id.as_str(), server).is_none(),
                "Duplicate frozen server"
            );
        }

        let mut packages = BTreeSet::new();
        let mut roots = BTreeSet::new();
        let mut package_skills = BTreeSet::new();
        let mut package_servers = BTreeSet::new();
        for package in &self.enabled_plugins {
            ensure!(
                installed.contains(package.name.as_str())
                    && packages.insert(package.name.as_str())
                    && store_root(&package.root)
                    && roots.insert(&package.root),
                "Invalid enabled plugin"
            );
            let skill_prefix = format!("{}:", package.name);
            for skill in &package.skills {
                ensure!(
                    skill
                        .name
                        .strip_prefix(&skill_prefix)
                        .is_some_and(valid_package_name)
                        && skill.plugin_root.as_ref() == Some(&package.root)
                        && confined(&skill.location, &package.root),
                    "Invalid plugin skill namespace or path"
                );
                ensure!(
                    package_skills.insert(skill.name.as_str())
                        && skills.get(skill.name.as_str()) == Some(&skill),
                    "Inconsistent frozen plugin skill"
                );
                ensure!(
                    indexed.contains(skill.name.as_str()) != skill.disabled,
                    "Invalid plugin skill index"
                );
            }
            let server_prefix = format!("{}__", package.name);
            for server in &package.servers {
                ensure!(
                    server
                        .id
                        .strip_prefix(&server_prefix)
                        .is_some_and(valid_package_name)
                        && server.env.is_empty()
                        && server.header_env.is_none()
                        && server
                            .command
                            .iter()
                            .chain(&server.url)
                            .chain(&server.args)
                            .all(|s| !s.contains("${")),
                    "Invalid plugin server declaration"
                );
                ensure!(
                    package_servers.insert(server.id.as_str())
                        && servers.get(server.id.as_str()) == Some(&server),
                    "Inconsistent frozen plugin server"
                );
            }
        }
        for skill in &self.skills {
            ensure!(
                skill.plugin_root.is_some() == package_skills.contains(skill.name.as_str()),
                "Orphan frozen plugin skill"
            );
        }
        for server in &self.servers {
            if !package_servers.contains(server.id.as_str()) {
                ensure!(
                    server.env_bindings.is_empty()
                        && server.id != "custom"
                        && !crate::config::catalog::DEFINITIONS
                            .iter()
                            .any(|d| d.id == server.id),
                    "Invalid standalone server declaration"
                );
            }
        }
        Ok(())
    }

    /// Reference-style frozen Session counts; MCP counts are declarations only.
    pub fn summary(&self) -> String {
        format!(
            "Skills: {} on · {} found · {} missing · {} skipped\nPlugins: {} on · {} installed\nMCP: {} declared (not connected)",
            self.indexed.len(),
            self.skills.len(),
            self.missing.len(),
            self.skipped.len(),
            self.enabled_plugins.len(),
            self.installed.len(),
            self.servers.len()
        )
    }
}
