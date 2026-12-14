//! Main Session JSONL. A complete newline-terminated record is the commit unit.
use super::context;
use crate::{
    provider::{AttemptReport, Message},
    sandbox,
};
use anyhow::{Context, Result, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn service_identity(header: &Value) -> Option<&str> {
    let provider = header["provider"].as_str()?;
    if provider == "custom" {
        Some(header["custom_provider"].as_str().unwrap_or("custom"))
    } else {
        Some(provider)
    }
}

pub fn set_provider_identity(header: &mut Value, service: &str) {
    if nib::config::catalog::definition(service).is_some() {
        header["provider"] = json!(service);
        header.as_object_mut().unwrap().remove("custom_provider");
    } else {
        header["provider"] = json!("custom");
        header["custom_provider"] = json!(service);
    }
}

// Keep the writer within the offline reader's input bound.
pub const RECORD_LIMIT: usize = 64 * 1024 * 1024;

// A record exceeding the limit is not a torn suffix: reject it without
// repairing or changing the durable log. Bound reads even without a newline.
pub(crate) fn read_record(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Result<usize> {
    line.clear();
    let n = reader
        .take(RECORD_LIMIT as u64 + 1)
        .read_until(b'\n', line)?;
    ensure!(n <= RECORD_LIMIT, "Session record exceeds size limit");
    Ok(n)
}

// Serialize directly into a capped Step buffer. Recording (including
// serialization or size-limit failures) must never fail the model Step.
pub fn encode_pure_run(
    rows: &mut Vec<u8>,
    step: usize,
    run: usize,
    id: &str,
    start_ms_epoch: u64,
    run_output_bytes: usize,
    record: sandbox::RunRecord,
) -> Result<bool> {
    #[derive(Serialize)]
    struct Row<'a> {
        step: usize,
        run: usize,
        meta: Meta<'a>,
    }
    #[derive(Serialize)]
    struct Meta<'a> {
        start_ms_epoch: u64,
        end: &'static str,
        elapsed_ms: u128,
        run_output_bytes: usize,
        output_policy: u8,
        incomplete: bool,
        rust_pure: Pure<'a>,
    }
    #[derive(Serialize)]
    struct Pure<'a> {
        id: &'a str,
        result: sandbox::PureResult,
    }
    let end = record.end().as_str();
    let elapsed_ms = record.elapsed_ms();
    let incomplete = record.incomplete();
    let Some(result) = record.into_pure_result() else {
        return Ok(false);
    };
    let row = Row {
        step,
        run,
        meta: Meta {
            start_ms_epoch,
            end,
            elapsed_ms,
            run_output_bytes,
            output_policy: 3,
            incomplete,
            rust_pure: Pure { id, result },
        },
    };
    struct Bounded<'a>(&'a mut Vec<u8>);
    impl Write for Bounded<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.0.len().saturating_add(buf.len()) > RECORD_LIMIT {
                return Err(std::io::Error::other("recording exceeds replay limit"));
            }
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut out = Bounded(rows);
    serde_json::to_writer(&mut out, &row)?;
    out.write_all(b"\n")?;
    Ok(true)
}

// Keep the durable Attempt schema separate from the internal streaming event.
fn attempt_records(reports: &[AttemptReport]) -> Value {
    json!(reports.iter().map(|report| {
        let mut row = json!({
            "start_ms": report.start_ms, "end_ms": report.end_ms,
            "bytes": report.bytes, "content_bytes": report.content_bytes,
            "first_content_ms": report.first_content_ms, "last_content_ms": report.last_content_ms,
            "max_gap_ms": report.max_gap_ms, "max_content_gap_ms": report.max_content_gap_ms,
            "error_name": report.error_name, "detail": report.error,
            "transport": report.transport,
        });
        row["incremental"] = json!(report.metadata.incremental);
        row["full_reason"]=json!(report.metadata.full_reason);
        if let Some(fallback)=&report.metadata.fallback {
            row["fallback_reason"]=json!(fallback.reason);
            row["fallback_at"]=json!(fallback.at);
            row["fallback_detail"]=json!(fallback.detail);
        }
        row.as_object_mut().unwrap().retain(|_,value|!value.is_null());
        row
    }).collect::<Vec<_>>())
}

