//! Read-only projection of the committed Session log. Never repair, execute,
//! or use these records to construct provider context.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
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

    pub(super) fn read(mut reader: impl BufRead) -> Result<Self> {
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
        let mut step = 0;
        annotate(&mut messages, &header, folded, &mut step, &mut events);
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
                    events.push(Event {
                        at: messages.len(),
                        lifecycle: true,
                        event: event.clone(),
                    });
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
            let replacement = match record.get("messages") {
                Some(Value::Array(rows)) => rows.as_slice(),
                None => &[],
                _ => continue,
            };
            if from == 0 && !record["model_ms"].is_null() {
                continue;
            }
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
                    events.retain(|e| e.at <= from);
                }
                messages.truncate(from);
                messages.extend_from_slice(replacement);
                // Snapshots change visible offsets, not the Session Step counter.
                if append && record["forked_from"].is_null() {
                    annotate(
                        &mut messages[from..],
                        &record,
                        folded,
                        &mut step,
                        &mut events,
                    );
                } else {
                    for m in &mut messages[from..] {
                        if m["source"] == "background" {
                            m["_unbound"] = true.into();
                        }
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
        bind_runs(&mut messages);
        Ok(Self { messages })
    }

    pub(super) fn prompts(&self) -> impl Iterator<Item = &str> {
        self.messages
            .iter()
            .filter(|m| ordinary_user(m))
            .filter_map(|m| m["content"].as_str())
    }
}

struct Event {
    at: usize,
    lifecycle: bool,
    event: Value,
}

