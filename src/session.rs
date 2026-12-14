mod context;
mod deferred;
pub mod log;

use crate::{
    provider::{AttemptReport, Message, Provider, StreamEvent, ToolCall, Usage},
    sandbox,
};
use anyhow::{Result, bail, ensure};
use nib::background::{self, Jobs, TaskBook, TaskIds, Via};
use nib::tools::{
    files::{Change, Workspace},
    undo::{UndoHistory, UndoTurn},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

const SYSTEM: &str = "You are nib, a focused coding assistant. Use run with fresh JavaScript and top-level await. External effects are available only through explicitly named capabilities. No ambient host or network access. Use rerun with a completed Run's source reference and optional exact edits to run it again from the beginning. Do not claim unperformed changes or tests. Answer directly when no Run is needed.";

pub fn validate_tuning(spec: &str) -> Result<()> {
    context::Tuning::resolve(context::Family::Unknown, spec).map(|_| ())
}

/// Process grants, never deserialized from a Session or a project file.
#[derive(Default)]
pub struct Network {
    pub mcp_http: Option<String>,
    pub search: bool,
}

#[derive(Default)]
struct SessionExtensions {
    snapshot: nib::extensions::Snapshot,
    mcp: Option<Arc<nib::extensions::mcp::SessionMcp>>,
}

impl SessionExtensions {
    fn bind(
        snapshot: nib::extensions::Snapshot,
        home: &std::path::Path,
        network: &Network,
    ) -> Result<Self> {
        let mcp = if let Some(url) = &network.mcp_http {
            // A restored catalog cannot re-enable an endpoint disabled since
            // the log was written. Require a matching current standalone declaration.
            let current = nib::config::FileConfig::load(home)?;
            let servers: Vec<_> = snapshot
                .servers
                .iter()
                .filter(|s| s.enabled && current.mcp_servers.contains(s))
                .cloned()
                .collect();
            nib::extensions::mcp::SessionMcp::new(&servers, url)?.map(Arc::new)
        } else {
            None
        };
        Ok(Self { snapshot, mcp })
    }
}

fn initial_history(
    settings: &Settings,
) -> Result<(Value, Vec<Message>, context::Tuning, SessionExtensions)> {
    let family = context::Family::for_model(&settings.model);
    let tuning = context::Tuning::resolve(family, &settings.tune)?;
    let (system, system_sha, extensions) = context::system(
        &settings.home,
        &settings.cwd,
        settings.max_steps,
        settings.run_output_bytes,
        &tuning,
        &settings.patches_off,
        context::HostTools {
            process: process_enabled(settings),
            auto_runs: settings.background_after_ms.is_some(),
            fetch: settings.fetch.as_ref(),
            network: &settings.network,
        },
    )?;
    let messages = vec![Message::System { content: system }];
    let mut header = json!({"cwd":settings.cwd,"provider":settings.provider,"model":settings.model,"family":family,"profile":family.profile(),"tuning":tuning,"system_sha":system_sha,"nib_version":env!("CARGO_PKG_VERSION"),"selected_effort":settings.selected_effort});
    log::set_provider_identity(&mut header, &settings.provider);
    let disabled = context::disabled_patches(&settings.patches_off);
    if !disabled.is_empty() {
        header["patches_off"] = json!(disabled);
    }
    context::record_extensions(&mut header, &extensions.snapshot)?;
    Ok((header, messages, tuning, extensions))
}

fn process_enabled(settings: &Settings) -> bool {
    matches!(settings.sandbox.mode, nib::config::SandboxMode::Workspace)
        && settings.user_home.is_some()
        && nib::platform::local_process_available()
}
fn workspace_for(settings: &Settings) -> Result<Arc<Workspace>> {
    let home = &settings.home;
    let cwd = &settings.cwd;
    let home = std::path::absolute(home)?;
    let root = cwd.canonicalize()?;
    ensure!(
        nib::platform::workspace_root_allowed(&root),
        "A dedicated non-system workspace is required"
    );
    let extra = if matches!(settings.sandbox.mode, nib::config::SandboxMode::Workspace) {
        nib::platform::explicit_roots(
            &root,
            &settings.sandbox.writable,
            settings.user_home.as_deref(),
            &home,
        )?
    } else {
        Vec::new()
    };
    let authorized = |path: &std::path::Path| {
        path.starts_with(&root)
            || root.starts_with(path)
            || extra
                .iter()
                .any(|root| path.starts_with(root) || root.starts_with(path))
    };
    let mut denied = vec![
        home.join("auth.json"),
        home.join("config.toml"),
        home.join("sessions"),
        home.join("locks"),
    ];
    if home != root && authorized(&home) {
        denied.push(home.clone());
    }
    if let Some(user) = &settings.user_home {
        for name in [".nib", ".codex", ".ssh", ".gnupg", ".aws"] {
            denied.push(user.join(name));
        }
    }
    if let Some(codex) = &settings.codex_home {
        denied.push(codex.join("auth.json"));
    }
    denied = denied
        .into_iter()
        .filter_map(|path| {
            if authorized(&path) {
                Some(path)
            } else {
                path.canonicalize().ok().filter(|path| authorized(path))
            }
        })
        .collect();
    Workspace::with_locks(&root, &home.join("locks"), &denied, &extra)
}

pub struct Settings {
    pub home: PathBuf,
    pub cwd: PathBuf,
    pub model: String,
    pub provider: String,
    pub effort: String,
    /// Explicit interactive preference, separate from startup overrides.
    pub selected_effort: Option<String>,
    pub context_window: u64,
    pub max_steps: Option<usize>,
    pub tune: String,
    pub patches_off: String,
    pub record_tools: bool,
    pub background_after_ms: Option<u64>,
    pub network: Network,
    pub fetch: Option<nib::tools::web::FetchOrigin>,
    pub run_output_bytes: usize,
    pub sandbox: nib::config::Sandbox,
    pub hooks: nib::platform::Hooks,
    pub user_home: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub local_rust_toolchain: Option<PathBuf>,
    pub agent_concurrency: usize,
    pub query_limits: background::QueryLimits,
    pub query_small_model: Option<String>,
}

pub struct Session<P> {
    provider: P,
    messages: Vec<Message>,
    log: Option<log::Log>,
    max_steps: Option<usize>,
    record_tools: bool,
    background_after_ms: Option<u64>,
    deferred: deferred::Recordings,
    network: Network,
    fetch: Option<nib::tools::web::FetchOrigin>,
    run_output_bytes: usize,
    context_window: u64,
    context_tokens: u64,
    compact_backoff: u64,
    effort: String,
    tuning: context::Tuning,
    tune_spec: String,
    patch_spec: String,
    extensions: SessionExtensions,
    context_source: Option<(PathBuf, PathBuf)>,
    workspace: Option<Arc<Workspace>>,
    undo: UndoHistory,
    hooks: nib::platform::Hooks,
    user_home: Option<PathBuf>,
    process_enabled: bool,
    local_rust_toolchain: Option<PathBuf>,
    jobs: Arc<Jobs>,
    job_limits: background::Limits,
    next_scope: u64,
    query_limits: background::QueryLimits,
    query_small_model: Option<String>,
    pending_agent_usage: Usage,
    pending_agent_calls: u64,
    agent_sessions: Arc<Mutex<HashMap<String, String>>>,
}

#[derive(Default)]
pub struct TurnStats {
    pub usage: Usage,
    pub steps: usize,
    pub timing: TurnTiming,
    changed_paths: Vec<PathBuf>,
}

#[derive(Default, Serialize)]
pub struct TurnTiming {
    wall_ms: u64,
    model_ms: u64,
    run_ms: u64,
    tool_bytes: u64,
    output_bytes: u64,
    llm_calls: u64,
    agent_calls: u64,
}

pub enum SessionEvent<'a> {
    /// Count of FIFO messages durably delivered in this Turn (TUI only).
    Interjections(usize),
    Step(usize),
    Stream(StreamEvent),
    RunStart(&'a str),
    RunEnd {
        result: &'a sandbox::RunResult,
        background_id: Option<&'a str>,
        output: &'a str,
        tool_summary: &'a Value,
        changes: &'a [Change],
    },
    Background(&'a background::Event),
    Usage(&'a Usage),
    Notice(&'a str),
}

#[derive(Deserialize)]
struct RunArgs {
    code: String,
    cwd: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RerunArgs {
    base: String,
    #[serde(default)]
    edits: Vec<RunEdit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunEdit {
    old_text: String,
    new_text: String,
}

fn patch_source(mut code: String, edits: &[RunEdit]) -> Result<String, String> {
    for (index, edit) in edits.iter().enumerate() {
        let reason = if edit.old_text.is_empty() {
            "old_text is empty"
        } else if let Some(start) = code.find(&edit.old_text) {
            // Check overlapping matches as well as disjoint matches.
            if code[start + edit.old_text.chars().next().unwrap().len_utf8()..]
                .contains(&edit.old_text)
            {
                "old_text matched more than once"
            } else {
                code.replace_range(start..start + edit.old_text.len(), &edit.new_text);
                continue;
            }
        } else {
            "old_text did not match"
        };
        return Err(format!(
            "error: edit {} of {}: {reason}; each edit searches the source after earlier edits",
            index + 1,
            edits.len()
        ));
    }
    Ok(code)
}

// Distinguish a failed durable append from an ineffective summary. A
// poisoned log must not be used for subsequent Step commits.
#[derive(Debug)]
struct CompactionCommitError(anyhow::Error);
impl std::fmt::Display for CompactionCommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "commit compaction: {}", self.0)
    }
}
impl std::error::Error for CompactionCommitError {}

enum Compaction {
    Compacted,
    TooFewSteps,
    Ineffective,
}

fn elapsed(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

fn add_usage(total: &mut Usage, usage: &Usage) {
    total.prompt_tokens = total.prompt_tokens.saturating_add(usage.prompt_tokens);
    total.completion_tokens = total
        .completion_tokens
        .saturating_add(usage.completion_tokens);
    total.prompt_cache_hit_tokens = total
        .prompt_cache_hit_tokens
        .saturating_add(usage.prompt_cache_hit_tokens);
    total.prompt_cache_write_tokens = total
        .prompt_cache_write_tokens
        .saturating_add(usage.prompt_cache_write_tokens);
}

/// One live Turn only. Closing it and withdrawing uncommitted text share
/// the admission lock so a late keypress cannot reach the next Turn.
#[derive(Clone)]
pub(crate) struct TurnInput(Arc<Mutex<Option<Arc<Jobs>>>>);

impl TurnInput {
    pub fn queue(&self, text: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|jobs| jobs.queue_user(text.to_owned()).is_ok())
    }

    pub fn close(self) {
        if let Some(jobs) = self.0.lock().unwrap().take() {
            // The editor keeps the originals until a post-commit acknowledgement.
            jobs.take_users();
        }
    }
}

impl<P: Provider> Session<P> {
    pub fn turn_input(&self) -> TurnInput {
        TurnInput(Arc::new(Mutex::new(Some(self.jobs.clone()))))
    }

    #[cfg(test)]
    pub fn new(provider: P) -> Self {
        Self {
            provider,
            messages: vec![Message::System {
                content: SYSTEM.into(),
            }],
            log: None,
            max_steps: None,
            deferred: Default::default(),
            record_tools: false,
            background_after_ms: None,
            fetch: None,
            network: Network::default(),
            run_output_bytes: sandbox::OUTPUT_BYTES,
            context_window: 128000,
            context_tokens: 0,
            compact_backoff: 0,
            effort: "default".into(),
            tuning: context::Tuning::resolve(context::Family::Unknown, "").unwrap(),
            tune_spec: String::new(),
            patch_spec: String::new(),
            extensions: Default::default(),
            context_source: None,
            workspace: None,
            undo: UndoHistory::default(),
            hooks: Default::default(),
            user_home: None,
            process_enabled: false,
            local_rust_toolchain: None,
            jobs: Arc::new(Jobs::new(
                TaskBook::new(background::Limits::default(), TaskIds::default()).unwrap(),
            )),
            job_limits: background::Limits::default(),
            next_scope: 0,
            query_limits: Default::default(),
            query_small_model: None,
            pending_agent_usage: Default::default(),
            pending_agent_calls: 0,
            agent_sessions: Default::default(),
        }
    }

    pub fn open(
        mut provider: P,
        settings: Settings,
        resumed: Option<(log::Log, Vec<Message>)>,
    ) -> Result<Self> {
        let workspace = workspace_for(&settings)?;
        let process_enabled = process_enabled(&settings);
        let (log, mut messages, tuning, extensions) = if let Some((log, messages)) = resumed {
            let tuning = context::Tuning::from_log(&log.header["tuning"]);
            let extensions = SessionExtensions::bind(
                context::restore_extensions(&log.header)?,
                &settings.home,
                &settings.network,
            )?;
            (log, messages, tuning, extensions)
        } else {
            let (header, messages, tuning, extensions) = initial_history(&settings)?;
            let log = log::Log::create(&settings.home.join("sessions"), header, &messages)?;
            (log, messages, tuning, extensions)
        };
        log::resolve_custom_reasoning(&mut messages, &provider)?;
        let context_tokens = log.context_tokens;
        let output_bytes = settings.run_output_bytes.clamp(128, 1024 * 1024);
        let job_limits = background::Limits {
            agent: settings.agent_concurrency,
            output_bytes,
            tasks: (128 * 1024 * 1024 / output_bytes).min(4096),
            ..Default::default()
        };
        let agent_sessions = Arc::new(Mutex::new(
            log.background_recovery
                .agent_sessions
                .iter()
                .filter_map(|row| {
                    Some((
                        row["id"].as_str()?.to_owned(),
                        row["session"].as_str()?.to_owned(),
                    ))
                })
                .collect(),
        ));
        let jobs = Arc::new(log.jobs(TaskBook::resume(job_limits, &log.background_recovery)?));
        provider.set_cache_key(log.cache_key());
        Ok(Self {
            provider,
            messages,
            log: Some(log),
            max_steps: settings.max_steps,
            record_tools: settings.record_tools,
            background_after_ms: settings.background_after_ms,
            deferred: Default::default(),
            fetch: settings.fetch,
            network: settings.network,
            run_output_bytes: settings.run_output_bytes,
            context_window: settings.context_window,
            context_tokens,
            compact_backoff: 0,
            effort: settings.effort,
            tuning,
            tune_spec: settings.tune,
            patch_spec: settings.patches_off,
            extensions,
            context_source: Some((settings.home, settings.cwd)),
            workspace: Some(workspace),
            undo: UndoHistory::default(),
            hooks: settings.hooks,
            user_home: settings.user_home,
            process_enabled,
            local_rust_toolchain: settings.local_rust_toolchain,
            jobs,
            job_limits,
            next_scope: 0,
            query_limits: settings.query_limits,
            query_small_model: settings.query_small_model,
            pending_agent_usage: Default::default(),
            pending_agent_calls: 0,
            agent_sessions,
        })
    }

    pub fn id(&self) -> &str {
        self.log.as_ref().map_or("", |log| log.id.as_str())
    }

    pub fn model(&self) -> &str {
        self.log
            .as_ref()
            .and_then(|log| log.header["model"].as_str())
            .unwrap_or("unknown")
    }

    pub fn provider(&self) -> &P {
        &self.provider
    }

    pub fn provider_id(&self) -> &str {
        self.log
            .as_ref()
            .and_then(|log| log::service_identity(&log.header))
            .unwrap_or("unknown")
    }

    pub fn effort(&self) -> &str {
        &self.effort
    }

    pub fn status_lines(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "Provider {} · {} · effort {} · context {}%",
            self.provider_id(),
            self.model(),
            self.effort,
            self.context_tokens.saturating_mul(100) / self.context_window.max(1)
        )];
        if let Some(profile) = self.log.as_ref().and_then(log::Log::retained_profile) {
            lines.push(format!(
                "{} · retained session Profile: {profile}",
                self.model()
            ));
        }
        lines.push(format!(
            "Skills: {} on · {} found",
            self.extensions.snapshot.indexed.len(),
            self.extensions.snapshot.skills.len()
        ));
        lines.push(format!(
            "Sandbox: explicit workspace and {} extra roots · approved local commands {} · no unrestricted shell",
            self.workspace
                .as_ref()
                .map_or(0, |w| w.paths().roots().len().saturating_sub(1)),
            if self.process_enabled {"enabled"} else {"disabled"}
        ));
        lines.push(format!(
            "Hooks: after_edit {} · turn_end {}",
            self.hooks.count(nib::platform::HookEvent::AfterEdit),
            self.hooks.count(nib::platform::HookEvent::TurnEnd)
        ));
        lines
    }

    pub fn selected_effort(&self) -> Option<&str> {
        self.log.as_ref()?.header["selected_effort"].as_str()
    }

    /// Called by the Session owner between Turns. Construct and commit before
    /// replacing the live provider. A service change never transfers history,
    /// cached continuations or the old profile to another service.
    /// Return whether the UI must clear its transcript.
    pub fn switch_model(&mut self, mut provider: P, settings: Settings) -> Result<bool> {
        let initial = self
            .log
            .as_ref()
            .is_some_and(|log| log.ordinal == 0 && log.header["forked_from"].is_null())
            && matches!(self.messages.as_slice(), [Message::System { .. }]);
        if !initial && settings.provider != self.provider_id() {
            let next = Self::open(provider, settings, None)?;
            *self = next;
            return Ok(true);
        }
        let workspace = workspace_for(&settings)?;
        let process_enabled = process_enabled(&settings);
        if let Some(previous) = &self.workspace {
            workspace.import_observations(previous.export_observations());
        }
        // Same service: retain the frozen system, tuning, origin-tagged
        // continuations and Step ordinals, including across process resume.
        let log = self
            .log
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Missing Session log"))?;
        let tokens = if initial {
            let (header, messages, tuning, extensions) = initial_history(&settings)?;
            log.replace_initial(header, &messages)?;
            self.messages = messages;
            self.tuning = tuning;
            self.extensions = extensions;
            self.context_source = Some((settings.home.clone(), settings.cwd.clone()));
            self.compact_backoff = 0;
            log.context_tokens
        } else {
            let tokens = context::Estimator::new(&provider).estimate(&self.messages);
            log.append(json!({
            "from": self.messages.len(), "messages": [],
            "model": settings.model, "context_tokens": tokens,
            "selected_effort": settings.selected_effort,
            }))?;
            if self.context_window != settings.context_window
                || log.header["model"] != settings.model
            {
                self.compact_backoff = 0;
            }
            log.header["model"] = json!(settings.model);
            log.header["selected_effort"] = json!(settings.selected_effort);
            tokens
        };
        provider.set_cache_key(log.cache_key());
        self.provider = provider;
        self.context_window = settings.context_window;
        self.context_tokens = tokens;
        self.max_steps = settings.max_steps;
        self.record_tools = settings.record_tools;
        self.background_after_ms = settings.background_after_ms;
        self.fetch = settings.fetch;
        self.network = settings.network;
        self.run_output_bytes = settings.run_output_bytes;
        self.effort = settings.effort;
        self.tune_spec = settings.tune;
        self.patch_spec = settings.patches_off;
        self.workspace = Some(workspace);
        self.hooks = settings.hooks;
        self.user_home = settings.user_home;
        self.process_enabled = process_enabled;
        self.local_rust_toolchain = settings.local_rust_toolchain;
        self.query_limits = settings.query_limits;
        self.query_small_model = settings.query_small_model;
        Ok(false)
    }

    pub fn reset(&mut self) -> Result<()> {
        if let Some(log) = &self.log {
            let mut header = log.header.clone();
            // /new must not inherit the child lineage or parent cache route.
            for key in ["parent_session_id", "forked_from", "cache_key", "task_ids"] {
                header.as_object_mut().unwrap().remove(key);
            }
            if let Some((home, cwd)) = &self.context_source {
                let family = context::Family::for_model(self.model());
                let tuning = context::Tuning::resolve(family, &self.tune_spec)?;
                header["family"] = json!(family);
                header["profile"] = json!(family.profile());
                header["tuning"] = serde_json::to_value(&tuning)?;
                let (system, sha, extensions) = context::system(
                    home,
                    cwd,
                    self.max_steps,
                    self.run_output_bytes,
                    &tuning,
                    &self.patch_spec,
                    context::HostTools {
                        process: self.process_enabled,
                        auto_runs: self.background_after_ms.is_some(),
                        fetch: self.fetch.as_ref(),
                        network: &self.network,
                    },
                )?;
                let disabled = context::disabled_patches(&self.patch_spec);
                header.as_object_mut().unwrap().remove("patches_off");
                if !disabled.is_empty() {
                    header["patches_off"] = json!(disabled);
                }
                header["cwd"] = json!(cwd);
                header["system_sha"] = json!(sha);
                context::record_extensions(&mut header, &extensions.snapshot)?;
                let messages = vec![Message::System { content: system }];
                let next = log::Log::create(&log.directory, header, &messages)?;
                self.provider.set_cache_key(next.cache_key());
                self.log = Some(next);
                self.messages = messages;
                self.extensions = extensions;
                self.tuning = tuning;
            }
        }
        self.messages.truncate(1);
        self.undo = UndoHistory::default();
        self.jobs.cancel_all();
        let book = TaskBook::new(self.job_limits, TaskIds::default())?;
        self.jobs = Arc::new(match &self.log {
            Some(log) => log.jobs(book),
            None => Jobs::new(book),
        });
        self.next_scope = 0;
        self.pending_agent_usage = Default::default();
        self.pending_agent_calls = 0;
        self.agent_sessions = Default::default();
        if let Some(workspace) = &self.workspace {
            workspace.clear_observations();
        }
        self.compact_backoff = 0;
        self.context_tokens = context::Estimator::new(&self.provider).estimate(&self.messages);
        Ok(())
    }

    pub fn undo(&mut self, cancel: &AtomicBool) -> Result<String> {
        let workspace = self
            .workspace
            .clone()
            .ok_or_else(|| anyhow::anyhow!("No workspace"))?;
        self.commit_undo_message("[undo requested] File restoration may follow. Re-read affected files before continuing.".into())?;
        let result = self.undo.undo(&workspace, cancel)?;
        let mut text = if !result.skipped.is_empty() {
            "Undo refused; no files changed. Resolve conflicts before retrying.".to_owned()
        } else if let Some(reason) = result.reason {
            if reason.starts_with("Nothing to undo") {
                reason.into()
            } else {
                format!(
                    "Undo refused; no files changed: {reason}. This Turn cannot be fully undone; earlier Turns cannot be undone across it."
                )
            }
        } else {
            "[undo] Restoring files to their contents before the latest edited Turn. Re-read listed files before continuing.".to_owned()
        };
        for (label, paths) in [
            ("restored", &result.restored),
            ("deleted", &result.deleted),
            (
                "skipped (external change or incomplete snapshot)",
                &result.skipped,
            ),
            ("failed", &result.failed),
        ] {
            for path in paths {
                text.push_str(&format!("\n{label}: {}", path.display()));
            }
        }
        self.commit_undo_message(text.clone())?;
        Ok(text)
    }

    fn background_events(&mut self, on_event: &mut impl FnMut(SessionEvent<'_>)) -> Result<()> {
        let (events, stops) = self.jobs.drain_events()?;
        if let Some(log) = &mut self.log {
            self.deferred.flush(log, false);
        }
        for event in events {
            if event.kind == background::Kind::Agent {
                if event.state == background::EventState::Started {
                    self.pending_agent_calls += 1;
                }
                if event.state == background::EventState::Finished
                    && let Some(execution) = &event.execution
                    && let Ok(usage) =
                        serde_json::from_value::<Usage>(execution["agent_result"]["usage"].clone())
                {
                    add_usage(&mut self.pending_agent_usage, &usage);
                }
            }
            on_event(SessionEvent::Background(&event));
        }
        for stop in stops {
            if let Some(log) = &mut self.log {
                log.append(json!({"task_stop":stop}))?;
            }
            if let Some(notice) = stop.notice() {
                on_event(SessionEvent::Notice(notice));
            }
        }
        Ok(())
    }

    fn deliver_inbox(
        &mut self,
        include_users: bool,
        on_event: &mut impl FnMut(SessionEvent<'_>),
    ) -> Result<()> {
        self.background_events(on_event)?;
        let jobs = self.jobs.clone();
        let ids = jobs.ids();
        let persist = |batch: &background::Batch| {
            if batch.messages.is_empty() {
                return Ok(());
            }
            let from = self.messages.len();
            let messages = batch
                .messages
                .iter()
                .map(|message| Message::User {
                    content: message.content.clone(),
                    images: vec![],
                    local: crate::provider::LocalUser {
                        source: message.source.map(str::to_owned),
                        background_id: message.background_id.clone(),
                        background_kind: message.background_kind,
                        interjection: message.interjection,
                        background_ok: message.background_ok,
                    },
                })
                .collect::<Vec<_>>();
            self.messages.extend(messages);
            let tokens = context::Estimator::new(&self.provider).estimate(&self.messages);
            if let Some(log) = &mut self.log {
                let record = json!({"from":from,"messages":log::messages_to_log(&self.messages[from..],log.header["model"].as_str().unwrap_or(""))?,
                    "deliveries":batch.deliveries,"task_ids":ids,"context_tokens":tokens});
                if let Err(error) = log.append(record) {
                    self.messages.truncate(from);
                    return Err(error);
                }
            }
            self.context_tokens = tokens;
            Ok(())
        };
        let batch = if include_users {
            jobs.commit(Via::Insert, &[], false, 0, persist)?
        } else {
            jobs.commit_background_only(persist)?
        };
        if batch.committed_users != 0 {
            on_event(SessionEvent::Interjections(batch.committed_users));
        }
        Ok(())
    }

    fn settle_background(
        &mut self,
        allow_interjections: bool,
        cancel: &AtomicBool,
        on_event: &mut impl FnMut(SessionEvent<'_>),
    ) -> Result<()> {
        while !self.jobs.blocking()?.is_empty() {
            ensure!(!cancel.load(Ordering::Acquire), "Canceled");
            self.background_events(on_event)?;
            // No tool output remains to fold into after the provisional
            // final answer. Insert queued input in FIFO order and continue
            // this Turn while the owned jobs remain active.
            if allow_interjections && self.jobs.has_user_input() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        ensure!(!cancel.load(Ordering::Acquire), "Canceled");
        self.deliver_inbox(allow_interjections, on_event)
    }

    fn run_hooks(
        &mut self,
        event: nib::platform::HookEvent,
        paths: &[PathBuf],
        status: Option<nib::platform::TurnStatus>,
        on_event: &mut impl FnMut(SessionEvent<'_>),
    ) -> Result<Option<nib::platform::HookFailure>> {
        let Some(workspace) = &self.workspace else {
            return Ok(None);
        };
        if self.hooks.count(event) == 0 {
            return Ok(None);
        }
        let report = self.hooks.execute(
            workspace.paths(),
            self.user_home.as_deref(),
            event,
            paths,
            status,
            self.local_rust_toolchain.as_deref(),
        );
        if let Some(log) = &mut self.log {
            for observation in report.observations {
                log.append(json!({"hook":observation}))?;
            }
        }
        if let Some(failure) = &report.failure {
            let label = if event == nib::platform::HookEvent::TurnEnd {
                "turn_end"
            } else {
                &failure.command
            };
            on_event(SessionEvent::Notice(&format!(
                "hook {label} · exit {}",
                failure.exit_code
            )));
        }
        Ok(report.failure)
    }

    fn commit_undo_message(&mut self, content: String) -> Result<()> {
        let from = self.messages.len();
        self.messages.push(Message::User {
            content: content.clone(),
            images: vec![],
            local: crate::provider::LocalUser {
                source: Some("undo".into()),
                ..Default::default()
            },
        });
        let tokens = context::Estimator::new(&self.provider).estimate(&self.messages);
        if let Some(log)=&mut self.log && let Err(error)=log.append(json!({"from":from,"messages":[{"role":"user","content":content,"source":"undo"}],"context_tokens":tokens})) {
            self.messages.pop();
            return Err(error);
        }
        self.context_tokens = tokens;
        Ok(())
    }

    fn publish(&mut self, from: usize, mut record: Value) -> Result<()> {
        if let Some(log) = &mut self.log {
            record["from"] = json!(from);
            record["model"] = log.header["model"].clone();
            let mut messages = log::messages_to_log(
                &self.messages[from..],
                log.header["model"].as_str().unwrap_or(""),
            )?;
            // The Step's effective effort is recorded once. A later history
            // replacement has no Step effort, so it retains per-message tags.
            if record["effort"].is_string() {
                for message in messages.as_array_mut().unwrap() {
                    if message["role"] == "assistant" {
                        message.as_object_mut().unwrap().remove("step_effort");
                        if record["waiting"] == true {
                            message["waiting"] = json!(true);
                        }
                    }
                    if message["role"] == "tool"
                        && let Some(run) = record["run_results"].as_array().and_then(|runs| {
                            runs.iter()
                                .find(|run| run["tool_call_id"] == message["tool_call_id"])
                        })
                    {
                        message["run_ok"] = run["ok"].clone();
                        message["tool_summary"] = run["tool_summary"].clone();
                        if let Some(count) = run.get("changed_files") {
                            message["run_changed_files"] = count.clone();
                        }
                        for key in ["executed_source", "run_cwd"] {
                            if let Some(value) = run.get(key) {
                                message[key] = value.clone();
                            }
                        }
                    }
                }
            }
            record["messages"] = messages;
            record["context_tokens"] = json!(self.context_tokens);
            log.append(record)?;
        }
        Ok(())
    }

    pub fn turn(
        &mut self,
        prompt: String,
        cancel: &Arc<AtomicBool>,
        stats: &mut TurnStats,
        on_event: impl FnMut(SessionEvent<'_>),
    ) -> Result<String> {
        self.turn_with_images(prompt, &[], cancel, stats, on_event)
    }

    pub fn turn_with_images(
        &mut self,
        prompt: String,
        paths: &[PathBuf],
        cancel: &Arc<AtomicBool>,
        stats: &mut TurnStats,
        mut on_event: impl FnMut(SessionEvent<'_>),
    ) -> Result<String> {
        *stats = TurnStats::default();
        ensure!(
            paths.len() <= nib::image::MAX_PER_RUN,
            "At most 4 images per ask"
        );
        let mut images = Vec::new();
        if !paths.is_empty() {
            ensure!(
                self.provider.supports_images(),
                "Selected model has no image input (does not support image input)"
            );
            let log = self
                .log
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("image attachments require a Session log"))?;
            let directory = log.image_directory();
            for path in paths {
                images.push(nib::image::import(&directory, path)?);
            }
        }
        self.deliver_inbox(false, &mut on_event)?;
        on_event(SessionEvent::Usage(&stats.usage));
        self.provider.begin_turn();
        let start = Instant::now();
        let mut committed = self.messages.len();
        let prompt = self.extensions.snapshot.expand(&prompt);
        let system = self
            .messages
            .iter()
            .find_map(|m| {
                if let Message::System { content } = m {
                    Some(content.as_str())
                } else {
                    None
                }
            })
            .unwrap_or("");
        self.messages.push(Message::User {
            content: context::turn_budget_text(system, self.max_steps, &prompt),
            images,
            local: Default::default(),
        });
        let undo = self.log.as_ref().map(|log| {
            let directory = log.directory.join(format!("{}.undo", log.id));
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            let _ = builder.create(&directory);
            Arc::new(Mutex::new(UndoTurn::new(&directory)))
        });
        let result = self.steps(cancel, stats, &mut committed, &mut on_event, undo.as_ref());
        if result.is_err() {
            // Join any transferred evaluator before reclaiming its Turn undo owner.
            self.jobs.cancel_all();
        }
        if let Some(log) = &mut self.log {
            self.deferred.flush(log, true);
        }
        if let Some(undo) = undo {
            let turn = Arc::try_unwrap(undo)
                .ok()
                .expect("Run workers released Turn undo scope")
                .into_inner()
                .unwrap();
            if self.undo.finish(turn) {
                on_event(SessionEvent::Notice(
                    "This Turn has no complete undo record; /undo cannot cross it.",
                ));
            }
        }
        if result.is_err() {
            self.jobs.discard_aborted_waits();
            if !stats.changed_paths.is_empty() {
                let paths = stats
                    .changed_paths
                    .iter()
                    .take(8)
                    .map(|path| path.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(", ");
                let more = stats.changed_paths.len().saturating_sub(8);
                on_event(SessionEvent::Notice(&format!(
                    "{} · edited: {paths}{} · /undo to revert edit/write · type continue to resume",
                    if cancel.load(Ordering::Acquire) {
                        "Canceled"
                    } else {
                        "Turn failed"
                    },
                    if more > 0 {
                        format!(", {more} more")
                    } else {
                        String::new()
                    }
                )));
            }
            self.messages.truncate(committed);
            self.context_tokens = self.log.as_ref().map_or_else(
                || context::Estimator::new(&self.provider).estimate(&self.messages),
                |log| log.context_tokens,
            );
            if let Err(error) = self.deliver_inbox(false, &mut on_event) {
                on_event(SessionEvent::Notice(&format!(
                    "Background delivery failed: {error}"
                )));
            }
        }
        add_usage(&mut stats.usage, &self.pending_agent_usage);
        stats.timing.agent_calls += self.pending_agent_calls;
        self.pending_agent_usage = Default::default();
        self.pending_agent_calls = 0;
        stats.timing.wall_ms = elapsed(start);
        if self.hooks.turn_end_pending(
            self.log
                .as_ref()
                .is_none_or(|log| log.header["parent_session_id"].is_null()),
            true,
            false,
        ) {
            use nib::platform::{HookEvent, TurnStatus};
            let status = if cancel.load(Ordering::Acquire) {
                TurnStatus::Cancelled
            } else if result.is_ok() {
                TurnStatus::Completed
            } else {
                TurnStatus::Failed
            };
            if let Err(error) = self.run_hooks(HookEvent::TurnEnd, &[], Some(status), &mut on_event)
            {
                on_event(SessionEvent::Notice(&format!(
                    "hook turn_end recording failed: {error}"
                )));
            }
        }
        result
    }

    /// Manual compaction uses the same durable replacement as automatic
    /// compaction, but bypasses the threshold and surfaces summary failures.
    pub fn compact_manual(
        &mut self,
        focus: &str,
        cancel: &AtomicBool,
        mut on_event: impl FnMut(SessionEvent<'_>),
    ) -> Result<()> {
        let mut committed = self.messages.len();
        let mut stats = TurnStats::default();
        self.compact_history(&mut committed, &mut stats, cancel, focus, &mut on_event)
            .map(|_| ())
    }

    fn compact(
        &mut self,
        committed: &mut usize,
        stats: &mut TurnStats,
        cancel: &AtomicBool,
        on_event: &mut impl FnMut(SessionEvent<'_>),
    ) -> Result<()> {
        // The first child request must see the inherited cache prefix even if
        // the parent was near its context window. Resume of an unstarted child
        // retains that exception; the first child Step ends it.
        if self
            .log
            .as_ref()
            .is_some_and(|log| log.is_fork() && log.ordinal == 0)
        {
            return Ok(());
        }
        let pending = &self.messages[*committed..];
        let size = self
            .context_tokens
            .saturating_add(context::Estimator::new(&self.provider).estimate(pending));
        if size < self.context_window - self.context_window / 4 || size < self.compact_backoff {
            return Ok(());
        }
        // Summary and evidence failures are best effort; a failed durable append is not.
        match self.compact_history(committed, stats, cancel, "", on_event) {
            Ok(Compaction::Compacted | Compaction::TooFewSteps) => {}
            Ok(Compaction::Ineffective) => {
                self.compact_backoff = size.saturating_add(self.context_window / 8)
            }
            Err(error) => {
                if cancel.load(Ordering::Acquire)
                    || error.downcast_ref::<CompactionCommitError>().is_some()
                {
                    return Err(error);
                }
                self.compact_backoff = size.saturating_add(self.context_window / 8);
                on_event(SessionEvent::Notice(&format!(
                    "automatic compaction failed, continuing without it: {error}"
                )));
            }
        }
        Ok(())
    }

    fn compact_history(
        &mut self,
        committed: &mut usize,
        stats: &mut TurnStats,
        cancel: &AtomicBool,
        focus: &str,
        on_event: &mut impl FnMut(SessionEvent<'_>),
    ) -> Result<Compaction> {
        ensure!(!cancel.load(Ordering::Acquire), "Canceled");
        let history = &self.messages[..*committed];
        let estimator = context::Estimator::new(&self.provider);
        let before = estimator.estimate(history);
        let old_count = history.len();
        let pending = &self.messages[*committed..];
        let directory = self
            .log
            .as_ref()
            .map(log::Log::output_directory)
            .transpose()?;
        let plan = match context::CompactPlan::plan(
            history,
            pending,
            self.context_window,
            directory.as_deref(),
            estimator,
            self.provider.advertised_tool_tokens(),
        ) {
            context::Plan::Ready(plan) => plan,
            context::Plan::TooFewSteps => {
                on_event(SessionEvent::Notice(
                    "compaction skipped: fewer than three complete Steps",
                ));
                return Ok(Compaction::TooFewSteps);
            }
            context::Plan::NoRoom => {
                on_event(SessionEvent::Notice(
                    "compaction skipped: no room for a summary within the context budget",
                ));
                return Ok(Compaction::Ineffective);
            }
        };
        let request = context::summary_request(&history[..plan.cut], focus);
        self.provider.clear_previous_response();
        let mut summary_attempts = Vec::new();
        let summary = self.provider.summarize(
            &request,
            plan.summary_tokens,
            &mut |event| {
                if let StreamEvent::AttemptFinished(report) = event {
                    summary_attempts.push(report);
                }
            },
            cancel,
        );
        self.provider.clear_previous_response();
        if let Some(log) = &mut self.log {
            log.record_fallbacks(&summary_attempts, stats.steps + 1)?;
        }
        ensure!(!cancel.load(Ordering::Acquire), "Canceled");
        let summary = summary?;
        add_usage(&mut stats.usage, &summary.usage);
        on_event(SessionEvent::Usage(&stats.usage));
        let Message::Assistant {
            content: Some(text),
            tool_calls,
            ..
        } = summary.message
        else {
            bail!("invalid compaction summary");
        };
        ensure!(
            tool_calls.is_empty() && summary.finish_reason == "stop",
            "invalid compaction summary"
        );
        let Some(replacement) = plan.replacement(
            history,
            &text,
            directory.as_deref(),
            context::Estimator::new(&self.provider),
        )?
        else {
            on_event(SessionEvent::Notice(
                "compaction skipped: the summary would exceed the context budget",
            ));
            return Ok(Compaction::Ineffective);
        };
        if let Some(log) = &self.log {
            for i in replacement.evidence {
                ensure!(!cancel.load(Ordering::Acquire), "Canceled");
                let Message::Tool { content, .. } = &history[i] else {
                    unreachable!()
                };
                log.save_evidence(content)?;
            }
        }
        let replacement = replacement.messages;
        let after = context::Estimator::new(&self.provider).estimate(&replacement);
        let new_count = replacement.len();
        ensure!(!cancel.load(Ordering::Acquire), "Canceled");
        if let Some(log) = &mut self.log {
            log.append(json!({"from":1, "messages":log::messages_to_log(&replacement[1..], log.header["model"].as_str().unwrap_or(""))?,
                "context_tokens":after,"deliveries":[]}))
                .map_err(CompactionCommitError)?;
        }
        let pending = self.messages.split_off(*committed);
        self.messages = replacement;
        *committed = self.messages.len();
        self.messages.extend(pending);
        self.context_tokens = after;
        self.compact_backoff = 0;
        on_event(SessionEvent::Notice(&format!(
            "compacted context: {old_count} → {new_count} messages, ~{before} → ~{after} tokens"
        )));
        Ok(Compaction::Compacted)
    }

    fn commit_interrupted(
        &mut self,
        committed: &mut usize,
        text: String,
        mut reasoning: String,
    ) -> Result<()> {
        let marker = if crate::process_terminated() {
            "[interrupted: process terminated]"
        } else {
            "[interrupted by user]"
        };
        if self.provider.keeps_partial_reasoning() && reasoning.is_empty() {
            let prior=self.provider.context_identity().is_some_and(|(service,model,protocol)|matches!(context::Family::for_model(model),context::Family::Deepseek) || self.messages.iter().any(|message| matches!(message,Message::Assistant{reasoning_content:Some(_),continuation:Some(c),..} if c.compatible(service,model,protocol))));
            if prior {
                reasoning = marker.into();
            }
        }
        let reasoning_content =
            (self.provider.keeps_partial_reasoning() && !reasoning.is_empty()).then_some(reasoning);
        let continuation = reasoning_content
            .as_ref()
            .and_then(|_| self.provider.partial_continuation());
        self.messages.push(Message::Assistant {
            content: Some(if text.is_empty() {
                marker.into()
            } else {
                format!("{text}\n\n{marker}")
            }),
            tool_calls: vec![],
            phase: None,
            reasoning_content,
            continuation,
            step_effort: None,
            legacy_reasoning: None,
        });
        self.context_tokens = self.context_tokens.saturating_add(
            context::Estimator::new(&self.provider).estimate(&self.messages[*committed..]),
        );
        self.publish(*committed, json!({"deliveries":[]}))?;
        *committed = self.messages.len();
        // The replay locator counts all appended assistant messages, including
        // interrupted ones, even though they never get Run recordings.
        if let Some(log) = &mut self.log {
            log.ordinal += 1;
        }
        Ok(())
    }

    fn steps(
        &mut self,
        cancel: &Arc<AtomicBool>,
        stats: &mut TurnStats,
        committed: &mut usize,
        on_event: &mut impl FnMut(SessionEvent<'_>),
        undo: Option<&Arc<Mutex<UndoTurn>>>,
    ) -> Result<String> {
        let mut seen = HashSet::new();
        let mut after_tools = false;
        for n in 1..=self.max_steps.unwrap_or(usize::MAX) {
            ensure!(!cancel.load(Ordering::Acquire), "Canceled");
            if *committed == self.messages.len() && !self.tuning.tool_delivery() {
                self.deliver_inbox(after_tools, on_event)?;
                *committed = self.messages.len();
            } else {
                self.background_events(on_event)?;
            }
            self.compact(committed, stats, cancel, on_event)?;
            let start = Instant::now();
            on_event(SessionEvent::Step(n));
            let mut reports: Vec<AttemptReport> = Vec::new();
            let mut attempts = 0;
            let mut partial = String::new();
            let keep_reasoning = self.provider.keeps_partial_reasoning();
            let mut partial_reasoning = String::new();
            let hold_stream = !self.jobs.blocking()?.is_empty() || self.jobs.pending()?;
            let mut held = Vec::new();
            let reply = self.provider.complete(
                &self.messages,
                &mut |event| {
                    match &event {
                        StreamEvent::AttemptStarted => {
                            attempts += 1;
                            partial.clear();
                            partial_reasoning.clear();
                            held.clear();
                        }
                        StreamEvent::Retry { .. } => {
                            partial.clear();
                            partial_reasoning.clear();
                            held.clear();
                        }
                        StreamEvent::AttemptFinished(report) => reports.push(report.clone()),
                        StreamEvent::Text(text) => partial.push_str(text),
                        StreamEvent::Reasoning(text) if keep_reasoning => {
                            partial_reasoning.push_str(text)
                        }
                        _ => {}
                    }
                    if hold_stream
                        && matches!(&event, StreamEvent::Text(_) | StreamEvent::Reasoning(_))
                    {
                        held.push(event);
                    } else {
                        on_event(SessionEvent::Stream(event));
                    }
                },
                cancel,
            );
            let model_ms = elapsed(start);
            if let Some(log) = &mut self.log {
                log.record_fallbacks(&reports, n)?;
            }
            if cancel.load(Ordering::Acquire) {
                self.commit_interrupted(
                    committed,
                    if hold_stream { String::new() } else { partial },
                    if hold_stream {
                        String::new()
                    } else {
                        partial_reasoning
                    },
                )?;
                bail!("Canceled");
            }
            let mut reply = match reply {
                Ok(reply) => reply,
                Err(error) => {
                    if let Some(log) = &mut self.log {
                        log.diagnose(&error.to_string(), attempts, &reports)?;
                    }
                    return Err(error);
                }
            };
            ensure!(!cancel.load(Ordering::Acquire), "Canceled");
            let Message::Assistant {
                content,
                tool_calls,
                ..
            } = &reply.message
            else {
                bail!("expected assistant reply");
            };
            let mut answer = if tool_calls.is_empty() {
                ensure!(
                    reply.finish_reason == "stop",
                    "provider did not complete the answer: {}",
                    reply.finish_reason
                );
                Some(
                    content
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("missing assistant content"))?,
                )
            } else {
                ensure!(
                    reply.finish_reason == "tool_calls",
                    "incomplete tool request"
                );
                for call in tool_calls {
                    ensure!(
                        !call.id.is_empty() && seen.insert(call.id.clone()),
                        "missing or duplicate tool call ID"
                    );
                }
                None
            };
            let waiting =
                answer.is_some() && (!self.jobs.blocking()?.is_empty() || self.jobs.pending()?);
            if waiting {
                answer = None;
            } else {
                for event in held {
                    on_event(SessionEvent::Stream(event));
                }
            }
            let mut results = Vec::new();
            let mut tools = Vec::new();
            let mut run_ms = 0;
            let mut output_bytes = 0;
            let mut tool_bytes = 0;
            let mut query_usage = background::QueryUsage::default();
            let mut query_calls = 0u64;
            let mut call_records = Vec::new();
            let mut calls_omitted = 0;
            let mut output_tokens = 0u64;
            let mut recording_id = if self.record_tools && !tool_calls.is_empty() {
                self.log.as_mut().and_then(log::Log::recording_id)
            } else {
                None
            };
            let step = self.log.as_ref().map_or(0, |log| log.ordinal + 1);
            let mut recorded = Vec::new();
            let mut scopes = Vec::new();
            let host_recorder = self
                .log
                .as_mut()
                .filter(|_| recording_id.is_some())
                .map(|log| Rc::new(RefCell::new(log.take_recorder())));
            for (index, call) in tool_calls.iter().enumerate() {
                ensure!(!cancel.load(Ordering::Acquire), "Canceled");
                let mut resolved = resolve_run(call, self.log.as_ref())?;
                if let (Ok(run), Some(workspace)) = (&resolved, &self.workspace)
                    && let Some(cwd) = &run.cwd
                    && workspace
                        .paths()
                        .directory(workspace.paths().root(), std::path::Path::new(cwd))
                        .is_err()
                {
                    resolved = Err(format!(
                        "error: cannot use Run cwd {}: outside authorized workspace",
                        json!(cwd)
                    ));
                }
                let mut source = None;
                if let Ok(run) = &resolved {
                    let mut row = json!({"step":step,"run":index,"code":run.code,
                        "arguments":call.function.arguments,"failed":false});
                    if let Some(base) = &run.base {
                        row["base"] = json!(base);
                    }
                    if let Some(cwd) = &run.cwd {
                        row["cwd"] = json!(cwd);
                    }
                    if let Some(log) = &mut self.log {
                        log.append(json!({"source":row}))?;
                    }
                    source = Some(row);
                    on_event(SessionEvent::RunStart(&run.code));
                }
                self.next_scope = self
                    .next_scope
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("Run scope exhausted"))?;
                scopes.push(self.next_scope);
                let run_start = Instant::now();
                let start_ms = recording_id.as_ref().map(|_| log::now_ms());
                let run_recorder = host_recorder
                    .as_ref()
                    .filter(|_| recording_id.is_some())
                    .cloned();
                if let Some(recorder) = &run_recorder {
                    recorder.borrow_mut().begin(step, index);
                }
                let mut background_id = None;
                let (mut result, owned, changes, images) = if let (Ok(run), Some(workspace)) =
                    (&resolved, &self.workspace)
                {
                    let output_directory = self
                        .log
                        .as_ref()
                        .map(log::Log::output_directory)
                        .transpose()?;
                    let access = sandbox::RunAccess {
                        handoff: None,
                        output_directory,
                        fetch: self.fetch.clone(),
                        mcp: self.extensions.mcp.clone(),
                        search: if self.network.search {
                            self.provider.search_capability()
                        } else {
                            None
                        },
                        view: self.log.as_ref().map(|log| sandbox::ViewAccess {
                            directory: log.image_directory(),
                            vision: self.provider.supports_images(),
                        }),
                        local_process_home: self.user_home.clone().filter(|_| self.process_enabled),
                        local_rust_toolchain: self.local_rust_toolchain.clone(),
                        jobs: Some(self.jobs.clone()),
                        scope: self.next_scope,
                        query: self.provider.isolated_query(
                            self.query_limits,
                            self.query_small_model.as_deref(),
                            self.log.as_ref().map(|log| crate::provider::QueryParent {
                                session_id: log.id.clone(),
                                journal: log.journal.clone(),
                                directory: log.directory.clone(),
                                cwd: log.header["cwd"]
                                    .as_str()
                                    .map(PathBuf::from)
                                    .unwrap_or_default(),
                                agent_sessions: self.agent_sessions.clone(),
                                snapshot: context::fork_snapshot(&self.messages, &reply.message),
                            }),
                        ),
                    };
                    let cwd = std::path::Path::new(run.cwd.as_deref().unwrap_or("."));
                    let outcome = if let Some(delay) = self.background_after_ms {
                        deferred::Execution {
                            code: run.code.clone(),
                            cwd: cwd.to_owned(),
                            workspace: workspace.clone(),
                            undo: undo.cloned(),
                            access,
                            step,
                            index,
                            budget: self.run_output_bytes,
                            identity: recording_id.clone().zip(start_ms),
                            recordings: self.deferred.clone(),
                        }
                        .execute(delay, cancel, run_recorder.as_ref())?
                    } else {
                        deferred::Outcome::Foreground(Box::new(sandbox::run_files(
                            &run.code,
                            cancel.clone(),
                            workspace,
                            cwd,
                            undo.cloned(),
                            run_recorder.clone(),
                            access,
                        )?))
                    };
                    match outcome {
                        deferred::Outcome::Foreground(files) => {
                            let preview = files
                                .record
                                .session_preview(self.run_output_bytes, None)
                                .expect("unreferenced preview");
                            query_usage.add(&files.query_usage);
                            query_calls += files.query_calls;
                            (preview, Some(files.record), files.changes, files.images)
                        }
                        deferred::Outcome::Background(id) => {
                            let ms = elapsed(run_start);
                            let logs = format!(
                                "Run still executing after {ms} ms; continuing in background as {id}. Captured output is preserved. Use tools.wait([\"{id}\"]) for the result."
                            );
                            background_id = Some(id);
                            (
                                sandbox::RunResult {
                                    ok: true,
                                    logs,
                                    value: None,
                                    error: None,
                                    truncated: false,
                                    full_output: None,
                                    stopped: None,
                                },
                                None,
                                vec![],
                                vec![],
                            )
                        }
                    }
                } else {
                    let (result, owned) = execute(
                        resolved
                            .as_ref()
                            .map(|run| run.code.as_str())
                            .map_err(String::as_str),
                        cancel.clone(),
                        self.run_output_bytes,
                    );
                    (result, owned, Vec::new(), Vec::new())
                };
                self.background_events(on_event)?;
                let hook_payload = if self.hooks.after_edit_pending(changes.len(), false) {
                    let paths = changes
                        .iter()
                        .map(|change| change.path.clone())
                        .collect::<Vec<_>>();
                    self.run_hooks(nib::platform::HookEvent::AfterEdit, &paths, None, on_event)?
                        .map(|failure| bounded_hook_payload(failure, self.run_output_bytes / 2))
                } else {
                    None
                };
                let process_summary = owned
                    .as_ref()
                    .and_then(sandbox::RunRecord::process_completion_summary);
                let file_summary = if result.ok {
                    None
                } else {
                    sandbox::completion_summary(&changes)
                };
                let completion_summary = match (process_summary, file_summary) {
                    (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
                    (Some(text), None) | (None, Some(text)) => Some(text),
                    (None, None) => None,
                }
                .filter(|text| text.len() <= self.run_output_bytes / 3);
                for change in &changes {
                    if !stats.changed_paths.contains(&change.path) {
                        stats.changed_paths.push(change.path.clone());
                    }
                }
                let preview_budget = self.run_output_bytes
                    - completion_summary.as_ref().map_or(0, |text| text.len() + 1)
                    - hook_payload.as_ref().map_or(0, |text| text.len() + 1);
                if (completion_summary.is_some() || hook_payload.is_some())
                    && let Some(owned) = &owned
                {
                    result = owned
                        .session_preview(preview_budget, None)
                        .expect("unreferenced preview");
                }
                if let (Some(log), Some(owned)) = (&self.log, &owned)
                    && owned.needs_archive(&result)
                {
                    // Archive the masked complete output, independent of opt-in raw
                    // call recording. A failed archive must not invent a reference.
                    let (text, partial) = owned.archive_output();
                    let saved = (|| -> Result<Option<sandbox::RunResult>> {
                        let path = context::evidence_path(&log.output_directory()?, &text);
                        let label = if partial {
                            "full output (first 16 MiB)"
                        } else {
                            "full output"
                        };
                        let reference = format!("[{label}: {}]", path.display());
                        let Some(preview) = owned.session_preview(preview_budget, Some(&reference))
                        else {
                            return Ok(None);
                        };
                        log.save_evidence(&text)?;
                        Ok(Some(preview))
                    })();
                    match saved {
                        Ok(Some(preview)) => result = preview,
                        Ok(None) | Err(_) => {
                            on_event(SessionEvent::Notice("Full Run output could not be saved"))
                        }
                    }
                }
                let failed = owned
                    .as_ref()
                    .is_some_and(|record| *record.end() == sandbox::End::Error);
                let mut content = result.session_display(owned.is_some() && !result.ok);
                if let Some(summary) = &completion_summary {
                    content = format!("{summary}\n{content}");
                }
                if let Some(payload) = &hook_payload {
                    content.push('\n');
                    content.push_str(payload);
                }
                if let (Some(log), Some(source)) = (&mut self.log, &mut source) {
                    source["failed"] = json!(failed);
                    log.append(json!({"source":source}))?;
                    if failed {
                        content.push_str(&format!("\nSource: {step}:{index} (rerun executes from the beginning; prior effects may repeat)"));
                    }
                }
                let remaining = self.max_steps.map(|limit| limit - n);
                let countdown = remaining
                    .filter(|left| *left <= 3)
                    .map(|left| format!("\n[{left} Steps left in this Turn]"));
                if let Some(marker) = &countdown {
                    content.push_str(marker);
                }
                let bytes = content.len() as u64;
                let ms = elapsed(run_start);
                let available = sandbox::MAX_CALL_RECORDS.saturating_sub(call_records.len());
                let summary = owned
                    .as_ref()
                    .map(|record| record.tool_summary(available))
                    .unwrap_or_else(|| json!({"counts":[],"omitted":0,"failures":0,"files":[]}));
                let run_tool_bytes =
                    owned.as_ref().map_or(0, sandbox::RunRecord::tool_bytes) as u64;
                let mut omitted = 0;
                if let Some(owned) = &owned {
                    let observations = owned.call_records(index);
                    let retained = available.min(observations.len());
                    omitted = owned.calls_omitted() + observations.len() - retained;
                    call_records.extend(observations.into_iter().take(retained));
                    calls_omitted += omitted;
                }
                on_event(SessionEvent::RunEnd {
                    result: &result,
                    background_id: background_id.as_deref(),
                    output: &content,
                    tool_summary: &summary,
                    changes: &changes,
                });
                let mut record = json!({"tool_call_id":call.id,"ok":result.ok,"run_ms":ms,"tool_bytes":run_tool_bytes,"output_bytes":bytes,"calls_omitted":omitted,"tool_summary":summary});
                if let Some(id) = &background_id {
                    record["background_id"] = json!(id);
                    if let Some(identity) = &recording_id {
                        record["rust_recording_id"] = json!(identity);
                    }
                }
                if !changes.is_empty() {
                    record["changed_files"] = json!(changes.len());
                }
                if let Some(summary) = completion_summary {
                    record["completion_summary"] = json!(summary);
                }
                if let Some(payload) = hook_payload {
                    record["hook_payload"] = json!(payload);
                }
                if let Ok(run) = &resolved {
                    if run.base.is_some() {
                        record["executed_source"] = json!(run.code);
                    }
                    if let Some(cwd) = &run.cwd {
                        record["run_cwd"] = json!(cwd);
                    }
                }
                if let Some(remaining) = remaining {
                    record["remaining_steps"] = json!(remaining);
                }
                if let Some(reference) = &result.full_output {
                    record["full_output"] = json!(reference);
                }
                if let (Some(id), Some(start_ms), Some(owned)) = (&recording_id, start_ms, owned) {
                    let encoded = if owned.created_calls() != 0 {
                        (|| -> Result<bool> {
                            let recorder = run_recorder
                                .as_ref()
                                .ok_or_else(|| anyhow::anyhow!("missing call recorder"))?;
                            let mut recorder = recorder.borrow_mut();
                            recorder.finish_run(&owned, start_ms, self.run_output_bytes, id);
                            ensure!(
                                recorder.enabled()
                                    && recorded.len().saturating_add(recorder.rows().len())
                                        <= log::RECORD_LIMIT,
                                "call recording unavailable"
                            );
                            recorded.extend_from_slice(recorder.rows());
                            Ok(true)
                        })()
                    } else {
                        log::encode_pure_run(
                            &mut recorded,
                            step,
                            index,
                            id,
                            start_ms,
                            self.run_output_bytes,
                            owned,
                        )
                    };
                    match encoded {
                        Ok(true) => record["rust_recording_id"] = json!(id),
                        Ok(false) => {}
                        Err(_) => {
                            recorded.clear();
                            recording_id = None;
                            if let Some(log) = &mut self.log {
                                log.disable_recording();
                            }
                        }
                    }
                }
                results.push(record);
                run_ms += ms;
                tool_bytes += run_tool_bytes;
                output_bytes += bytes;
                output_tokens = output_tokens
                    .saturating_add(bytes / 3 + 1)
                    .saturating_add(images.len() as u64 * nib::image::ESTIMATED_TOKENS);
                tools.push(Message::Tool {
                    images,
                    tool_call_id: call.id.clone(),
                    content,
                });
            }
            ensure!(!cancel.load(Ordering::Acquire), "Canceled");
            if waiting {
                self.provider.clear_previous_response();
                if let Message::Assistant {
                    content,
                    continuation,
                    reasoning_content,
                    phase,
                    legacy_reasoning,
                    ..
                } = &mut reply.message
                {
                    *content = Some("Waiting.".into());
                    *continuation = None;
                    *reasoning_content = None;
                    *phase = None;
                    *legacy_reasoning = None;
                }
            }
            if let Message::Assistant { step_effort, .. } = &mut reply.message {
                *step_effort = Some(crate::provider::StepEffort {
                    effort: self.effort.clone(),
                });
            }
            after_tools = !tools.is_empty();
            let fold = self.tuning.tool_delivery() && after_tools;
            self.messages.push(reply.message);
            self.messages.extend(tools);
            let tokens = reply
                .usage
                .prompt_tokens
                .saturating_add(reply.usage.completion_tokens);
            self.context_tokens = if tokens == 0 {
                context::Estimator::new(&self.provider).estimate(&self.messages)
            } else {
                tokens.saturating_add(output_tokens)
            };
            self.background_events(on_event)?;
            let agent_calls = self.pending_agent_calls;
            let mut step_usage = reply.usage.clone();
            add_usage(&mut step_usage, &self.pending_agent_usage);
            add_usage(
                &mut step_usage,
                &Usage {
                    prompt_tokens: query_usage.prompt_tokens,
                    completion_tokens: query_usage.completion_tokens,
                    prompt_cache_hit_tokens: query_usage.prompt_cache_hit_tokens,
                    prompt_cache_write_tokens: query_usage.prompt_cache_write_tokens,
                },
            );
            let mut record = json!({"usage":step_usage,"llm_calls":query_calls,"agent_calls":agent_calls,"turn_step":n,"effort":self.effort,
                "ms":elapsed(start),"model_ms":model_ms,"run_ms":run_ms,"attempts":attempts.max(1),
                "tool_bytes":tool_bytes,"output_bytes":output_bytes,"run_results":results,"calls":call_records,"calls_omitted":calls_omitted,
                "deliveries":[]});
            if waiting {
                record["waiting"] = json!(true);
            }
            log::step_metrics(&mut record, &reports);
            let jobs = self.jobs.clone();
            let ids = jobs.ids();
            let batch = jobs.commit_step(
                if fold { Via::Fold } else { Via::Wait },
                &scopes,
                self.max_steps != Some(n),
                output_bytes,
                |batch| {
                    if !batch.fold_text.is_empty()
                        && let Some(Message::Tool { content, .. }) = self.messages.last_mut()
                    {
                        if let Some(last) = record["run_results"]
                            .as_array_mut()
                            .and_then(|rows| rows.last_mut())
                        {
                            last["output"] = json!(content);
                        }
                        content.push_str(&batch.fold_text);
                        self.context_tokens = self
                            .context_tokens
                            .saturating_add(batch.fold_text.len() as u64 / 3 + 1);
                    }
                    record["output_bytes"] = json!(batch.output_bytes);
                    record["deliveries"] = json!(batch.deliveries);
                    if ids != TaskIds::default() {
                        record["task_ids"] = json!(ids);
                    }
                    self.publish(*committed, record)
                },
            )?;
            if batch.committed_users != 0 {
                on_event(SessionEvent::Interjections(batch.committed_users));
            }
            let charged_bytes = batch.output_bytes.unwrap_or(output_bytes);
            *committed = self.messages.len();
            if let Some(log) = &mut self.log {
                log.ordinal += 1;
                let recorder = host_recorder
                    .and_then(Rc::into_inner)
                    .map(RefCell::into_inner);
                log.record_runs(step, &recorded, recorder);
                self.deferred.flush(log, false);
            }
            stats.steps += 1;
            stats.timing.model_ms += model_ms;
            stats.timing.run_ms += run_ms;
            stats.timing.tool_bytes += tool_bytes;
            stats.timing.output_bytes += charged_bytes;
            stats.timing.llm_calls += query_calls;
            stats.timing.agent_calls += agent_calls;
            self.pending_agent_usage = Default::default();
            self.pending_agent_calls = 0;
            add_usage(&mut stats.usage, &step_usage);
            on_event(SessionEvent::Usage(&stats.usage));
            if waiting {
                on_event(SessionEvent::Notice("Waiting."));
                self.settle_background(self.max_steps != Some(n), cancel, on_event)?;
                *committed = self.messages.len();
            }
            if let Some(answer) = answer {
                return Ok(answer);
            }
        }
        self.settle_background(false, cancel, on_event)?;
        *committed = self.messages.len();
        bail!(
            "Turn stopped after {} steps (Step limit)",
            self.max_steps.unwrap_or(usize::MAX)
        )
    }
}

fn bounded_hook_payload(mut failure: nib::platform::HookFailure, budget: usize) -> String {
    let clip = |text: &mut String, cap: usize| {
        if text.len() > cap {
            text.truncate(text.floor_char_boundary(cap.saturating_sub("…".len())));
            text.push('…');
        }
    };
    clip(&mut failure.command, budget / 8);
    let mut payload = json!({"hook":failure}).to_string();
    while payload.len() > budget {
        let cap = failure.output.len() / 2;
        clip(&mut failure.output, cap);
        payload = json!({"hook":failure}).to_string();
    }
    payload
}

struct ResolvedRun {
    code: String,
    base: Option<String>,
    cwd: Option<String>,
}

fn resolve_cwd(
    log: Option<&log::Log>,
    requested: Option<String>,
) -> Result<Option<String>, String> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    let error = || {
        format!(
            "error: cannot use Run cwd {}: InvalidDirectory",
            serde_json::json!(requested)
        )
    };
    let root = if let Some(root) = log.and_then(|log| log.header["cwd"].as_str()) {
        PathBuf::from(root)
    } else {
        std::env::current_dir().map_err(|_| error())?
    };
    if requested.is_empty() || requested.contains('\0') {
        return Err(error());
    }
    let path = std::fs::canonicalize(root.join(&requested)).map_err(|_| error())?;
    if !path.is_dir() {
        return Err(error());
    }
    Ok(Some(path.to_str().ok_or_else(error)?.to_owned()))
}

fn resolve_run(call: &ToolCall, log: Option<&log::Log>) -> Result<Result<ResolvedRun, String>> {
    Ok(match (call.kind.as_str(), call.function.name.as_str()) {
        ("function" | "custom", "run") => serde_json::from_str::<RunArgs>(&call.function.arguments)
            .map_err(|_| "error: expected Run arguments {code: string, cwd?: string}".into())
            .and_then(|args| {
                let requested = if call.kind == "custom" {
                    args.code
                        .lines()
                        .next()
                        .and_then(|line| line.strip_prefix("// @cwd:"))
                        .map(|value| {
                            serde_json::from_str::<String>(value).map_err(|_| {
                                "error: expected a JSON string after // @cwd:".to_owned()
                            })
                        })
                        .transpose()?
                } else {
                    args.cwd
                };
                let cwd = resolve_cwd(log, requested)?;
                Ok(ResolvedRun {
                    code: args.code,
                    base: None,
                    cwd,
                })
            }),
        ("function", "rerun") => {
            let Ok(args) = serde_json::from_str::<RerunArgs>(&call.function.arguments) else {
                return Ok(Err("error: expected {base: string, edits?: [{old_text: string, new_text: string}]}".into()));
            };
            let Some(source) = log
                .map(|log| log.find_source(&args.base))
                .transpose()?
                .flatten()
            else {
                return Ok(Err("error: base source unavailable in this Session".into()));
            };
            let original = source.cwd;
            let cwd = match resolve_cwd(log, original.clone()) {
                Ok(cwd) if cwd == original => cwd,
                Ok(_) => {
                    return Ok(Err(
                        "error: original Run cwd no longer resolves to the same directory".into(),
                    ));
                }
                Err(error) => return Ok(Err(error)),
            };
            patch_source(source.code, &args.edits).map(|code| ResolvedRun {
                code,
                base: Some(args.base),
                cwd,
            })
        }
        _ => Err("error: expected run or rerun".into()),
    })
}

fn execute(
    code: Result<&str, &str>,
    cancel: Arc<AtomicBool>,
    budget: usize,
) -> (sandbox::RunResult, Option<sandbox::RunRecord>) {
    match code {
        Ok(code) => {
            let record = sandbox::run(code, cancel);
            (
                record
                    .session_preview(budget, None)
                    .expect("unreferenced preview"),
                Some(record),
            )
        }
        Err(error) => (
            sandbox::RunResult {
                ok: false,
                logs: String::new(),
                value: None,
                error: Some(error.into()),
                truncated: false,
                full_output: None,
                stopped: None,
            },
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{FunctionCall, Reply};

    fn answer(text: &str) -> Reply {
        Reply {
            message: Message::Assistant {
                content: Some(text.into()),
                tool_calls: vec![],
                phase: None,
                step_effort: None,
                legacy_reasoning: None,
                reasoning_content: None,
                continuation: None,
            },
            finish_reason: "stop".into(),
            usage: Usage::default(),
        }
    }

    fn call(id: &str) -> Reply {
        Reply {
            message: Message::Assistant {
                content: None,
                tool_calls: vec![ToolCall {
                    id: id.into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "run".into(),
                        arguments: r#"{"code":"6 * 7"}"#.into(),
                    },
                }],
                phase: None,
                step_effort: None,
                legacy_reasoning: None,
                reasoning_content: None,
                continuation: None,
            },
            finish_reason: "tool_calls".into(),
            usage: Usage::default(),
        }
    }

    struct Mock {
        replies: std::collections::VecDeque<Reply>,
    }
    impl Provider for Mock {
        fn complete(
            &mut self,
            _: &[Message],
            _: &mut dyn FnMut(StreamEvent),
            _: &AtomicBool,
        ) -> Result<Reply> {
            self.replies
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("offline"))
        }
    }

    fn turn(
        session: &mut Session<Mock>,
        prompt: &str,
        mut on_run: impl FnMut(&sandbox::RunResult),
    ) -> Result<String> {
        session.turn(
            prompt.into(),
            &Arc::new(AtomicBool::new(false)),
            &mut TurnStats::default(),
            |event| {
                if let SessionEvent::RunEnd { result, .. } = event {
                    on_run(result);
                }
            },
        )
    }

    #[test]
    fn tool_result_and_history() {
        let mut session = Session::new(Mock {
            replies: [call("r1"), answer("42"), answer("still 42")].into(),
        });
        let answer = turn(&mut session, "calculate", |r| {
            assert_eq!(r.value.as_deref(), Some("42"))
        })
        .unwrap();
        assert_eq!(answer, "42");
        assert!(
            matches!(&session.messages[3], Message::Tool { tool_call_id, content, .. } if tool_call_id == "r1" && content.contains("42"))
        );
        turn(&mut session, "again", |_| unreachable!()).unwrap();
        assert_eq!(session.messages.len(), 7);
        session.reset().unwrap();
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn failed_turn_retains_completed_steps() {
        let mut session = Session::new(Mock {
            replies: [answer("first"), call("r1")].into(),
        });
        turn(&mut session, "one", |_| unreachable!()).unwrap();
        assert!(turn(&mut session, "two", |_| {}).is_err());
        assert_eq!(session.messages.len(), 6);
        assert!(matches!(
            session.messages.last(),
            Some(Message::Tool { .. })
        ));
        assert!(turn(&mut session, "three", |_| {}).is_err());
        assert_eq!(session.messages.len(), 6);
    }

    #[test]
    fn failed_cross_service_open_keeps_original_session() {
        let temp = tempfile::tempdir().unwrap();
        let settings = |provider: &str, model: &str| Settings {
            home: temp.path().join("home"),
            cwd: temp.path().into(),
            model: model.into(),
            provider: provider.into(),
            effort: "default".into(),
            selected_effort: None,
            context_window: 128000,
            max_steps: None,
            tune: String::new(),
            patches_off: String::new(),
            record_tools: false,
            background_after_ms: None,
            fetch: None,
            network: Network::default(),
            run_output_bytes: sandbox::OUTPUT_BYTES,
            sandbox: Default::default(),
            hooks: Default::default(),
            user_home: None,
            codex_home: None,
            local_rust_toolchain: None,
            agent_concurrency: 4,
            query_limits: Default::default(),
            query_small_model: None,
        };
        let mut session = Session::open(
            Mock {
                replies: [answer("first"), answer("still original")].into(),
            },
            settings("one", "gpt-original"),
            None,
        )
        .unwrap();
        turn(&mut session, "first", |_| unreachable!()).unwrap();
        let id = session.id().to_owned();
        let directory = temp.path().join("home/sessions");
        let moved = temp.path().join("old-sessions");
        std::fs::rename(&directory, &moved).unwrap();
        std::fs::write(&directory, "not a directory").unwrap();
        assert!(
            session
                .switch_model(
                    Mock {
                        replies: [answer("wrong")].into()
                    },
                    settings("two", "claude-local")
                )
                .is_err()
        );
        assert_eq!(session.id(), id);
        assert_eq!(session.provider_id(), "one");
        assert_eq!(session.model(), "gpt-original");
        assert_eq!(session.messages.len(), 3);
        assert_eq!(
            turn(&mut session, "second", |_| unreachable!()).unwrap(),
            "still original"
        );
        assert_eq!(session.messages.len(), 5);
    }

    #[test]
    fn model_switch_before_first_step_reinitializes_same_session_and_resume() {
        let temp = tempfile::tempdir().unwrap();
        let settings = |service: &str, model: &str| Settings {
            home: temp.path().join("home"),
            cwd: temp.path().into(),
            model: model.into(),
            provider: service.into(),
            effort: "default".into(),
            selected_effort: None,
            context_window: 128000,
            max_steps: None,
            tune: String::new(),
            patches_off: String::new(),
            record_tools: false,
            background_after_ms: None,
            fetch: None,
            network: Network::default(),
            run_output_bytes: sandbox::OUTPUT_BYTES,
            sandbox: Default::default(),
            hooks: Default::default(),
            user_home: None,
            codex_home: None,
            local_rust_toolchain: None,
            agent_concurrency: 4,
            query_limits: Default::default(),
            query_small_model: None,
        };
        let mut session = Session::open(
            Mock {
                replies: Default::default(),
            },
            settings("one", "gpt-fixture"),
            None,
        )
        .unwrap();
        let id = session.id().to_owned();
        let original = session.log.as_ref().unwrap().header.clone();
        assert!(
            !session
                .switch_model(
                    Mock {
                        replies: Default::default()
                    },
                    settings("two", "deepseek-fixture")
                )
                .unwrap()
        );
        assert_eq!(session.id(), id);
        assert_eq!(session.provider_id(), "two");
        let header = session.log.as_ref().unwrap().header.clone();
        assert_eq!(header["profile"], "deepseek");
        assert_eq!(header["tuning"]["delivery"], "tool");
        assert_ne!(header["system_sha"], original["system_sha"]);
        drop(session);
        let (log, history) = log::Log::resume(&temp.path().join("home/sessions"), &id).unwrap();
        assert_eq!(log.header["provider"], "custom");
        assert_eq!(log.header["custom_provider"], "two");
        assert_eq!(log.header["profile"], "deepseek");
        assert!(matches!(history.as_slice(), [Message::System { .. }]));
        assert_eq!(log.ordinal, 0);
    }

    #[test]
    fn recording_obeys_completed_step_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let settings = || Settings {
            home: temp.path().join("home"),
            cwd: temp.path().into(),
            model: "mock".into(),
            provider: "chat_completions".into(),
            effort: "default".into(),
            selected_effort: None,
            context_window: 128000,
            max_steps: None,
            tune: String::new(),
            patches_off: String::new(),
            record_tools: true,
            background_after_ms: None,
            fetch: None,
            network: Network::default(),
            run_output_bytes: sandbox::OUTPUT_BYTES,
            sandbox: Default::default(),
            hooks: Default::default(),
            user_home: None,
            codex_home: None,
            local_rust_toolchain: None,
            agent_concurrency: 4,
            query_limits: Default::default(),
            query_small_model: None,
        };
        let read = |id| {
            let mut reply = call(id);
            if let Message::Assistant { tool_calls, .. } = &mut reply.message {
                tool_calls[0].function.arguments =
                    json!({"code":"await tools.read({path:'input.txt'})"}).to_string();
            }
            reply
        };
        std::fs::write(temp.path().join("input.txt"), "fixture").unwrap();
        let mut reply = read("first");
        if let Message::Assistant { tool_calls, .. } = &mut reply.message {
            let mut second = tool_calls[0].clone();
            second.id = "second".into();
            tool_calls.push(second);
        }
        let mut session = Session::open(
            Mock {
                replies: [reply, read("retry"), answer("ok")].into(),
            },
            settings(),
            None,
        )
        .unwrap();
        let path = temp
            .path()
            .join("home/sessions")
            .join(format!("{}.calls.jsonl", session.id()));
        let cancel = Arc::new(AtomicBool::new(false));
        let result = session.turn(
            "arithmetic".into(),
            &cancel,
            &mut TurnStats::default(),
            |event| {
                if matches!(event, SessionEvent::RunEnd { .. }) {
                    cancel.store(true, Ordering::Release);
                }
            },
        );
        assert!(result.is_err());
        assert!(!path.exists());
        assert_eq!(session.log.as_ref().unwrap().ordinal, 0);

        // A canceled Step never published the original bytes, so the retry
        // must not refer to them through a same_as alias.
        assert_eq!(turn(&mut session, "retry", |_| {}).unwrap(), "ok");
        let calls = std::fs::read_to_string(&path).unwrap();
        let row: Value = serde_json::from_str(calls.lines().next().unwrap()).unwrap();
        assert_eq!(row["name"], "read");
        assert!(row["result"].as_str().unwrap().contains("fixture"));

        // A later failed model Step must not discard a committed Run.
        let mut session = Session::open(
            Mock {
                replies: [call("r")].into(),
            },
            settings(),
            None,
        )
        .unwrap();
        let path = temp
            .path()
            .join("home/sessions")
            .join(format!("{}.calls.jsonl", session.id()));
        assert!(turn(&mut session, "arithmetic", |_| {}).is_err());
        let row: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(row["step"], 1);
        assert_eq!(row["meta"]["rust_pure"]["result"]["value"], "42");
    }

    // A committed fixture with a large result in the latest whole Run group.
    fn compaction_history() -> Vec<Message> {
        vec![
            Message::System {
                content: "frozen".into(),
            },
            Message::User {
                content: "exact constraint".into(),
                images: vec![],
                local: Default::default(),
            },
            answer(&"old".repeat(4500)).message,
            answer(&"older".repeat(3000)).message,
            call("c").message,
            Message::Tool {
                images: vec![],
                tool_call_id: "c".into(),
                content: format!("{}MIDDLE-NEEDLE{}", "界".repeat(1600), "尾".repeat(1600)),
            },
        ]
    }

    fn compaction_session() -> (tempfile::TempDir, Session<Mock>) {
        let temp = tempfile::tempdir().unwrap();
        let mut session = Session::new(Mock {
            replies: [answer("handoff")].into(),
        });
        session.messages = compaction_history();
        session.context_window = 16_000;
        session.context_tokens = context::estimate(&session.messages);
        session.log = Some(
            log::Log::create(temp.path(), json!({"model":"mock"}), &session.messages).unwrap(),
        );
        (temp, session)
    }

    #[cfg(unix)]
    #[test]
    fn compaction_archives_exact_result_before_durable_replacement() {
        let (_temp, mut session) = compaction_session();
        let Message::Tool {
            content: original, ..
        } = session.messages.last().unwrap()
        else {
            unreachable!()
        };
        let original = original.clone();
        let log = session.log.as_ref().unwrap();
        let id = log.id.clone();
        let directory = log.directory.clone();
        let output = log.output_directory().unwrap();
        let path = context::evidence_path(&output, &original);
        let log_path = directory.join(format!("{id}.jsonl"));
        let before = std::fs::read(&log_path).unwrap();
        assert!(!output.exists());
        session
            .compact_manual("", &AtomicBool::new(false), |_| {})
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let Message::Tool {
            content,
            tool_call_id,
            ..
        } = session.messages.last().unwrap()
        else {
            panic!("lost Run group")
        };
        assert_eq!(tool_call_id, "c");
        assert!(content.contains(&format!("[recorded output: {}]", path.display())));
        assert!(content.contains("bytes omitted by compaction"));
        assert!(!content.contains("MIDDLE-NEEDLE"));
        assert!(content.len() < original.len() / 8);
        assert!(std::fs::read(&log_path).unwrap().starts_with(&before));
        let expected = log::messages_to_log(&session.messages, "mock").unwrap();
        drop(session);
        let (log, history) = log::Log::resume(&directory, &id).unwrap();
        assert_eq!(log::messages_to_log(&history, "mock").unwrap(), expected);
        assert_eq!(log.context_tokens, context::estimate(&history));
        assert_eq!(log.ordinal, 3);
        log.save_evidence(&original).unwrap(); // content-addressed dedup
        assert_eq!(std::fs::read_dir(output).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn compaction_evidence_failure_preserves_committed_log() {
        let (_temp, mut session) = compaction_session();
        let log = session.log.as_ref().unwrap();
        let output = log.output_directory().unwrap();
        let path = log.directory.join(format!("{}.jsonl", log.id));
        std::fs::write(&output, "blocked").unwrap();
        let before = std::fs::read(&path).unwrap();
        let tokens = session.context_tokens;
        let expected = log::messages_to_log(&session.messages, "mock").unwrap();
        assert!(
            session
                .compact_manual("", &AtomicBool::new(false), |_| {})
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(session.context_tokens, tokens);
        assert_eq!(
            log::messages_to_log(&session.messages, "mock").unwrap(),
            expected
        );
        session.provider.replies.push_back(answer("handoff"));
        let mut committed = session.messages.len();
        let mut notices = Vec::new();
        session
            .compact(
                &mut committed,
                &mut TurnStats::default(),
                &AtomicBool::new(false),
                &mut |event| {
                    if let SessionEvent::Notice(s) = event {
                        notices.push(s.to_owned());
                    }
                },
            )
            .unwrap();
        assert!(notices[0].contains("automatic compaction failed"));
        assert_eq!(session.compact_backoff, tokens + session.context_window / 8);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn compaction_evidence_rejects_symlinks_and_corrupt_dedup() {
        use std::os::unix::fs::symlink;
        let (temp, session) = compaction_session();
        let log = session.log.as_ref().unwrap();
        let output = log.output_directory().unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let text = "fixture".repeat(400);
        let filename = context::evidence_path(&outside, &text);
        symlink(&outside, &output).unwrap();
        assert!(log.save_evidence(&text).is_err());
        assert!(!filename.exists());
        std::fs::remove_file(&output).unwrap();
        std::fs::create_dir(&output).unwrap();
        let target = context::evidence_path(&output, &text);
        std::fs::write(&filename, "untouched").unwrap();
        symlink(&filename, &target).unwrap();
        assert!(log.save_evidence(&text).is_err());
        assert_eq!(std::fs::read_to_string(&filename).unwrap(), "untouched");
        std::fs::remove_file(&target).unwrap();
        std::fs::write(&target, "x".repeat(text.len())).unwrap();
        assert!(log.save_evidence(&text).is_err());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "x".repeat(text.len())
        );
    }

    #[cfg(unix)]
    #[test]
    fn compaction_cancel_before_evidence_keeps_log_untouched() {
        let (_temp, mut session) = compaction_session();
        let log = session.log.as_ref().unwrap();
        let output = log.output_directory().unwrap();
        let path = log.directory.join(format!("{}.jsonl", log.id));
        let before = std::fs::read(&path).unwrap();
        let cancel = AtomicBool::new(false);
        assert!(
            session
                .compact_manual("", &cancel, |event| {
                    if matches!(event, SessionEvent::Usage(_)) {
                        cancel.store(true, Ordering::Release);
                    }
                })
                .is_err()
        );
        assert!(!output.exists());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(session.compact_backoff, 0);
    }

    #[test]
    fn compaction_backoff_retries_at_growth_boundary_and_manual_bypasses() {
        let mut session = Session::new(Mock {
            replies: [answer(""), answer("handoff")].into(),
        });
        session.messages = compaction_history();
        session.context_window = 16_000;
        session.context_tokens = context::estimate(&session.messages);
        let mut committed = session.messages.len();
        let mut stats = TurnStats::default();
        let cancel = AtomicBool::new(false);
        session
            .compact(&mut committed, &mut stats, &cancel, &mut |_| {})
            .unwrap();
        let boundary = session.context_tokens + session.context_window / 8;
        assert_eq!(session.compact_backoff, boundary);
        session.context_tokens = boundary - 1;
        session
            .compact(&mut committed, &mut stats, &cancel, &mut |_| {})
            .unwrap();
        assert_eq!(session.provider.replies.len(), 1);
        session.context_tokens = boundary;
        session
            .compact(&mut committed, &mut stats, &cancel, &mut |_| {})
            .unwrap();
        assert!(session.provider.replies.is_empty());
        assert_eq!(session.compact_backoff, 0);

        session.messages = compaction_history();
        session.compact_backoff = u64::MAX;
        session.provider.replies.push_back(answer("manual"));
        session.compact_manual("", &cancel, |_| {}).unwrap();
        assert_eq!(session.compact_backoff, 0);
    }

    #[test]
    fn oversized_summary_skips_without_mutating_committed_history() {
        let (_temp, mut session) = compaction_session();
        session.provider.replies = [answer(&"oversize".repeat(10000))].into();
        let before = session.messages.clone();
        let path = session
            .log
            .as_ref()
            .unwrap()
            .directory
            .join(format!("{}.jsonl", session.id()));
        let bytes = std::fs::read(&path).unwrap();
        let mut notices = Vec::new();
        session
            .compact_manual("", &AtomicBool::new(false), |event| {
                if let SessionEvent::Notice(message) = event {
                    notices.push(message.to_owned())
                }
            })
            .unwrap();
        assert_eq!(
            notices,
            ["compaction skipped: the summary would exceed the context budget"]
        );
        assert_eq!(
            serde_json::to_value(&session.messages).unwrap(),
            serde_json::to_value(before).unwrap()
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn compaction_no_room_backs_off_but_short_history_does_not() {
        let mut session = Session::new(Mock { replies: [].into() });
        session.context_window = 100;
        session.context_tokens = 100;
        let mut committed = session.messages.len();
        session
            .compact(
                &mut committed,
                &mut TurnStats::default(),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(session.compact_backoff, 0);
        session.messages = compaction_history();
        session.context_tokens = context::estimate(&session.messages);
        committed = session.messages.len();
        session
            .compact(
                &mut committed,
                &mut TurnStats::default(),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(
            session.compact_backoff,
            context::estimate(&session.messages) + 12
        );
    }

    #[test]
    fn step_limit() {
        const MAX_STEPS: usize = 16;
        let mut session = Session::new(Mock {
            replies: (0..MAX_STEPS).map(|i| call(&format!("r{i}"))).collect(),
        });
        session.max_steps = Some(MAX_STEPS);
        assert!(
            turn(&mut session, "loop", |_| {})
                .unwrap_err()
                .to_string()
                .contains("Step limit")
        );
        assert_eq!(session.messages.len(), 2 + 2 * MAX_STEPS);
    }
}
