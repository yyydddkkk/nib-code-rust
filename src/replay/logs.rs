use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Key(pub usize, pub usize);
impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.0, self.1)
    }
}

pub(super) struct Run {
    pub code: String,
    pub expected: Option<String>,
    pub completion_ok: Option<bool>,
    pub summary: Option<String>,
    pub hook_payload: Option<String>,
    pub source_reference: bool,
    pub remaining_steps: Option<u64>,
    pub recording_id: Option<String>,
    pub full_output: Option<String>,
    origin: Origin,
}

// Old logs can carry a keyed background_run without a RunResult. An explicit
// foreground result, however, owns its output even when it carries Inbox text.
enum Origin {
    Legacy,
    Foreground,
    Background(String),
}

fn string(v: &Value, k: &str) -> Option<String> {
    v[k].as_str().map(str::to_owned)
}
fn identity(v: &Value, k: &str) -> Result<Option<String>> {
    if v[k].is_null() {
        return Ok(None);
    }
    Ok(Some(
        string(v, k)
            .filter(|id| !id.is_empty())
            .context("InvalidReplayLog: invalid identity")?,
    ))
}
fn nat(v: &Value) -> Result<usize> {
    Ok(v.as_u64().context("InvalidReplayLog")?.try_into()?)
}
fn rows(data: &str) -> impl Iterator<Item = Result<Value>> + '_ {
    // Ignore an unterminated tail, which is not a committed JSONL row.
    data.split_inclusive('\n')
        .filter(|s| s.ends_with('\n') && !s.trim().is_empty())
        .map(|s| Ok(serde_json::from_str(s)?))
}

fn completion(runs: &mut BTreeMap<Key, Run>, id: Option<&str>, c: &Value) -> Result<()> {
    if c.is_null() {
        return Ok(());
    }
    let key = Key(nat(&c["step"])?, nat(&c["run_index"])?);
    let Some(run) = runs.get_mut(&key) else {
        return Ok(());
    };
    // IDs can be reused. Keep the registration on the original key even
    // after a completion: a subsequent receipt updates that Run, never the
    // next registration with the same ID.
    match &run.origin {
        Origin::Foreground => return Ok(()),
        Origin::Background(want) if id != Some(want.as_str()) => return Ok(()),
        _ => {}
    }
    if let Some(actual) = identity(c, "rust_recording_id")?
        && run.recording_id.as_ref() != Some(&actual)
    {
        return Ok(());
    }
    run.completion_ok = c["ok"].as_bool();
    run.full_output = string(c, "full_output");
    run.hook_payload = string(c, "hook_payload");
    run.expected = Some(string(c, "output").context("InvalidReplayLog")?);
    run.summary = string(c, "completion_summary");
    run.remaining_steps = None;
    if let Some(reference) = c["source_reference"].as_bool() {
        run.source_reference = reference;
    }
    Ok(())
}