// Match within this Step, not globally: tool call IDs can recur across Turns.
fn annotate(
    messages: &mut [Value],
    record: &Value,
    folded: bool,
    step: &mut u64,
    events: &mut Vec<Event>,
) {
    if !record["forked_from"].is_null() {
        return;
    }
    let end = record["from"].as_u64().unwrap_or(0) as usize + messages.len();
    let mut index = 0;
    for message in messages.iter_mut() {
        if message["role"] == "assistant" {
            *step += 1;
            index = 0;
        }
        if message["source"] == "background" && !record["deliveries"].is_null() {
            // Modern receipts, not the embedded legacy payload, own completion metadata.
            message["background_run"] = Value::Null;
            message["_unbound"] = true.into();
        }
        if message["role"] != "tool" {
            continue;
        }
        message["_step"] = (*step).into();
        message["_run"] = index.into();
        if let Some(result) = record["run_results"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["tool_call_id"] == message["tool_call_id"])
        {
            message["_foreground"] = result["background_id"].is_null().into();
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
                && record.get("deliveries").is_none()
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
    for d in record["deliveries"].as_array().into_iter().flatten() {
        let event = &d["event"];
        if d["via"] == "insert"
            && let Some(message) = messages
                .iter_mut()
                .find(|m| m["_unbound"] == true && m["background_id"] == event["id"])
        {
            message["_unbound"] = false.into();
            if event["state"] == "finished" {
                message["background_run"] = event["completion"].clone();
            }
            for (src, dst) in [("kind", "background_kind"), ("ok", "background_ok")] {
                if !event[src].is_null() {
                    message[dst] = event[src].clone();
                }
            }
        } else {
            events.push(Event {
                at: end,
                lifecycle: false,
                event: event.clone(),
            });
        }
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
fn with_deliveries(messages: Vec<Value>, events: Vec<Event>) -> Vec<Value> {
    // An unkeyed lifecycle row and its delivery describe one occurrence.
    // Count occurrences, not distinct IDs: tasks can reuse an ID.
    let mut delivered = HashMap::new();
    for m in &messages {
        if m["source"] == "background"
            && m["_unbound"] != true
            && m["background_run"]["step"].is_null()
            && let Some(id) = m["background_id"].as_str()
        {
            *delivered.entry(id).or_insert(0usize) += 1;
        }
    }
    for Event {
        lifecycle, event, ..
    } in &events
    {
        if !lifecycle
            && event["completion"]["step"].is_null()
            && let Some(id) = event["id"].as_str()
        {
            *delivered.entry(id).or_default() += 1;
        }
    }
    let mut extra = Vec::new();
    for Event {
        at,
        lifecycle,
        event,
    } in &events
    {
        let Some(id) = event["id"].as_str() else {
            continue;
        };
        let Some(kind @ ("run" | "agent" | "bash")) = event["kind"].as_str() else {
            continue;
        };
        let lost = event["state"] == "lost";
        if !lost
            && event["state"] != "finished"
            && !(event["state"].is_null() && event["completion"].is_object())
        {
            continue;
        }
        // A bare repair marker carries no Run output. Lost records must
        // never apply a stale completion payload to another registration.
        if kind == "run"
            && ((lost && event["completion"].is_object())
                || (!lost
                    && *lifecycle
                    && event["completion"].is_null()
                    && event["result"].is_null()))
        {
            continue;
        }
        if *lifecycle
            && event["completion"]["step"].is_null()
            && let Some(count) = delivered.get_mut(id)
            && *count > 0
        {
            *count -= 1;
            continue;
        }
        let content = if lost {
            format!("[background {kind} {id} lost: process ended]")
        } else {
            event["result"].as_str().unwrap_or_default().to_owned()
        };
        let display = serde_json::json!({
            "role": "user", "source": "background", "background_id": id,
            "background_kind": kind, "background_ok": event["ok"],
            "background_run": if lost { &Value::Null } else { &event["completion"] }, "content": content,
        });
        extra.push((*at, display));
    }
    let mut result = Vec::with_capacity(messages.len() + extra.len());
    let mut iter = messages.into_iter();
    let mut pos = 0;
    for (at, m) in extra {
        result.extend(iter.by_ref().take(at - pos));
        result.push(m);
        pos = at;
    }
    result.extend(iter);
    result
}

fn bind_runs(messages: &mut Vec<Value>) {
    // A background Run finishes in its original block, even when the
    // completion arrives several Steps later. Other tasks fold separately.
    let mut origins = HashMap::new();
    let mut pending = HashMap::<_, VecDeque<usize>>::new();
    let mut completions = HashMap::new();
    let mut hidden = Vec::new();
    let mut standalone = HashMap::new();
    for (i, m) in messages.iter().enumerate() {
        let id = m["background_id"].as_str();
        if m["role"] == "tool" {
            if let (Some(step), Some(run)) = (m["_step"].as_u64(), m["_run"].as_u64()) {
                origins.insert((step, run), i);
            }
            if let Some(id) = id
                && m["_foreground"] != true
            {
                pending.entry(id).or_default().push_back(i);
            }
            continue;
        }
        let c = &m["background_run"];
        if m["source"] != "background"
            || m["_unbound"] == true
            || !(m["background_kind"] == "run" || (m["background_kind"].is_null() && c.is_object()))
        {
            continue;
        }
        // Keyed receipts update their original Run, even after another
        // registration with the same ID. Never fall back on a key miss.
        let origin = if let (Some(step), Some(run)) = (c["step"].as_u64(), c["run_index"].as_u64())
        {
            let Some(&origin) = origins.get(&(step, run)) else {
                if let Some(previous) = standalone.insert((step, run, id), i) {
                    hidden.push(previous);
                }
                continue;
            };
            let tool = &messages[origin];
            if tool["_foreground"] == true
                || matches!((tool["background_id"].as_str(), id), (Some(want), Some(actual)) if want != actual)
            {
                hidden.push(i);
                continue;
            }
            Some(origin)
        } else {
            id.and_then(|id| pending.get_mut(id)).and_then(|queue| {
                while queue
                    .front()
                    .is_some_and(|index| completions.contains_key(index))
                {
                    queue.pop_front();
                }
                queue.pop_front()
            })
        };
        if let Some(origin) = origin {
            completions.insert(origin, i);
            hidden.push(i);
        }
    }

    for (origin, i) in completions {
        let completion = messages[i].take();
        messages[origin]["_completion"] = completion;
    }
    for i in hidden {
        messages[i] = Value::Null;
    }
    messages.retain(|m| !m.is_null());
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
