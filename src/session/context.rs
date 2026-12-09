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
    pub fn name(self) -> &'static str {
        match self {
            Self::Gpt => "gpt",
            Self::Deepseek => "deepseek",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Unknown => "unknown",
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

pub const MAX_EVIDENCE_BYTES: usize = 16 * 1024 * 1024;

fn archivable(text: &str) -> bool {
    (2048..=MAX_EVIDENCE_BYTES).contains(&text.len())
}

pub fn evidence_path(directory: &Path, text: &str) -> std::path::PathBuf {
    let hash: String = digest(&SHA256, text.as_bytes()).as_ref()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    directory.join(format!("{hash}.txt"))
}

fn reference(directory: &Path, text: &str) -> String {
    format!(
        "[recorded output: {}]",
        evidence_path(directory, text).display()
    )
}

fn archive_preview(directory: &Path, text: &str) -> String {
    let mut head = 256;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - 256;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}\n[{} bytes omitted by compaction; use tools.read to recover the recorded result]\n{}\n{}",
        &text[..head],
        tail - head,
        &text[tail..],
        reference(directory, text)
    )
}

pub enum Plan {
    Ready(CompactPlan),
    TooFewSteps,
    NoRoom,
}

pub struct CompactPlan {
    pub cut: usize,
    end: usize,
    pub limit: u64,
    pub summary_tokens: u64,
    pinned: Option<usize>,
    // Only retained results have previews; originals stay in committed history.
    previews: Vec<(usize, String)>,
}

pub struct Replacement {
    pub messages: Vec<Message>,
    pub evidence: Vec<usize>,
}

impl CompactPlan {
    pub fn plan(
        history: &[Message],
        pending: &[Message],
        window: u64,
        directory: Option<&Path>,
    ) -> Plan {
        let ends: Vec<_> = history
            .iter()
            .enumerate()
            .filter_map(|(i, m)| match m {
                Message::Assistant { tool_calls, .. } => Some(i + 1 + tool_calls.len()),
                _ => None,
            })
            .collect();
        if ends.len() < 3 {
            return Plan::TooFewSteps;
        }
        let end = *ends.last().unwrap();
        let pinned = if pending
            .iter()
            .chain(&history[end..])
            .any(|m| matches!(m, Message::User { .. }))
        {
            None
        } else {
            history[1..end].iter().rposition(|m| matches!(m, Message::User { content, .. } if !content.starts_with(SUMMARY_PREFIX))).map(|i| i + 1)
        };
        let pending_tokens = estimate(pending);
        let limit = estimate(history).saturating_sub(1).min(window / 2).min(
            (window - window / 4)
                .saturating_sub(1)
                .saturating_sub(pending_tokens),
        );
        let fixed = estimate(&history[..1])
            + estimate(&history[end..])
            + pinned.map_or(0, |i| estimate(&history[i..i + 1]))
            + 16;
        let available = limit.saturating_sub(fixed);
        let conversation = estimate(&history[1..end]);
        let summary_tokens = (window.min(conversation) / 8)
            .clamp(32, 2048)
            .min(available);
        if summary_tokens < 32 {
            return Plan::NoRoom;
        }
        let mut cut = end;
        let goal = window / 10;
        let fixed = fixed
            .saturating_add(summary_tokens)
            .saturating_add(pending_tokens);
        let recent_target = if fixed < goal { goal - fixed } else { 2048 };
        let mut remaining = (available - summary_tokens).min(recent_target).min(16_384);
        let mut previews = Vec::new();
        for start in (ends[0]..end).rev() {
            if matches!(history[start], Message::Tool { .. }) {
                continue;
            }
            let credit = if pinned == Some(start) {
                estimate(&history[start..start + 1])
            } else {
                0
            };
            let mut cost = estimate(&history[start..cut]).saturating_sub(credit);
            let prior = previews.len();
            if cost > remaining
                && let Some(directory) = directory
            {
                for (i, message) in history.iter().enumerate().take(cut).skip(start) {
                    if let Message::Tool { content, .. } = message
                        && archivable(content)
                    {
                        let preview = archive_preview(directory, content);
                        if preview.len() < content.len() {
                            cost -= (content.len() / 3 - preview.len() / 3) as u64;
                            previews.push((i, preview));
                        }
                    }
                }
            }
            if cost > remaining {
                previews.truncate(prior);
                break;
            }
            remaining -= cost;
            cut = start;
        }
        Plan::Ready(Self {
            cut,
            end,
            limit,
            summary_tokens,
            pinned,
            previews,
        })
    }

