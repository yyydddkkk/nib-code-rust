use super::{
    editor::{clean, fit, wrap},
    history::{History, ordinary_user},
    markdown::{dim, render},
};
use crate::{
    provider::{StreamEvent, Usage},
    session::SessionEvent,
};
use nib::background::{EventState, Kind};
use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use serde_json::Value;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

pub struct ModelSelection {
    pub label: String,
    pub fresh: bool,
}

pub struct SessionSelection {
    pub id: String,
    pub label: String,
    pub history: History,
    pub resumed: bool,
}

pub enum Event {
    SideFactory(super::side::Factory),
    InputReady(crate::session::TurnInput),
    Interjections(usize),
    Step(usize),
    Waiting,
    CompletedRun {
        id: String,
        ok: bool,
        output: String,
    },
    Background {
        id: String,
        kind: Kind,
        state: EventState,
    },
    Text(String),
    Reasoning,
    Arguments,
    Retry(String),
    Notice(String),
    RunStart(String),
    RunEnd {
        ok: bool,
        output: String,
    },
    Usage(Usage),
    End(Result<String, String>),
    ModelSelected(Result<ModelSelection, String>),
    SessionsListed(Result<Vec<crate::session::log::SessionChoice>, String>),
    Status(Vec<String>),
    UndoResult(String),
    SessionSelected(Result<Option<SessionSelection>, String>),
    /// Supplied by the future Session prediction service, never requested by UI.
    #[allow(dead_code)]
    Prediction {
        turn: u64,
        suggestion: Option<String>,
    },
}
impl Event {
    pub fn from_session(event: SessionEvent<'_>) -> Option<Self> {
        Some(match event {
            SessionEvent::Interjections(n) => Self::Interjections(n),
            SessionEvent::Step(n) => Self::Step(n),
            SessionEvent::Stream(StreamEvent::Text(t)) if !t.is_empty() => Self::Text(t),
            SessionEvent::Stream(StreamEvent::Reasoning(t)) if !t.is_empty() => Self::Reasoning,
            SessionEvent::Stream(StreamEvent::ToolArguments { bytes, .. }) if bytes > 0 => {
                Self::Arguments
            }
            SessionEvent::Stream(StreamEvent::Retry {
                attempt, reason, ..
            }) => Self::Retry(format!("Retrying · attempt {attempt}/5 · {reason}")),
            SessionEvent::RunStart(code) => Self::RunStart(code.into()),
            SessionEvent::RunEnd { result, output, .. } => Self::RunEnd {
                ok: result.ok,
                output: output.into(),
            },
            SessionEvent::Usage(u) => Self::Usage(u.clone()),
            SessionEvent::Background(task)
                if task.kind == Kind::Run && task.state != EventState::Started =>
            {
                Self::CompletedRun {
                    id: task.id.clone(),
                    ok: task.ok == Some(true),
                    output: task
                        .completion
                        .as_ref()
                        .and_then(|c| c["output"].as_str())
                        .or(task.result.as_deref())
                        .unwrap_or("Run ended without a result")
                        .to_owned(),
                }
            }
            SessionEvent::Background(task) => Self::Background {
                id: task.id.clone(),
                kind: task.kind,
                state: task.state,
            },
            SessionEvent::Notice("Waiting.") => Self::Waiting,
            SessionEvent::Notice(s) => Self::Notice(s.into()),
            _ => return None,
        })
    }
}

// The live event and the persisted envelope share the same display formatting.
fn run_output(
    logs: &str,
    value: Option<&str>,
    error: Option<&str>,
    truncated: bool,
    full_output: Option<&str>,
) -> String {
    let mut parts = vec![logs.to_owned()];
    if let Some(v) = value {
        parts.push(format!("result: {v}"));
    }
    if let Some(e) = error {
        parts.push(e.into());
    }
    if truncated {
        parts.push("Run output truncated".into());
    }
    if let Some(reference) = full_output {
        parts.push(reference.into());
    }
    parts.join("\n")
}

fn restored_output(message: &serde_json::Value) -> (bool, String) {
    let content = message["content"].as_str().unwrap_or("");
    // A Step-limit hint may follow the JSON envelope. It is model context,
    // not part of the Run preview; parse just the first complete JSON value.
    let envelope = serde_json::Deserializer::from_str(content)
        .into_iter::<serde_json::Value>()
        .next()
        .and_then(Result::ok);
    if let Some(v) = envelope
        && let (Some(ok), Some(truncated)) = (v["ok"].as_bool(), v["truncated"].as_bool())
    {
        return (
            ok,
            run_output(
                v["logs"].as_str().unwrap_or(""),
                v["value"].as_str(),
                v["error"].as_str(),
                truncated,
                v["full_output"].as_str(),
            ),
        );
    }
    (message["run_ok"].as_bool().unwrap_or(true), content.into())
}

// A display label is never an input path. Resume projects metadata only;
// even a missing or cleared image keeps its historical reference.
pub(super) fn safe_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_control() { '�' } else { c })
        .collect()
}

fn image_label(index: usize, name: &str, dimensions: Option<(u64, u64)>) -> String {
    let mut label = format!("[Image #{}] {}", index + 1, safe_name(name));
    if let Some((width, height)) = dimensions {
        label.push_str(&format!(" · {width}×{height}"));
    }
    label
}

fn restored_images(message: &serde_json::Value) -> Vec<String> {
    message["images"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, image)| {
            image_label(
                i,
                image["name"].as_str().unwrap_or("Unnamed image"),
                image["width"].as_u64().zip(image["height"].as_u64()),
            )
        })
        .collect()
}

