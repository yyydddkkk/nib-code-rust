//! Configuration resolution without provider transport or process-global state.
pub mod catalog;
mod mcp;
mod persist;
#[cfg(test)]
mod tests;
use crate::auth::{Credential, Lookup, Store};
use anyhow::{Context, Result, bail, ensure};
pub use catalog::Protocol;
pub use persist::{
    add_endpoint, save_codex_fast, save_codex_reuse, save_effort, save_mcp, save_model, save_skill,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub type Env = BTreeMap<String, String>;
const FILE_CAP: u64 = 1024 * 1024;

pub fn home(env: &Env) -> Result<PathBuf> {
    if let Some(path) = env.get("NIB_HOME") {
        return Ok(path.into());
    }
    Ok(user_home(env)?.join(".nib"))
}
fn user_home(env: &Env) -> Result<PathBuf> {
    let value = if cfg!(windows) {
        env.get("USERPROFILE").or_else(|| env.get("HOME"))
    } else {
        env.get("HOME")
    };
    Ok(value.context("Missing home")?.into())
}
pub fn codex_home(env: &Env) -> Result<PathBuf> {
    if let Some(path) = env.get("CODEX_HOME") {
        return Ok(path.into());
    }
    default_codex_home(env)
}
/// The Codex CLI default, independent of nib's development isolation.
pub fn default_codex_home(env: &Env) -> Result<PathBuf> {
    Ok(user_home(env)?.join(".codex"))
}
/// Opt-in isolation for the Rust executable during migration. Library callers
/// retain the pinned Zig home and Codex fallback rules unless they use this.
/// Explicit homes (including synthetic credential stores) always take priority.
pub fn development_env(mut env: Env) -> Result<Env> {
    if !env.contains_key("NIB_HOME") {
        let home = user_home(&env)?.join(".nib-rust");
        env.insert(
            "NIB_HOME".into(),
            home.into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("Invalid home path"))?,
        );
    }
    if !env.contains_key("CODEX_HOME") {
        let codex = home(&env)?.join("codex");
        env.insert(
            "CODEX_HOME".into(),
            codex
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("Invalid Codex home path"))?,
        );
    }
    Ok(env)
}

pub fn record_tools(env: &Env) -> bool {
    env.get("NIB_RECORD").is_some_and(|v| v != "off")
}

