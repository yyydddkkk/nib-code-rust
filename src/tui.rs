//! Presentation only: the caller owns Session and supplies events.
mod catalog;
mod editor;
mod history;
pub use history::History;
mod markdown;
mod model;
mod paths;
mod selection;
mod side;
mod switches;

use crate::session::log::SessionChoice;
use anyhow::Result;
pub use catalog::argument as model_argument;
use crossterm::{
    cursor::{Hide, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    execute,
    terminal::{
        self, BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen,
        LeaveAlternateScreen,
    },
};
use editor::{Editor, fit, wrap};
use markdown::dim;
pub use model::{Event, ModelSelection, SessionSelection};

pub fn effort_argument(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("/effort")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}
pub fn resume_argument(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("/resume")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

const EFFORTS: &[&str] = &[
    "default", "off", "none", "minimal", "low", "medium", "high", "xhigh", "max",
];
use model::Model;
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, BorderType, Borders},
};
use std::{
    io::{self, Stdout},
    path::PathBuf,
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};

pub enum Command {
    Submit {
        prompt: String,
        images: Vec<PathBuf>,
        turn: u64,
    },
    SelectModel {
        provider: String,
        model: String,
    },
    SelectEffort {
        effort: String,
    },
    Cancel,
    ListSessions,
    Status,
    Resume(String),
    Reset,
    Undo,
    Quit,
}

#[cfg(unix)]
struct ExitSignal {
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ids: Vec<signal_hook::SigId>,
}
#[cfg(unix)]
impl ExitSignal {
    fn install() -> Result<Self> {
        let mut guard = Self {
            flag: Default::default(),
            ids: vec![],
        };
        for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGHUP] {
            guard
                .ids
                .push(signal_hook::flag::register(signal, guard.flag.clone())?);
        }
        Ok(guard)
    }
    fn pending(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::Acquire)
    }
}
#[cfg(unix)]
impl Drop for ExitSignal {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

struct ScreenGuard;
impl ScreenGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            Hide
        )?;
        Ok(guard)
    }
}
impl Drop for ScreenGuard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            EndSynchronizedUpdate,
            Show,
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

const COMMANDS: &[(&str, &str)] = &[
    ("/new", "New Session"),
    ("/undo", "Restore files from latest edited Turn"),
    ("/resume", "Resume a Session"),
    ("/compact", "Compact context, optionally with focus"),
    ("/quit", "Exit"),
    ("/simple", "Toggle Simple mode"),
    ("/help", "Keyboard shortcuts"),
    ("/status", "Turn details"),
    ("/model", "Choose model"),
    ("/skills", "Choose or toggle skills for new sessions"),
    ("/mcp", "List or enable MCP servers for new sessions"),
    ("/plugins", "List or enable plugins for new sessions"),
    ("/effort", "Choose reasoning effort"),
    ("/image", "Select an image path for next message"),
    ("/btw", "Ask an isolated side question"),
    ("/image-clear", "Remove all selected images"),
];

const MAX_SKILL_ROWS: usize = 11;

fn cycle_selection(selected: &mut usize, code: KeyCode, len: usize) {
    let step = if code == KeyCode::Up { len - 1 } else { 1 };
    *selected = (*selected + step) % len;
}

enum Menu {
    Skills {
        start: usize,
        hits: switches::Completions,
    },
    Paths {
        start: usize,
        hits: Vec<paths::Entry>,
    },
    Slash(Vec<&'static str>),
    Models(Vec<catalog::Choice>),
    Sessions(Vec<SessionChoice>),
    Efforts,
    Switches(switches::Switches),
    Panel(Vec<String>),
    ModelDetails {
        qualified: String,
        lines: Vec<String>,
    },
}
impl Menu {
    fn len(&self) -> usize {
        match self {
            Self::Skills { hits, .. } => hits.len(),
            Self::Paths { hits, .. } => hits.len(),
            Self::Slash(h) => h.len(),
            Self::Models(h) => h.len(),
            Self::Sessions(h) => h.len(),
            Self::Efforts => EFFORTS.len(),
            Self::Switches(s) => s.len(),
            Self::Panel(h) | Self::ModelDetails { lines: h, .. } => h.len(),
        }
    }
    fn label(&self, i: usize) -> String {
        match self {
            Self::Skills { hits, .. } => hits.label(i),
            Self::Paths { hits, .. } => hits[i].label(),
            Self::Slash(h) => format!(
                "{}  {}",
                h[i],
                COMMANDS.iter().find(|(c, _)| *c == h[i]).unwrap().1
            ),
            Self::Models(h) => h
                .get(i)
                .map_or_else(|| "No matching catalog models".into(), |c| c.qualified()),
            Self::Sessions(h) => format!("{} · {}", &h[i].id[..8], model::safe_name(&h[i].preview)),
            Self::Efforts => format!("/effort {}", EFFORTS[i]),
            Self::Switches(s) => s.label(i),
            Self::Panel(h) | Self::ModelDetails { lines: h, .. } => h[i].clone(),
        }
    }
}

struct Ui {
    side: side::Side,
    model: Model,
    editor: Editor,
    index: paths::Index,
    root: PathBuf,
    denied: Vec<PathBuf>,
    menu: Option<Menu>,
    selected: usize,
    visible: Vec<Option<model::Toggle>>,
    sticky: Option<usize>,
    resized: bool,
    viewport: usize,
    total: usize,
    scroll_top: usize,
    width: usize,
    press: Option<(u16, u16)>,
    dragging_thumb: bool,
    selection: selection::Selection,
    model_label: String,
    selection_pending: bool,
    cancel_requested: bool,
    queued: std::collections::VecDeque<String>,
    input: Option<crate::session::TurnInput>,
    images: Vec<PathBuf>,
    turn: u64,
    ghost: Option<String>,
}
impl Ui {
    fn new(root: PathBuf, denied: Vec<PathBuf>, label: String) -> Self {
        let project = root.file_name().and_then(|p| p.to_str()).unwrap_or(".");
        Self {
            side: Default::default(),
            model: Model::new(format!("{project} · {label}")),
            editor: Editor::default(),
            index: paths::Index::default(),
            root,
            denied,
            menu: None,
            selected: 0,
            visible: vec![],
            sticky: None,
            resized: false,
            viewport: 0,
            total: 0,
            scroll_top: 0,
            width: 80,
            press: None,
            dragging_thumb: false,
            selection: Default::default(),
            model_label: label,
            selection_pending: false,
            cancel_requested: false,
            queued: Default::default(),
            input: None,
            images: vec![],
            turn: 0,
            ghost: None,
        }
    }
    fn update_menu(&mut self) {
        self.selected = 0;
        if let Some(query) = catalog::argument(self.editor.text.trim_start())
            && self.editor.text != "/model"
        {
            self.menu = Some(Menu::Models(catalog::choices(query)));
        } else if self.editor.text.starts_with('/')
            && !self.editor.text.contains(char::is_whitespace)
        {
            self.menu = Some(Menu::Slash(
                COMMANDS
                    .iter()
                    .filter(|(s, _)| s.starts_with(&self.editor.text))
                    .map(|(s, _)| *s)
                    .collect(),
            ));
        } else if let Some((start, query)) = paths::mention(&self.editor.text, self.editor.cursor)
            && self.editor.is_plain(start)
        {
            self.index.refresh(self.root.clone(), self.denied.clone());
            self.menu = Some(Menu::Paths {
                start,
                hits: paths::hits(&self.index.entries, query),
            });
        } else if let Some((start, query)) =
            switches::mention(&self.editor.text, self.editor.cursor)
            && self.editor.is_plain(start)
        {
            let mut hits = match self.menu.take() {
                Some(Menu::Skills { hits, .. }) => hits,
                _ => switches::Completions::discover(),
            };
            hits.filter(query);
            self.menu = Some(Menu::Skills { start, hits });
        } else {
            self.menu = None;
        }
    }
    fn status_panel(&mut self, mut lines: Vec<String>) {
        if self.model.steps == 0 && !self.model.active {
            lines.push("No completed turn yet.".into());
        } else {
            lines.push(format!(
                "{} steps · {} Runs",
                self.model.steps, self.model.runs
            ));
            lines.push(format!(
                "{} input · {} output tokens",
                self.model.usage.prompt_tokens, self.model.usage.completion_tokens
            ));
        }
        self.panel(
            lines
                .into_iter()
                .map(|line| model::safe_name(&line))
                .collect(),
        );
    }