struct Background<'a> {
    label: String,
    status: &'static str,
    output: &'a str,
    ok: bool,
}

fn background(message: &Value) -> Background<'_> {
    let id = message["background_id"].as_str().unwrap_or("?");
    let kind = match message["background_kind"].as_str() {
        Some("run") => "Run",
        Some("bash") => "bash",
        _ => "agent",
    };
    let content = message["content"].as_str().unwrap_or("");
    if content.starts_with("[background ")
        && content.lines().next().is_some_and(|s| s.contains(" lost:"))
    {
        return Background {
            label: format!("! {id} {kind} · lost"),
            status: "lost",
            output: content,
            ok: false,
        };
    }
    let (heading, body) = content
        .split_once('\n')
        .filter(|(h, _)| h.starts_with("[background ") || h.starts_with("background "))
        .unwrap_or(("", content));
    let completion = &message["background_run"];
    let output = completion["output"].as_str().unwrap_or(body);
    let parsed = serde_json::from_str::<Value>(body).unwrap_or_default();
    let ok = message["background_ok"]
        .as_bool()
        .or_else(|| completion["ok"].as_bool())
        .unwrap_or_else(|| {
            if kind == "bash" {
                parsed["exit_code"] == 0
            } else {
                parsed["ok"] == true
            }
        });
    let timed_out = parsed["timed_out"] == true
        || parsed["error"]
            .as_str()
            .is_some_and(|e| e.contains("timed out"))
        || body.starts_with("{\"timed_out\":true,");
    let status = if ok {
        "completed"
    } else if timed_out {
        "timed out"
    } else {
        "failed"
    };
    let mut label = format!("{id} {kind} · {status}");
    let mut mark = if ok {
        "✓"
    } else if timed_out {
        "!"
    } else {
        "✗"
    };
    if let Some(next) = parsed["superseded_by"].as_str() {
        label = format!("{id} superseded by {next}");
        mark = " ";
    } else if kind == "bash" {
        if let Some(fields) = heading
            .strip_prefix(&format!("[background bash {id} finished · "))
            .and_then(|s| s.strip_suffix(']'))
        {
            let mut parts = fields.split(" · ");
            let state = parts.next().unwrap_or(status);
            if state == "timed out" {
                mark = "!";
            }
            label = format!("{id} bash · {state}");
            if let Some(ms) = parts
                .next()
                .and_then(|s| s.strip_suffix(" ms"))
                .and_then(|n| n.parse().ok())
            {
                label.push_str(&format!(" · {}", time(Duration::from_millis(ms))));
            }
        } else if !timed_out && let Some(code) = parsed["exit_code"].as_i64() {
            label.push_str(&format!(" · exit {code}"));
        }
    }
    Background {
        label: format!("{mark} {label}"),
        status,
        output,
        ok,
    }
}