pub(crate) fn read_optional(path: &Path) -> Result<Option<String>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut data = Vec::new();
    file.take(FILE_CAP + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= FILE_CAP, "File exceeds 1 MiB");
    Ok(Some(String::from_utf8(data).map_err(|error| {
        let line = error.as_bytes()[..error.utf8_error().valid_up_to()]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count()
            + 1;
        anyhow::anyhow!("{}:{line}: invalid UTF-8", path.display())
    })?))
}
pub(crate) fn atomic_write(path: &Path, data: &[u8], secret: bool) -> Result<()> {
    ensure!(data.len() as u64 <= FILE_CAP, "File exceeds 1 MiB");
    // Preserve a configuration symlink: replace its resolved target, not the link.
    // A dangling link is an error, rather than silently changing its meaning.
    let target = if fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) {
        fs::canonicalize(path)?
    } else {
        path.to_owned()
    };
    let path = target.as_path();
    let dir = path.parent().context("Missing parent directory")?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if secret {
            0o600
        } else {
            fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0o600)
        };
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = secret;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Default,
    Off,
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}
impl Effort {
    pub fn parse(value: &str) -> Result<Self> {
        serde_json::from_value(serde_json::Value::String(value.into())).map_err(|_| {
            anyhow::anyhow!(
                "Invalid effort; expected default|off|none|minimal|low|medium|high|xhigh|max"
            )
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Off => "off",
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}
#[derive(Debug, Clone, Default, Serialize)]
pub struct Reasoning {
    pub thinking: Option<bool>,
    pub effort: Option<Effort>,
}
impl Reasoning {
    pub fn set(&mut self, effort: Effort) {
        *self = match effort {
            Effort::Default => Self::default(),
            Effort::Off => Self {
                thinking: Some(false),
                effort: None,
            },
            other => Self {
                thinking: Some(true),
                effort: Some(other),
            },
        };
    }
    pub fn chat_effort(&self) -> &'static str {
        if self.thinking == Some(false) {
            "off"
        } else {
            self.effort.unwrap_or(Effort::Default).as_str()
        }
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub llm_concurrency: u64,
    pub llm_calls_per_run: u64,
    pub llm_input_kib: u64,
    pub agent_concurrency: u64,
    pub max_steps: Option<u64>,
    pub stream_idle_timeout_s: u64,
    pub stream_content_timeout_s: u64,
    pub request_timeout_s: u64,
    pub run_background_after_ms: u64,
    pub run_output_bytes: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            llm_concurrency: 4,
            llm_calls_per_run: 100,
            llm_input_kib: 256,
            agent_concurrency: 4,
            max_steps: None,
            stream_idle_timeout_s: 300,
            stream_content_timeout_s: 120,
            request_timeout_s: 300,
            run_background_after_ms: 10000,
            run_output_bytes: 32768,
        }
    }
}
impl Limits {
    fn validate(&self) -> Result<()> {
        for (name, value, min, max) in [
            ("llm_concurrency", self.llm_concurrency, 1, 64),
            ("llm_calls_per_run", self.llm_calls_per_run, 1, 10000),
            ("llm_input_kib", self.llm_input_kib, 1, 65536),
            ("agent_concurrency", self.agent_concurrency, 1, 64),
            ("max_steps", self.max_steps.unwrap_or(1), 1, 100000),
            ("stream_idle_timeout_s", self.stream_idle_timeout_s, 1, 3600),
            (
                "stream_content_timeout_s",
                self.stream_content_timeout_s,
                1,
                3600,
            ),
            ("request_timeout_s", self.request_timeout_s, 1, 3600),
            (
                "run_background_after_ms",
                self.run_background_after_ms,
                1,
                3600000,
            ),
            ("run_output_bytes", self.run_output_bytes, 16384, 16777216),
        ] {
            ensure!(
                (min..=max).contains(&value),
                "{name} must be between {min} and {max}"
            );
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexTransport {
    #[default]
    Websocket,
    Sse,
}
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunTool {
    #[default]
    Custom,
    Function,
}
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Summary {
    #[default]
    Off,
    Auto,
}
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub context_window: Option<u64>,
    pub protocol: Option<Protocol>,
    pub api_key_env: Option<String>,
    pub vision: Option<bool>,
    pub max_output: Option<u32>,
    pub transport: Option<CodexTransport>,
    pub run_tool: Option<RunTool>,
    pub reasoning_summary: Option<Summary>,
    pub fast: Option<bool>,
}
pub use crate::platform::Hooks;
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    #[default]
    Off,
    Workspace,
}
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sandbox {
    pub mode: SandboxMode,
    pub writable: Vec<String>,
}
#[derive(Clone, Default)]
pub struct FileConfig {
    pub provider: Option<String>,
    pub reuse_codex_cli: bool,
    pub effort: Option<Effort>,
    pub simple: bool,
    pub open: Option<String>,
    pub limits: Limits,
    pub providers: Vec<(String, Settings)>,
    pub skills: BTreeMap<String, bool>,
    pub plugins: BTreeMap<String, bool>,
    pub hooks: Hooks,
    pub sandbox: Sandbox,
    pub mcp: BTreeMap<String, bool>,
    pub mcp_servers: Vec<crate::extensions::Server>,
}
fn decode<T: serde::de::DeserializeOwned>(value: toml::Value, label: &str) -> Result<T> {
    value
        .try_into()
        .map_err(|_| anyhow::anyhow!("Invalid {label} configuration"))
}
pub fn endpoint_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
        "Use letters, digits, _ and - only"
    );
    ensure!(
        id != "custom" && catalog::definition(id).is_none(),
        "Name is taken by a built-in service"
    );
    Ok(())
}
fn env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, c)| c.is_ascii_alphabetic() || c == b'_' || (i > 0 && c.is_ascii_digit()))
}
fn config_error(text: &str, path: &[&str], message: impl std::fmt::Display) -> anyhow::Error {
    // Parse source spans only on error; never include parser input or values.
    let offset = toml_edit::Document::parse(text)
        .ok()
        .and_then(|doc| {
            let mut item = doc.as_item();
            for key in path {
                item = item.as_table_like()?.get(key)?;
            }
            item.span().map(|span| span.start)
        })
        .unwrap_or(0);
    let line = text.as_bytes()[..offset.min(text.len())]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
        + 1;
    anyhow::anyhow!("config.toml:{line}: {message}")
}
fn secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase().replace('-', "_");
    [
        "api_key",
        "apikey",
        "token",
        "secret",
        "password",
        "credential",
        "authorization",
    ]
    .iter()
    .any(|word| lower.contains(word))
}
const SECRET_GUIDANCE: &str = "secrets are not allowed; use NIB_API_KEY or DEEPSEEK_API_KEY (Codex uses CODEX_HOME/auth.json)";

