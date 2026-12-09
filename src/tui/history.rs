//! Read-only projection of the committed Session log. Never repair, execute,
//! or use these records to construct provider context.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

#[derive(Default)]
pub struct History {
    pub(super) messages: Vec<Value>,
}

impl History {
    /// The Session owner has already opened/locked the log.
    pub fn load(path: &Path) -> Result<Self> {
        Self::read(BufReader::new(File::open(path)?))
    }

    fn read(mut reader: impl BufRead) -> Result<Self> {
        let mut line = Vec::new();
        crate::session::log::read_record(&mut reader, &mut line)?;
        ensure!(line.ends_with(b"\n"), "incomplete Session header");
        let header: Value = serde_json::from_slice(&line)?;
        let initial = header["messages"]
            .as_array()
            .context("missing Session messages")?;
        ensure!(
            (header["from"].is_null() || header["from"] == 0) && valid(initial),
            "invalid Session header"
        );
        let mut messages = initial.clone();
        loop {
            if crate::session::log::read_record(&mut reader, &mut line)? == 0
                || !line.ends_with(b"\n")
            {
                break;
            }
            let Ok(record) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let Some(from) = record["from"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
            else {
                continue;
            };
            if from == 0 || from > messages.len() || record["repair"] == true {
                continue;
            }
            let Some(replacement) = record["messages"].as_array() else {
                continue;
            };
            if replacement.is_empty()
                && [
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
            {
                continue;
            }
            // A replacement is atomic, including all matching Run results.
            if valid(messages[..from].iter().chain(replacement)) {
                messages.truncate(from);
                messages.extend_from_slice(replacement);
            }
        }
        Ok(Self { messages })
    }

    pub(super) fn prompts(&self) -> impl Iterator<Item = &str> {
        self.messages
            .iter()
            .filter(|m| ordinary_user(m))
            .filter_map(|m| m["content"].as_str())
    }
}

pub(super) fn ordinary_user(message: &Value) -> bool {
    message["role"] == "user"
        && message["source"] != "undo"
        && message["source"] != "background"
        && !message["content"]
            .as_str()
            .is_some_and(|s| s.starts_with("Earlier session summary:\n"))
}

// Mirror the committed message boundary of Session log replay, retaining
// optional presentation metadata which the provider Message type discards.
fn valid<'a>(messages: impl IntoIterator<Item = &'a Value>) -> bool {
    let mut messages = messages.into_iter();
    if messages
        .next()
        .is_none_or(|m| m["role"] != "system" || !m["content"].is_string())
    {
        return false;
    }
    while let Some(m) = messages.next() {
        match m["role"].as_str() {
            Some("user") if m["content"].is_string() => {}
            Some("assistant") if m["content"].is_string() || m["content"].is_null() => {
                if m["tool_calls"].is_null() {
                    continue;
                }
                let Some(calls) = m["tool_calls"].as_array() else {
                    return false;
                };
                for call in calls {
                    let Some(id) = call["id"].as_str() else {
                        return false;
                    };
                    if !call["function"]["name"].is_string()
                        || !call["function"]["arguments"].is_string()
                        || messages.next().is_none_or(|r| {
                            r["role"] != "tool"
                                || r["tool_call_id"] != id
                                || !r["content"].is_string()
                        })
                    {
                        return false;
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_committed_replacement_history_is_projected() {
        let data = concat!(
            "{\"from\":0,\"messages\":[{\"role\":\"system\",\"content\":\"hidden\"}]}\n",
            "{\"from\":1,\"messages\":[{\"role\":\"user\",\"content\":\"old\"},{\"role\":\"assistant\",\"content\":\"answer\"}]}\n",
            "{\"from\":1,\"messages\":[{\"role\":\"user\",\"content\":\"Earlier session summary:\\nold\"},{\"role\":\"user\",\"content\":\"new\"}]}\n",
            "{\"from\":3,\"messages\":[{\"role\":\"assistant\",\"tool_calls\":[{\"id\":\"x\",\"function\":{\"name\":\"run\",\"arguments\":\"{}\"}}]}]}\n",
            "{\"from\":3,\"messages\":[{\"role\":\"user\",\"content\":\"uncommitted\"}]}"
        );
        let h = History::read(data.as_bytes()).unwrap();
        assert_eq!(h.prompts().collect::<Vec<_>>(), ["new"]);
        assert_eq!(h.messages.len(), 3);
    }
}
