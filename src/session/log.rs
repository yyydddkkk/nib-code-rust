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
    collections::HashMap,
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
    committed_recorder: Option<sandbox::record::Recorder>,
    // Rebuilt only from appended, native Run results, never copied snapshots.
    recording_ids: HashMap<(u64, u64), String>,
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
            committed_recorder: None,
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
                if steps == 1
                    && let Some(results) = record["run_results"].as_array()
                {
                    for (run, result) in results.iter().enumerate() {
                        if let Some(id) = result["rust_recording_id"]
                            .as_str()
                            .filter(|id| valid_id(id))
                        {
                            recording_ids.insert((ordinal as u64, run as u64), id.to_owned());
                        }
                    }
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
            committed_recorder: None,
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
        if self.calls.is_none() && !self.recording_ids.is_empty() {
            match self.restore_calls(self.ordinal + 1) {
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

    // Move, rather than share, the alias index. Abandoning a Step drops its
    // speculative hashes; the next Step can safely restart with literal results.
    pub fn take_recorder(&mut self) -> sandbox::record::Recorder {
        self.committed_recorder
            .take()
            .unwrap_or_else(|| sandbox::record::Recorder::new(true))
    }

    // Called after the main Step has committed. Recording failure is nonfatal.
    pub fn record_runs(
        &mut self,
        step: usize,
        rows: &[u8],
        recorder: Option<sandbox::record::Recorder>,
    ) {
        if rows.is_empty() || self.recording_failed {
            return;
        }
        if self.append_calls(step, rows).is_err() {
            self.disable_recording();
        } else {
            self.committed_recorder = recorder.map(sandbox::record::Recorder::into_next_step);
        }
    }

    fn append_calls(&mut self, step: usize, rows: &[u8]) -> Result<()> {
        if self.calls.is_none() {
            self.calls = Some(self.restore_calls(step)?);
        }
        let file = self.calls.as_mut().unwrap();
        let offset = file.seek(SeekFrom::End(0))?;
        ensure!(
            offset.saturating_add(rows.len() as u64) <= RECORD_LIMIT as u64,
            "recording exceeds replay limit"
        );
        if let Err(error) = file.write_all(rows).and_then(|_| file.sync_data()) {
            let _ = file.set_len(offset);
            return Err(error.into());
        }
        Ok(())
    }

    fn restore_calls(&mut self, step: usize) -> Result<File> {
        let ids = std::mem::take(&mut self.recording_ids);
        let path = self.directory.join(format!("{}.calls.jsonl", self.id));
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
        // Stage only verified literal results until their matching footer.
        let mut pending = HashMap::<_, Vec<[u8; 32]>>::new();
        let mut restored = sandbox::record::Recorder::new(true);
        // Completion order need not be Step order. Compact complete lines in
        // the bounded read buffer; leave the original intact during validation.
        let mut offset = 0;
        let mut retained = 0;
        let mut moved = false;
        while let Some(len) = memchr::memchr(b'\n', &bytes[offset..]) {
            let start = offset;
            offset += len + 1;
            let line = &bytes[start..offset];
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let row: Value = serde_json::from_slice(line)?;
            let n = row["step"].as_u64().context("missing recorded Step")?;
            ensure!(n > 0, "invalid recorded Step");
            if n >= step as u64 {
                continue;
            }
            if start != retained {
                bytes.copy_within(start..offset, retained);
                moved = true;
            }
            retained += offset - start;
            let Some(run) = row["run"].as_u64() else {
                continue;
            };
            let key = (n, run);
            let Some(expected) = ids.get(&key) else {
                continue;
            };
            if let Some(meta) = row.get("meta") {
                if let Some(hashes) = pending.remove(&key)
                    && meta["rust_recording_id"].as_str() == Some(expected.as_str())
                    && meta["incomplete"] == false
                {
                    restored.restore_hashes(hashes);
                }
            } else if row["ok"] == true
                && row["truncated"] == false
                && let Some(text) = row["result"].as_str()
            {
                use sha2::{Digest, Sha256};
                let hash = Sha256::digest(text.as_bytes());
                if row["sha256"] == format!("{hash:x}") {
                    pending.entry(key).or_default().push(hash.into());
                }
            }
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
        self.committed_recorder = Some(restored);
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
        self.journal.0.lock().unwrap().append(record)?;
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