fn settings(value: toml::Value, id: &str, custom: bool, text: &str) -> Result<Settings> {
    let base = if custom {
        vec!["providers", id]
    } else {
        vec![id]
    };
    let problem = |key: &str, message: &str| {
        let mut path = base.clone();
        if !key.is_empty() {
            path.push(key);
        }
        config_error(text, &path, message)
    };
    let table = value
        .as_table()
        .ok_or_else(|| problem("", "Expected provider table"))?;
    let mut allowed = vec!["model", "base_url", "context_window"];
    if custom {
        allowed.extend(["protocol", "api_key_env", "vision", "max_output"]);
    }
    if id == "codex" {
        allowed.extend(["transport", "run_tool", "reasoning_summary", "fast"]);
    }
    for (key, value) in table {
        if !allowed.contains(&key.as_str()) {
            return Err(problem(
                key,
                if secret_key(key) {
                    SECRET_GUIDANCE
                } else {
                    "unknown provider key"
                },
            ));
        }
        match key.as_str() {
            "context_window" | "max_output" => {
                let n = value
                    .as_integer()
                    .ok_or_else(|| problem(key, "must be an integer"))?;
                if n <= 0 || (key == "max_output" && u32::try_from(n).is_err()) {
                    return Err(problem(key, "must be a positive integer within range"));
                }
            }
            "vision" | "fast" => {
                if !value.is_bool() {
                    return Err(problem(key, "must be a boolean"));
                }
            }
            _ => {
                if !value.is_str() {
                    return Err(problem(key, "must be a string"));
                }
            }
        }
        let valid = match key.as_str() {
            "protocol" => matches!(
                value.as_str(),
                Some("responses" | "chat_completions" | "anthropic_messages")
            ),
            "transport" => matches!(value.as_str(), Some("websocket" | "sse")),
            "run_tool" => matches!(value.as_str(), Some("custom" | "function")),
            "reasoning_summary" => matches!(value.as_str(), Some("off" | "auto")),
            "api_key_env" => value.as_str().is_some_and(env_name),
            _ => true,
        };
        if !valid {
            return Err(problem(key, "invalid provider value"));
        }
    }
    let s: Settings =
        decode(value, "provider").map_err(|_| problem("", "Invalid provider configuration"))?;
    if custom
        && !(s.protocol.is_some()
            && s.base_url.as_ref().is_some_and(|s| !s.is_empty())
            && s.model.as_ref().is_some_and(|s| !s.is_empty())
            && s.context_window.is_some())
    {
        return Err(problem(
            "",
            "Custom provider requires protocol, base_url, model and context_window",
        ));
    }
    Ok(s)
}
impl FileConfig {
    pub fn parse(text: &str) -> Result<Self> {
        Self::parse_with_source(text).map(|(config, _)| config)
    }

