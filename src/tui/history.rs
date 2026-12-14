//! Read-only projection of the committed Session log. Never repair, execute,
//! or use these records to construct provider context.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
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
        let folded = header["tuning"]["delivery"] == "tool";
        let mut tasks = HashMap::new();
        let mut events = Vec::new();
        annotate(&mut messages, &header, folded);
        loop {
            if crate::session::log::read_record(&mut reader, &mut line)? == 0
                || !line.ends_with(b"\n")
            {
                break;
            }
            let Ok(record) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if record["repair"] == true || !record["source"].is_null() || !record["hook"].is_null()
            {
                continue;
            }
            if let Some(id) = record["bash"]["id"].as_str() {
                let row = tasks
                    .entry(id.to_owned())
                    .or_insert_with(|| serde_json::json!({"id":id}));
                for key in [
                    "state",
                    "command",
                    "status",
                    "elapsed_ms",
                    "exit_code",
                    "superseded_by",
                    "detached",
                ] {
                    if !record["bash"][key].is_null() {
                        row[key] = record["bash"][key].clone();
                    }
                }
                continue;
            }
            if !record["background"].is_null() {
                let event = &record["background"];
                // A start (including its execution payload) is not output.
                if event["state"] != "started" {
                    events.push((messages.len(), event.clone()));
                }
                continue;
            }
            let Some(from) = record["from"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
            else {
                continue;
            };
            if from > messages.len() {
                continue;
            }
            let Some(replacement) = record["messages"].as_array() else {
                continue;
            };
            if replacement.is_empty()
                && [
                    "diagnostic",
                    "agent_session",
                    "task_stop",
                    "sandbox_unavailable",
                    "transport_fallback",
                ]
                .iter()
                .any(|key| !record[key].is_null())
            {
                continue;
            }
            // A replacement is atomic, including all matching Run results.
            if valid(messages[..from].iter().chain(replacement)) {
                let append = from == messages.len();
                if !append {
                    events.retain(|(at, _)| *at <= from);
                }
                messages.truncate(from);
                messages.extend_from_slice(replacement);
                annotate(&mut messages[from..], &record, folded);
                if append && record["forked_from"].is_null() {
                    for delivery in record["deliveries"].as_array().into_iter().flatten() {
                        events.push((messages.len(), delivery["event"].clone()));
                    }
                }
            }
        }
        let mut messages = with_deliveries(messages, events);
        for message in &mut messages {
            if let Some(calls) = message["background_run"]["calls"].as_array() {
                let index = message["background_run"]["run_index"].as_u64().unwrap_or(0);
                let rows = bash_calls(calls, index);
                if !rows.is_null() {
                    message["bash_tasks"] = rows;
                }
            }
            if let Some(rows) = message["bash_tasks"].as_array_mut() {
                for row in rows {
                    if let Some(task) = row["id"].as_str().and_then(|id| tasks.get(id)) {
                        let failed = row["ok"] == false;
                        *row = task.clone();
                        if failed && row["status"].is_null() {
                            row["status"] = "failed".into();
                        }
                    }
                }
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

// Match within this Step, not globally: tool call IDs can recur across Turns.
fn annotate(messages: &mut [Value], record: &Value, folded: bool) {
    let mut index = 0;
    for message in messages {
        if message["role"] == "assistant" {
            index = 0;
        }
        if message["role"] != "tool" {
            continue;
        }
        if let Some(result) = record["run_results"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["tool_call_id"] == message["tool_call_id"])
        {
            for (src, dst) in [
                ("background_id", "background_id"),
                ("executed_source", "executed_source"),
                ("ok", "run_ok"),
            ] {
                if !result[src].is_null() {
                    message[dst] = result[src].clone();
                }
            }
            // The provider-facing content may include folded deliveries.
            if result["output"].is_string() {
                message["content"] = result["output"].clone();
            } else if folded
                && record["deliveries"].is_null()
                && let Some(n) = result["output_bytes"].as_u64()
                && let Some(text) = message["content"].as_str()
            {
                message["content"] =
                    text[..text.floor_char_boundary(n.min(text.len() as u64) as usize)].into();
            }
        }
        if let Some(calls) = record["calls"].as_array() {
            let rows = bash_calls(calls, index);
            if !rows.is_null() {
                message["bash_tasks"] = rows;
            }
        }
        index += 1;
    }
}

fn bash_calls(calls: &[Value], index: u64) -> Value {
    let rows: Vec<_> = calls
        .iter()
        .filter(|call| {
            call["name"] == "bash"
                && call["id"].is_string()
                && call["run_index"].as_u64().unwrap_or(0) == index
        })
        .map(|c| serde_json::json!({"id":c["id"],"ok":c["ok"],"state":"started"}))
        .collect();
    if rows.is_empty() {
        Value::Null
    } else {
        Value::Array(rows)
    }
}

// Only after applying all offsets can we insert display-only results for
// folded/wait deliveries. An inserted message and its receipt are one result.
fn with_deliveries(mut messages: Vec<Value>, events: Vec<(usize, Value)>) -> Vec<Value> {
    if events.is_empty() {
        return messages;
    }
    let mut inserted = HashMap::new();
    for (i, m) in messages.iter().enumerate() {
        if m["source"] == "background"
            && let Some(id) = m["background_id"].as_str()
        {
            inserted.insert(id.to_owned(), i);
        }
    }
    let mut seen = HashSet::new();
    let mut extra = Vec::new();
    for (at, event) in events.into_iter().rev() {
        let Some(id) = event["id"].as_str() else {
            continue;
        };
        if !matches!(event["state"].as_str(), Some("finished" | "lost"))
            || !seen.insert(id.to_owned())
        {
            continue;
        }
        let Some(kind @ ("run" | "agent" | "bash")) = event["kind"].as_str() else {
            continue;
        };
        if let Some(&i) = inserted.get(id) {
            for (src, dst) in [
                ("kind", "background_kind"),
                ("ok", "background_ok"),
                ("completion", "background_run"),
            ] {
                if messages[i][dst].is_null() && !event[src].is_null() {
                    messages[i][dst] = event[src].clone();
                }
            }
            continue;
        }
        let content = if event["state"] == "lost" {
            format!("[background {kind} {id} lost: process ended]")
        } else {
            event["result"].as_str().unwrap_or_default().to_owned()
        };
        let display = serde_json::json!({
            "role": "user", "source": "background", "background_id": id,
            "background_kind": kind, "background_ok": event["ok"],
            "background_run": event["completion"], "content": content,
        });
        extra.push((at, display));
    }
    let mut result = Vec::with_capacity(messages.len() + extra.len());
    let mut iter = messages.into_iter();
    let mut pos = 0;
    for (at, m) in extra.into_iter().rev() {
        result.extend(iter.by_ref().take(at - pos));
        result.push(m);
        pos = at;
    }
    result.extend(iter);
    result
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
    fn delivery_offsets_survive_only_committed_history() {
        let data = concat!(
            r#"{"messages":[{"role":"system","content":"s"}],"tuning":{"delivery":"tool"}}"#,
            "\n",
            r#"{"from":1,"messages":[{"role":"assistant","tool_calls":[{"id":"x","function":{"name":"run","arguments":"{}"}}]},{"role":"tool","tool_call_id":"x","content":"中文 folded"}],"run_results":[{"tool_call_id":"x","output_bytes":6}]}"#,
            "\n",
            r#"{"from":3,"messages":[{"role":"user","content":"old"}],"deliveries":[{"via":"fold","event":{"kind":"agent","id":"a1","state":"finished","result":"removed"}}]}"#,
            "\n",
            r#"{"from":3,"messages":[{"role":"user","content":"new"}]}"#,
            "\n",
            r#"{"from":4,"messages":[],"deliveries":[{"via":"wait","event":{"kind":"run","id":"r1","state":"finished","completion":{"output":"own"}}}]}"#,
            "\n",
            r#"{"from":4,"messages":[{"role":"assistant","content":"answer"}]}"#,
            "\n",
            r#"{"background":{"kind":"run","id":"r1","state":"lost"}}"#
        );
        let h = History::read(data.as_bytes()).unwrap();
        assert_eq!(h.prompts().collect::<Vec<_>>(), ["new"]);
        assert_eq!(h.messages.len(), 6);
        assert_eq!(h.messages[2]["content"], "中文");
        assert_eq!(h.messages[4]["background_run"]["output"], "own");
        assert_eq!(h.messages[5]["content"], "answer");
    }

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
