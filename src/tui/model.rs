use super::{
    editor::{clean, fit, wrap},
    history::{History, ordinary_user},
    markdown::{dim, render},
};
use crate::{
    provider::{StreamEvent, Usage},
    session::SessionEvent,
};
use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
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
    Step(usize),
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
            SessionEvent::RunEnd { result, .. } => Self::RunEnd {
                ok: result.ok,
                output: run_output(
                    &result.logs,
                    result.value.as_deref(),
                    result.error.as_deref(),
                    result.truncated,
                    result.full_output.as_deref(),
                ),
            },
            SessionEvent::Usage(u) => Self::Usage(u.clone()),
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

enum Block {
    User {
        text: String,
        images: Vec<String>,
    },
    Answer(String),
    Run {
        script: String,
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
    block: Block,
    cache: Option<(usize, bool, Vec<Row>)>,
}
pub struct Model {
    entries: Vec<Entry>,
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
    pub new_output: bool,
    pub title: String,
}

impl Model {
    pub fn new(title: String) -> Self {
        Self {
            entries: vec![],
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
            new_output: false,
            title,
        }
    }
    fn push(&mut self, block: Block) -> usize {
        let i = self.entries.len();
        self.entries.push(Entry { block, cache: None });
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
                            let (ok, output) = restored_output(result);
                            self.push(Block::Run {
                                script: script.into(),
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
    pub fn follow(&mut self) {
        self.offset = None;
        self.new_output = false;
    }
    pub fn clear(&mut self) {
        let simple = self.simple;
        *self = Self::new(self.title.clone());
        self.simple = simple;
    }
    fn changed(&mut self, i: usize) {
        self.entries[i].cache = None;
        if self.offset.is_some() {
            self.new_output = true;
        }
    }
    fn phase(&mut self, name: &str) {
        self.phase = name.into();
        self.progress = Instant::now();
    }
    pub fn consume(&mut self, event: Event) {
        match event {
            Event::Step(n) => {
                self.steps = n;
                self.draft = None;
                self.phase("Waiting for model");
            }
            Event::Text(t) => {
                self.phase("Generating response");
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
            Event::Reasoning => self.phase("Thinking"),
            Event::Arguments => self.phase("Writing Run"),
            Event::Retry(reason) => {
                if let Some(i) = self.draft.take() {
                    self.entries[i].block = Block::Notice("Interrupted · retrying".into());
                    self.interrupted = Some(i);
                    self.changed(i);
                }
                self.phase(&reason);
            }
            Event::RunStart(script) => {
                self.draft = None;
                self.run = Some(self.push(Block::Run {
                    script,
                    output: None,
                    ok: true,
                    open: false,
                    full: false,
                }));
                self.runs += 1;
                self.phase("Running");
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
                self.phase("Waiting for model");
            }
            Event::Usage(u) => self.usage = u,
            Event::Prediction { .. }
            | Event::ModelSelected(_)
            | Event::SessionsListed(_)
            | Event::Status(_)
            | Event::SessionSelected(_) => {}
            Event::End(result) => {
                match result {
                    Ok(answer) => {
                        if let Some(i) = self.draft.take().or(self.interrupted.take()) {
                            self.entries[i].block = Block::Answer(answer);
                            self.changed(i);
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
                self.active = false;
                self.phase.clear();
            }
        }
    }
    pub fn status(&self) -> String {
        if self.new_output {
            return "New output below".into();
        }
        if !self.active {
            return String::new();
        }
        let mut s = format!("{} · {}", self.phase, time(self.started.elapsed()));
        if self.progress.elapsed().as_secs() >= 30 {
            s.push_str(&format!(" · no progress {}", time(self.progress.elapsed())));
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
                entry.cache = None;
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
    pub fn rows(&mut self, width: usize) -> Vec<&Row> {
        for (i, e) in self.entries.iter_mut().enumerate() {
            if !e
                .cache
                .as_ref()
                .is_some_and(|(w, simple, _)| *w == width && *simple == self.simple)
            {
                e.cache = Some((width, self.simple, layout(&e.block, i, width, self.simple)));
            }
        }
        self.entries
            .iter()
            .flat_map(|e| &e.cache.as_ref().unwrap().2)
            .collect()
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
            script,
            output,
            ok,
            open,
            full,
        } => {
            let title = if output.is_none() {
                "  Run · running"
            } else if !ok {
                "  Run · failed ✗"
            } else {
                "  Run"
            };
            add(
                Line::styled(
                    title,
                    if *ok {
                        dim()
                    } else {
                        Style::default().fg(Color::Red)
                    },
                ),
                Some(Toggle::Block(i)),
            );
            if *open {
                for (name, text) in [
                    ("Result", output.as_deref().unwrap_or("")),
                    ("Script", script.as_str()),
                ] {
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
        };
        let content = format!(
            "{}\n[2 Steps left in this Turn]",
            serde_json::to_string(&result).unwrap()
        );
        let restored = restored_output(&serde_json::json!({"content":content}));
        let Some(Event::RunEnd { ok, output }) = Event::from_session(SessionEvent::RunEnd {
            result: &result,
            output: "",
        }) else {
            panic!("missing Run preview")
        };
        assert_eq!(restored, (ok, output));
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