    fn panel(&mut self, lines: Vec<String>) {
        self.menu = Some(Menu::Panel(lines));
        self.selected = 0;
    }
    fn model_details(&mut self, qualified: String, mut lines: Vec<String>) {
        lines.push(if self.model.active {
            "Turn running · retry selection when it ends".into()
        } else {
            "Enter select · Esc cancel".into()
        });
        self.editor.clear();
        self.menu = Some(Menu::ModelDetails { qualified, lines });
        self.selected = 0;
    }
    fn confirm_model(&mut self, qualified: String, tx: &impl Fn(Command)) {
        if self.model.active || self.selection_pending {
            self.panel(vec![
                "Turn running or model selection pending · retry when idle".into(),
            ]);
            return;
        }
        let Some((provider, model)) = qualified.split_once('/') else {
            return;
        };
        self.selection_pending = true;
        self.ghost = None;
        self.turn += 1; // invalidate old prediction generations
        tx(Command::SelectModel {
            provider: provider.into(),
            model: model.into(),
        });
    }
    fn confirm_effort(&mut self, effort: &str, tx: &impl Fn(Command)) {
        if self.model.active || self.selection_pending {
            self.panel(vec![
                "Turn running or model selection pending · retry when idle".into(),
            ]);
            return;
        }
        if nib::config::Effort::parse(effort).is_err() {
            self.panel(vec![
                "Invalid effort · use /effort to choose a level".into(),
            ]);
            return;
        }
        self.selection_pending = true;
        self.ghost = None;
        self.turn += 1;
        tx(Command::SelectEffort {
            effort: effort.into(),
        });
    }
    fn model_selected(&mut self, result: Result<ModelSelection, String>) {
        self.selection_pending = false;
        match result {
            Ok(ModelSelection { label, fresh }) => {
                if fresh {
                    self.model.clear();
                    self.images.clear();
                    self.selection = Default::default();
                    self.scroll_top = 0;
                    self.ghost = None;
                }
                let project = self
                    .root
                    .file_name()
                    .and_then(|p| p.to_str())
                    .unwrap_or(".");
                self.model.title = format!("{project} · {label}");
                self.model_label = label.clone();
                self.model.consume(Event::Notice(format!(
                    "Selected model · {label}{}",
                    if fresh { " · new Session" } else { "" }
                )));
            }
            Err(error) => self
                .model
                .consume(Event::Notice(format!("Could not select model: {error}"))),
        }
    }
    fn confirm_resume(&mut self, id: String, tx: &impl Fn(Command)) {
        if self.model.active || self.selection_pending {
            self.panel(vec![
                "Turn running or selection pending · retry when idle".into(),
            ]);
            return;
        }
        self.selection_pending = true;
        self.ghost = None;
        self.turn += 1;
        tx(Command::Resume(id));
    }

    fn sessions_listed(&mut self, result: Result<Vec<SessionChoice>, String>) {
        self.selection_pending = false;
        match result {
            Ok(choices) if choices.is_empty() => {
                self.panel(vec!["No Sessions for this directory".into()])
            }
            Ok(choices) if self.editor.text.is_empty() => {
                self.menu = Some(Menu::Sessions(choices));
                self.selected = 0;
            }
            Ok(_) => {}
            Err(error) => self
                .model
                .consume(Event::Notice(format!("Could not list Sessions: {error}"))),
        }
    }

    fn session_selected(&mut self, result: Result<Option<SessionSelection>, String>) {
        self.selection_pending = false;
        match result {
            Ok(Some(SessionSelection {
                id,
                label,
                history,
                resumed,
            })) => {
                self.model.clear();
                self.model.restore(&history);
                self.editor.restore_history(history.prompts());
                self.images.clear();
                self.reset_mouse();
                self.scroll_top = 0;
                self.ghost = None;
                self.queued.clear();
                self.menu = None;
                let project = self
                    .root
                    .file_name()
                    .and_then(|p| p.to_str())
                    .unwrap_or(".");
                self.model.title = format!("{project} · {label}");
                self.model_label = label;
                self.model.consume(Event::Notice(format!(
                    "{} session {}",
                    if resumed { "resumed" } else { "new" },
                    &id[..8]
                )));
            }
            Ok(None) => self
                .model
                .consume(Event::Notice("Already in this session".into())),
            Err(error) => self
                .model
                .consume(Event::Notice(format!("Could not open session: {error}"))),
        }
    }