pub fn step_metrics(record: &mut Value, reports: &[AttemptReport]) {
    record["model_attempts"] = attempt_records(reports);
    // First data measures the whole Step, including any failed attempts.
    if let Some(first) = reports.iter().filter_map(|r| r.first_data_ms).min() {
        record["first_data_ms"] = json!(first);
    }
    // Gaps and argument progress belong only to the successful attempt.
    if let Some(last) = reports.last().filter(|r| r.error.is_none()) {
        record["transport"] = json!(last.transport);
        record["incremental"] = json!(last.metadata.incremental);
        if let Some(reason) = last.metadata.full_reason {
            record["full_reason"] = json!(reason);
        }
        if let Some(items) = last.metadata.input_items {
            record["input_items"] = json!(items);
        }
        if let Some(bytes) = last.metadata.input_bytes {
            record["input_bytes"] = json!(bytes);
        }
        if let Some(index) = last.metadata.mismatch_index {
            record["mismatch_index"] = json!(index);
        }
        if let Some(fallback) = &last.metadata.fallback {
            record["transport_fallback"] = json!(fallback.reason);
            record["transport_fallback_at"] = json!(fallback.at);
            if let Some(detail) = &fallback.detail {
                record["transport_fallback_detail"] = json!(detail);
            }
        }
        record["code"] = json!(last.codes);
        if let Some(gap) = last.max_gap_ms {
            record["max_gap_ms"] = json!(gap);
        }
        if let Some(gap) = last.max_content_gap_ms {
            record["max_content_gap_ms"] = json!(gap);
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn id() -> Result<String> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("generate Session ID"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub struct SessionChoice {
    pub id: String,
    pub preview: String,
    modified: SystemTime,
}

pub(super) struct Source {
    pub code: String,
    pub cwd: Option<String>,
}

struct Writer {
    file: File,
    poisoned: bool,
}

// The Session and its owned workers share the same locked append boundary.
// Workers only receive the narrow lifecycle methods, not a mutable Log.
#[derive(Clone)]
pub(crate) struct Journal(Arc<Mutex<Writer>>);

impl Journal {
    fn new(file: File) -> Self {
        Self(Arc::new(Mutex::new(Writer {
            file,
            poisoned: false,
        })))
    }

    pub(crate) fn bind_agent(&self, id: &str, session: &str, fork: bool) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .append(json!({"agent_session":{"id":id,"session":session,"fork":fork}}))
    }
}

type RunKey = (u64, u64);
type RecordingIds = HashMap<RunKey, String>;

fn run_ids(record: &Value, step: usize) -> Vec<(RunKey, String)> {
    record["run_results"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(run, result)| {
            let id = result["rust_recording_id"]
                .as_str()
                .filter(|id| valid_id(id))?;
            Some(((step as u64, run as u64), id.to_owned()))
        })
        .collect()
}

#[derive(Default)]
struct CallBatch {
    groups: Vec<std::ops::Range<usize>>,
    keys: HashSet<RunKey>,
    hashes: Vec<[u8; 32]>,
}

impl CallBatch {
    // A footer seals exactly one contiguous group. Never let a later footer
    // rescue an abandoned prefix, or publish hashes before the write syncs.
    fn scan(
        bytes: &[u8],
        ids: &RecordingIds,
        ordinal: usize,
        append: Option<usize>,
    ) -> Result<Self> {
        use sha2::{Digest, Sha256};
        let mut batch = Self::default();
        let mut offset = 0;
        let mut start = 0;
        let mut pending = None;
        let mut seq = 0;
        let mut hashes = Vec::new();
        while let Some(len) = memchr::memchr(b'\n', &bytes[offset..]) {
            let pos = offset;
            offset += len + 1;
            let line = &bytes[pos..offset];
            if line.iter().all(u8::is_ascii_whitespace) {
                ensure!(append.is_none(), "empty recording row");
                continue;
            }
            let row: Value = serde_json::from_slice(line)?;
            let step = row["step"].as_u64().context("missing recorded Step")?;
            ensure!(step > 0, "invalid recorded Step");
            if step > ordinal as u64 {
                ensure!(append.is_none(), "uncommitted Step");
                pending = None;
                continue;
            }
            let key = (step, row["run"].as_u64().context("missing recorded Run")?);
            if let Some(parent) = append {
                ensure!(
                    step == parent as u64 && ids.contains_key(&key),
                    "unexpected recorded Run"
                );
            }
            if pending != Some(key) {
                ensure!(append.is_none() || pending.is_none(), "unfinished Run");
                pending = Some(key);
                start = pos;
                seq = 0;
                hashes.clear();
            }
            if let Some(meta) = row.get("meta") {
                pending = None;
                let identity = meta
                    .get("rust_recording_id")
                    .or_else(|| meta["rust_pure"].get("id"));
                match (ids.get(&key), identity) {
                    (Some(expected), Some(actual)) if actual == expected => {
                        ensure!(batch.keys.insert(key), "duplicate Run footer");
                        if meta["incomplete"] == false
                            && matches!(meta["end"].as_str(), Some("ok" | "error"))
                        {
                            batch.hashes.append(&mut hashes);
                        }
                    }
                    // Preserve legacy rows without using them as alias targets.
                    (None, None) if append.is_none() => {}
                    _ => {
                        ensure!(append.is_none(), "unmatched Run footer");
                        continue;
                    }
                }
                batch.groups.push(start..offset);
            } else {
                if ids.contains_key(&key) {
                    ensure!(
                        row["seq"].as_u64() == Some(seq),
                        "invalid recorded sequence"
                    );
                    if row["ok"] == true
                        && row["truncated"] == false
                        && let Some(text) = row["result"].as_str()
                    {
                        let hash = Sha256::digest(text.as_bytes());
                        if row["sha256"] == format!("{hash:x}") {
                            hashes.push(hash.into());
                        }
                    }
                }
                seq += 1;
            }
        }
        if append.is_some() {
            ensure!(
                offset == bytes.len() && pending.is_none(),
                "torn Run recording"
            );
        }
        Ok(batch)
    }
}

pub struct Log {
    pub(super) journal: Journal,
    pub id: String,
    pub directory: PathBuf,
    pub header: Value,
    origin_model: Option<String>,
    pub ordinal: usize,
    pub context_tokens: u64,
    calls: Option<File>,
    recording_failed: bool,
    committed_recorder: sandbox::record::Recorder,
    // Unflushed native Run identities. Never accept a copied snapshot as a parent.
    recording_ids: RecordingIds,
    last_fallback: Option<(u64, String)>,
    pub(super) background_recovery: nib::background::Recovery,
}

fn create_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    #[cfg(not(unix))]
    fs::create_dir_all(path)?;
    Ok(())
}

pub fn messages_to_log(messages: &[Message], model: &str) -> Result<Value> {
    let mut result = serde_json::to_value(messages)?;
    for msg in result.as_array_mut().unwrap() {
        let obj = msg.as_object_mut().unwrap();
        if obj.get("content").is_some_and(Value::is_null) {
            obj.remove("content");
        }
        let display = obj.remove("reasoning_content");
        if let Some(raw) = obj.remove("legacy_reasoning") {
            obj.insert("reasoning".into(), raw);
            continue;
        }
        let continuation = obj.get_mut("continuation");
        let mut canonical = None;
        if let Some(c) = continuation {
            let service = c["provider"].as_str().unwrap_or("chat_completions");
            let provider = if nib::config::catalog::definition(service).is_some() {
                service
            } else {
                "custom"
            };
            let chat = c["protocol"] == "chat_completions";
            let data = if chat {
                display.and_then(|v| v.as_str().map(str::to_owned))
            } else {
                c["items"]
                    .as_array()
                    .filter(|items| !items.is_empty())
                    .map(serde_json::to_string)
                    .transpose()?
            };
            if let Some(data) = data {
                let mut reasoning = json!({"provider":provider,"includes_output":!chat && c["includes_output"]==true,"data":data});
                if !chat || provider == "custom" {
                    reasoning["model"] = json!(c["model"].as_str().unwrap_or(model));
                }
                canonical = Some(reasoning);
            }
            // Canonical reasoning is the single payload. Keep only native
            // identity/effort/response metadata for exact Rust continuation.
            c.as_object_mut().unwrap().remove("items");
            if chat && canonical.is_none() {
                obj.remove("continuation");
            }
        } else if let Some(display) = display {
            canonical =
                Some(json!({"provider":"chat_completions","data":display,"includes_output":false}));
        }
        if let Some(reasoning) = canonical {
            obj.insert("reasoning".into(), reasoning);
        }
    }
    Ok(result)
}

fn decode_messages(value: &Value, record: &Value, session_model: &str) -> Result<Vec<Message>> {
    use crate::provider::Protocol;
    let mut messages = value.as_array().context("missing messages")?.clone();
    for msg in &mut messages {
        let obj = msg.as_object_mut().context("invalid message")?;
        let mut reasoning = obj.remove("reasoning");
        // Pinned Zig logs prefer a valid legacy string over the newer field.
        if let Some(raw) = obj.remove("reasoning_content")
            && raw.is_string()
        {
            if obj
                .get("continuation")
                .is_some_and(|c| c["protocol"] != "chat_completions")
            {
                // Old Rust logs kept display text separately from opaque items.
                obj.insert("reasoning_content".into(), raw);
            } else {
                reasoning = Some(json!({"provider":"chat_completions","data":raw}));
            }
        }
        if let Some(mut reasoning) =
            reasoning.filter(|_| obj.get("role").is_some_and(|role| role == "assistant"))
        {
            if let Some(c) = obj.get_mut("continuation").filter(|c| !c.is_null()) {
                if c["protocol"] == "chat_completions"
                    && let Some(data) = reasoning["data"].as_str()
                {
                    obj.insert("reasoning_content".into(), json!(data));
                } else if c["protocol"] != "chat_completions"
                    && c["items"].as_array().is_none_or(Vec::is_empty)
                    && let Some(data) = reasoning["data"].as_str()
                {
                    let items = serde_json::from_str::<Vec<Value>>(data)
                        .map_err(|_| anyhow::anyhow!("invalid legacy continuation items"))?;
                    c["items"] = json!(items);
                }
            } else {
                let provider = reasoning["provider"].as_str().unwrap_or("");
                if provider == "custom" {
                    if reasoning.get("model").is_none()
                        && let Some(origin) = record["model"].as_str()
                    {
                        reasoning["model"] = json!(origin);
                    }
                    obj.insert("legacy_reasoning".into(), reasoning);
                } else {
                    let protocol =
                        nib::config::catalog::definition(provider).map(|d| match d.protocol {
                            nib::config::Protocol::ChatCompletions => Protocol::ChatCompletions,
                            nib::config::Protocol::Responses => Protocol::Responses,
                            nib::config::Protocol::AnthropicMessages => Protocol::AnthropicMessages,
                        });
                    if let (Some(protocol), Some(data)) = (protocol, reasoning["data"].as_str()) {
                        // Do not attribute an opaque legacy item to the header model:
                        // a later compaction may have copied it from another model.
                        let origin = reasoning["model"]
                            .as_str()
                            .or(record["model"].as_str())
                            .unwrap_or(if protocol == Protocol::ChatCompletions {
                                session_model
                            } else {
                                ""
                            });
                        let items = if protocol == Protocol::ChatCompletions {
                            obj.insert("reasoning_content".into(), json!(data));
                            vec![]
                        } else {
                            serde_json::from_str::<Vec<Value>>(data)
                                .map_err(|_| anyhow::anyhow!("invalid legacy continuation items"))?
                        };
                        obj.insert(
                        "continuation".into(),
                        json!({
                            "provider":provider,"model":origin,"protocol":protocol,
                            "items":items,"effort":record["effort"].as_str().unwrap_or("default"),
                            "includes_output":reasoning["includes_output"] == true
                        }),
                    );
                    }
                }
            }
        }
        if obj.get("role").is_some_and(|r| r == "assistant")
            && !obj.contains_key("step_effort")
            && let Some(effort) = record["effort"].as_str()
        {
            obj.insert("step_effort".into(), json!({"effort":effort}));
        }
        if let Some(calls) = obj.get_mut("tool_calls") {
            if calls.is_null() {
                *calls = json!([]);
            }
            if let Some(calls) = calls.as_array_mut() {
                for call in calls {
                    if let Some(call) = call.as_object_mut() {
                        call.entry("type").or_insert(json!("function"));
                    }
                }
            }
        }
    }
    serde_json::from_value(json!(messages)).map_err(|_| anyhow::anyhow!("invalid Session messages"))
}

pub(super) fn resolve_custom_reasoning(
    messages: &mut [Message],
    provider: &impl crate::provider::Provider,
) -> Result<()> {
    use crate::provider::{Continuation, Protocol};
    let Some((service, model, protocol)) = provider.context_identity() else {
        return Ok(());
    };
    if nib::config::catalog::definition(service).is_some() {
        return Ok(());
    }
    for message in messages {
        let Message::Assistant {
            legacy_reasoning,
            continuation,
            reasoning_content,
            step_effort,
            ..
        } = message
        else {
            continue;
        };
        let Some(raw) = legacy_reasoning.take() else {
            continue;
        };
        let data = raw["data"]
            .as_str()
            .context("Invalid custom reasoning data")?;
        let origin = raw["model"]
            .as_str()
            .unwrap_or(if protocol == Protocol::ChatCompletions {
                model
            } else {
                ""
            });
        let items = if protocol == Protocol::ChatCompletions {
            *reasoning_content = Some(data.into());
            vec![]
        } else {
            serde_json::from_str(data)
                .map_err(|_| anyhow::anyhow!("Invalid custom continuation items"))?
        };
        *continuation = Some(Box::new(Continuation {
            provider: service.into(),
            model: origin.into(),
            protocol,
            items,
            includes_output: raw["includes_output"] == true,
            effort: step_effort
                .as_ref()
                .map(|s| s.effort.clone())
                .unwrap_or_else(|| "default".into()),
            response_id: None,
        }));
    }
    Ok(())
}

fn valid_history(messages: &[Message]) -> bool {
    if !matches!(messages.first(), Some(Message::System { .. })) {
        return false;
    }
    let mut i = 1;
    while i < messages.len() {
        match &messages[i] {
            Message::User { .. } => i += 1,
            Message::Assistant { tool_calls, .. } => {
                i += 1;
                for call in tool_calls {
                    if !matches!(messages.get(i), Some(Message::Tool { tool_call_id, .. }) if *tool_call_id == call.id)
                    {
                        return false;
                    }
                    i += 1;
                }
            }
            _ => return false,
        }
    }
    true
}

impl Log {
    /// Only a source associated with a committed successful or script-failed
    /// Run in this Session is reusable. A start row alone is not evidence.
    pub(super) fn find_source(&self, reference: &str) -> Result<Option<Source>> {
        let mut reader = BufReader::new(File::open(
            self.directory.join(format!("{}.jsonl", self.id)),
        )?);
        let mut line = Vec::new();
        let (mut len, mut ordinal) = (0usize, 0usize);
        let mut candidate: Option<Value> = None;
        while read_record(&mut reader, &mut line)? != 0 && line.ends_with(b"\n") {
            let Ok(row) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if let Some(source) = row.get("source") {
                if let (Some(step), Some(run)) = (source["step"].as_u64(), source["run"].as_u64())
                    && reference == format!("{step}:{run}")
                {
                    candidate = Some(source.clone());
                }
                continue;
            }
            if row["repair"] == true
                || [
                    "diagnostic",
                    "hook",
                    "background",
                    "bash",
                    "task_stop",
                    "agent_session",
                    "sandbox_unavailable",
                    "transport_fallback",
                ]
                .iter()
                .any(|key| !row[*key].is_null())
            {
                continue;
            }
            let Some(messages) = row["messages"].as_array() else {
                continue;
            };
            let Some(from) = row["from"].as_u64().and_then(|n| usize::try_from(n).ok()) else {
                continue;
            };
            let appended = from == len && row["forked_from"].is_null();
            len = from.saturating_add(messages.len());
            if !appended {
                continue;
            }
            for (position, message) in messages.iter().enumerate() {
                if message["role"] != "assistant" {
                    continue;
                }
                ordinal += 1;
                let Some(source) = candidate
                    .as_ref()
                    .filter(|s| s["step"].as_u64() == Some(ordinal as u64))
                else {
                    continue;
                };
                let Some(index) = source["run"].as_u64().and_then(|n| usize::try_from(n).ok())
                else {
                    continue;
                };
                let Some(call) = message["tool_calls"]
                    .as_array()
                    .and_then(|calls| calls.get(index))
                else {
                    return Ok(None);
                };
                if !matches!(call["function"]["name"].as_str(), Some("run" | "rerun"))
                    || !source["failed"].is_boolean()
                    || !(source["cwd"].is_null() || source["cwd"].is_string())
                {
                    return Ok(None);
                }
                let Some(result) = messages[position + 1..]
                    .iter()
                    .take_while(|m| m["role"] == "tool")
                    .find(|m| m["tool_call_id"] == call["id"])
                else {
                    return Ok(None);
                };
                if !result["content"].is_string() {
                    return Ok(None);
                }
                let Some(code) = source["code"].as_str() else {
                    return Ok(None);
                };
                let args = call["function"]["arguments"]
                    .as_str()
                    .and_then(|args| serde_json::from_str::<Value>(args).ok());
                let executed = result["executed_source"]
                    .as_str()
                    .or_else(|| args.as_ref()?.get("code")?.as_str());
                let ok = result["run_ok"].as_bool().or_else(|| {
                    row["run_results"]
                        .as_array()?
                        .iter()
                        .find(|r| r["tool_call_id"] == call["id"])?["ok"]
                        .as_bool()
                });
                let cwd = source["cwd"].as_str().map(str::to_owned);
                return Ok((executed == Some(code)
                    && result["run_cwd"].as_str() == cwd.as_deref()
                    && (ok == Some(true) || source["failed"] == true && ok == Some(false)))
                .then(|| Source {
                    code: code.to_owned(),
                    cwd,
                }));
            }
        }
        Ok(None)
    }

    /// The recorded cache route is independent of the child Session ID.
    pub fn cache_key(&self) -> &str {
        self.header["cache_key"]
            .as_str()
            .filter(|key| !key.is_empty())
            .unwrap_or(&self.id)
    }

    pub fn is_fork(&self) -> bool {
        !self.header["forked_from"].is_null()
    }

    /// The effective model may change in later committed records; adaptation
    /// describes the frozen original system/profile, not those selections.
    pub fn retained_profile(&self) -> Option<&str> {
        let model = self.header["model"].as_str()?;
        let profile = (!self.is_fork())
            .then(|| self.header["profile"].as_str())
            .flatten();
        let Some(profile) = profile else {
            return self
                .origin_model
                .as_deref()
                .filter(|origin| *origin != model)
                .map(|_| "unknown");
        };
        let family = context::Family::for_model(model);
        (profile != family.profile()
            || self.header["family"]
                .as_str()
                .is_some_and(|recorded| recorded != family.name()))
        .then_some(profile)
    }

    pub fn image_directory(&self) -> PathBuf {
        self.directory.join(format!("{}.images", self.id))
    }

    pub fn output_directory(&self) -> Result<PathBuf> {
        ensure!(valid_id(&self.id), "invalid Session ID");
        let path = std::path::absolute(self.directory.join(format!("{}.outputs", self.id)))?;
        ensure!(path.to_str().is_some(), "invalid output directory encoding");
        Ok(path)
    }

    /// Publish exact recorded text before a replacement record can reference it.
    #[cfg(unix)]
    pub fn save_evidence(&self, text: &str) -> Result<()> {
        use nix::{
            errno::Errno,
            fcntl::{OFlag, open, openat, renameat},
            sys::stat::{Mode, mkdirat},
            unistd::{UnlinkatFlags, unlinkat},
        };
        use std::os::unix::fs::MetadataExt;
        ensure!(
            text.len() <= context::MAX_EVIDENCE_BYTES,
            "recorded output exceeds limit"
        );
        let path = self.output_directory()?;
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let parent = open(path.parent().unwrap(), flags, Mode::empty())?;
        let name = path.file_name().unwrap();
        match mkdirat(&parent, name, Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let directory: File = openat(&parent, name, flags, Mode::empty())?.into();
        let artifact = context::evidence_path(&path, text);
        let name = artifact.file_name().unwrap();
        match openat(
            &directory,
            name,
            OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => {
                let file = File::from(fd);
                let metadata = file.metadata()?;
                ensure!(
                    metadata.is_file()
                        && metadata.nlink() == 1
                        && metadata.len() == text.len() as u64,
                    "invalid recorded output"
                );
                let mut existing = Vec::new();
                (&file)
                    .take(text.len() as u64 + 1)
                    .read_to_end(&mut existing)?;
                ensure!(existing == text.as_bytes(), "invalid recorded output");
                file.sync_all()?;
            }
            Err(Errno::ENOENT) => {
                let temporary = format!(".{}.tmp", id()?);
                let temp = temporary.as_str();
                let mut file: File = openat(
                    &directory,
                    temp,
                    OFlag::O_WRONLY
                        | OFlag::O_CREAT
                        | OFlag::O_EXCL
                        | OFlag::O_NOFOLLOW
                        | OFlag::O_CLOEXEC,
                    Mode::S_IRUSR | Mode::S_IWUSR,
                )?
                .into();
                let result = (|| -> Result<()> {
                    file.write_all(text.as_bytes())?;
                    file.sync_all()?;
                    renameat(&directory, temp, &directory, name)?;
                    Ok(())
                })();
                if result.is_err() {
                    let _ = unlinkat(&directory, temp, UnlinkatFlags::NoRemoveDir);
                }
                result?;
            }
            Err(error) => return Err(error.into()),
        }
        directory.sync_all()?;
        File::from(parent).sync_all()?;
        Ok(())
    }

    #[cfg(not(unix))]
    pub fn save_evidence(&self, _text: &str) -> Result<()> {
        anyhow::bail!("recorded output storage is not supported on this platform yet")
    }

    pub fn create(directory: &Path, mut header: Value, messages: &[Message]) -> Result<Self> {
        create_directory(directory)?;
        let id = id()?;
        let path = directory.join(format!("{id}.jsonl"));
        let mut options = OpenOptions::new();
        options.read(true).append(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path)?;
        file.try_lock()
            .with_context(|| format!("lock Session {id}"))?;
        header["nib_version"] = json!(env!("NIB_BUILD_VERSION"));
        header["from"] = json!(0);
        header["messages"] = messages_to_log(messages, header["model"].as_str().unwrap_or(""))?;
        header["context_tokens"] = json!(context::estimate(messages));
        header["at"] = json!(now_ms());
        let mut background_recovery = nib::background::Recovery::default();
        background_recovery.observe(&header)?;
        let mut log = Self {
            journal: Journal::new(file),
            id,
            directory: directory.into(),
            origin_model: header["model"].as_str().map(str::to_owned),
            header: header.clone(),
            ordinal: 0,
            context_tokens: context::estimate(messages),
            calls: None,
            recording_failed: false,
            committed_recorder: sandbox::record::Recorder::new(true),
            recording_ids: HashMap::new(),
            last_fallback: None,
            background_recovery,
        };
        log.append(header)?;
        Ok(log)
    }

    pub(super) fn replace_initial(
        &mut self,
        mut header: Value,
        messages: &[Message],
    ) -> Result<()> {
        ensure!(
            self.ordinal == 0 && matches!(messages, [Message::System { .. }]),
            "Cannot replace a started Session"
        );
        header["nib_version"] = json!(env!("NIB_BUILD_VERSION"));
        header["from"] = json!(0);
        header["messages"] = messages_to_log(messages, header["model"].as_str().unwrap_or(""))?;
        header["context_tokens"] = json!(context::estimate(messages));
        header["at"] = json!(now_ms());
        self.append(header.clone())?;
        self.origin_model = header["model"].as_str().map(str::to_owned);
        self.header = header;
        Ok(())
    }

    pub fn resume(directory: &Path, id: &str) -> Result<(Self, Vec<Message>)> {
        Self::open_history(directory, id, true)
    }

    /// Explicit offline branching of committed history. No child execution,
    /// task inheritance or attachment file access.
    pub fn fork(directory: &Path, id: &str) -> Result<String> {
        let (parent, mut history) = Self::open_history(directory, id, false)?;
        let mut header = parent.header.clone();
        context::restore_extensions(&header)?;
        header["parent_session_id"] = json!(id);
        header["forked_from"] =
            json!({"session": id, "message_count": history.len().saturating_sub(1)});
        header["cache_key"] = json!(parent.cache_key());
        for key in [
            "task_ids",
            "agent_session",
            "background",
            "bash",
            "task_stop",
        ] {
            header.as_object_mut().unwrap().remove(key);
        }
        for message in &mut history {
            message.omit_images();
        }
        let child = Self::create(directory, header, &history)?;
        Ok(child.id)
    }

    fn open_history(directory: &Path, id: &str, repair: bool) -> Result<(Self, Vec<Message>)> {
        ensure!(valid_id(id), "invalid Session ID");
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(directory.join(format!("{id}.jsonl")))?;
        file.try_lock()
            .with_context(|| format!("Session {id} is locked"))?;
        let mut reader = BufReader::new(&file);
        let mut line = Vec::new();
        read_record(&mut reader, &mut line)?;
        ensure!(line.ends_with(b"\n"), "incomplete Session header");
        let mut header: Value = serde_json::from_slice(&line)?;
        ensure!(
            header["from"].is_null() || header["from"] == 0,
            "invalid Session header"
        );
        let mut background_recovery = nib::background::Recovery::default();
        background_recovery.observe(&header)?;
        let mut origin_model = header["model"].as_str().map(str::to_owned);
        let mut model = origin_model.clone().unwrap_or_default();
        let mut history = decode_messages(&header["messages"], &header, &model)?;
        ensure!(valid_history(&history), "invalid Session header history");
        // The inherited prefix is not work performed by the child.
        let mut ordinal = if header["forked_from"].is_null() {
            history
                .iter()
                .filter(|m| matches!(m, Message::Assistant { .. }))
                .count()
        } else {
            0
        };
        let mut context_tokens = header["context_tokens"]
            .as_u64()
            .unwrap_or_else(|| context::estimate(&history));
        let mut recording_ids = HashMap::new();
        let mut partial = false;
        let mut damaged = false;
        loop {
            if read_record(&mut reader, &mut line)? == 0 {
                break;
            }
            if !line.ends_with(b"\n") {
                partial = true;
                damaged = true;
                break;
            }
            if line == b"\n" {
                continue;
            }
            let Ok(record @ Value::Object(_)) = serde_json::from_slice::<Value>(&line) else {
                damaged = true;
                continue;
            };
            // Source and hook rows do not establish a history boundary.
            if !record["source"].is_null() || !record["hook"].is_null() {
                continue;
            }
            if record["repair"] == true {
                damaged = false;
                background_recovery.observe(&record)?;
                continue;
            }
            // A torn suffix is recoverable, but a committed record after an
            // unacknowledged break is ambiguous. Never silently drop a Step.
            ensure!(
                !damaged,
                "Invalid Session log: unrepaired interior corruption"
            );
            background_recovery.observe(&record)?;
            if [
                "diagnostic",
                "agent_session",
                "bash",
                "task_stop",
                "background",
                "sandbox_unavailable",
                "transport_fallback",
            ]
            .iter()
            .any(|key| !record[key].is_null())
                && record["messages"].as_array().is_none_or(Vec::is_empty)
            {
                continue;
            }
            let from = record["from"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .context("Invalid Session log: missing or invalid from")?;
            if from == 0 {
                let initial = ordinal == 0
                    && header["forked_from"].is_null()
                    && matches!(history.as_slice(), [Message::System { .. }])
                    && record["provider"].is_string()
                    && record["cwd"].is_string();
                let next_model = record["model"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&model);
                let replacement = decode_messages(&record["messages"], &record, next_model)?;
                ensure!(
                    valid_history(&replacement) && record["model_ms"].is_null(),
                    "Invalid Session log: invalid full history replacement"
                );
                if initial {
                    ensure!(
                        matches!(replacement.as_slice(), [Message::System { .. }]),
                        "Invalid Session log: invalid initial replacement"
                    );
                }
                model = next_model.to_owned();
                if initial {
                    origin_model = Some(model.clone());
                    header = record.clone();
                }
                context_tokens = record["context_tokens"]
                    .as_u64()
                    .unwrap_or_else(|| context::estimate(&replacement));
                history = replacement;
                continue;
            }
            ensure!(
                from > 0 && from <= history.len(),
                "Invalid Session log: invalid from"
            );
            // The Zig schema defaults absent messages to an empty slice.
            // This also permits a model-only checkpoint at the end of history.
            let empty = json!([]);
            let replacement =
                decode_messages(record.get("messages").unwrap_or(&empty), &record, &model)?;
            let appended = from == history.len();
            history.truncate(from);
            history.extend(replacement);
            ensure!(
                valid_history(&history),
                "Invalid Session log: invalid message history"
            );
            if appended && record["forked_from"].is_null() {
                let steps = history[from..]
                    .iter()
                    .filter(|m| matches!(m, Message::Assistant { .. }))
                    .count();
                ordinal += steps;
                if steps == 1 {
                    recording_ids.extend(run_ids(&record, ordinal));
                }
            }
            context_tokens = record["context_tokens"]
                .as_u64()
                .unwrap_or_else(|| context::estimate(&history));
            if let Some(next_model) = record["model"].as_str() {
                model = next_model.to_owned();
            }
            // Explicit selection checkpoints can set or clear the preference.
            // Step effort is telemetry, not a startup preference.
            if let Some(effort) = record.get("selected_effort") {
                ensure!(
                    effort.is_null()
                        || effort
                            .as_str()
                            .is_some_and(|s| nib::config::Effort::parse(s).is_ok()),
                    "Invalid Session effort preference"
                );
                header["selected_effort"] = effort.clone();
            }
        }
        ensure!(
            repair || !damaged,
            "Session needs recovery before branching"
        );
        // Effective model is the latest committed model, not necessarily the header's.
        if !model.is_empty() {
            header["model"] = json!(model);
        }
        let mut log = Self {
            journal: Journal::new(file),
            id: id.into(),
            directory: directory.into(),
            header,
            origin_model,
            ordinal,
            context_tokens,
            calls: None,
            recording_failed: false,
            committed_recorder: sandbox::record::Recorder::new(true),
            recording_ids,
            last_fallback: None,
            background_recovery,
        };
        if partial {
            // Never turn a valid but unterminated JSON object into a commit.
            log.journal.0.lock().unwrap().file.write_all(b"!\n")?;
        }
        if damaged {
            log.append(json!({"repair":true}))?;
        }
        if repair {
            for record in log.background_recovery.repair_records() {
                log.append(record)?;
            }
        }
        let directory = log.image_directory();
        for message in &mut history {
            if let Message::User { images, .. } | Message::Tool { images, .. } = message {
                for image in images {
                    image.bind(&directory);
                }
            }
        }
        Ok((log, history))
    }

    /// Top-level Sessions started in this directory with a committed user
    /// message. Like the pinned picker, inspect at most eight history rows.
    pub fn list(directory: &Path, cwd: &Path) -> Result<Vec<SessionChoice>> {
        let mut found = Vec::new();
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(found),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !valid_id(id)
                || path.extension().is_none_or(|e| e != "jsonl")
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            let mut line = Vec::new();
            let file = File::open(&path)?;
            let mut reader = BufReader::new(file);
            if read_record(&mut reader, &mut line).is_err() || !line.ends_with(b"\n") {
                continue;
            }
            let Ok(header) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if header["cwd"].as_str() != cwd.to_str()
                || !header["parent_session_id"].is_null()
                || !header["forked_from"].is_null()
            {
                continue;
            }
            let mut rows = 1;
            while rows < 8 {
                if read_record(&mut reader, &mut line).is_err() || !line.ends_with(b"\n") {
                    break;
                }
                let Ok(record) = serde_json::from_slice::<Value>(&line) else {
                    rows += 1;
                    continue;
                };
                if !record["diagnostic"].is_null() {
                    continue;
                }
                rows += 1;
                let Some(user) = record["messages"]
                    .as_array()
                    .and_then(|messages| messages.iter().find(|message| message["role"] == "user"))
                else {
                    continue;
                };
                let preview = user["content"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or("");
                found.push(SessionChoice {
                    id: id.to_owned(),
                    preview: preview[..preview.floor_char_boundary(preview.len().min(60))].into(),
                    modified: entry.metadata()?.modified()?,
                });
                break;
            }
        }
        found.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.id.cmp(&b.id)));
        Ok(found)
    }

    pub fn latest(directory: &Path, cwd: &Path) -> Result<String> {
        Self::list(directory, cwd)?
            .into_iter()
            .next()
            .map(|choice| choice.id)
            .context("No Session for this directory")
    }

    pub fn resolve_id(directory: &Path, cwd: &Path, prefix: &str) -> Result<String> {
        ensure!(
            !prefix.is_empty()
                && prefix.len() <= 32
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "Invalid Session ID"
        );
        if prefix.len() == 32 {
            return Ok(prefix.to_owned());
        }
        let mut matches = Self::list(directory, cwd)?
            .into_iter()
            .filter(|choice| choice.id.starts_with(prefix));
        let choice = matches
            .next()
            .context("No Session here starts with that ID")?;
        ensure!(
            matches.next().is_none(),
            "Several Sessions start with that ID; type more of it"
        );
        Ok(choice.id)
    }

    // Only called on opt-in, and only for a Step with actual Runs.
    pub fn recording_id(&mut self) -> Option<String> {
        if self.recording_failed {
            return None;
        }
        // Open an existing recording only on the first opt-in Run. A new
        // Session still creates no sidecar until its first Step commits.
        if self.calls.is_none() && self.calls_path().exists() {
            match self.restore_calls() {
                Ok(file) => self.calls = Some(file),
                Err(_) => {
                    self.disable_recording();
                    return None;
                }
            }
        }
        match id() {
            Ok(id) => Some(id),
            Err(_) => {
                self.disable_recording();
                None
            }
        }
    }

    pub fn disable_recording(&mut self) {
        self.calls = None;
        if !self.recording_failed {
            self.recording_failed = true;
            eprintln!("warning: tool call recording disabled (cannot write calls JSONL)");
        }
    }

    pub fn take_recorder(&self) -> sandbox::record::Recorder {
        self.committed_recorder.fork()
    }

    // Compatibility for the synchronous Step collector. Its speculative
    // index is not evidence that every captured row reached the sidecar.
    pub fn record_runs(
        &mut self,
        step: usize,
        rows: &[u8],
        recorder: Option<sandbox::record::Recorder>,
    ) {
        drop(recorder);
        self.flush_runs(step, rows);
    }

    /// The Session writer calls this once per completed buffer, after the
    /// parent Step commits. Completion order is independent of Step order.
    pub fn flush_runs(&mut self, step: usize, rows: &[u8]) {
        if rows.is_empty() || self.recording_failed || step == 0 || step > self.ordinal {
            return;
        }
        if self.append_calls(step, rows).is_err() {
            self.disable_recording();
        }
    }

    fn append_calls(&mut self, step: usize, rows: &[u8]) -> Result<()> {
        ensure!(rows.len() <= RECORD_LIMIT, "recording exceeds replay limit");
        if self.calls.is_none() {
            self.calls = Some(self.restore_calls()?);
        }
        let file = self.calls.as_mut().unwrap();
        let offset = file.seek(SeekFrom::End(0))?;
        ensure!(
            offset.saturating_add(rows.len() as u64) <= RECORD_LIMIT as u64,
            "recording exceeds replay limit"
        );
        let batch = CallBatch::scan(rows, &self.recording_ids, self.ordinal, Some(step))?;
        if let Err(error) = file.write_all(rows).and_then(|_| file.sync_data()) {
            if file.set_len(offset).is_ok() {
                let _ = file.sync_data();
            }
            return Err(error.into());
        }
        self.publish_calls(batch);
        Ok(())
    }

    fn publish_calls(&mut self, batch: CallBatch) {
        for key in batch.keys {
            self.recording_ids.remove(&key);
        }
        if !batch.hashes.is_empty() {
            self.committed_recorder.restore_hashes(batch.hashes);
        }
    }

    fn calls_path(&self) -> PathBuf {
        self.directory.join(format!("{}.calls.jsonl", self.id))
    }

    fn restore_calls(&mut self) -> Result<File> {
        let path = self.calls_path();
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(nix::libc::O_NOFOLLOW);
        }
        let mut file = match options.clone().create_new(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                ensure!(
                    fs::symlink_metadata(&path)?.is_file(),
                    "not a regular sidecar"
                );
                options.open(&path)?
            }
            Err(e) => return Err(e.into()),
        };
        file.try_lock()?;
        ensure!(file.metadata()?.is_file(), "not a regular sidecar");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(RECORD_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= RECORD_LIMIT,
            "recording exceeds replay limit"
        );
        // Compact only whole groups, in physical completion order. The
        // caller may be flushing a much older Step than the main high-water.
        let batch = CallBatch::scan(&bytes, &self.recording_ids, self.ordinal, None)?;
        let mut retained = 0;
        let mut moved = false;
        for range in &batch.groups {
            if range.start != retained {
                bytes.copy_within(range.clone(), retained);
                moved = true;
            }
            retained += range.len();
        }
        if moved {
            // Never overwrite a later committed group with a partial write.
            // Hold both locks across rename and keep the published handle.
            let mut replacement = tempfile::NamedTempFile::new_in(&self.directory)?;
            replacement.as_file().try_lock()?;
            replacement.write_all(&bytes[..retained])?;
            replacement.as_file().sync_all()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let locked = file.metadata()?;
                let current = fs::symlink_metadata(&path)?;
                ensure!(
                    (locked.dev(), locked.ino()) == (current.dev(), current.ino()),
                    "sidecar changed during restore"
                );
            }
            file = replacement.persist(&path)?;
            #[cfg(unix)]
            File::open(&self.directory)?.sync_all()?;
        } else if retained != bytes.len() {
            file.set_len(retained as u64)?;
            file.sync_data()?;
        }
        self.publish_calls(batch);
        Ok(file)
    }

    pub fn diagnose(
        &mut self,
        message: &str,
        attempts: usize,
        reports: &[AttemptReport],
    ) -> Result<()> {
        let error_name = reports
            .last()
            .and_then(|r| r.error_name)
            .unwrap_or("ProviderFailure");
        self.append(json!({"diagnostic": {
            "error_name":error_name, "message":message, "attempts":attempts,
            "step": self.ordinal + 1, "model_attempts":attempt_records(reports)
        }}))
    }

    pub fn record_fallbacks(&mut self, reports: &[AttemptReport], step: usize) -> Result<()> {
        for report in reports {
            if let Some(fallback) = &report.metadata.fallback {
                let key = (fallback.at, fallback.reason.clone());
                if self.last_fallback.as_ref() == Some(&key) {
                    continue;
                }
                let mut record = json!({"transport":if fallback.reason=="previous_response_not_found"{"websocket"}else{"sse"},"transport_fallback":fallback.reason,"transport_fallback_at":fallback.at,"turn_step":step,"full_reason":if fallback.reason=="previous_response_not_found"{"previous_response_not_found"}else{"sse_fallback"}});
                if let Some(detail) = &fallback.detail {
                    record["transport_fallback_detail"] = json!(detail);
                }
                self.append(record)?;
                self.last_fallback = Some(key);
            }
        }
        Ok(())
    }

    pub(super) fn jobs(&self, book: nib::background::TaskBook) -> nib::background::Jobs {
        let journal = self.journal.clone();
        nib::background::Jobs::new(book).with_journal(move |event, ids| {
            journal
                .0
                .lock()
                .unwrap()
                .append(json!({"background":event,"task_ids":ids}))
        })
    }

    pub fn append(&mut self, record: Value) -> Result<()> {
        let tokens = record["context_tokens"].as_u64();
        let ids = run_ids(&record, self.ordinal + 1);
        self.journal.0.lock().unwrap().append(record)?;
        self.recording_ids.extend(ids);
        if let Some(tokens) = tokens {
            self.context_tokens = tokens;
        }
        Ok(())
    }
}

