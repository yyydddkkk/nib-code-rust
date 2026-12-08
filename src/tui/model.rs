use super::{
    editor::{clean, fit, wrap},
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
use std::time::{Duration, Instant};

pub enum Event {
    Step(usize),
    Text(String),
    Reasoning,
    Arguments,
    Retry(String),
    RunStart(String),
    RunEnd {
        ok: bool,
        output: String,
    },
    Usage(Usage),
    End(Result<String, String>),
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
            SessionEvent::RunEnd { result, .. } => {
                let mut parts = vec![result.logs.clone()];
                if let Some(v) = &result.value {
                    parts.push(format!("result: {v}"));
                }
                if let Some(e) = &result.error {
                    parts.push(e.clone());
                }
                if result.truncated {
                    parts.push("Run output truncated".into());
                }
                Self::RunEnd {
                    ok: result.ok,
                    output: parts.join("\n"),
                }
            }
            SessionEvent::Usage(u) => Self::Usage(u.clone()),
            _ => return None,
        })
    }
}

enum Block {
    User(String),
    Answer(String),
    Run {
        script: String,
        output: Option<String>,
        ok: bool,
        open: bool,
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

pub struct Row {
    pub line: Line<'static>,
    pub toggle: Option<usize>,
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
    pub fn begin(&mut self, prompt: String) {
        self.push(Block::User(prompt));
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
            Event::Prediction { .. } => {}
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
    pub fn toggle(&mut self, i: usize) {
        if let Some(entry) = self.entries.get_mut(i)
            && entry.block.toggle()
        {
            entry.cache = None;
        }
    }
    pub fn toggle_latest(&mut self) {
        if let Some(i) = self
            .entries
            .iter()
            .rposition(|e| matches!(e.block, Block::Run { .. } | Block::Failure { .. }))
        {
            self.toggle(i);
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
        Block::User(text) => {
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
            add(Line::styled("▎", Style::default().fg(Color::Blue)), None);
        }
        Block::Answer(text) => {
            for line in render(text, width) {
                add(line, None);
            }
            add(Line::default(), None);
        }
        Block::Notice(s) => add(Line::styled(fit(&clean(s), width), dim()), None),
        Block::Failure { message, open } => {
            add(
                Line::styled(
                    fit(
                        &format!("✗ {}", clean(message.lines().next().unwrap_or(""))),
                        width,
                    ),
                    Style::default().fg(Color::Red),
                ),
                Some(i),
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
                Some(i),
            );
            if *open {
                for (name, text) in [
                    ("Result", output.as_deref().unwrap_or("")),
                    ("Script", script.as_str()),
                ] {
                    add(Line::styled(format!("    {name}"), dim()), None);
                    for r in wrap(&clean(text), width.saturating_sub(6)) {
                        add(Line::raw(format!("      {}", r.text)), None);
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
    fn retry_replaces_only_current_draft() {
        let mut m = Model::new("mock".into());
        m.begin("first".into());
        m.consume(Event::Text("old answer".into()));
        m.consume(Event::End(Ok("old answer".into())));
        m.begin("second".into());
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