    pub fn replacement(
        self,
        history: &[Message],
        summary: &str,
        directory: Option<&Path>,
    ) -> Result<Replacement> {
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
        let mut evidence = Vec::new();
        let mut previews = self.previews;
        previews.sort_unstable_by_key(|(i, _)| *i);
        let mut previews = previews.into_iter().peekable();
        for (i, message) in history.iter().enumerate().skip(self.cut) {
            if previews.peek().is_some_and(|(index, _)| *index == i) {
                let (_, content) = previews.next().unwrap();
                let Message::Tool { tool_call_id, .. } = message else {
                    unreachable!()
                };
                result.push(Message::Tool {
                    tool_call_id: tool_call_id.clone(),
                    content,
                });
                evidence.push(i);
            } else {
                result.push(message.clone());
            }
        }
        let tokens = estimate(&result);
        ensure!(
            tokens <= self.limit,
            "compaction summary exceeds context budget"
        );
        if self.cut == self.end
            && let Some(directory) = directory
        {
            let recent: Vec<_> = (1..self.cut).rev().filter(|&i| {
                matches!(&history[i], Message::Tool { content, .. } if archivable(content))
            }).take(3).collect();
            if !recent.is_empty() {
                let Message::User { content, .. } = &mut result[1] else {
                    unreachable!()
                };
                let mut handoff = content.clone();
                handoff.push_str("\n\nRecent tool results (read as needed with tools.read):");
                for &i in &recent {
                    let Message::Tool { content, .. } = &history[i] else {
                        unreachable!()
                    };
                    handoff.push('\n');
                    handoff.push_str(&reference(directory, content));
                }
                let delta = (handoff.len() / 3 - content.len() / 3) as u64;
                if delta <= self.limit - tokens {
                    *content = handoff;
                    evidence.extend(recent);
                }
            }
        }
        Ok(Replacement {
            messages: result,
            evidence,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_references_only_three_recent_results_and_only_if_they_fit() {
        let directory = Path::new("/fixture/sessions/a.outputs");
        let mut history = vec![Message::System {
            content: "system".into(),
        }];
        for i in 0..5 {
            history.push(Message::Tool {
                tool_call_id: i.to_string(),
                content: format!("{i}{}", "x".repeat(3072)),
            });
        }
        let plan = |limit| CompactPlan {
            cut: history.len(),
            end: history.len(),
            limit,
            summary_tokens: 32,
            pinned: None,
            previews: vec![],
        };
        let with = plan(1024)
            .replacement(&history, "summary", Some(directory))
            .unwrap();
        assert_eq!(with.evidence, vec![5, 4, 3]);
        let Message::User { content, .. } = &with.messages[1] else {
            unreachable!()
        };
        assert_eq!(content.matches("[recorded output: ").count(), 3);
        assert!(content.contains("Recent tool results (read as needed with tools.read):"));
        let without = plan(estimate(&with.messages) - 1)
            .replacement(&history, "summary", Some(directory))
            .unwrap();
        assert!(without.evidence.is_empty());
        assert!(
            matches!(&without.messages[1], Message::User { content, .. } if content == "Earlier session summary:\nsummary")
        );
        assert!(
            plan(estimate(&without.messages) - 1)
                .replacement(&history, "summary", Some(directory))
                .is_err()
        );
    }

    #[test]
    fn evidence_bounds_hash_and_utf8_preview() {
        assert!(!archivable(&"x".repeat(2047)));
        assert!(archivable(&"x".repeat(2048)));
        assert!(archivable(&"x".repeat(MAX_EVIDENCE_BYTES)));
        assert!(!archivable(&"x".repeat(MAX_EVIDENCE_BYTES + 1)));
        let directory = Path::new("/fixture");
        assert_eq!(
            evidence_path(directory, "abc"),
            directory.join("ba7816bf8f01cfea414140de5dae2223.txt")
        );
        let text = "界".repeat(1000);
        let preview = archive_preview(directory, &text);
        assert!(preview.starts_with(&"界".repeat(85)));
        assert!(preview.contains("[2490 bytes omitted by compaction;"));
        assert!(!preview.contains('\u{fffd}'));
    }
}