impl Writer {
    fn append(&mut self, mut record: Value) -> Result<()> {
        ensure!(!self.poisoned, "Session log needs recovery");
        record["at"] = json!(now_ms());
        let object = record.as_object_mut().context("invalid Session record")?;
        object.entry("from").or_insert(json!(0));
        object.entry("messages").or_insert(json!([]));
        object.entry("context_tokens").or_insert(json!(0));
        object.entry("repair").or_insert(json!(false));
        if let Some(usage) = object.get_mut("usage").and_then(Value::as_object_mut)
            && usage
                .get("prompt_cache_write_tokens")
                .and_then(Value::as_u64)
                == Some(0)
        {
            usage.remove("prompt_cache_write_tokens");
        }
        let mut bytes = serde_json::to_vec(&record)?;
        bytes.push(b'\n');
        ensure!(
            bytes.len() <= RECORD_LIMIT,
            "Session record exceeds size limit"
        );
        let offset = self.file.seek(SeekFrom::End(0))?;
        if let Err(error) = self
            .file
            .write_all(&bytes)
            .and_then(|_| self.file.sync_data())
        {
            self.poisoned = true;
            // Best effort rollback; stop further commits on this handle.
            let _ = self.file.set_len(offset);
            return Err(error).context("append Session record");
        }
        Ok(())
    }
}