    pub(crate) fn parse_with_source(text: &str) -> Result<(Self, mcp::Source<'_>)> {
        ensure!(text.len() as u64 <= FILE_CAP, "Configuration exceeds 1 MiB");
        let doc = mcp::document(text)?;
        Ok((Self::from_document(&doc)?, doc))
    }
    fn from_document(doc: &mcp::Source<'_>) -> Result<Self> {
        let text: &str = doc.raw();
        let mut table: toml::Table =
            toml::from_str(text).map_err(|_| anyhow::anyhow!("Invalid TOML configuration"))?;
        let mut out = Self::default();
        mcp::load(doc, &mut out)?;
        table.remove("mcp");
        table.remove("MCP");
        for (key, value) in table {
            let problem = |message: &str| config_error(text, &[&key], message);
            match key.as_str() {
                "provider" => {
                    out.provider = Some(
                        value
                            .as_str()
                            .ok_or_else(|| problem("must be a string"))?
                            .to_owned(),
                    )
                }
                "reuse_codex_cli" => out.reuse_codex_cli = decode(value, "reuse_codex_cli")?,
                "effort" => {
                    out.effort = Some(
                        Effort::parse(value.as_str().ok_or_else(|| problem("must be a string"))?)
                            .map_err(|_| problem("invalid effort"))?,
                    )
                }
                "ui" => {
                    out.simple = match value.as_str() {
                        Some("simple") => true,
                        Some("normal" | "pages") => false,
                        _ => bail!("ui must be normal or simple"),
                    }
                }
                "open" => {
                    let cmd: String = decode(value, "open")?;
                    ensure!(!cmd.trim().is_empty(), "open must not be empty");
                    out.open = Some(cmd);
                }
                "limits" => {
                    let fields = value
                        .as_table()
                        .ok_or_else(|| problem("Expected limits table"))?;
                    for (field, value) in fields {
                        let error = |message| config_error(text, &["limits", field], message);
                        if !matches!(
                            field.as_str(),
                            "llm_concurrency"
                                | "llm_calls_per_run"
                                | "llm_input_kib"
                                | "agent_concurrency"
                                | "max_steps"
                                | "stream_idle_timeout_s"
                                | "stream_content_timeout_s"
                                | "request_timeout_s"
                                | "run_background_after_ms"
                                | "run_output_bytes"
                        ) {
                            return Err(error(if secret_key(field) {
                                SECRET_GUIDANCE
                            } else {
                                "unknown limits key"
                            }));
                        }
                        if !value.is_integer() {
                            return Err(error("must be an integer"));
                        }
                        if value.as_integer().is_some_and(|n| n <= 0) {
                            return Err(error("must be a positive integer"));
                        }
                    }
                    out.limits = decode(value, "limits")
                        .map_err(|_| problem("Invalid limits configuration"))?;
                }
                "skills" => out.skills = decode(value, "skills")?,
                "plugins" => out.plugins = decode(value, "plugins")?,
                "hooks" => {
                    let fields = value
                        .as_table()
                        .ok_or_else(|| problem("Expected hooks table"))?;
                    for (field, value) in fields {
                        if !matches!(field.as_str(), "after_edit" | "turn_end") {
                            return Err(config_error(text, &["hooks", field], "unknown hooks key"));
                        }
                        if !value
                            .as_array()
                            .is_some_and(|items| items.iter().all(|item| item.is_str()))
                        {
                            return Err(config_error(
                                text,
                                &["hooks", field],
                                "must be an array of strings",
                            ));
                        }
                    }
                    out.hooks = decode(value, "hooks")
                        .map_err(|_| problem("Invalid hooks configuration"))?;
                }
                "sandbox" => {
                    let fields = value
                        .as_table()
                        .ok_or_else(|| problem("Expected sandbox table"))?;
                    for (field, value) in fields {
                        let error = |message| config_error(text, &["sandbox", field], message);
                        match field.as_str() {
                            "mode" if !matches!(value.as_str(), Some("off" | "workspace")) => {
                                return Err(error("mode must be off or workspace"));
                            }
                            "writable"
                                if !value.as_array().is_some_and(|items| {
                                    items.iter().all(|item| item.is_str())
                                }) =>
                            {
                                return Err(error("must be an array of strings"));
                            }
                            "mode" | "writable" => {}
                            _ => return Err(error("unknown sandbox key")),
                        }
                    }
                    out.sandbox = decode(value, "sandbox")
                        .map_err(|_| problem("Invalid sandbox configuration"))?;
                }
                "providers" => {
                    for (id, value) in value.as_table().context("Expected providers table")? {
                        endpoint_id(id)
                            .map_err(|error| config_error(text, &["providers", id], error))?;
                        out.providers
                            .push((id.clone(), settings(value.clone(), id, true, text)?));
                    }
                }
                id if catalog::definition(id).is_some() => out
                    .providers
                    .push((key.clone(), settings(value, id, false, text)?)),
                _ => {
                    return Err(problem(if secret_key(&key) {
                        SECRET_GUIDANCE
                    } else if value.is_table() {
                        "unknown section"
                    } else {
                        "unknown top-level key"
                    }));
                }
            }
        }
        out.limits.validate().map_err(|error| {
            let message = error.to_string();
            config_error(
                text,
                &["limits", message.split_whitespace().next().unwrap_or("")],
                &message,
            )
        })?;
        if let Some(id) = &out.provider
            && catalog::definition(id).is_none()
            && out.settings(id).is_none()
        {
            return Err(config_error(
                text,
                &["provider"],
                "provider must be a known built-in or configured service",
            ));
        }
        if !out
            .sandbox
            .writable
            .iter()
            .all(|p| Path::new(p).is_absolute() || p == "~" || p.starts_with("~/"))
        {
            return Err(config_error(
                text,
                &["sandbox", "writable"],
                "Writable paths must be absolute or start with ~/",
            ));
        }
        Ok(out)
    }
    pub fn load(home: &Path) -> Result<Self> {
        let path = home.join("config.toml");
        let text = read_optional(&path)
            .with_context(|| format!("Cannot read {}", path.display()))?
            .unwrap_or_default();
        Self::parse(&text).map_err(|error| {
            let detail = error.to_string();
            if let Some(location) = detail.strip_prefix("config.toml:") {
                anyhow::anyhow!("{}:{location}", path.display())
            } else {
                anyhow::anyhow!("Invalid configuration in {}: {detail}", path.display())
            }
        })
    }
    pub fn settings(&self, id: &str) -> Option<&Settings> {
        self.providers
            .iter()
            .find(|(name, _)| name == id)
            .map(|(_, s)| s)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Resolved {
    pub provider: String,
    pub protocol: Protocol,
    pub model: String,
    pub base_url: String,
    pub context_window: u64,
    pub vision: bool,
    pub max_output: Option<u32>,
    pub custom_run: bool,
    pub can_disable_reasoning: bool,
    pub small_model: Option<&'static str>,
    pub reasoning: Reasoning,
    pub limits: Limits,
    pub codex_transport: CodexTransport,
    pub codex_fast: bool,
    pub codex_run_tool: RunTool,
    pub reasoning_summary: Summary,
    pub simple: bool,
    pub open: Option<String>,
    #[serde(skip_serializing)]
    pub hooks: Hooks,
    pub sandbox: Sandbox,
    pub enabled_skills: Vec<String>,
    pub enabled_plugins: Vec<String>,
    pub api_key_env: Option<String>,
    pub record_tools: bool,
    #[serde(skip_serializing)]
    pub credential: Credential,
}
impl Resolved {
    /// Safe 401 guidance; never contains a credential value.
    pub fn key_hint(&self) -> &str {
        if self.credential.source == crate::auth::Source::Stored {
            "the key stored by nib (run nib login)"
        } else {
            self.api_key_env.as_deref().unwrap_or("API key")
        }
    }

    pub fn same_service(&self, other: &Self) -> bool {
        self.provider == other.provider
    }

    pub fn same_model(&self, other: &Self) -> bool {
        self.same_service(other) && self.model == other.model
    }

    pub fn codex_service_tier(&self) -> Option<&'static str> {
        (self.provider == "codex"
            && self.codex_fast
            && (self.model == "gpt-5.5"
                || catalog::definition("codex")
                    .is_some_and(|d| d.models.iter().any(|m| m.id == self.model))))
        .then_some("priority")
    }
}
fn override_enum<T: serde::de::DeserializeOwned>(env: &Env, name: &str, fallback: T) -> Result<T> {
    match env.get(name) {
        Some(s) => serde_json::from_value(serde_json::Value::String(s.clone()))
            .map_err(|_| anyhow::anyhow!("Invalid {name}")),
        None => Ok(fallback),
    }
}
fn positive_env(env: &Env, name: &str, fallback: u64) -> Result<u64> {
    let Some(s) = env.get(name) else {
        return Ok(fallback);
    };
    let n = s
        .parse::<u64>()
        .map_err(|_| anyhow::anyhow!("{name}: expected a positive integer"))?;
    ensure!(n > 0, "{name}: must be greater than zero");
    Ok(n)
}
fn enabled(map: &BTreeMap<String, bool>) -> Vec<String> {
    map.iter()
        .filter(|(_, v)| **v)
        .map(|(k, _)| k.clone())
        .collect()
}
impl FileConfig {
    /// Configured provider before any credential-based startup fallback.
    pub fn provider_name<'a>(&'a self, env: &'a Env) -> Result<&'a str> {
        let id = env
            .get("NIB_PROVIDER")
            .or(self.provider.as_ref())
            .map(String::as_str)
            .unwrap_or("codex");
        ensure!(
            catalog::definition(id).is_some()
                || self.settings(id).is_some_and(|s| s.protocol.is_some()),
            "NIB_PROVIDER: unknown provider"
        );
        Ok(id)
    }