    fn start(&mut self, prompt: String, images: Vec<PathBuf>, tx: &impl Fn(Command)) {
        self.turn += 1;
        self.ghost = None;
        self.selection = Default::default();
        self.model.begin(prompt.clone(), &images);
        tx(Command::Submit {
            prompt,
            images,
            turn: self.turn,
        });
    }
    fn finish_turn(&mut self, result: Result<String, String>, tx: &impl Fn(Command)) {
        self.input = None;
        // Escape may race a successful worker response. Never resend in that case.
        let restore = std::mem::take(&mut self.cancel_requested) || result.is_err();
        self.model.consume(Event::End(result));
        if self.queued.is_empty() {
            return;
        }
        if restore {
            let count = self.queued.len();
            self.selection = Default::default();
            self.editor.restore_queued(self.queued.drain(..));
            self.update_menu();
            let plural = if count == 1 { "" } else { "s" };
            self.model.consume(Event::Notice(format!(
                "{count} queued message{plural} returned to input"
            )));
        } else {
            let prompt = editor::join_queued(self.queued.drain(..));
            if let Some(prompt) = prompt {
                self.start(prompt, vec![], tx);
            }
        }
    }
    fn prediction(&mut self, turn: u64, suggestion: Option<String>) {
        if turn == self.turn && !self.model.active {
            self.ghost = suggestion
                .filter(|s| !s.trim().is_empty() && s.trim() != "NONE" && !s.contains('\n'));
        }
    }
    fn submit(&mut self, tx: &impl Fn(Command)) -> bool {
        if self.selection_pending {
            return true; // keep the draft; never send it with an uncertain identity
        }
        let text = self.editor.text.trim();
        if let Some(question) = side::argument(text) {
            if !self.images.is_empty() || self.editor.has_pastes() {
                self.panel(vec!["Side requests accept plain text only".into()]);
                return true;
            }
            if let Err(error) = self.side.start(question) {
                self.panel(vec![error.to_string()]);
            }
            self.editor.clear();
            return true;
        }
        if let Some(menu) = switches::command(text) {
            self.editor.clear();
            self.selected = 0;
            self.menu = Some(menu);
            return true;
        }
        // A catalog command is always local, even with no matches, after Esc,
        // after bracketed paste, or while a Turn is active.
        if let Some(query) = catalog::argument(text) {
            let hits = catalog::choices(query);
            if hits.is_empty()
                && let Some((provider, model)) = query.split_once('/')
                && !provider.is_empty()
                && !model.is_empty()
                && !query.contains(char::is_whitespace)
            {
                self.model_details(
                    query.into(),
                    vec![
                        "Explicit model · active model unchanged".into(),
                        query.into(),
                        "Resolved settings will be validated on selection".into(),
                    ],
                );
                return true;
            }
            if query.is_empty() {
                self.editor.clear();
                self.editor.insert("/model ");
            }
            self.menu = Some(Menu::Models(hits));
            self.selected = 0;
            return true;
        }
        if let Some(effort) = effort_argument(text) {
            let effort = effort.to_owned();
            self.editor.clear();
            if effort.is_empty() {
                self.menu = Some(Menu::Efforts);
                self.selected = EFFORTS
                    .iter()
                    .position(|e| {
                        self.model_label
                            .rsplit_once(" · ")
                            .is_some_and(|(_, value)| value == *e)
                    })
                    .unwrap_or(0);
            } else {
                self.confirm_effort(&effort, tx);
            }
            return true;
        }
        if let Some(id) = resume_argument(text) {
            let id = id.to_owned();
            self.editor.clear();
            if self.model.active {
                self.panel(vec!["Turn running · retry command when it ends".into()]);
            } else if id.is_empty() {
                self.selection_pending = true;
                tx(Command::ListSessions);
            } else {
                self.confirm_resume(id, tx);
            }
            return true;
        }
        // Selection is a local command, never inferred from paste, a mention,
        // history labels, or model output. The worker imports only on Send.
        if let Some(path) = text.strip_prefix("/image")
            && (path.is_empty() || path.starts_with(char::is_whitespace))
        {
            let path = path.trim();
            let mut notice = None;
            if !path.is_empty() {
                if path.contains(char::is_control) || self.editor.has_pastes() {
                    notice = Some("Use one literal image path per command".into());
                } else if self.images.len() >= nib::image::MAX_PER_RUN {
                    notice = Some("At most 4 images per message".into());
                } else {
                    self.images.push(self.root.join(path));
                }
            }
            self.editor.clear();
            let mut lines = vec![notice.unwrap_or_else(|| {
                "Usage: /image <path> · /image-clear removes selections".into()
            })];
            lines.extend(self.images.iter().enumerate().map(|(i, p)| {
                format!(
                    "[Image #{}] {}",
                    i + 1,
                    model::safe_name(&p.to_string_lossy())
                )
            }));
            self.panel(lines);
            return true;
        }
        match text {
            "/image-clear" => {
                self.images.clear();
                self.panel(vec!["Image selections cleared".into()]);
            }
            "/quit" => return false,
            "/simple" => self.model.simple = !self.model.simple,
            "/new" => {
                if self.model.active {
                    self.panel(vec!["Turn running · retry command when it ends".into()]);
                } else {
                    self.selection_pending = true;
                    self.turn += 1;
                    self.ghost = None;
                    tx(Command::Reset);
                }
            }
            "/undo" => {
                if self.model.active {
                    self.panel(vec!["Turn running · retry command when it ends".into()]);
                } else {
                    self.selection_pending = true;
                    tx(Command::Undo);
                }
            }
            "/help" => self.panel(vec![
                "Enter send · Shift+Enter newline".into(),
                "Ctrl+O toggle Run · Ctrl+S toggle Simple mode".into(),
                "PgUp/PgDn scroll · Ctrl+Home/End top/live · Esc cancel".into(),
                "/skills · /mcp · /plugins · Space toggle for new sessions".into(),
                "/image <path> select · /image-clear remove selections".into(),
                "/resume <id or prefix> · /resume opens the Session picker".into(),
            ]),
            "/status" => {
                if self.model.active {
                    self.status_panel(vec![self.model_label.clone()]);
                } else {
                    self.selection_pending = true;
                    tx(Command::Status);
                }
            }
            _ if text.is_empty() => return true,
            _ if !self.images.is_empty()
                && (text == "/compact"
                    || text
                        .strip_prefix("/compact")
                        .is_some_and(|s| s.starts_with(char::is_whitespace))) =>
            {
                self.panel(vec![
                    "Compaction accepts text only · /image-clear first".into(),
                ]);
                return true;
            }
            _ if self.model.active && !self.images.is_empty() => {
                self.panel(vec!["Turn running · send images when idle".into()]);
                return true;
            }
            _ if self.model.active => {
                let prompt = self.editor.take();
                if let Some(input) = &self.input
                    && !input.queue(&prompt)
                {
                    // Once a prompt is deferred, later ones cannot overtake it.
                    self.input = None;
                }
                self.queued.push_back(prompt);
                return true;
            }
            _ => {
                let prompt = self.editor.take();
                let images = std::mem::take(&mut self.images);
                self.start(prompt, images, tx);
                return true;
            }
        }
        self.editor.clear();
        true
    }
    fn scroll(&mut self, delta: isize) {
        let max = self.total.saturating_sub(self.viewport);
        let next = self.scroll_top.saturating_add_signed(delta).min(max);
        self.scroll_top = next;
        if next >= max && !self.selection.dragging && self.selection.range().is_none() {
            self.model.follow();
        } else {
            self.model.pin(next);
        }
    }
    fn key(&mut self, k: KeyEvent, tx: &impl Fn(Command)) -> bool {
        if k.kind == KeyEventKind::Release {
            return true;
        }
        if self.side.key(k.code) {
            return true;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        if k.code == KeyCode::Tab
            && self.menu.is_none()
            && self.editor.text.is_empty()
            && let Some(ghost) = self.ghost.take()
        {
            self.editor.insert(&ghost);
            return true;
        }
        match (k.code, ctrl, shift) {
            (KeyCode::Char('c'), true, _) | (KeyCode::Esc, _, _) => {
                // An unmatched $word caches discovery but has no visible menu to dismiss.
                if self
                    .menu
                    .take()
                    .is_some_and(|m| !matches!(m, Menu::Skills { ref hits, .. } if hits.len() == 0))
                {
                    return true;
                }
                if self.model.active {
                    self.cancel_requested = true;
                    tx(Command::Cancel);
                } else if ctrl {
                    self.editor.clear();
                    self.images.clear();
                }
                return true;
            }
            (KeyCode::Char('d'), true, _) if self.editor.text.is_empty() && !self.model.active => {
                return false;
            }
            (KeyCode::Char('u'), true, _) => {
                self.editor.clear();
                self.images.clear();
                self.menu = None;
                return true;
            }
            (KeyCode::Home, true, _) | (KeyCode::End, true, _) => {
                self.reset_mouse();
                if k.code == KeyCode::Home {
                    self.scroll_top = 0;
                    self.model.pin(0);
                } else {
                    self.scroll_top = self.total.saturating_sub(self.viewport);
                    self.model.follow();
                }
                return true;
            }
            (KeyCode::Char('s'), true, _) => {
                self.reset_mouse();
                self.model.simple = !self.model.simple;
                return true;
            }
            (KeyCode::Char('o'), true, _) => {
                self.reset_mouse();
                self.model.toggle_latest();
                return true;
            }
            (KeyCode::PageUp, _, _) => {
                self.scroll(-(self.viewport.max(2) as isize - 1));
                return true;
            }
            (KeyCode::PageDown, _, _) => {
                self.scroll(self.viewport.max(2) as isize - 1);
                return true;
            }
            _ => {}
        }
        if let Some(Menu::Switches(menu)) = &mut self.menu {
            if !ctrl && let Some(mention) = menu.key(k.code, &mut self.selected) {
                self.editor.clear();
                self.editor.insert(&mention);
                self.menu = None;
            }
            return true;
        }
        if k.code == KeyCode::Enter
            && !shift
            && matches!(self.menu, Some(Menu::ModelDetails { .. }))
        {
            let Some(Menu::ModelDetails { qualified, .. }) = self.menu.take() else {
                unreachable!()
            };
            self.confirm_model(qualified, tx);
            return true;
        }
        if let Some(menu) = &self.menu
            && menu.len() > 0
            && !matches!(menu, Menu::Panel(_) | Menu::ModelDetails { .. })
        {
            match k.code {
                KeyCode::Up | KeyCode::Down if matches!(menu, Menu::Skills { .. }) => {
                    cycle_selection(&mut self.selected, k.code, menu.len());
                    return true;
                }
                KeyCode::Up => {
                    self.selected = self.selected.saturating_sub(1);
                    return true;
                }
                KeyCode::Down => {
                    self.selected = (self.selected + 1).min(menu.len() - 1);
                    return true;
                }
                KeyCode::Enter | KeyCode::Tab if !shift => match self.menu.take().unwrap() {
                    Menu::Skills { start, hits } => {
                        self.editor.replace(start, &hits.insertion(self.selected));
                        return true;
                    }
                    Menu::Paths { start, hits } => {
                        let e = &hits[self.selected];
                        self.editor.replace(start, &e.insertion());
                        if e.dir {
                            self.update_menu();
                        }
                        return true;
                    }
                    Menu::Slash(hits) => {
                        self.editor.clear();
                        self.editor.insert(hits[self.selected]);
                        return self.submit(tx);
                    }
                    Menu::Models(hits) => {
                        let choice = hits[self.selected];
                        if k.code == KeyCode::Tab {
                            self.editor.clear();
                            self.editor
                                .insert(&format!("/model {}", choice.qualified()));
                            self.update_menu();
                        } else {
                            self.model_details(choice.qualified(), choice.details());
                        }
                        return true;
                    }
                    Menu::Sessions(hits) => {
                        let id = hits[self.selected].id.clone();
                        self.editor.clear();
                        if k.code == KeyCode::Tab {
                            self.editor.insert(&format!("/resume {id}"));
                        } else {
                            self.confirm_resume(id, tx);
                        }
                        return true;
                    }
                    Menu::Efforts => {
                        let effort = EFFORTS[self.selected];
                        if k.code == KeyCode::Tab {
                            self.editor.clear();
                            self.editor.insert(&format!("/effort {effort}"));
                        } else {
                            self.confirm_effort(effort, tx);
                        }
                        return true;
                    }
                    Menu::Switches(_) | Menu::Panel(_) | Menu::ModelDetails { .. } => {
                        unreachable!()
                    }
                },
                _ => {}
            }
        }
        if matches!(self.menu, Some(Menu::Panel(_) | Menu::ModelDetails { .. })) {
            self.menu = None;
        }
        match (k.code, ctrl, shift) {
            (KeyCode::Enter, false, true) | (KeyCode::Char('j'), true, _) => {
                self.editor.insert("\n")
            }
            (KeyCode::Enter, _, _) => {
                self.menu = None;
                return self.submit(tx);
            }
            (KeyCode::Left, _, _) | (KeyCode::Char('b'), true, _) => self.editor.left(),
            (KeyCode::Right, _, _) | (KeyCode::Char('f'), true, _) => self.editor.right(),
            (KeyCode::Home, _, _) | (KeyCode::Char('a'), true, _) => self.editor.home(),
            (KeyCode::End, _, _) | (KeyCode::Char('e'), true, _) => self.editor.end(),
            (KeyCode::Backspace, _, _) => self.editor.backspace(),
            (KeyCode::Delete, _, _) => self.editor.delete(),
            (KeyCode::Up, _, _) => self.editor.vertical(self.width, true),
            (KeyCode::Down, _, _) => self.editor.vertical(self.width, false),
            (KeyCode::Char(c), false, _)
                if !k
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::SUPER) =>
            {
                self.editor.insert(&c.to_string())
            }
            _ => return true,
        }
        self.update_menu();
        true
    }
    fn reset_mouse(&mut self) {
        self.selection = Default::default();
        self.press = None;
        self.dragging_thumb = false;
    }
    fn point(&self, column: u16, row: u16) -> selection::Point {
        (
            // Sticky headings are disclosure controls. A drag to the top
            // must not silently include all the hidden lines above it.
            (self.scroll_top
                + (row as usize)
                    .max(usize::from(self.sticky.is_some()))
                    .min(self.viewport.saturating_sub(1)))
            .min(self.total.saturating_sub(1)),
            (column as usize).saturating_sub(1),
        )
    }
    fn copy_selection(&mut self) {
        use base64::Engine;
        use std::io::Write;
        if let Some(text) = self
            .selection
            .copy(|i| self.model.row(i).map(|row| row.line.to_string()))
        {
            let encoded = base64::engine::general_purpose::STANDARD.encode(text);
            let mut out = io::stdout().lock();
            let _ = write!(out, "\x1b]52;c;{encoded}\x1b\\");
            let _ = out.flush();
        }
    }
    fn input(&mut self, input: Input, tx: &impl Fn(Command)) -> bool {
        match input {
            Input::Key(k) => return self.key(k, tx),
            Input::Resize(_, _) => {
                self.resized = true;
                if self.selection.anchor.is_some()
                    && self.scroll_top == self.total.saturating_sub(self.viewport)
                {
                    self.model.follow();
                }
                self.reset_mouse();
                self.visible.clear();
                self.sticky = None;
                self.viewport = 0;
            }
            Input::Paste(s) => {
                self.menu = None;
                let text = s.replace("\r\n", "\n").replace('\r', "\n");
                // Keep side prompts literal: clearing them must not record an
                // editor history entry just to expand a collapsed paste.
                if side::argument(&self.editor.text).is_some()
                    || (self.editor.cursor == 0 && side::argument(&text).is_some())
                {
                    self.editor.insert(&text);
                } else {
                    self.editor.paste(&text);
                }
            }
            Input::Mouse(m) if self.side.wheel(m.row, m.kind) => {}
            Input::Mouse(m) => match m.kind {
                _ if self.viewport == 0 => {}
                MouseEventKind::ScrollUp => self.scroll(-3),
                MouseEventKind::ScrollDown => self.scroll(3),
                MouseEventKind::Down(MouseButton::Left) => {
                    self.press = Some((m.column, m.row));
                    self.dragging_thumb =
                        m.column as usize == self.width + 5 && (m.row as usize) < self.viewport;
                    if !self.dragging_thumb
                        && (m.row as usize) < self.viewport
                        && !(m.row == 0 && self.sticky.is_some())
                    {
                        self.selection = selection::Selection {
                            anchor: Some(self.point(m.column, m.row)),
                            end: None,
                            dragging: true,
                        };
                        self.model.pin(self.scroll_top);
                    } else {
                        self.selection = Default::default();
                    }
                }
                MouseEventKind::Drag(MouseButton::Left) => {
                    if self.dragging_thumb {
                        let max = self.total.saturating_sub(self.viewport);
                        let next = (m.row as usize * max / self.viewport.saturating_sub(1).max(1))
                            .min(max);
                        self.scroll_top = next;
                        if next == max {
                            self.model.follow();
                        } else {
                            self.model.pin(next);
                        }
                    } else if self.selection.dragging {
                        self.selection.end = Some(self.point(m.column, m.row));
                    }
                    self.press = None;
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    if self.selection.dragging {
                        let point = self.point(m.column, m.row);
                        self.selection.end = Some(point);
                        self.selection.dragging = false;
                        if self.selection.range().is_none() {
                            self.selection = Default::default();
                            if self.scroll_top == self.total.saturating_sub(self.viewport) {
                                self.model.follow();
                            }
                        }
                    }
                    // Finish click selection before requesting disclosure focus:
                    // returning to follow mode must not discard that request.
                    if !self.dragging_thumb
                        && self.press == Some((m.column, m.row))
                        && let Some(Some(i)) = self.visible.get(m.row as usize)
                    {
                        self.model.toggle(*i);
                    }
                    self.press = None;
                    self.dragging_thumb = false;
                }
                MouseEventKind::Up(MouseButton::Right) => self.copy_selection(),
                _ => {}
            },
            _ => {}
        }
        true
    }
    fn draw(&mut self, terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
        execute!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
        // SIGWINCH can coalesce a shrink and grow back to the same size.
        // Ratatui's autoresize alone would then diff against a stale screen.
        let result = if std::mem::take(&mut self.resized) {
            terminal.clear()
        } else {
            Ok(())
        };
        let result = result.and_then(|()| self.paint(terminal));
        // Always release synchronized updates, including after a write error.
        let end = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
        result?;
        end?;
        Ok(())
    }
    fn paint(&mut self, terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> io::Result<()> {
        terminal
            .draw(|f| {
                let a = f.area();
                let w = a.width as usize;
                let h = a.height as usize;
                if w < 8 || h < 4 {
                    self.viewport = 0;
                    self.visible.clear();
                    self.reset_mouse();
                    return;
                }
                let h = self.side.draw(f, a);
                self.width = w - 6;
                let editor_rows = wrap(&self.editor.text, self.width);
                let (cy, cx) = self.editor.position(&editor_rows);
                let panel_h = self.menu.as_ref().map_or(0, |m| {
                    let len = match m {
                        Menu::Skills { .. } => m.len().min(MAX_SKILL_ROWS),
                        Menu::Switches(menu) => menu.visible_len(),
                        Menu::Models(_) => m.len().max(1),
                        _ => m.len(),
                    };
                    len.min(h / 2).min(h.saturating_sub(4))
                });
                let edit_h = editor_rows
                    .len()
                    .min((h - panel_h).saturating_sub(3).max(1))
                    .min((h / 3).max(1));
                self.editor.top = self.editor.top.min(cy).max((cy + 1).saturating_sub(edit_h));
                let box_y = h - panel_h - edit_h - 2;
                let mut status = if self.selection_pending {
                    "Selection pending…".into()
                } else {
                    self.model.status()
                };
                if !self.queued.is_empty() {
                    status.push_str(&format!(" · {} queued", self.queued.len()));
                }
                let reserve = usize::from(h >= 8 || !status.is_empty());
                // Pending work is transient, not transcript history. Keep previews
                // bounded even for large pastes and leave room for the transcript.
                let available = box_y.saturating_sub(reserve + usize::from(!status.is_empty()));
                let limit = (available / 2).min(6);
                let queued = self.queued.len().min(limit.div_ceil(2));
                let pending = self
                    .model
                    .working_rows()
                    .take(limit - queued)
                    .chain(self.queued.iter().take(queued).map(|text| {
                        let preview: String = text
                            .chars()
                            .take(w)
                            .map(|c| if c.is_control() { ' ' } else { c })
                            .collect();
                        format!("▎ {} · queued", fit(&preview, w.saturating_sub(13)))
                    }))
                    .collect::<Vec<_>>();
                self.viewport = available - pending.len();
                for (i, line) in pending.iter().enumerate() {
                    f.render_widget(
                        Line::styled(fit(line, w - 2), dim()),
                        Rect::new(1, (self.viewport + i) as u16, a.width - 2, 1),
                    );
                }
                let simple = self.model.simple;
                let title = self.model.title.clone();
                self.total = self.model.reflow(w - 2, self.viewport);
                let max = self.total.saturating_sub(self.viewport);
                self.scroll_top = self.model.offset.unwrap_or(max).min(max);
                self.sticky = if self.viewport > 1 {
                    self.model.sticky_heading(self.scroll_top)
                } else {
                    None
                };
                self.visible.clear();
                if self.total == 0 && self.viewport > 0 {
                    f.render_widget(
                        Line::styled(fit(&title, w - 2), dim()),
                        Rect::new(1, 0, a.width - 2, 1),
                    );
                }
                for y in 0..self.viewport {
                    let index = if y == 0 {
                        self.sticky.unwrap_or(self.scroll_top)
                    } else {
                        self.scroll_top + y
                    };
                    let Some(row) = self.model.row(index) else {
                        break;
                    };
                    self.visible.push(row.toggle);
                    f.render_widget(row.line.clone(), Rect::new(1, y as u16, a.width - 2, 1));
                    if let Some(((first, start), (last, end))) = self.selection.range()
                        && index >= first
                        && index <= last
                    {
                        let lo = if index == first { start } else { 0 };
                        let hi = if index == last { end + 1 } else { w - 2 };
                        for col in lo.min(w - 2)..hi.min(w - 2) {
                            f.buffer_mut()[(1 + col as u16, y as u16)]
                                .set_style(Style::default().add_modifier(Modifier::REVERSED));
                        }
                    }
                }
                if max > 0 && self.viewport > 0 {
                    let thumb = self.scroll_top * self.viewport.saturating_sub(1) / max;
                    f.render_widget(
                        Line::styled("▐", dim()),
                        Rect::new(a.width - 1, thumb as u16, 1, 1),
                    );
                }
                if reserve > 0 && !status.is_empty() && box_y > 0 {
                    let style = if status.starts_with("Retrying") || status.contains("no progress")
                    {
                        Style::default().fg(Color::Yellow)
                    } else {
                        dim()
                    };
                    f.render_widget(
                        Line::styled(fit(&status, w - 2), style),
                        Rect::new(1, (box_y - 1) as u16, a.width - 2, 1),
                    );
                }
                let mut frame = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(dim());
                if let Some(Menu::Switches(menu)) = &self.menu {
                    frame = frame.title_top(Line::styled(fit(&menu.hint(), w - 2), dim()));
                } else if matches!(self.menu, Some(Menu::Models(_))) {
                    frame = frame.title_top(Line::styled(
                        fit(" Local catalog · Enter for details ", w - 2),
                        dim(),
                    ));
                } else if matches!(self.menu, Some(Menu::Sessions(_))) {
                    frame = frame.title_top(Line::styled(
                        fit(" Recent Sessions · Enter resume ", w - 2),
                        dim(),
                    ));
                } else if !self.images.is_empty() {
                    frame = frame.title_top(Line::styled(
                        fit(
                            &format!(" {} selected image(s) · /image to list ", self.images.len()),
                            w - 2,
                        ),
                        dim(),
                    ));
                }
                if !simple && w > 12 {
                    frame = frame.title_bottom(
                        Line::styled(format!(" {} ", fit(&self.model_label, w - 8)), dim())
                            .right_aligned(),
                    );
                }
                f.render_widget(
                    frame,
                    Rect::new(0, box_y as u16, a.width, (edit_h + 2) as u16),
                );
                let y = box_y + 1;
                let suggestion = match &self.menu {
                    Some(Menu::Switches(menu)) => menu.notice(),
                    _ => self.ghost.as_deref(),
                };
                if self.editor.text.is_empty() && (suggestion.is_some() || !simple) {
                    f.render_widget(
                        Line::styled(
                            fit(
                                suggestion.unwrap_or("Ask about this project · / for commands"),
                                self.width,
                            ),
                            dim(),
                        ),
                        Rect::new(3, y as u16, self.width as u16, 1),
                    );
                } else {
                    for (i, row) in editor_rows
                        .iter()
                        .skip(self.editor.top)
                        .take(edit_h)
                        .enumerate()
                    {
                        f.render_widget(
                            Line::raw(row.text.clone()),
                            Rect::new(3, (y + i) as u16, self.width as u16, 1),
                        );
                    }
                }
                if let Some(menu) = &self.menu {
                    let top = self.selected.saturating_sub(panel_h.saturating_sub(1));
                    for i in 0..panel_h {
                        let index = top + i;
                        let style = if index == self.selected
                            && menu.len() > 0
                            && !matches!(menu, Menu::Panel(_) | Menu::ModelDetails { .. })
                        {
                            Style::default().add_modifier(Modifier::REVERSED)
                        } else {
                            Style::default()
                        };
                        f.render_widget(
                            Line::styled(format!("  {}", fit(&menu.label(index), w - 4)), style),
                            Rect::new(0, (h - panel_h + i) as u16, a.width, 1),
                        );
                    }
                }
                f.set_cursor_position((
                    (3 + cx.min(self.width)) as u16,
                    (y + cy - self.editor.top) as u16,
                ));
            })
            .map(|_| ())
    }
}

/// Run on the terminal thread. Model requests are exclusively the caller's responsibility.
pub fn run(
    root: PathBuf,
    denied: Vec<PathBuf>,
    label: String,
    history: History,
    tx: impl Fn(Command),
    rx: Receiver<Event>,
) -> Result<()> {
    #[cfg(unix)]
    let signals = ExitSignal::install()?;
    let _guard = ScreenGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut ui = Ui::new(root, denied, label);
    ui.model.restore(&history);
    ui.editor.restore_history(history.prompts());
    let mut last = Instant::now();
    let mut dirty = true;
    loop {
        #[cfg(unix)]
        if signals.pending() {
            tx(Command::Quit);
            return Ok(());
        }
        // Bound each drain so a burst cannot starve input.
        for _ in 0..256 {
            match rx.try_recv() {
                Ok(Event::SideFactory(factory)) => ui.side.factory = Some(factory),
                Ok(Event::Prediction { turn, suggestion }) => {
                    ui.prediction(turn, suggestion);
                    dirty = true;
                }
                Ok(Event::ModelSelected(result)) => {
                    ui.model_selected(result);
                    dirty = true;
                }
                Ok(Event::Status(lines)) => {
                    ui.selection_pending = false;
                    ui.status_panel(lines);
                    dirty = true;
                }
                Ok(Event::UndoResult(text)) => {
                    ui.selection_pending = false;
                    ui.model.consume(Event::Notice(text));
                    dirty = true;
                }
                Ok(Event::SessionsListed(result)) => {
                    ui.sessions_listed(result);
                    dirty = true;
                }
                Ok(Event::SessionSelected(result)) => {
                    ui.session_selected(result);
                    dirty = true;
                }
                Ok(Event::InputReady(input)) => {
                    if ui.queued.iter().all(|text| input.queue(text)) {
                        ui.input = Some(input);
                    }
                }
                Ok(Event::Interjections(count)) => {
                    for text in ui.queued.drain(..count) {
                        ui.model.interjection(text);
                    }
                    dirty = true;
                }
                Ok(Event::End(result)) => {
                    ui.finish_turn(result, &tx);
                    dirty = true;
                }
                Ok(event) => {
                    ui.model.consume(event);
                    dirty = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Ok(()),
            }
        }
        dirty |= ui.side.poll();
        if ui.index.poll() && matches!(ui.menu, Some(Menu::Paths { .. })) {
            ui.update_menu();
            dirty = true;
        }
        if dirty || ui.model.active && last.elapsed() >= Duration::from_millis(100) {
            ui.draw(&mut terminal)?;
            dirty = false;
            last = Instant::now();
        }
        if event::poll(Duration::from_millis(16))? {
            for _ in 0..128 {
                if !ui.input(event::read()?, &tx) {
                    tx(Command::Quit);
                    return Ok(());
                }
                dirty = true;
                if !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn escape_prevents_resend_even_if_turn_finishes_successfully() {
        let mut ui = Ui::new("/fixture".into(), vec![], "mock".into());
        let commands = std::cell::RefCell::new(vec![]);
        let tx = |c| commands.borrow_mut().push(c);
        ui.start("active".into(), vec![], &tx);
        ui.editor.insert("queued");
        ui.submit(&tx);
        ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        ui.finish_turn(Ok("done".into()), &tx);
        assert!(matches!(
            commands.borrow().as_slice(),
            [Command::Submit { .. }, Command::Cancel]
        ));
        assert!(ui.queued.is_empty());
        assert_eq!(ui.editor.text, "queued");
        assert!(!ui.model.active);
    }

    #[test]
    fn image_selection_is_explicit_and_cannot_join_queued_text() {
        use std::cell::RefCell;
        let mut ui = Ui::new("/fixture".into(), vec![], "mock".into());
        let commands = RefCell::new(vec![]);
        let tx = |c| commands.borrow_mut().push(c);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        ui.input(Input::Paste("not a selected.png".into()), &tx);
        ui.key(enter, &tx);
        assert!(
            matches!(commands.borrow().last(), Some(Command::Submit { images, .. }) if images.is_empty())
        );
        ui.editor.insert("queued text");
        ui.key(enter, &tx);
        assert_eq!(ui.queued.front().unwrap(), "queued text");
        for _ in 0..5 {
            ui.editor.insert("/image path with spaces.png");
            ui.key(enter, &tx);
        }
        assert_eq!(ui.images.len(), 4);
        assert_eq!(ui.images[0], PathBuf::from("/fixture/path with spaces.png"));
        ui.editor.insert("image prompt");
        ui.key(enter, &tx);
        assert_eq!(ui.editor.text, "image prompt");
        assert_eq!(ui.queued.len(), 1);
        assert_eq!(commands.borrow().len(), 1);
        ui.finish_turn(Ok("done".into()), &tx);
        assert!(
            matches!(commands.borrow().last(), Some(Command::Submit { images, .. }) if images.is_empty())
        );
        assert_eq!(ui.images.len(), 4);
        ui.model.consume(Event::End(Ok("done".into())));
        ui.key(enter, &tx);
        assert!(
            matches!(commands.borrow().last(), Some(Command::Submit { prompt, images, .. }) if prompt == "image prompt" && images.len() == 4)
        );
        assert!(ui.images.is_empty());
    }

    #[test]
    fn selected_images_clear_with_draft_or_fresh_session_only() {
        let mut ui = Ui::new("/fixture".into(), vec![], "mock".into());
        let tx = |_: Command| panic!("must stay local");
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        ui.editor.insert("/image shot.png");
        ui.key(enter, &tx);
        ui.model_selected(Ok(ModelSelection {
            label: "mock · high".into(),
            fresh: false,
        }));
        assert_eq!(ui.images.len(), 1);
        ui.model_selected(Err("selection failed".into()));
        assert_eq!(ui.images.len(), 1);
        ui.editor.insert("/compact");
        ui.key(enter, &tx);
        assert_eq!(ui.images.len(), 1);
        ui.key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &tx,
        );
        assert!(ui.images.is_empty());
        ui.editor.insert("/image another.png");
        ui.key(enter, &tx);
        ui.model_selected(Ok(ModelSelection {
            label: "other".into(),
            fresh: true,
        }));
        assert!(ui.images.is_empty());
    }

    #[test]
    fn catalog_selection_never_submits_or_queues_even_during_turn() {
        let mut ui = Ui::new(".".into(), vec![], "mock".into());
        let tx = |_: Command| panic!("catalog interaction must stay in UI");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        ui.model.active = true;
        ui.editor.insert("/model GPT-6.1-T");
        ui.update_menu();
        ui.key(key(KeyCode::Down), &tx);
        ui.key(key(KeyCode::Tab), &tx);
        assert_eq!(ui.editor.text, "/model openai/gpt-6.1-terra");
        ui.key(key(KeyCode::Enter), &tx);
        assert!(
            matches!(&ui.menu, Some(Menu::ModelDetails { lines, .. }) if lines[1] == "openai/gpt-6.1-terra")
        );
        assert!(ui.editor.text.is_empty());
        ui.key(key(KeyCode::Esc), &tx);
        ui.input(Input::Paste("/model unknown".into()), &tx);
        ui.key(key(KeyCode::Enter), &tx);
        assert!(matches!(&ui.menu, Some(Menu::Models(hits)) if hits.is_empty()));
        ui.key(key(KeyCode::Esc), &tx);
        assert!(ui.menu.is_none());
        ui.key(key(KeyCode::Enter), &tx);
        assert!(ui.queued.is_empty());
        assert!(ui.model.active);
        assert_eq!(ui.model_label, "mock");
    }

    #[test]
    fn confirmed_selection_waits_for_session_ack_before_sending_draft() {
        use std::cell::RefCell;
        let mut ui = Ui::new(".".into(), vec![], "old".into());
        let commands = RefCell::new(vec![]);
        let tx = |command| commands.borrow_mut().push(command);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        ui.editor.insert("/model chat_completions/mock");
        ui.key(enter, &tx);
        assert!(commands.borrow().is_empty());
        ui.key(enter, &tx);
        assert!(matches!(
            commands.borrow().as_slice(),
            [Command::SelectModel { provider, model }] if provider == "chat_completions" && model == "mock"
        ));
        assert!(ui.selection_pending);
        assert_eq!(ui.model_label, "old");
        ui.editor.insert("unsent draft");
        ui.key(enter, &tx);
        assert_eq!(commands.borrow().len(), 1);
        assert_eq!(ui.editor.text, "unsent draft");
        assert!(ui.queued.is_empty());
        ui.model_selected(Err("unavailable".into()));
        assert_eq!(ui.model_label, "old");
        assert!(!ui.selection_pending);
        assert_eq!(ui.editor.text, "unsent draft");
        assert_eq!(commands.borrow().len(), 1);
        ui.key(enter, &tx);
        assert!(
            matches!(commands.borrow().last(), Some(Command::Submit { prompt, .. }) if prompt == "unsent draft")
        );
    }

    #[test]
    fn session_commands_never_queue_and_switch_waits_for_ack() {
        use std::cell::RefCell;
        let mut ui = Ui::new(".".into(), vec![], "old".into());
        let commands = RefCell::new(vec![]);
        let tx = |command| commands.borrow_mut().push(command);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        ui.model.active = true;
        for command in ["/new", "/undo", "/resume", "/resume abc"] {
            ui.editor.insert(command);
            ui.key(enter, &tx);
            assert!(commands.borrow().is_empty());
            assert!(ui.queued.is_empty());
        }
        ui.model.active = false;
        ui.editor.insert("/resume abc");
        ui.key(enter, &tx);
        assert!(matches!(commands.borrow().as_slice(), [Command::Resume(id)] if id == "abc"));
        assert!(ui.selection_pending);
        ui.editor.insert("unsent draft");
        ui.key(enter, &tx);
        assert_eq!(commands.borrow().len(), 1);
        ui.session_selected(Err("locked".into()));
        assert_eq!(ui.model_label, "old");
        assert_eq!(ui.editor.text, "unsent draft");
        assert!(!ui.selection_pending);
    }

    #[test]
    fn prediction_is_only_an_editable_ghost_and_late_generations_are_dropped() {
        let mut ui = Ui::new(".".into(), vec![], "mock".into());
        let tx = |_: Command| panic!("accepting a prediction must not send");
        ui.turn = 1;
        ui.editor.insert("draft");
        ui.prediction(1, Some("Check CI".into()));
        assert_eq!(ui.editor.text, "draft");
        ui.editor.clear();
        ui.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert_eq!(ui.editor.text, "Check CI");
        assert!(ui.ghost.is_none());
        ui.editor.clear();
        ui.turn = 2;
        ui.prediction(1, Some("late".into()));
        assert!(ui.ghost.is_none());
        ui.prediction(2, Some("NONE".into()));
        assert!(ui.ghost.is_none());
        ui.prediction(2, Some("next".into()));
        assert_eq!(ui.ghost.as_deref(), Some("next"));
        ui.model.active = true;
        ui.prediction(2, Some("during turn".into()));
        assert_eq!(ui.ghost.as_deref(), Some("next"));
    }
}