#[cfg(test)]
mod recording_tests {
    use super::*;
    use sandbox::record::Recorder;
    use std::{cell::RefCell, rc::Rc, sync::atomic::AtomicBool};

    fn create(dir: &Path) -> Log {
        Log::create(
            dir,
            json!({"model":"fixture"}),
            &[Message::System {
                content: "fixture".into(),
            }],
        )
        .unwrap()
    }

    fn commit(log: &mut Log, identity: &str, name: &str) {
        let code = format!(r#"(await tools.read({{path:"{name}"}})).text"#);
        let call = format!("call-{}", log.ordinal);
        log.append(json!({
            "from": 1 + 2 * log.ordinal,
            "messages": [
                {"role":"assistant","tool_calls":[{"type":"function","id":call,
                    "function":{"name":"run","arguments":json!({"code":code}).to_string()}}]},
                {"role":"tool","tool_call_id":call,"content":name}
            ],
            "run_results":[{"tool_call_id":call,"rust_recording_id":identity}]
        }))
        .unwrap();
        log.ordinal += 1;
    }

    fn read(recorder: Recorder, step: usize, identity: &str, name: &str) -> Recorder {
        let (mut recorder, run) = capture(recorder, step, name);
        recorder.finish_run(&run, 42, 32768, identity);
        recorder
    }

    fn capture(mut recorder: Recorder, step: usize, name: &str) -> (Recorder, sandbox::RunRecord) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        fs::write(root.join(name), name).unwrap();
        let workspace =
            nib::tools::files::Workspace::new(&root, &tmp.path().join("state"), &[]).unwrap();
        recorder.begin(step, 0);
        let recorder = Rc::new(RefCell::new(recorder));
        let run = sandbox::run_files(
            &format!(r#"(await tools.read({{path:"{name}"}})).text"#),
            Arc::new(AtomicBool::new(false)),
            &workspace,
            Path::new("."),
            None,
            Some(recorder.clone()),
            sandbox::RunAccess {
                handoff: None,
                view: None,
                fetch: None,
                mcp: None,
                search: None,
                output_directory: None,
                local_process_home: None,
                local_rust_toolchain: None,
                jobs: None,
                scope: 1,
                query: None,
            },
        )
        .unwrap();
        assert_eq!(run.record.end(), &sandbox::End::Ok);
        (Rc::into_inner(recorder).unwrap().into_inner(), run.record)
    }

    fn first(rows: &[u8]) -> Value {
        serde_json::Deserializer::from_slice(rows)
            .into_iter()
            .next()
            .unwrap()
            .unwrap()
    }

    #[test]
    fn late_completion_restores_at_main_high_water_and_merges_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        let mut log = create(&dir);
        let path = log.calls_path();
        let a = log.recording_id().unwrap();
        let b = log.recording_id().unwrap();
        let root = log.take_recorder();
        let early = root.fork();
        let late = root.fork();
        let (tx, rx) = std::sync::mpsc::channel();
        let (ready, started) = std::sync::mpsc::channel();
        let first_id = a.clone();
        let worker = std::thread::spawn(move || {
            let (mut recorder, run) = capture(late, 1, "a");
            ready.send(()).unwrap();
            rx.recv().unwrap();
            recorder.finish_run(&run, 42, 32768, &first_id);
            recorder
        });
        started.recv().unwrap();
        let second = read(early, 2, &b, "b");
        log.flush_runs(2, second.rows());
        assert!(!path.exists());
        commit(&mut log, &a, "a");
        commit(&mut log, &b, "b");
        log.flush_runs(2, second.rows());
        assert_eq!(fs::read(&path).unwrap(), second.rows());
        assert!(File::open(&path).unwrap().try_lock().is_err());
        let sid = log.id.clone();
        drop(log);

        tx.send(()).unwrap();
        let first_run = worker.join().unwrap();
        let canceled = read(root.fork(), 3, &id().unwrap(), "canceled");
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(canceled.rows()).unwrap();
        file.write_all(b"{\"step\":1").unwrap();
        drop(file);
        let (mut log, _) = Log::resume(&dir, &sid).unwrap();
        // No recording_id() between resume and flush: this append must
        // itself lock and restore Step 2, even though Step 1 arrived last.
        log.flush_runs(1, first_run.rows());
        let expected = [second.rows(), first_run.rows()].concat();
        assert_eq!(fs::read(&path).unwrap(), expected);
        for reopen in [false, true] {
            if reopen {
                drop(log);
                (log, _) = Log::resume(&dir, &sid).unwrap();
                assert!(log.recording_id().is_some());
            }
            for (name, original) in [("a", &first_run), ("b", &second)] {
                let alias = read(log.take_recorder(), 3, &a, name);
                assert_eq!(
                    first(alias.rows())["result"]["same_as"],
                    first(original.rows())["sha256"]
                );
            }
            let retry = read(log.take_recorder(), 3, &a, "canceled");
            assert!(first(retry.rows())["result"].is_string());
        }
        assert_eq!(fs::read(path).unwrap(), expected);
    }