    pub fn resolve(
        &self,
        env: &Env,
        lookup: &Lookup<'_>,
        cli_effort: Option<Effort>,
    ) -> Result<Resolved> {
        let id = self.provider_name(env)?;
        let def = catalog::definition(id);
        let empty = Settings::default();
        let s = self.settings(id).unwrap_or(&empty);
        let protocol = def.map(|d| d.protocol).or(s.protocol).unwrap();
        let model = env
            .get("NIB_MODEL")
            .cloned()
            .or_else(|| s.model.clone())
            .or_else(|| def.map(|d| d.default_model.into()))
            .unwrap();
        let base_url = env
            .get("NIB_BASE_URL")
            .cloned()
            .or_else(|| s.base_url.clone())
            .or_else(|| def.map(|d| d.base_url.into()))
            .unwrap();
        ensure!(
            !model.trim().is_empty() && !base_url.trim().is_empty(),
            "Provider model and base_url must not be empty"
        );
        let uri =
            url::Url::parse(&base_url).map_err(|_| anyhow::anyhow!("Invalid provider base URL"))?;
        ensure!(
            matches!(uri.scheme(), "http" | "https")
                && uri.host().is_some()
                && uri.username().is_empty()
                && uri.password().is_none()
                && uri.fragment().is_none()
                && uri.query().is_none(),
            "Provider base URL must use HTTP(S) without credentials, query or fragment"
        );
        let info = def.and_then(|d| d.models.iter().find(|m| m.id == model));
        let window = s
            .context_window
            .or(info.map(|m| m.context_window))
            .or((id == "chat_completions").then_some(1000000))
            .unwrap_or(0);
        let context_window = positive_env(env, "NIB_CONTEXT_WINDOW", window)?;
        ensure!(
            context_window > 0,
            "Unknown model context window; set context_window or NIB_CONTEXT_WINDOW"
        );
        let mut reasoning = Reasoning::default();
        if !env.contains_key("NIB_THINKING")
            && !env.contains_key("NIB_REASONING_EFFORT")
            && let Some(e) = self.effort
        {
            reasoning.set(e);
        }
        if let Some(t) = env.get("NIB_THINKING") {
            reasoning.thinking = Some(match t.as_str() {
                "on" => true,
                "off" => false,
                _ => bail!("NIB_THINKING: expected on or off"),
            });
        }
        if let Some(e) = env.get("NIB_REASONING_EFFORT") {
            match Effort::parse(e)? {
                Effort::Default => {}
                Effort::Off => reasoning.thinking = Some(false),
                other => reasoning.effort = Some(other),
            }
        }
        if let Some(e) = cli_effort {
            reasoning.set(e);
        }
        let mut limits = self.limits.clone();
        if env.contains_key("NIB_MAX_STEPS") {
            limits.max_steps = Some(positive_env(
                env,
                "NIB_MAX_STEPS",
                limits.max_steps.unwrap_or(16),
            )?);
        }
        limits.run_output_bytes =
            positive_env(env, "NIB_RUN_OUTPUT_BYTES", limits.run_output_bytes)?;
        limits.stream_idle_timeout_s = positive_env(
            env,
            "NIB_STREAM_IDLE_TIMEOUT_S",
            limits.stream_idle_timeout_s,
        )?;
        limits.stream_content_timeout_s = positive_env(
            env,
            "NIB_STREAM_CONTENT_TIMEOUT_S",
            limits.stream_content_timeout_s,
        )?;
        limits.request_timeout_s =
            positive_env(env, "NIB_REQUEST_TIMEOUT_S", limits.request_timeout_s)?;
        limits.validate()?;
        let codex = self.settings("codex").unwrap_or(&empty);
        let codex_run_tool = override_enum(
            env,
            "NIB_CODEX_RUN_TOOL",
            codex.run_tool.unwrap_or_default(),
        )?;
        let mut sandbox = self.sandbox.clone();
        sandbox.mode = override_enum(env, "NIB_SANDBOX", sandbox.mode)?;
        for root in &mut sandbox.writable {
            if root == "~" || root.starts_with("~/") {
                *root = user_home(env)?
                    .join(root.trim_start_matches('~').trim_start_matches('/'))
                    .to_string_lossy()
                    .into_owned();
            }
        }
        let credential = lookup.select(id, s.api_key_env.as_deref());
        let api_key_env = match &credential.source {
            crate::auth::Source::Environment(name) => Some(name.clone()),
            _ => def
                .and_then(|d| d.api_key_env.first().map(|s| s.to_string()))
                .or_else(|| s.api_key_env.clone()),
        };
        Ok(Resolved {
            provider: id.into(),
            model,
            base_url,
            protocol,
            context_window,
            vision: s
                .vision
                .or(def.map(|d| d.vision))
                .unwrap_or(protocol != Protocol::ChatCompletions),
            max_output: if protocol == Protocol::Responses {
                None
            } else {
                s.max_output
            },
            custom_run: if id == "codex" {
                matches!(codex_run_tool, RunTool::Custom)
            } else {
                def.is_some_and(|d| d.custom_run)
            },
            can_disable_reasoning: info.is_none_or(|m| m.can_disable_reasoning),
            small_model: def.and_then(|d| d.small_model),
            reasoning,
            limits,
            codex_run_tool,
            codex_transport: override_enum(
                env,
                "NIB_CODEX_TRANSPORT",
                codex.transport.unwrap_or_default(),
            )?,
            codex_fast: id == "codex" && codex.fast.unwrap_or(false),
            reasoning_summary: override_enum(
                env,
                "NIB_REASONING_SUMMARY",
                codex.reasoning_summary.unwrap_or_default(),
            )?,
            simple: self.simple,
            open: self.open.clone(),
            hooks: self.hooks.clone(),
            sandbox,
            enabled_skills: enabled(&self.skills),
            enabled_plugins: enabled(&self.plugins),
            credential,
            api_key_env,
            record_tools: record_tools(env),
        })
    }
    pub fn startup(
        &self,
        env: &Env,
        lookup: &Lookup<'_>,
        cli_effort: Option<Effort>,
    ) -> Result<Resolved> {
        let resolved = self.resolve(env, lookup, cli_effort)?;
        if env.contains_key("NIB_PROVIDER") || resolved.credential.source.available() {
            return Ok(resolved);
        }
        let mut selected = env.clone();
        for key in ["NIB_MODEL", "NIB_BASE_URL", "NIB_CONTEXT_WINDOW"] {
            selected.remove(key);
        }
        for id in catalog::STARTUP_ORDER.iter().copied().chain(
            self.providers
                .iter()
                .filter(|(id, _)| catalog::definition(id).is_none())
                .map(|(id, _)| id.as_str()),
        ) {
            selected.insert("NIB_PROVIDER".into(), id.into());
            if let Ok(candidate) = self.resolve(&selected, lookup, cli_effort)
                && candidate.credential.source.available()
            {
                return Ok(candidate);
            }
        }
        Ok(resolved)
    }
    pub fn resume(
        &self,
        env: &Env,
        lookup: &Lookup<'_>,
        current: &Resolved,
        provider: &str,
        model: Option<&str>,
        effort: Option<Effort>,
    ) -> Result<Resolved> {
        let mut selected = env.clone();
        if env
            .get("NIB_PROVIDER")
            .map(String::as_str)
            .unwrap_or(&current.provider)
            != provider
        {
            selected.remove("NIB_BASE_URL");
            selected.remove("NIB_CONTEXT_WINDOW");
        }
        selected.insert("NIB_PROVIDER".into(), provider.into());
        selected.remove("NIB_MODEL");
        if let Some(model) = model {
            selected.insert("NIB_MODEL".into(), model.into());
        }
        self.resolve(&selected, lookup, effort)
    }
    pub fn model_entries(&self, lookup: &Lookup<'_>, active: &Resolved) -> Vec<(String, String)> {
        let mut entries = Vec::new();
        let mut push = |id: &str, model: &str| {
            let entry = (id.to_owned(), model.to_owned());
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        };
        for d in catalog::DEFINITIONS {
            if self.settings(d.id).is_none()
                && self.provider.as_deref() != Some(d.id)
                && active.provider != d.id
                && (d.id == "chat_completions" || !lookup.select(d.id, None).source.available())
            {
                continue;
            }
            if d.models.is_empty() {
                push(d.id, d.default_model);
            }
            for model in d.models {
                push(d.id, model.id);
            }
        }
        for (id, s) in &self.providers {
            if let Some(model) = &s.model {
                push(id, model);
            }
        }
        push(&active.provider, &active.model);
        entries.sort_by_key(|(id, _)| id != &active.provider);
        entries
    }
}

/// Explicit home; no ambient credential/config reads.
pub fn load(env: &Env, home: &Path, cli_effort: Option<Effort>) -> Result<Resolved> {
    load_session(env, home, cli_effort, None)
}

/// Resolve a persisted service/model through the same config and credential lookup.
pub fn load_session(
    env: &Env,
    home: &Path,
    cli_effort: Option<Effort>,
    session: Option<(&str, Option<&str>)>,
) -> Result<Resolved> {
    let file = FileConfig::load(home)?;
    let nib = Store::load(&home.join("auth.json")).unwrap_or_default();
    let codex = codex_home(env)
        .ok()
        .and_then(|p| Store::load(&p.join("auth.json")).ok())
        .unwrap_or_default();
    let lookup = Lookup {
        env,
        nib: &nib,
        codex: &codex,
    };
    let current = file.startup(env, &lookup, cli_effort)?;
    if let Some((provider, model)) = session
        && (provider != current.provider || model.is_some_and(|m| m != current.model))
    {
        file.resume(env, &lookup, &current, provider, model, cli_effort)
    } else {
        Ok(current)
    }
}
