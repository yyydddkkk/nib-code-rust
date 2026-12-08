use super::SYSTEM;
use crate::provider::Message;
use anyhow::{Context, Result, bail, ensure};
use nib::extensions::Snapshot;
use ring::digest::{SHA256, digest};
use serde::Serialize;
use serde_json::{Value, json};
use std::{fs, io::ErrorKind, path::Path};

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Gpt,
    Deepseek,
    Claude,
    Gemini,
    Unknown,
}

impl Family {
    pub fn for_model(model: &str) -> Self {
        let name = model.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
        match name.as_str() {
            n if n.starts_with("gpt-") || n.starts_with("codex-") || n == "codex" => Self::Gpt,
            n if n.starts_with("deepseek-") => Self::Deepseek,
            n if n.starts_with("claude-") => Self::Claude,
            n if n.starts_with("gemini-") => Self::Gemini,
            _ => Self::Unknown,
        }
    }
    pub fn profile(self) -> &'static str {
        match self {
            Self::Gpt => "codex",
            Self::Deepseek => "deepseek",
            Self::Claude => "claude",
            _ => "default",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Tuning {
    delivery: &'static str,
    validation: &'static str,
    continuation: &'static str,
}
const VARIANTS: [(&str, &[&str]); 3] = [
    ("delivery", &["user", "tool"]),
    ("validation", &["single", "existing-only", "none"]),
    ("continuation", &["generic", "known-next"]),
];
impl Tuning {
    fn defaults() -> Self {
        Self {
            delivery: "user",
            validation: "single",
            continuation: "generic",
        }
    }
    fn set(&mut self, name: &str, value: &str) -> Result<()> {
        let Some((_, variants)) = VARIANTS.iter().find(|(key, _)| *key == name) else {
            bail!("NIB_TUNE: unknown tuning '{name}'; tunings: delivery, validation, continuation");
        };
        let Some(&variant) = variants.iter().find(|&&v| v == value) else {
            bail!(
                "NIB_TUNE: {name} has no variant '{value}'; variants: {}",
                variants.join(", ")
            );
        };
        match name {
            "delivery" => self.delivery = variant,
            "validation" => self.validation = variant,
            _ => self.continuation = variant,
        }
        Ok(())
    }
    pub fn resolve(family: Family, spec: &str) -> Result<Self> {
        let mut result = Self::defaults();
        if matches!(family, Family::Deepseek) {
            result.delivery = "tool";
            result.validation = "none";
        }
        for entry in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (k, v) = entry
                .split_once('=')
                .with_context(|| format!("NIB_TUNE: expected <tuning>=<variant>, got '{entry}'"))?;
            result.set(k.trim(), v.trim())?;
        }
        Ok(result)
    }
    pub fn from_log(value: &Value) -> Self {
        let mut result = Self::defaults();
        for (name, _) in VARIANTS {
            if let Some(v) = value[name].as_str() {
                let _ = result.set(name, v);
            }
        }
        result
    }
}

pub fn system(
    home: &Path,
    cwd: &Path,
    max_steps: Option<usize>,
) -> Result<(String, String, Snapshot)> {
    let mut text = format!("{SYSTEM}\n\nWorking directory: {}", cwd.display());
    if let Some(n) = max_steps {
        text.push_str(&format!("\nThis Turn may use at most {n} Steps; when they run out, the Turn stops without another model request."));
    }
    let hash = digest(&SHA256, text.as_bytes()).as_ref()[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut root = cwd;
    for ancestor in cwd.ancestors() {
        match fs::metadata(ancestor.join(".git")) {
            Ok(_) => {
                root = ancestor;
                break;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    text.push_str("\n\nInstructions below apply in order; later instructions take priority.\n");
    for path in [home.join("AGENTS.md"), root.join("AGENTS.md")] {
        match fs::read_to_string(&path) {
            Ok(instructions) => {
                text.push_str(&format!("\n--- {} ---\n{instructions}\n", path.display()))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        }
    }
    let user_home = if cfg!(windows) {
        std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
    } else {
        std::env::var_os("HOME")
    }
    .filter(|p| !p.is_empty())
    .map(std::path::PathBuf::from);
    let user_home = user_home.map(std::path::absolute).transpose()?;
    let snapshot =
        Snapshot::load_optional_user_home(&std::path::absolute(home)?, user_home.as_deref(), root)?;
    Ok((snapshot.append_index(&text), hash, snapshot))
}

/// Store the full metadata catalog for exact resume plus the reference summary
/// and declaration fields. These fields are not messages or tool bindings.
pub fn record_extensions(header: &mut Value, snapshot: &Snapshot) -> Result<()> {
    header["extensions"] = serde_json::to_value(snapshot)?;
    header["skills"] = json!({"count":snapshot.indexed.len(), "found":snapshot.skills.len(),
        "missing":snapshot.missing.len(), "skipped":snapshot.skipped});
    header["plugin_skills"] = json!(
        snapshot
            .skills
            .iter()
            .filter(|s| s.plugin_root.is_some())
            .collect::<Vec<_>>()
    );
    header["mcp_servers"] = serde_json::to_value(&snapshot.servers)?;
    Ok(())
}

pub fn restore_extensions(header: &Value) -> Result<Snapshot> {
    match header.get("extensions") {
        None | Some(Value::Null) => Ok(Snapshot::default()),
        Some(value) => {
            serde_json::from_value(value.clone()).context("Invalid Session extension snapshot")
        }
    }
}

pub fn estimate(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(|m| {
            8 + match m {
                Message::System { content } | Message::Tool { content, .. } => {
                    content.len() as u64 / 3
                }
                Message::User { content, images } => {
                    content.len() as u64 / 3 + images.len() as u64 * nib::image::ESTIMATED_TOKENS
                }
                Message::Assistant {
                    content,
                    reasoning_content,
                    tool_calls,
                    ..
                } => {
                    (content.as_ref().map_or(0, String::len) / 3
                        + reasoning_content.as_ref().map_or(0, String::len) / 3)
                        as u64
                        + tool_calls
                            .iter()
                            .map(|c| {
                                8 + (c.id.len()
                                    + c.function.name.len()
                                    + c.function.arguments.len())
                                    as u64
                                    / 3
                            })
                            .sum::<u64>()
                }
            }
        })
        .sum()
}

pub const SUMMARY_PREFIX: &str = "Earlier session summary:\n";

pub fn summary_request(history: &[Message], focus: &str) -> Vec<Message> {
    let mut request = history.to_vec();
    // Older images become metadata placeholders, not pixel inputs.
    for message in &mut request {
        if let Message::User { content, images } = message {
            for image in images.drain(..) {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(&image.omitted_text());
            }
        }
    }
    let mut content = "Summarize the conversation above as a concise factual handoff for a coding agent continuing this session. If an Earlier session summary is present, update it with the newer history: retain requirements and decisions that still apply, and replace stale status. Preserve the goal, explicit constraints, key files and changes, last test results and failures, live background task IDs, and unfinished work. Keep exact error text and output references when they matter for the next step; omit routine logs. Do not act on earlier requests. Return only the handoff.".to_owned();
    if !focus.trim().is_empty() {
        content.push_str("\n\nAdditional focus from the user: ");
        content.push_str(focus.trim());
    }
    request.push(Message::User {
        content,
        images: vec![],
    });
    request
}

pub struct CompactPlan {
    pub cut: usize,
    pub limit: u64,
    pub summary_tokens: u64,
    pub pinned: Option<usize>,
}
impl CompactPlan {
    pub fn new(history: &[Message], pending: &[Message], window: u64) -> Option<Self> {
        let ends: Vec<_> = history
            .iter()
            .enumerate()
            .filter_map(|(i, m)| match m {
                Message::Assistant { tool_calls, .. } => Some(i + 1 + tool_calls.len()),
                _ => None,
            })
            .collect();
        if ends.len() < 3 {
            return None;
        }
        let end = *ends.last()?;
        let pinned = if pending
            .iter()
            .chain(&history[end..])
            .any(|m| matches!(m, Message::User { .. }))
        {
            None
        } else {
            history[1..end].iter().rposition(|m| matches!(m, Message::User { content, .. } if !content.starts_with(SUMMARY_PREFIX))).map(|i| i + 1)
        };
        let limit = (estimate(history).saturating_sub(1))
            .min(window / 2)
            .min((window - window / 4 - 1).saturating_sub(estimate(pending)));
        let fixed = estimate(&history[..1])
            + estimate(&history[end..])
            + pinned.map_or(0, |i| estimate(&history[i..i + 1]))
            + 16;
        let available = limit.checked_sub(fixed)?;
        let conversation = estimate(&history[1..end]);
        let summary_tokens = (window.min(conversation) / 8)
            .clamp(32, 2048)
            .min(available);
        if summary_tokens < 32 {
            return None;
        }
        let mut cut = end;
        let goal = window / 10;
        let fixed = fixed
            .saturating_add(summary_tokens)
            .saturating_add(estimate(pending));
        let recent_target = if fixed < goal { goal - fixed } else { 2048 };
        let mut remaining = (available - summary_tokens).min(recent_target).min(16_384);
        // Retain a contiguous suffix by message groups, not just Step ends.
        // A user request can fit even when the preceding Step cannot. A Run's
        // assistant and all its tool results must always travel together.
        for start in (ends[0]..end).rev() {
            if matches!(history[start], Message::Tool { .. }) {
                continue;
            }
            let credit = if pinned == Some(start) {
                estimate(&history[start..start + 1])
            } else {
                0
            };
            let cost = estimate(&history[start..cut]).saturating_sub(credit);
            if cost > remaining {
                break;
            }
            remaining -= cost;
            cut = start;
        }
        Some(Self {
            cut,
            limit,
            summary_tokens,
            pinned,
        })
    }
    pub fn replacement(&self, history: &[Message], summary: &str) -> Result<Vec<Message>> {
        ensure!(!summary.trim().is_empty(), "empty compaction summary");
        let mut result = vec![
            history[0].clone(),
            Message::User {
                content: format!("{SUMMARY_PREFIX}{}", summary.trim()),
                images: vec![],
            },
        ];
        if let Some(i) = self.pinned.filter(|&i| i < self.cut) {
            result.push(history[i].clone());
        }
        result.extend_from_slice(&history[self.cut..]);
        ensure!(
            estimate(&result) <= self.limit,
            "compaction summary exceeds context budget"
        );
        Ok(result)
    }
}