    #[test]
    fn canceled_and_torn_groups_cannot_seed_a_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = create(tmp.path());
        let a = log.recording_id().unwrap();
        let b = log.recording_id().unwrap();
        commit(&mut log, &a, "a");
        commit(&mut log, &b, "b");
        let mut canceled = log.take_recorder();
        canceled.begin(1, 0);
        canceled.capture(0, "read", "{}", true, "aborted");
        canceled.finish(1, &sandbox::End::Cancelled, 42, 32768);
        let mut rows = std::str::from_utf8(canceled.rows()).unwrap().lines();
        let literal = rows.next().unwrap();
        let mut footer: Value = serde_json::from_str(rows.next().unwrap()).unwrap();
        footer["meta"]["rust_recording_id"] = json!(a);
        let group = format!("{literal}\n{footer}\n");
        log.flush_runs(1, group.as_bytes());
        let torn = read(log.take_recorder(), 2, &b, "b");
        let sid = log.id.clone();
        let path = log.calls_path();
        drop(log);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&torn.rows()[..torn.rows().len() - 1])
            .unwrap();
        drop(file);
        let (mut log, _) = Log::resume(tmp.path(), &sid).unwrap();
        let id = log.recording_id().unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), group);
        let mut retry = log.take_recorder();
        retry.begin(3, 0);
        retry.capture(0, "read", "{}", true, "aborted");
        assert_eq!(first(retry.rows())["result"], "aborted");
        assert!(first(read(log.take_recorder(), 3, &id, "b").rows())["result"].is_string());
    }

    #[test]
    fn rejected_batch_never_commits_a_valid_prefix_or_its_hashes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = create(tmp.path());
        let id = log.recording_id().unwrap();
        let run = read(log.take_recorder(), 1, &id, "pending");
        commit(&mut log, &id, "pending");
        let torn = [run.rows(), b"{\"step\":"].concat();
        log.flush_runs(1, &torn);
        assert!(log.recording_failed);
        assert!(fs::read(log.calls_path()).unwrap().is_empty());
        let retry = read(log.take_recorder(), 2, &id, "pending");
        assert!(first(retry.rows())["result"].is_string());
    }
}