fn bash_details(message: &Value, label: &mut String) -> Vec<String> {
    message["bash_tasks"]
        .as_array()
        .or_else(|| message["bash_replacements"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|task| {
            let id = task["id"].as_str()?;
            if task["state"] == "started" && task["superseded_by"].is_null() {
                return None;
            }
            let mut row = id.to_owned();
            if let Some(cmd) = task["command"].as_str() {
                row.push_str(&format!(" {cmd}"));
            }
            if let Some(ms) = task["elapsed_ms"].as_u64() {
                row.push_str(&format!(" · {}", time(Duration::from_millis(ms))));
            }
            if let Some(next) = task["superseded_by"].as_str() {
                row.push_str(&format!(" · superseded by {next}"));
            } else {
                let status = match task["status"].as_str() {
                    None | Some("done") => "completed",
                    Some("timed_out") => "timed out",
                    Some("working") => "running",
                    Some(s) => s,
                };
                if matches!(status, "failed" | "timed out" | "canceled") {
                    label.push_str(&format!(" · {id} {status}"));
                }
                row.push_str(&format!(" · {status}"));
                if let Some(code) = task["exit_code"].as_i64() {
                    row.push_str(&format!(" · exit {code}"));
                }
            }
            Some(row)
        })
        .collect()
}

enum Block {
    User {
        text: String,
        images: Vec<String>,
    },
    Answer(String),
    Run {
        script: Option<String>,
        label: Option<String>,
        tasks: Vec<String>,
        output: Option<String>,
        ok: bool,
        open: bool,
        full: bool,
    },
    Notice(String),
    Failure {
        message: String,
        open: bool,
    },
    Footer(String),
}
impl Block {
    fn toggle(&mut self) -> bool {
        match self {
            Self::Run { open, .. } | Self::Failure { open, .. } => {
                *open = !*open;
                true
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Toggle {
    Block(usize),
    FullResult(usize),
}
pub struct Row {
    pub line: Line<'static>,
    pub toggle: Option<Toggle>,
}
struct Entry {
    start: usize,
    block: Block,
    rows: Vec<Row>,
    dirty: bool,
}
impl Entry {
    fn sticky(&self, row: usize) -> bool {
        matches!(self.block, Block::Run { open: true, .. }) && row > 0 && row + 1 < self.rows.len()
    }

    // Count content bytes, not screen rows. Ignore repeated indentation on
    // wrapped detail lines; give blank Markdown separators their own position.
    fn extent(&self, row: &Row) -> usize {
        let len: usize = row.line.spans.iter().map(|s| s.content.len()).sum();
        let indent = match self.block {
            Block::Run { .. } => 6,
            Block::User { .. } => 2,
            _ => 0,
        };
        len.saturating_sub(indent).max(1)
    }
}

const WAITING: &str = "Waiting for background tasks";

struct Working {
    id: String,
    kind: Kind,
    observed: Instant,
    origin: Option<usize>,
}

pub struct Model {
    // In start-event order. Session supplies lifecycle, not execution timestamps.
    working: Vec<Working>,
    entries: Vec<Entry>,
    // Entries before this index already have valid starts and wrapped rows.
    indexed: usize,
    layout_key: (usize, bool),
    draft: Option<usize>,
    run: Option<usize>,
    interrupted: Option<usize>,
    pub active: bool,
    phase: String,
    started: Instant,
    progress: Instant,
    pub steps: usize,
    pub runs: usize,
    pub usage: Usage,
    pub simple: bool,
    pub offset: Option<usize>,
    // Preserve the original reading position through successive width changes.
    anchor: Option<(usize, usize)>,
    focus: Option<usize>,
    pub new_output: bool,
    pub title: String,
}

impl Model {
    pub fn new(title: String) -> Self {
        Self {
            entries: vec![],
            indexed: 0,
            layout_key: (0, false),
            working: vec![],
            draft: None,
            run: None,
            interrupted: None,
            active: false,
            phase: String::new(),
            started: Instant::now(),
            progress: Instant::now(),
            steps: 0,
            runs: 0,
            usage: Usage::default(),
            simple: false,
            offset: None,
            anchor: None,
            focus: None,
            new_output: false,
            title,
        }
    }
    fn push(&mut self, block: Block) -> usize {
        let i = self.entries.len();
        self.entries.push(Entry {
            start: 0,
            block,
            rows: vec![],
            dirty: true,
        });
        if self.offset.is_some() {
            self.new_output = true;
        }
        i
    }
    pub fn restore(&mut self, history: &History) {
        let mut messages = history.messages.iter();
        while let Some(message) = messages.next() {
            let content = message["content"].as_str().unwrap_or("");
            match message["role"].as_str() {
                Some("user") if message["source"] == "background" => {
                    let mut task = background(message);
                    self.push(Block::Run {
                        tasks: bash_details(message, &mut task.label),
                        label: Some(task.label),
                        output: Some(task.output.into()),
                        script: None,
                        ok: task.ok,
                        open: false,
                        full: false,
                    });
                }
                Some("user") if ordinary_user(message) => {
                    self.push(Block::User {
                        text: content.into(),
                        images: restored_images(message),
                    });
                }
                Some("user") => {
                    self.push(Block::Notice(content.into()));
                }
                Some("assistant") => {
                    if !content.is_empty() {
                        self.push(if message["waiting"] == true {
                            Block::Notice(content.into())
                        } else {
                            Block::Answer(content.into())
                        });
                    }
                    if let Some(calls) = message["tool_calls"].as_array() {
                        for call in calls {
                            // History validation guarantees ordered matching results.
                            let Some(result) = messages.next() else { break };
                            let args = call["function"]["arguments"].as_str().unwrap_or("");
                            let args =
                                serde_json::from_str::<serde_json::Value>(args).unwrap_or_default();
                            let script = result["executed_source"]
                                .as_str()
                                .or_else(|| args["code"].as_str())
                                .unwrap_or("");
                            let completion = result.get("_completion");
                            let id = result["background_id"].as_str().or_else(|| {
                                completion.map(|m| m["background_id"].as_str().unwrap_or("?"))
                            });
                            let mut label = "  Run".to_owned();
                            let mut tasks = completion
                                .map(|m| bash_details(m, &mut label))
                                .unwrap_or_default();
                            if tasks.is_empty() {
                                tasks = bash_details(result, &mut label);
                            }
                            let (ok, output) = if let (Some(id), Some(m)) = (id, completion) {
                                let task = background(m);
                                label.push_str(&format!(" · {id} {}", task.status));
                                (task.ok, task.output.into())
                            } else {
                                if let Some(id) = id {
                                    label.push_str(&format!(" · {id} running"));
                                }
                                restored_output(result)
                            };
                            self.push(Block::Run {
                                label: (label != "  Run").then_some(label),
                                tasks,
                                script: Some(script.into()),
                                output: Some(output),
                                ok,
                                open: !ok,
                                full: false,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        self.follow();
    }
    pub fn interjection(&mut self, text: String) {
        self.push(Block::User {
            text,
            images: vec![],
        });
    }

    pub fn begin(&mut self, prompt: String, paths: &[PathBuf]) {
        let images = paths
            .iter()
            .enumerate()
            .map(|(i, p)| {
                image_label(
                    i,
                    &p.file_name().unwrap_or(p.as_os_str()).to_string_lossy(),
                    None,
                )
            })
            .collect();
        self.push(Block::User {
            text: prompt,
            images,
        });
        self.active = true;
        self.started = Instant::now();
        self.progress = self.started;
        self.steps = 0;
        self.runs = 0;
        self.usage = Usage::default();
        self.phase = "Waiting for model".into();
        self.follow();
    }
    pub fn pin(&mut self, offset: usize) {
        self.anchor = None;
        self.offset = Some(offset);
    }
    pub fn follow(&mut self) {
        self.anchor = None;
        self.focus = None;
        self.offset = None;
        self.new_output = false;
    }
    pub fn clear(&mut self) {
        let simple = self.simple;
        *self = Self::new(self.title.clone());
        self.simple = simple;
    }
    fn changed(&mut self, i: usize) {
        self.entries[i].dirty = true;
        self.indexed = self.indexed.min(i);
        if self.offset.is_some() {
            self.new_output = true;
        }
    }
    fn progress(&mut self, name: &str) {
        self.phase = name.into();
        self.progress = Instant::now();
    }
    pub fn consume(&mut self, event: Event) {
        match event {
            Event::Step(n) => {
                self.steps = n;
                self.draft = None;
                self.phase = "Waiting for model".into();
            }
            Event::Waiting => {
                self.phase = WAITING.into();
                self.push(Block::Notice("Waiting.".into()));
            }
            Event::CompletedRun { id, ok, output } => {
                let Some(index) = self
                    .working
                    .iter()
                    .position(|task| task.id == id && task.kind == Kind::Run)
                else {
                    return;
                };
                let task = self.working.remove(index);
                if let Some(i) = task.origin {
                    // A very short continuation may already have completed
                    // when the foreground handoff preview is delivered.
                    if self.run == Some(i) {
                        self.run = None;
                    }
                    if let Block::Run {
                        label,
                        output: out,
                        ok: success,
                        open,
                        ..
                    } = &mut self.entries[i].block
                    {
                        let status = if ok { "completed" } else { "failed" };
                        *label = Some(format!("  Run · {id} {status}"));
                        *out = Some(output);
                        *success = ok;
                        *open |= !ok;
                    }
                    self.changed(i);
                }
                self.progress = Instant::now();
            }
            Event::Background { id, kind, state } => {
                let index = self.working.iter().position(|task| task.id == id);
                match (state, index) {
                    (EventState::Started, None) => {
                        let origin = if kind == Kind::Run { self.run } else { None };
                        if let Some(i) = origin {
                            if let Block::Run { label, .. } = &mut self.entries[i].block {
                                *label = Some(format!("  Run · {id} running"));
                            }
                            self.changed(i);
                        }
                        self.working.push(Working {
                            id,
                            kind,
                            observed: Instant::now(),
                            origin,
                        });
                    }
                    (EventState::Finished | EventState::Lost, Some(i)) => {
                        self.working.remove(i);
                    }
                    _ => return,
                }
                self.progress = Instant::now();
            }
            Event::Text(t) => {
                self.progress("Generating response");
                let i = if let Some(i) = self.draft {
                    i
                } else if let Some(i) = self.interrupted.take() {
                    self.entries[i].block = Block::Answer(String::new());
                    i
                } else {
                    self.push(Block::Answer(String::new()))
                };
                self.draft = Some(i);
                if let Block::Answer(s) = &mut self.entries[i].block {
                    s.push_str(&t);
                }
                self.changed(i);
            }
            Event::Notice(s) => {
                self.push(Block::Notice(s));
            }
            Event::Reasoning => self.progress("Thinking"),
            Event::Arguments => self.progress("Writing Run"),
            Event::Retry(reason) => {
                if let Some(i) = self.draft.take() {
                    self.entries[i].block = Block::Notice("Interrupted · retrying".into());
                    self.interrupted = Some(i);
                    self.changed(i);
                }
                self.phase = reason;
            }
            Event::RunStart(script) => {
                self.draft = None;
                self.run = Some(self.push(Block::Run {
                    script: Some(script),
                    label: None,
                    tasks: vec![],
                    output: None,
                    ok: true,
                    open: false,
                    full: false,
                }));
                self.runs += 1;
                self.progress("Running Run");
            }
            Event::RunEnd { ok, output } => {
                if let Some(i) = self.run.take() {
                    if let Block::Run {
                        output: out,
                        ok: success,
                        open,
                        ..
                    } = &mut self.entries[i].block
                    {
                        *out = Some(output);
                        *success = ok;
                        *open = !ok;
                    }
                    self.changed(i);
                }
                self.progress("Waiting for model");
            }
            Event::Usage(u) => self.usage = u,
            Event::SideFactory(_)
            | Event::InputReady(_)
            | Event::Interjections(_)
            | Event::Prediction { .. }
            | Event::ModelSelected(_)
            | Event::SessionsListed(_)
            | Event::Status(_)
            | Event::UndoResult(_)
            | Event::SessionSelected(_) => {}
            Event::End(result) => {
                match result {
                    Ok(answer) => {
                        if let Some(i) = self.draft.take().or(self.interrupted.take()) {
                            // The committed answer usually matches the last streamed
                            // frame. Do not reparse that Markdown or signal new output.
                            if !matches!(&self.entries[i].block, Block::Answer(text) if text == &answer)
                            {
                                self.entries[i].block = Block::Answer(answer);
                                self.changed(i);
                            }
                        } else if !answer.is_empty() {
                            self.push(Block::Answer(answer));
                        }
                    }
                    Err(message) => {
                        self.push(Block::Failure {
                            message,
                            open: false,
                        });
                    }
                }
                self.draft = None;
                self.interrupted = None;
                let elapsed = self.started.elapsed();
                if elapsed >= Duration::from_secs(1) {
                    self.push(Block::Footer(time(elapsed)));
                }
                self.working.clear();
                self.active = false;
                self.phase.clear();
            }
        }
    }
    pub fn working_rows(&self) -> impl Iterator<Item = String> + '_ {
        self.working.iter().map(|task| {
            format!(
                "{} {} · working · {}",
                task.kind.name(),
                task.id,
                time(task.observed.elapsed())
            )
        })
    }
    pub fn status(&self) -> String {
        if self.new_output {
            return "New output below".into();
        }
        if !self.active {
            return String::new();
        }
        // Like Zig's waitingTask, prefer a Run over other jobs, preserving
        // start order within each group. Only observed active IDs are available.
        let mut s = if self.phase == WAITING
            && let Some(task) = self
                .working
                .iter()
                .min_by_key(|task| task.kind != Kind::Run)
        {
            format!(
                "Waiting for {} · {}",
                task.id,
                time(task.observed.elapsed())
            )
        } else {
            self.phase.clone()
        };
        s.push_str(&format!(" · turn {}", time(self.started.elapsed())));
        if self.progress.elapsed().as_secs() >= 30 {
            s.push_str(&format!(" · no progress {}", time(self.progress.elapsed())));
        }
        let count = self.working.len();
        if count > 0 {
            let plural = if count == 1 { "" } else { "s" };
            s.push_str(&format!(" · {count} background task{plural}"));
        }
        s
    }
    pub fn toggle(&mut self, action: Toggle) {
        let i = match action {
            Toggle::Block(i) | Toggle::FullResult(i) => i,
        };
        if let Some(entry) = self.entries.get_mut(i) {
            let changed = match action {
                Toggle::Block(_) => entry.block.toggle(),
                Toggle::FullResult(_) => {
                    if let Block::Run { full, .. } = &mut entry.block {
                        *full = !*full;
                        true
                    } else {
                        false
                    }
                }
            };
            if changed {
                self.focus = Some(i);
                self.anchor = None;
                entry.dirty = true;
                self.indexed = self.indexed.min(i);
            }
        }
    }
    pub fn toggle_latest(&mut self) {
        if let Some(i) = self
            .entries
            .iter()
            .rposition(|e| matches!(e.block, Block::Run { .. } | Block::Failure { .. }))
        {
            self.toggle(Toggle::Block(i));
        }
    }
    // Keep a block index instead of flattening every cached row on each
    // keystroke. Only the viewport (or an explicit selection) needs row data.
    pub fn reflow(&mut self, width: usize, viewport: usize) -> usize {
        let rewrap = self.layout_key != (width, self.simple);
        if rewrap {
            self.layout_key = (width, self.simple);
            self.indexed = 0;
        }
        let mut total = self.entries[..self.indexed]
            .last()
            .map_or(0, |e| e.start + e.rows.len());
        for (i, e) in self.entries.iter_mut().enumerate().skip(self.indexed) {
            let stale = rewrap || e.dirty;
            if (stale || e.start != total)
                && self.focus.is_none()
                && self.anchor.is_none()
                && let Some(top) = self.offset
                && (e.start..e.start + e.rows.len()).contains(&top)
            {
                // A pinned heading occupies the first screen row. Anchor the
                // first *visible* detail, not the row hidden by that heading.
                let first = top - e.start;
                let first = first + usize::from(e.sticky(first));
                let bytes = e.rows[..first].iter().map(|r| e.extent(r)).sum();
                self.anchor = Some((i, bytes));
            }
            if stale {
                e.rows = layout(&e.block, i, width, self.simple);
                e.dirty = false;
            }
            if let Some((block, mut bytes)) = self.anchor
                && block == i
                && (stale || e.start != total)
            {
                let row = e
                    .rows
                    .iter()
                    .position(|r| {
                        let len = e.extent(r);
                        if bytes < len {
                            return true;
                        }
                        bytes -= len;
                        false
                    })
                    .unwrap_or(e.rows.len().saturating_sub(1));
                let sticky = row > 0 && e.sticky(row - 1);
                self.offset = Some(total + row - usize::from(sticky));
            }
            e.start = total;
            total += e.rows.len();
        }
        self.indexed = self.entries.len();
        if let Some(i) = self.focus.take() {
            let heading = self.entries[i].start;
            let max = total.saturating_sub(viewport);
            let top = self.offset.unwrap_or(max).min(max);
            if heading < top || heading >= top + viewport {
                self.pin(heading);
            } else if top == max {
                self.follow();
            }
        }
        total
    }

    fn entry_at(&self, index: usize) -> Option<&Entry> {
        let end = self.entries.partition_point(|e| e.start <= index);
        self.entries[..end].last()
    }

    pub fn row(&self, index: usize) -> Option<&Row> {
        let e = self.entry_at(index)?;
        e.rows.get(index - e.start)
    }

    pub fn sticky_heading(&self, top: usize) -> Option<usize> {
        let e = self.entry_at(top)?;
        e.sticky(top - e.start).then_some(e.start)
    }

    #[cfg(test)]
    fn rows(&mut self, width: usize) -> Vec<&Row> {
        self.reflow(width, 32);
        self.entries.iter().flat_map(|e| &e.rows).collect()
    }
}

fn time(d: Duration) -> String {
    let s = d.as_secs();
    if s == 0 {
        "<1s".into()
    } else if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{}s", s / 60, s % 60)
    } else {
        format!("{}h{}m{}s", s / 3600, s / 60 % 60, s % 60)
    }
}

fn layout(block: &Block, i: usize, width: usize, simple: bool) -> Vec<Row> {
    let mut rows = vec![];
    let mut add = |line, toggle| rows.push(Row { line, toggle });
    match block {
        Block::User { text, images } => {
            add(Line::styled("▎", Style::default().fg(Color::Blue)), None);
            for (n, row) in wrap(&clean(text), width.saturating_sub(2))
                .into_iter()
                .enumerate()
            {
                add(
                    Line::from(vec![
                        Span::styled(
                            if n == 0 { "▎ " } else { "  " },
                            Style::default().fg(Color::Blue),
                        ),
                        Span::raw(row.text),
                    ]),
                    None,
                );
            }
            for image in images {
                for row in wrap(image, width.saturating_sub(2)) {
                    add(Line::styled(format!("  {}", row.text), dim()), None);
                }
            }
            add(Line::styled("▎", Style::default().fg(Color::Blue)), None);
        }
        Block::Answer(text) => {
            for line in render(text, width) {
                add(line, None);
            }
            add(Line::default(), None);
        }
        Block::Notice(s) => {
            for row in wrap(&clean(s), width) {
                add(Line::styled(row.text, dim()), None);
            }
        }
        Block::Failure { message, open } => {
            add(
                Line::styled(
                    fit(
                        &format!("✗ {}", clean(message.lines().next().unwrap_or(""))),
                        width,
                    ),
                    Style::default().fg(Color::Red),
                ),
                Some(Toggle::Block(i)),
            );
            if *open {
                for r in wrap(&clean(message), width) {
                    add(Line::raw(r.text), None);
                }
            }
            add(Line::styled("type continue to resume", dim()), None);
        }
        Block::Footer(s) if !simple => add(Line::styled(s.clone(), dim()).right_aligned(), None),
        Block::Footer(_) => {}
        Block::Run {
            label,
            tasks,
            script,
            output,
            ok,
            open,
            full,
        } => {
            let title = if let Some(label) = label {
                label.as_str()
            } else if output.is_none() {
                "  Run · running"
            } else if !ok {
                "  Run · failed ✗"
            } else {
                "  Run"
            };
            add(
                Line::styled(
                    fit(&safe_name(title), width),
                    if *ok {
                        dim()
                    } else {
                        Style::default().fg(Color::Red)
                    },
                ),
                Some(Toggle::Block(i)),
            );
            if *open {
                for task in tasks {
                    for row in wrap(&clean(task), width.saturating_sub(4)) {
                        add(Line::styled(format!("    {}", row.text), dim()), None);
                    }
                }
                for (name, text) in [("Result", output.as_deref()), ("Script", script.as_deref())] {
                    let Some(text) = text else { continue };
                    add(Line::styled(format!("    {name}"), dim()), None);
                    let cleaned = clean(text);
                    let count = cleaned.trim_end_matches('\n').lines().count();
                    let preview = name == "Result" && count > 20;
                    let shown = if preview && !full {
                        cleaned.lines().take(20).collect::<Vec<_>>().join("\n")
                    } else {
                        cleaned
                    };
                    if preview && !full {
                        add(
                            Line::styled(
                                format!("      Preview · first 20 of {count} lines"),
                                dim(),
                            ),
                            None,
                        );
                    }
                    for r in wrap(&shown, width.saturating_sub(6)) {
                        add(Line::raw(format!("      {}", r.text)), None);
                    }
                    if preview {
                        add(
                            Line::styled(
                                if *full {
                                    "      Show preview"
                                } else {
                                    "      Show full result"
                                },
                                dim(),
                            ),
                            Some(Toggle::FullResult(i)),
                        );
                    }
                }
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    fn restored_runs(log: &str) -> Vec<(String, String, bool)> {
        let history = History::read(log.as_bytes()).unwrap();
        let mut model = Model::new("mock".into());
        model.restore(&history);
        model
            .entries
            .into_iter()
            .filter_map(|entry| match entry.block {
                Block::Run {
                    label, output, ok, ..
                } => Some((label.unwrap_or_default().trim().into(), output.unwrap(), ok)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn reused_run_receipts() {
        let runs = restored_runs(
            r#"{"messages":[{"role":"system","content":"s"}],"tuning":{"delivery":"tool"}}
{"from":1,"messages":[{"role":"assistant","tool_calls":[{"id":"x","function":{"name":"run","arguments":"{}"}},{"id":"y","function":{"name":"run","arguments":"{}"}}]},{"role":"tool","tool_call_id":"x","content":"own\nInbox"},{"role":"tool","tool_call_id":"y","content":"registered"}],"run_results":[{"tool_call_id":"x","output_bytes":3},{"tool_call_id":"y","background_id":"r1"}]}
{"background":{"kind":"run","id":"r1","state":"finished","completion":{"step":1,"run_index":1,"ok":true,"output":"preliminary"}}}
{"from":4,"messages":[{"role":"assistant","tool_calls":[{"id":"y","function":{"name":"run","arguments":"{}"}}]},{"role":"tool","tool_call_id":"y","content":"registered"}],"run_results":[{"tool_call_id":"y","background_id":"r1"}]}
{"from":6,"messages":[{"role":"user","source":"background","background_kind":"run","background_id":"r1","content":"summary"}],"deliveries":[{"via":"insert","event":{"id":"r1","kind":"run","state":"finished","completion":{"step":2,"run_index":0,"ok":false,"output":"second"}}}]}
{"from":7,"messages":[{"role":"assistant","tool_calls":[{"id":"x","function":{"name":"run","arguments":"{}"}}]},{"role":"tool","tool_call_id":"x","content":"modern\nInbox"}],"run_results":[{"tool_call_id":"x","output":"modern"}],"deliveries":[{"via":"fold","event":{"kind":"run","id":"r1","state":"finished","completion":{"step":1,"run_index":1,"ok":true,"output":"first"}}},{"via":"fold","event":{"kind":"run","id":"r1","state":"finished","completion":{"step":3,"run_index":0,"output":"not own"}}}]}
{"from":9,"messages":[],"deliveries":[{"via":"wait","event":{"kind":"run","id":"r1","state":"finished","completion":{"step":1,"run_index":1,"ok":true,"output":"first"}}},{"via":"wait","event":{"kind":"run","id":"r2","state":"finished","completion":{"step":2,"run_index":0,"output":"wrong id"}}}]}
"#,
        );
        assert_eq!(
            runs,
            [
                ("".into(), "own".into(), true),
                ("Run · r1 completed".into(), "first".into(), true),
                ("Run · r1 failed".into(), "second".into(), false),
                ("".into(), "modern".into(), true),
            ]
        );
    }

    #[test]
    fn unkeyed_receipts_are_fifo() {
        let runs = restored_runs(
            r#"{"messages":[{"role":"system","content":"s"}]}
{"from":1,"messages":[{"role":"assistant","tool_calls":[{"id":"x","function":{"name":"run","arguments":"{}"}},{"id":"y","function":{"name":"run","arguments":"{}"}}]},{"role":"tool","tool_call_id":"x","content":"registered"},{"role":"tool","tool_call_id":"y","content":"registered"}],"run_results":[{"tool_call_id":"x","background_id":"r1"},{"tool_call_id":"y","background_id":"r1"}]}
{"background":{"kind":"run","id":"r1","state":"finished","ok":true,"result":"one"}}
{"from":4,"messages":[],"deliveries":[{"via":"wait","event":{"kind":"run","id":"r1","state":"finished","ok":true,"result":"one"}},{"via":"wait","event":{"kind":"run","id":"r1","state":"finished","ok":false,"result":"two"}}]}
"#,
        );
        assert_eq!(
            runs,
            [
                ("Run · r1 completed".into(), "one".into(), true),
                ("Run · r1 failed".into(), "two".into(), false),
            ]
        );
    }

    #[test]
    fn replacement_step_keys() {
        let runs = restored_runs(
            r#"{"forked_from":{"session":"parent"},"messages":[{"role":"system","content":"s"},{"role":"assistant","content":"inherited"}]}
{"from":2,"messages":[{"role":"assistant","content":"old"},{"role":"assistant","content":"old too"}]}
{"from":4,"messages":[],"deliveries":[{"via":"wait","event":{"kind":"agent","id":"a1","state":"finished","result":"removed"}}]}
{"from":2,"messages":[{"role":"assistant","content":"snapshot"}],"deliveries":[{"via":"wait","event":{"kind":"agent","id":"a1","state":"finished","result":"ignored"}}]}
{"from":3,"messages":[{"role":"assistant","tool_calls":[{"id":"x","function":{"name":"run","arguments":"{}"}}]},{"role":"tool","tool_call_id":"x","content":"registered"}]}
{"from":5,"messages":[{"role":"user","source":"background","background_id":"r7","content":"summary","background_run":{"step":3,"run_index":0,"ok":true,"output":"legacy"}}]}
{"from":2,"messages":[{"role":"assistant","tool_calls":[{"id":"x","function":{"name":"run","arguments":"{}"}}]}]}
{"from":2,"messages":[]}"#,
        );
        assert_eq!(runs, [("Run · r7 completed".into(), "legacy".into(), true)]);
    }

    #[test]
    fn restored_bash_headings_and_truncated_results_keep_terminal_status() {
        for (content, label, body) in [
            (
                "[background bash b1 finished · exit 0 · 15 ms]\nfailed command",
                "b1 bash · exit 0 · <1s",
                "failed command",
            ),
            (
                "[background bash b1 finished · timed out · 2000 ms]\npartial output",
                "b1 bash · timed out · 2s",
                "partial output",
            ),
            (
                "[background bash b1 finished · canceled]\npartial",
                "b1 bash · canceled",
                "partial",
            ),
            (
                "[background bash b1 finished]\n{\"output\":\"partial",
                "b1 bash · completed",
                "{\"output\":\"partial",
            ),
        ] {
            let message = serde_json::json!({"background_id":"b1","background_kind":"bash",
                "background_ok":!content.contains("timed out") && !content.contains("canceled"),"content":content});
            let task = background(&message);
            assert!(task.label.ends_with(label), "{}", task.label);
            assert_eq!(task.output, body);
        }
    }

    #[test]
    fn image_metadata_is_display_only_even_for_missing_files() {
        let history = History {
            messages: vec![serde_json::json!({
                "role": "user", "content": "describe",
                "images": [
                    {"name": "shot\n.png", "path": "/never/open/me", "width": 640, "height": 480},
                    {"name": "other.png", "path": "/another/missing/path"}
                ]
            })],
        };
        let mut model = Model::new("mock".into());
        model.restore(&history);
        let text = model
            .rows(80)
            .iter()
            .map(|r| r.line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("[Image #1] shot�.png · 640×480"));
        assert!(text.contains("[Image #2] other.png"));
        assert!(!text.contains("/never/open/me"));
        assert_eq!(history.prompts().collect::<Vec<_>>(), ["describe"]);
    }

    #[test]
    fn notice_is_independent_of_final_answer_and_run_preview() {
        let mut model = Model::new("mock".into());
        model.begin("prompt".into(), &[]);
        model.consume(Event::Text("partial".into()));
        model.consume(Event::from_session(SessionEvent::Notice("notice")).unwrap());
        model.consume(Event::End(Ok("final text".into())));
        assert!(matches!(&model.entries[1].block, Block::Answer(s) if s == "final text"));
        assert!(matches!(&model.entries[2].block, Block::Notice(s) if s == "notice"));
        assert!(!model.active);

        let result = crate::sandbox::RunResult {
            ok: false,
            logs: "example".into(),
            value: None,
            error: Some("error".into()),
            truncated: true,
            full_output: Some("[full output: /fixture/record.txt]".into()),
            stopped: None,
        };
        let content = format!(
            "{}\n[2 Steps left in this Turn]",
            result.session_display(true)
        );
        let restored = restored_output(&serde_json::json!({"content":content,"run_ok":false}));
        let Some(Event::RunEnd { ok, output }) = Event::from_session(SessionEvent::RunEnd {
            result: &result,
            background_id: None,
            output: &content,
            tool_summary: &serde_json::Value::Null,
            changes: &[],
        }) else {
            panic!("missing Run preview")
        };
        assert_eq!(restored, (ok, output));
    }

    #[test]
    fn live_completion_updates_only_its_original_run_in_either_order() {
        for early in [false, true] {
            let mut model = Model::new("mock".into());
            model.consume(Event::RunStart("first".into()));
            model.consume(Event::Background {
                id: "r1".into(),
                kind: Kind::Run,
                state: EventState::Started,
            });
            let completion = || Event::CompletedRun {
                id: "r1".into(),
                ok: true,
                output: "late".into(),
            };
            if early {
                model.consume(completion());
            }
            model.consume(Event::RunEnd {
                ok: true,
                output: "pending".into(),
            });
            model.consume(Event::RunStart("second".into()));
            if !early {
                model.consume(completion());
            }
            model.consume(Event::RunEnd {
                ok: true,
                output: "own".into(),
            });
            assert!(
                matches!(&model.entries[0].block, Block::Run {output:Some(s), label:Some(l),..} if s=="late" && l.ends_with("r1 completed"))
            );
            assert!(matches!(&model.entries[1].block, Block::Run {output:Some(s),..} if s=="own"));
            assert!(model.working.is_empty());
        }
    }

    #[test]
    fn pinned_answer_survives_earlier_background_growth_and_stream_commit() {
        let mut model = Model::new("mock".into());
        model.consume(Event::RunStart("slow".into()));
        model.consume(Event::Background {
            id: "r1".into(),
            kind: Kind::Run,
            state: EventState::Started,
        });
        model.consume(Event::RunEnd {
            ok: true,
            output: "pending".into(),
        });
        model.consume(Event::Text("reading here".into()));
        model.reflow(80, 4);
        model.pin(1);
        model.consume(Event::CompletedRun {
            id: "r1".into(),
            ok: false,
            output: "error\n".repeat(15),
        });
        model.consume(Event::Text("\nmore".into()));
        let total = model.reflow(80, 4);
        assert!(model.new_output);
        assert!(model.offset.unwrap() > 15);
        assert_eq!(
            model.row(model.offset.unwrap()).unwrap().line.to_string(),
            "reading here"
        );
        assert!(model.row(total).is_none());
        model.follow();
        model.consume(Event::End(Ok("reading here\nmore".into())));
        assert_eq!(model.reflow(80, 4), total);
        assert!(model.offset.is_none());
        assert!(!model.new_output);
    }

    #[test]
    fn waiting_prefers_runs_then_returns_to_the_first_active_job() {
        let mut m = Model::new("mock".into());
        m.begin("task".into(), &[]);
        let task = |id: &str, kind, state| Event::Background {
            id: id.into(),
            kind,
            state,
        };
        m.consume(task("a1", Kind::Agent, EventState::Started));
        m.consume(task("r2", Kind::Run, EventState::Started));
        m.consume(task("r3", Kind::Run, EventState::Started));
        m.consume(Event::Waiting);
        assert!(m.status().starts_with("Waiting for r2 · "));
        m.consume(task("r2", Kind::Run, EventState::Finished));
        assert!(m.status().starts_with("Waiting for r3 · "));
        m.consume(task("r3", Kind::Run, EventState::Lost));
        assert!(m.status().starts_with("Waiting for a1 · "));
    }

    #[test]
    fn waiting_tracks_lifecycle_without_counting_metadata_as_progress() {
        let mut m = Model::new("mock".into());
        m.begin("task".into(), &[]);
        let task = |id: &str, state| Event::Background {
            id: id.into(),
            kind: Kind::Bash,
            state,
        };
        m.consume(task("b1", EventState::Started));
        m.consume(task("b2", EventState::Started));
        m.progress -= Duration::from_secs(31);
        m.consume(Event::Step(2));
        m.consume(Event::Retry("Retrying".into()));
        m.consume(Event::Usage(Usage::default()));
        m.consume(task("b1", EventState::Started));
        m.consume(Event::from_session(SessionEvent::Notice("Waiting.")).unwrap());
        let status = m.status();
        assert!(status.starts_with("Waiting for b1 · "));
        assert!(status.contains("no progress") && status.ends_with("2 background tasks"));
        m.consume(task("b1", EventState::Finished));
        assert!(m.status().starts_with("Waiting for b2 · "));
        assert!(!m.status().contains("no progress"));
        m.consume(task("b2", EventState::Lost));
        assert!(
            m.status()
                .starts_with("Waiting for background tasks · turn")
        );
        m.consume(Event::Step(3));
        assert!(m.status().starts_with("Waiting for model · turn"));
        m.consume(task("b3", EventState::Started));
        m.consume(Event::End(Err("Canceled".into())));
        assert!(m.status().is_empty());
        assert_eq!(m.working_rows().count(), 0);
    }

    #[test]
    fn retry_replaces_only_current_draft() {
        let mut m = Model::new("mock".into());
        m.begin("first".into(), &[]);
        m.consume(Event::Text("old answer".into()));
        m.consume(Event::End(Ok("old answer".into())));
        m.begin("second".into(), &[]);
        m.consume(Event::Text("bad draft".into()));
        m.consume(Event::Retry("Retrying".into()));
        let text = |m: &mut Model| {
            m.rows(80)
                .iter()
                .map(|r| r.line.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text(&mut m).contains("Interrupted · retrying"));
        assert!(!text(&mut m).contains("bad draft"));
        m.consume(Event::Text("new answer".into()));
        m.consume(Event::End(Ok("new answer".into())));
        let s = text(&mut m);
        assert!(s.contains("old answer") && s.contains("new answer"));
        assert_eq!(s.matches("new answer").count(), 1);
        assert!(!s.contains("Interrupted"));
    }
}
