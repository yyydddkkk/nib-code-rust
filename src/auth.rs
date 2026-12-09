//! Credential lookup and persistence. Callers explicitly supply locations and environment.
pub mod cli;
pub mod models;
pub mod oauth;
#[cfg(test)]
mod tests;
use crate::config::{Env, atomic_write, catalog::definition, read_optional};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fmt, path::Path};

#[derive(Clone, Serialize, Deserialize)]
pub struct Tokens {
    #[serde(default)]
    pub id_token: String,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    pub account_id: String,
}
impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Tokens([redacted])")
    }
}

#[derive(Clone)]
pub struct Store(Value);
impl Default for Store {
    fn default() -> Self {
        Self(json!({}))
    }
}
impl Store {
    pub fn load(path: &Path) -> Result<Self> {
        let Some(text) = read_optional(path)? else {
            return Ok(Self(json!({})));
        };
        let value: Value =
            serde_json::from_str(&text).map_err(|_| anyhow::anyhow!("Invalid auth file"))?;
        ensure!(value.is_object(), "Invalid auth file");
        Ok(Self(value))
    }
    pub fn key(&self, id: &str) -> Option<&str> {
        self.0
            .get("keys")?
            .get(id)?
            .as_str()
            .filter(|s| !s.is_empty())
    }
    pub fn tokens(&self) -> Option<Tokens> {
        let value = self.0.get("tokens")?.as_object()?;
        let field = |name| value.get(name).and_then(Value::as_str);
        let tokens = Tokens {
            access_token: field("access_token")?.to_owned(),
            account_id: field("account_id")?.to_owned(),
            id_token: field("id_token").unwrap_or_default().to_owned(),
            refresh_token: field("refresh_token").unwrap_or_default().to_owned(),
        };
        (!tokens.access_token.is_empty()
            && !tokens.account_id.is_empty()
            && !tokens.access_token.contains(['\r', '\n'])
            && !tokens.account_id.contains(['\r', '\n']))
        .then_some(tokens)
    }
    pub fn set_key(&mut self, id: &str, key: &str) {
        if !self.0["keys"].is_object() {
            self.0["keys"] = json!({});
        }
        self.0["keys"][id] = json!(key);
    }
    pub fn remove(&mut self, id: &str) -> bool {
        if id == "codex" {
            let root = self.0.as_object_mut().expect("store object");
            root.remove("last_refresh");
            return root.remove("tokens").is_some();
        }
        self.0
            .get_mut("keys")
            .and_then(Value::as_object_mut)
            .and_then(|keys| keys.remove(id))
            .is_some()
    }
    pub fn set_tokens(&mut self, tokens: &Tokens, timestamp: &str) {
        if !self.0["tokens"].is_object() {
            self.0["tokens"] = json!({});
        }
        for (name, value) in [
            ("id_token", &tokens.id_token),
            ("access_token", &tokens.access_token),
            ("refresh_token", &tokens.refresh_token),
            ("account_id", &tokens.account_id),
        ] {
            self.0["tokens"][name] = json!(value);
        }
        self.0["last_refresh"] = json!(timestamp);
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        self.save_with_mode(path, true)
    }
    pub(crate) fn save_with_mode(&self, path: &Path, private: bool) -> Result<()> {
        ensure!(self.0.is_object(), "Invalid auth file");
        atomic_write(path, &serde_json::to_vec_pretty(&self.0)?, private)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Missing,
    Environment(String),
    Stored,
    CodexNib,
    CodexCli,
    NoKey,
}
impl Source {
    pub fn available(&self) -> bool {
        *self != Self::Missing
    }
    pub fn description(&self) -> String {
        match self {
            Self::Missing => "no key".into(),
            Self::Environment(name) => format!("key from {name}"),
            Self::Stored => "key stored by nib".into(),
            Self::CodexNib => "ChatGPT login stored by nib".into(),
            Self::CodexCli => "ChatGPT login from the Codex CLI".into(),
            Self::NoKey => "no key needed".into(),
        }
    }
}
#[derive(Clone, Debug)]
pub struct Credential {
    pub source: Source,
    pub stored: bool,
    secret: Option<Secret>,
    pub tokens: Option<Tokens>,
}
#[derive(Clone)]
struct Secret(String);
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}
impl Credential {
    pub fn api_key(&self) -> Option<&str> {
        self.secret.as_ref().map(|s| s.0.as_str())
    }
}
pub struct Lookup<'a> {
    pub env: &'a Env,
    pub nib: &'a Store,
    pub codex: &'a Store,
}
impl Lookup<'_> {
    pub fn select(&self, id: &str, custom_env: Option<&str>) -> Credential {
        if id == "codex" {
            let nib = self.nib.tokens();
            let stored = nib.is_some();
            let (tokens, source) = if stored {
                (nib, Source::CodexNib)
            } else if let Some(tokens) = self.codex.tokens() {
                (Some(tokens), Source::CodexCli)
            } else {
                (None, Source::Missing)
            };
            return Credential {
                source,
                stored,
                secret: None,
                tokens,
            };
        }
        let names = definition(id)
            .map(|d| d.api_key_env.to_vec())
            .unwrap_or_else(|| custom_env.into_iter().collect());
        let saved = self.nib.key(id);
        let (source, key) = if let Some((name, key)) = names.iter().find_map(|name| {
            self.env
                .get(*name)
                .filter(|v| !v.is_empty())
                .map(|v| (*name, v.as_str()))
        }) {
            (Source::Environment(name.into()), Some(key))
        } else if saved.is_some() {
            (Source::Stored, saved)
        } else if definition(id).is_none() && custom_env.is_none() {
            (Source::NoKey, None)
        } else {
            (Source::Missing, None)
        };
        Credential {
            source,
            stored: saved.is_some(),
            secret: key.map(|k| Secret(k.into())),
            tokens: None,
        }
    }
}

pub fn save_key(home: &Path, id: &str, key: &str) -> Result<()> {
    if id == "codex" || key.is_empty() {
        bail!("Expected an API-key service and a nonempty key");
    }
    let path = home.join("auth.json");
    let mut store = Store::load(&path)?;
    store.set_key(id, key);
    store.save(&path)
}
pub fn sign_out(home: &Path, id: &str) -> Result<bool> {
    let path = home.join("auth.json");
    let mut store = Store::load(&path)?;
    let removed = store.remove(id);
    if removed {
        store.save(&path)?;
    }
    Ok(removed)
}