pub(super) fn load_main(data: &str) -> Result<BTreeMap<Key, Run>> {
    let mut runs = BTreeMap::<Key, Run>::new();
    let mut sources = HashMap::<Key, (String, bool)>::new();
    let (mut len, mut step, mut records) = (0usize, 0usize, 0usize);
    let mut torn = false;
    let mut folded = false;
    for row in rows(data) {
        let row = match row {
            Ok(row) => row,
            Err(_) => {
                torn = true;
                continue;
            }
        };
        ensure!(row.is_object(), "InvalidReplayLog");
        if !row["source"].is_null() {
            let s = &row["source"];
            let key = Key(nat(&s["step"])?, nat(&s["run"])?);
            let code = string(s, "code").context("InvalidReplayLog")?;
            let failed = s["failed"].as_bool().context("InvalidReplayLog")?;
            sources.insert(key, (code, failed));
            if let Some(run) = runs.get_mut(&key) {
                run.source_reference = failed;
            }
            continue;
        }
        if row["repair"] == true {
            torn = false;
            continue;
        }
        ensure!(!torn, "InvalidReplayLog");
        if !row["background"].is_null() {
            let event = &row["background"];
            if (event["kind"].is_null() || event["kind"] == "run")
                && (event["state"].is_null() || event["state"] == "finished")
            {
                completion(&mut runs, event["id"].as_str(), &event["completion"])?;
            }
            continue;
        }
        if [
            "diagnostic",
            "agent_session",
            "bash",
            "task_stop",
            "sandbox_unavailable",
            "hook",
        ]
        .iter()
        .any(|k| !row[*k].is_null())
        {
            continue;
        }
        let empty = vec![];
        let messages = if row["messages"].is_null() {
            &empty
        } else {
            row["messages"].as_array().context("InvalidReplayLog")?
        };
        if messages.is_empty() && row["transport_fallback"].is_string() {
            continue;
        }
        let from = if row["from"].is_null() {
            0
        } else {
            nat(&row["from"])?
        };
        ensure!(from <= len, "InvalidReplayLog");
        if records == 0 {
            folded = row["tuning"]["delivery"] == "tool";
        }
        records += 1;
        let appended = from == len;
        len = from
            .checked_add(messages.len())
            .context("InvalidReplayLog")?;
        if !appended || !row["forked_from"].is_null() {
            continue;
        }
        // Tool call IDs are local to their assistant message. Consume each
        // result once even when multiple Steps were appended in one record.
        let mut results = HashMap::<&str, Vec<&Value>>::new();
        if let Some(items) = row["run_results"].as_array() {
            for result in items.iter().rev() {
                if let Some(id) = result["tool_call_id"].as_str() {
                    results.entry(id).or_default().push(result);
                }
            }
        }
        for (m, msg) in messages.iter().enumerate() {
            if row["deliveries"].is_null()
                && (msg["background_kind"].is_null() || msg["background_kind"] == "run")
            {
                completion(
                    &mut runs,
                    msg["background_id"].as_str(),
                    &msg["background_run"],
                )?;
            }
            if msg["role"] != "assistant" {
                continue;
            }
            step += 1;
            let Some(calls) = msg["tool_calls"].as_array() else {
                continue;
            };
            for (index, call) in calls.iter().enumerate() {
                let key = Key(step, index);
                let f = &call["function"];
                let Some(name @ ("run" | "rerun")) = f["name"].as_str() else {
                    continue;
                };
                let Some(args) = f["arguments"]
                    .as_str()
                    .and_then(|a| serde_json::from_str::<Value>(a).ok())
                else {
                    continue;
                };
                let source = sources.get(&key);
                let code = if name == "rerun" {
                    source.map(|s| s.0.clone())
                } else {
                    string(&args, "code")
                };
                let Some(code) = code else {
                    continue;
                };
                let id = call["id"].as_str().context("InvalidReplayLog")?;
                let mut expected = messages[m + 1..]
                    .iter()
                    .take_while(|r| r["role"] != "assistant")
                    .find(|r| r["role"] == "tool" && r["tool_call_id"] == id)
                    .and_then(|r| string(r, "content"));
                let mut run = Run {
                    code,
                    expected: None,
                    completion_ok: None,
                    summary: None,
                    hook_payload: None,
                    source_reference: source.is_some_and(|s| s.1),
                    remaining_steps: None,
                    recording_id: None,
                    full_output: None,
                    origin: Origin::Legacy,
                };
                if let Some(result) = results.get_mut(id).and_then(Vec::pop) {
                    run.summary = string(result, "completion_summary");
                    run.hook_payload = string(result, "hook_payload");
                    run.remaining_steps = result["remaining_steps"].as_u64();
                    run.recording_id = identity(result, "rust_recording_id")?;
                    run.full_output = string(result, "full_output");
                    run.origin = Origin::Foreground;
                    if let Some(id) = identity(result, "background_id")? {
                        run.origin = Origin::Background(id);
                        expected = None;
                    } else if let Some(own) = string(result, "output") {
                        expected = Some(own);
                    } else if folded
                        && row.get("deliveries").is_none()
                        && let (Some(text), Some(n)) =
                            (&mut expected, result["output_bytes"].as_u64())
                    {
                        text.truncate(text.floor_char_boundary(n.min(text.len() as u64) as usize));
                    }
                }
                run.expected = expected;
                runs.insert(key, run);
            }
        }
        if !row["deliveries"].is_null() {
            let deliveries = row["deliveries"].as_array().context("InvalidReplayLog")?;
            for d in deliveries {
                let event = &d["event"];
                if event["state"] == "finished" && event["kind"] == "run" {
                    let id = event["id"].as_str().context("InvalidReplayLog")?;
                    completion(&mut runs, Some(id), &event["completion"])?;
                }
            }
        }
    }
    ensure!(records != 0, "InvalidReplayLog");
    Ok(runs)
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Entry {
    pub index: usize,
    pub seq: usize,
    pub name: String,
    pub args: Value,
    pub ok: bool,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub truncated: bool,
}
#[derive(Deserialize)]
pub(super) struct PureRecording {
    pub id: String,
    pub result: crate::sandbox::PureResult,
}

pub(super) struct Recording {
    pub key: Key,
    pub start: i64,
    pub end: Option<String>,
    pub budget: usize,
    pub policy: u64,
    pub incomplete: bool,
    pub entries: Vec<Entry>,
    pub pure: Option<PureRecording>,
    pub recording_id: Option<String>,
    pub process_tools: bool,
    pub background_tools: bool,
    pub llm_tools: bool,
    pub view_tools: bool,
    pub fetch_tools: bool,
    pub mcp_tools: bool,
    pub search_tools: bool,
}
pub(super) fn load_calls(data: &str, runs: &BTreeMap<Key, Run>) -> Result<Vec<Recording>> {
    let mut records = Vec::<Recording>::new();
    let mut by_key = HashMap::new();
    let mut literals = Vec::new();
    let mut aliases = Vec::new();
    for row in rows(data) {
        let row = row?;
        let key = Key(nat(&row["step"])?, nat(&row["run"])?);
        ensure!(
            key.0 > 0 && row.get("type").is_none() && row.get("same_as").is_none(),
            "InvalidReplayLog"
        );
        let i = *by_key.entry(key).or_insert_with(|| {
            records.push(Recording {
                key,
                start: 0,
                end: None,
                budget: 16384,
                policy: 0,
                incomplete: false,
                entries: vec![],
                pure: None,
                recording_id: None,
                process_tools: false,
                background_tools: false,
                llm_tools: false,
                view_tools: false,
                fetch_tools: false,
                mcp_tools: false,
                search_tools: false,
            });
            records.len() - 1
        });
        let r = &mut records[i];
        ensure!(r.end.is_none(), "InvalidReplayLog: row after metadata");
        if let Some(meta) = row.get("meta") {
            r.start = meta["start_ms_epoch"]
                .as_i64()
                .context("InvalidReplayLog")?;
            let end = meta["end"].as_str().context("InvalidReplayLog")?;
            ensure!(
                matches!(end, "ok" | "error" | "timeout" | "cancelled"),
                "InvalidReplayLog"
            );
            r.end = Some(end.into());
            r.recording_id = identity(meta, "rust_recording_id")?;
            r.process_tools = meta["rust_process_tools"] == true;
            r.background_tools = meta["rust_background_tools"] == true;
            r.llm_tools = meta["rust_llm_tools"] == true;
            r.view_tools = meta["rust_view_tools"] == true;
            r.fetch_tools = meta["rust_fetch_tools"] == true;
            r.mcp_tools = meta["rust_mcp_tools"] == true;
            r.search_tools = meta["rust_search_tools"] == true;
            r.incomplete |= matches!(end, "timeout" | "cancelled");
            if let Some(v) = meta.get("incomplete") {
                r.incomplete |= v.as_bool().context("InvalidReplayLog")?;
            }
            if let Some(v) = meta.get("run_output_bytes") {
                r.budget = nat(v)?;
                ensure!((16384..=16777216).contains(&r.budget), "InvalidReplayLog");
            }
            if let Some(v) = meta.get("output_policy") {
                r.policy = v.as_u64().context("InvalidReplayLog")?;
                ensure!(r.policy <= 3, "InvalidReplayLog");
            }
            if let Some(pure) = meta.get("rust_pure") {
                ensure!(
                    r.entries.is_empty() && matches!(r.policy, 0 | 2 | 3),
                    "InvalidReplayLog: invalid pure recording"
                );
                let pure: PureRecording = serde_json::from_value(pure.clone())?;
                ensure!(
                    !pure.id.is_empty() && r.recording_id.as_ref().is_none_or(|id| *id == pure.id),
                    "InvalidReplayLog: inconsistent recording ID"
                );
                r.incomplete |= pure.result.console.len() != pure.result.console_bytes
                    || pure.result.source_bytes > super::MAX_SCRIPT;
                r.pure = Some(pure);
            }
            continue;
        }
        ensure!(row.get("args").is_some(), "InvalidReplayLog");
        let mut e: Entry = serde_json::from_value(row.clone())?;
        if e.ok {
            let position = (i, r.entries.len());
            if let Some(hash) = e.result.get("same_as").and_then(Value::as_str) {
                aliases.push((position, hash.to_owned(), literals.len()));
            } else if e.result.is_null() {
                // Missing data must reject, unlike a recorded JSON "null".
                r.incomplete = true;
            } else {
                let text = e.result.as_str().context("InvalidReplayLog")?;
                ensure!(
                    text.len() <= 1024 * 1024,
                    "replay result exceeds record byte limit"
                );
                if let Some(hash) = row["sha256"].as_str().filter(|h| !h.is_empty()) {
                    literals.push((hash.to_owned(), position));
                }
            }
        } else {
            ensure!(row.get("result").is_none(), "InvalidReplayLog");
            if e.error.is_none() {
                e.truncated = true;
            }
        }
        r.incomplete |= e.truncated;
        r.entries.push(e);
    }
    for r in &mut records {
        let mut indices = HashSet::new();
        let mut seq = HashSet::new();
        for e in &r.entries {
            ensure!(
                indices.insert(e.index) && seq.insert(e.seq),
                "InvalidReplayLog: duplicate call"
            );
        }
        r.incomplete |= r.end.is_none()
            || (0..r.entries.len()).any(|i| !indices.contains(&i) || !seq.contains(&i));
    }
    // Native groups can reach disk in either order. Only a verified literal
    // from a committed group may supply another Run's virtual tool result.
    let mut verified = HashMap::new();
    if !aliases.is_empty() {
        use sha2::{Digest, Sha256};
        for (hash, (i, j)) in &literals {
            let source = &records[*i];
            if !source.incomplete
                && source.recording_id.is_some()
                && runs
                    .get(&source.key)
                    .is_some_and(|run| run.recording_id == source.recording_id)
            {
                let text = source.entries[*j].result.as_str().unwrap();
                if format!("{:x}", Sha256::digest(text)) == *hash {
                    verified.insert(hash.as_str(), (*i, *j));
                }
            }
        }
    }
    // Pinned logs use backward references, including truncated prefixes.
    let mut prior = HashMap::new();
    let mut cursor = 0;
    let mut expanded_bytes = 0usize;
    for ((i, j), hash, count) in aliases {
        for (key, pos) in &literals[cursor..count] {
            prior.insert(key.as_str(), *pos);
        }
        cursor = count;
        let lookup = if records[i].recording_id.is_some() {
            &verified
        } else {
            &prior
        };
        let Some(&(src, entry)) = lookup.get(hash.as_str()) else {
            records[i].entries[j].result = Value::Null;
            records[i].incomplete = true;
            continue;
        };
        let source = &records[src].entries[entry];
        expanded_bytes = expanded_bytes.saturating_add(source.result.as_str().unwrap().len());
        ensure!(
            expanded_bytes <= super::MAX_LOG,
            "replay alias expansion exceeds byte limit"
        );
        let (result, truncated) = (source.result.clone(), source.truncated);
        records[i].entries[j].result = result;
        records[i].entries[j].truncated |= truncated;
        records[i].incomplete |= truncated;
    }
    for r in &mut records {
        r.entries.sort_by_key(|e| e.index);
    }
    Ok(records)
}
