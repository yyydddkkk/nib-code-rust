//! Main Session JSONL. A complete newline-terminated record is the commit unit.
use super::context;
use crate::provider::Message;
use anyhow::{Context, Result, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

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

pub struct Log {
    file: File,
    pub id: String,
    pub directory: PathBuf,
    pub header: Value,
    pub ordinal: usize,
    pub context_tokens: u64,
    poisoned: bool,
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
        if obj.get("continuation").is_some_and(|c| {
            c["protocol"] == "chat_completions" && c["items"].as_array().is_some_and(Vec::is_empty)
        }) {
            obj.remove("continuation");
        }
        if let Some(reasoning) = obj.remove("reasoning_content") {
            obj.insert(
                "reasoning".into(),
                json!({"provider":"chat_completions", "model":model, "data":reasoning}),
            );
        }
    }
    Ok(result)
}

fn decode_messages(value: &Value, model: &str) -> Result<Vec<Message>> {
    let mut messages = value.as_array().context("missing messages")?.clone();
    for msg in &mut messages {
        let obj = msg.as_object_mut().context("invalid message")?;
        if let Some(reasoning) = obj.remove("reasoning")
            && reasoning["provider"] == "chat_completions"
            && (reasoning["model"].is_null() || reasoning["model"] == model)
            && let Some(data) = reasoning["data"].as_str()
        {
            obj.insert("reasoning_content".into(), json!(data));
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
    Ok(serde_json::from_value(json!(messages))?)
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
        let mut log = Self {
            file,
            id,
            directory: directory.into(),
            header: header.clone(),
            ordinal: 0,
            context_tokens: context::estimate(messages),
            poisoned: false,
        };
        log.append(header)?;
        Ok(log)
    }

    pub fn resume(directory: &Path, id: &str) -> Result<(Self, Vec<Message>)> {
        ensure!(valid_id(id), "invalid Session ID");
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(directory.join(format!("{id}.jsonl")))?;
        file.try_lock()
            .with_context(|| format!("Session {id} is locked"))?;
        let mut reader = BufReader::new(&file);
        let mut line = Vec::new();
        reader.read_until(b'\n', &mut line)?;
        ensure!(line.ends_with(b"\n"), "incomplete Session header");
        let header: Value = serde_json::from_slice(&line)?;
        ensure!(header["from"] == 0, "invalid Session header");
        let model = header["model"].as_str().context("missing Session model")?;
        let mut history = decode_messages(&header["messages"], model)?;
        ensure!(valid_history(&history), "invalid Session header history");
        let mut ordinal = 0;
        let mut context_tokens = header["context_tokens"]
            .as_u64()
            .unwrap_or_else(|| context::estimate(&history));
        let mut partial = false;
        let mut damaged = false;
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if !line.ends_with(b"\n") {
                partial = true;
                damaged = true;
                break;
            }
            let Ok(record) = serde_json::from_slice::<Value>(&line) else {
                damaged = true;
                continue;
            };
            if record["repair"] == true {
                damaged = false;
                continue;
            }
            if [
                "source",
                "diagnostic",
                "agent_session",
                "bash",
                "task_stop",
                "background",
                "sandbox_unavailable",
                "transport_fallback",
                "hook",
            ]
            .iter()
            .any(|key| !record[key].is_null())
                && record["messages"].as_array().is_none_or(Vec::is_empty)
            {
                continue;
            }
            let Some(from) = record["from"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
            else {
                continue;
            };
            if from == 0 || from > history.len() {
                damaged = true;
                continue;
            }
            let Ok(replacement) = decode_messages(&record["messages"], model) else {
                damaged = true;
                continue;
            };
            let mut next = history[..from].to_vec();
            next.extend(replacement);
            if !valid_history(&next) {
                damaged = true;
                continue;
            }
            if from == history.len() {
                ordinal += next[from..].iter().filter(|m| matches!(m, Message::Assistant { content, .. }
                    if !content.as_deref().is_some_and(|text| text.ends_with("[interrupted by user]") || text.ends_with("[interrupted: process terminated]")))).count();
            }
            context_tokens = record["context_tokens"]
                .as_u64()
                .unwrap_or_else(|| context::estimate(&next));
            history = next;
        }
        let mut log = Self {
            file,
            id: id.into(),
            directory: directory.into(),
            header,
            ordinal,
            context_tokens,
            poisoned: false,
        };
        if partial {
            // Never turn a valid but unterminated JSON object into a commit.
            log.file.write_all(b"!\n")?;
        }
        if damaged {
            log.append(json!({"repair":true}))?;
        }
        Ok((log, history))
    }

    pub fn latest(directory: &Path, cwd: &Path) -> Result<String> {
        let mut latest = None;
        for entry in fs::read_dir(directory).context("No Session for this directory")? {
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
            let mut header = String::new();
            let file = File::open(&path)?;
            BufReader::new(file).read_line(&mut header)?;
            if !header.ends_with('\n') {
                continue;
            }
            let Ok(header) = serde_json::from_str::<Value>(&header) else {
                continue;
            };
            if header["cwd"].as_str() != cwd.to_str() || !header["parent_session_id"].is_null() {
                continue;
            }
            let modified = entry.metadata()?.modified()?;
            if latest.as_ref().is_none_or(|(t, _)| modified > *t) {
                latest = Some((modified, id.to_owned()));
            }
        }
        latest
            .map(|(_, id)| id)
            .context("No Session for this directory")
    }

    pub fn append(&mut self, mut record: Value) -> Result<()> {
        ensure!(!self.poisoned, "Session log needs recovery");
        record["at"] = json!(now_ms());
        let object = record.as_object_mut().context("invalid Session record")?;
        object.entry("from").or_insert(json!(0));
        object.entry("messages").or_insert(json!([]));
        let mut bytes = serde_json::to_vec(&record)?;
        bytes.push(b'\n');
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
        if let Some(tokens) = record["context_tokens"].as_u64() {
            self.context_tokens = tokens;
        }
        Ok(())
    }
}
