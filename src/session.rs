mod context;
pub mod log;

use crate::{
    provider::{AttemptReport, Message, Provider, StreamEvent, ToolCall, Usage},
    sandbox,
};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

const MAX_STEPS: usize = 16;
const SYSTEM: &str = "You are nib, a focused coding assistant. Help the user understand and improve code. You can use run for pure JavaScript computations; it has no access to the host. Do not claim to have read, changed or tested workspace files. Answer directly when no Run is needed.";

pub fn validate_tuning(spec: &str) -> Result<()> {
    context::Tuning::resolve(context::Family::Unknown, spec).map(|_| ())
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
    pub record_tools: bool,
    pub run_output_bytes: usize,
}

pub struct Session<P> {
    provider: P,
    messages: Vec<Message>,
    log: Option<log::Log>,
    max_steps: usize,
    explicit_cap: bool,
    record_tools: bool,
    run_output_bytes: usize,
    context_window: u64,
    context_tokens: u64,
    compact_backoff: u64,
    effort: String,
    tuning: context::Tuning,
    tune_spec: String,
    extensions: nib::extensions::Snapshot,
    context_source: Option<(PathBuf, PathBuf)>,
}

#[derive(Default)]
pub struct TurnStats {
    pub usage: Usage,
    pub steps: usize,
    pub timing: TurnTiming,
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
    Step(usize),
    Stream(StreamEvent),
    RunStart(&'a str),
    RunEnd {
        result: &'a sandbox::RunResult,
        output: &'a str,
    },
    Usage(&'a Usage),
    Notice(&'a str),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    code: String,
    // Removed per-Run effort scheduling remains inert for legacy callers.
    #[serde(default, rename = "effort")]
    _effort: Option<serde_json::Value>,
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

impl<P: Provider> Session<P> {
    #[cfg(test)]
    pub fn new(provider: P) -> Self {
        Self {
            provider,
            messages: vec![Message::System {
                content: SYSTEM.into(),
            }],
            log: None,
            max_steps: MAX_STEPS,
            explicit_cap: false,
            record_tools: false,
            run_output_bytes: sandbox::OUTPUT_BYTES,
            context_window: 128000,
            context_tokens: 0,
            compact_backoff: 0,
            effort: "default".into(),
            tuning: context::Tuning::resolve(context::Family::Unknown, "").unwrap(),
            tune_spec: String::new(),
            extensions: Default::default(),
            context_source: None,
        }
    }

    pub fn open(
        mut provider: P,
        settings: Settings,
        resumed: Option<(log::Log, Vec<Message>)>,
    ) -> Result<Self> {
        let (log, messages, tuning, extensions) = if let Some((log, messages)) = resumed {
            let tuning = context::Tuning::from_log(&log.header["tuning"]);
            let extensions = context::restore_extensions(&log.header)?;
            (log, messages, tuning, extensions)
        } else {
            let family = context::Family::for_model(&settings.model);
            let tuning = context::Tuning::resolve(family, &settings.tune)?;
            let (system, system_sha, extensions) =
                context::system(&settings.home, &settings.cwd, settings.max_steps)?;
            let messages = vec![Message::System { content: system }];
            let mut header = json!({"cwd":settings.cwd,"provider":settings.provider,"model":settings.model,
                "family":family,"profile":family.profile(),"tuning":tuning,"system_sha":system_sha,
                "nib_version":env!("CARGO_PKG_VERSION"),"selected_effort":settings.selected_effort});
            context::record_extensions(&mut header, &extensions)?;
            let log = log::Log::create(&settings.home.join("sessions"), header, &messages)?;
            (log, messages, tuning, extensions)
        };
        let context_tokens = log.context_tokens;
        provider.set_cache_key(log.cache_key());
        Ok(Self {
            provider,
            messages,
            log: Some(log),
            max_steps: settings.max_steps.unwrap_or(MAX_STEPS),
            explicit_cap: settings.max_steps.is_some(),
            record_tools: settings.record_tools,
            run_output_bytes: settings.run_output_bytes,
            context_window: settings.context_window,
            context_tokens,
            compact_backoff: 0,
            effort: settings.effort,
            tuning,
            tune_spec: settings.tune,
            extensions,
            context_source: Some((settings.home, settings.cwd)),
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

    pub fn provider_id(&self) -> &str {
        self.log
            .as_ref()
            .and_then(|log| log.header["provider"].as_str())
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
            self.extensions.indexed.len(),
            self.extensions.skills.len()
        ));
        lines.push("Sandbox: pure JavaScript · host capabilities unavailable".into());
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
        if settings.provider != self.provider_id() {
            let next = Self::open(provider, settings, None)?;
            *self = next;
            return Ok(true);
        }
        // Same service: retain the frozen system, tuning, origin-tagged
        // continuations and Step ordinals, including across process resume.
        let log = self
            .log
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Missing Session log"))?;
        let tokens = context::estimate(&self.messages);
        log.append(json!({
            "from": self.messages.len(), "messages": [],
            "model": settings.model, "context_tokens": tokens,
            "selected_effort": settings.selected_effort,
        }))?;
        if self.context_window != settings.context_window || log.header["model"] != settings.model {
            self.compact_backoff = 0;
        }
        log.header["model"] = json!(settings.model);
        log.header["selected_effort"] = json!(settings.selected_effort);
        provider.set_cache_key(log.cache_key());
        self.provider = provider;
        self.context_window = settings.context_window;
        self.context_tokens = tokens;
        self.max_steps = settings.max_steps.unwrap_or(MAX_STEPS);
        self.explicit_cap = settings.max_steps.is_some();
        self.record_tools = settings.record_tools;
        self.run_output_bytes = settings.run_output_bytes;
        self.effort = settings.effort;
        self.tune_spec = settings.tune;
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
                let (system, sha, extensions) =
                    context::system(home, cwd, self.explicit_cap.then_some(self.max_steps))?;
                header["cwd"] = json!(cwd);
                header["system_sha"] = json!(sha);
                context::record_extensions(&mut header, &extensions)?;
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
        self.compact_backoff = 0;
        self.context_tokens = context::estimate(&self.messages);
        Ok(())
    }

    fn publish(&mut self, from: usize, mut record: Value) -> Result<()> {
        if let Some(log) = &mut self.log {
            record["from"] = json!(from);
            record["model"] = log.header["model"].clone();
            record["messages"] = log::messages_to_log(
                &self.messages[from..],
                log.header["model"].as_str().unwrap_or(""),
            )?;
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
        on_event(SessionEvent::Usage(&stats.usage));
        self.provider.begin_turn();
        let start = Instant::now();
        let mut committed = self.messages.len();
        self.messages.push(Message::User {
            content: self.extensions.expand(&prompt),
            images,
        });
        let result = self.steps(cancel, stats, &mut committed, &mut on_event);
        if result.is_err() {
            self.messages.truncate(committed);
            self.context_tokens = self.log.as_ref().map_or_else(
                || context::estimate(&self.messages),
                |log| log.context_tokens,
            );
        }
        stats.timing.wall_ms = elapsed(start);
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
        let before = context::estimate(&self.messages[..*committed]);
        let size = self
            .context_tokens
            .max(before)
            .saturating_add(context::estimate(pending));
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
        let before = context::estimate(history);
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
        let summary = self
            .provider
            .summarize(&request, plan.summary_tokens, cancel);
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
        let replacement = plan.replacement(history, &text, directory.as_deref())?;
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
        let after = context::estimate(&replacement);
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
            "compacted context: ~{before} → ~{after} tokens"
        )));
        Ok(Compaction::Compacted)
    }

    fn commit_interrupted(&mut self, committed: &mut usize, text: String) -> Result<()> {
        self.messages.push(Message::Assistant {
            content: Some(if text.is_empty() {
                "[interrupted by user]".into()
            } else {
                format!("{text}\n\n[interrupted by user]")
            }),
            tool_calls: vec![],
            phase: None,
            reasoning_content: None,
            continuation: None,
        });
        self.context_tokens = context::estimate(&self.messages);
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
    ) -> Result<String> {
        let mut seen = HashSet::new();
        for n in 1..=self.max_steps {
            ensure!(!cancel.load(Ordering::Acquire), "Canceled");
            self.compact(committed, stats, cancel, on_event)?;
            let start = Instant::now();
            on_event(SessionEvent::Step(n));
            let mut reports: Vec<AttemptReport> = Vec::new();
            let mut attempts = 0;
            let mut partial = String::new();
            let reply = self.provider.complete(
                &self.messages,
                &mut |event| {
                    match &event {
                        StreamEvent::AttemptStarted => {
                            attempts += 1;
                            partial.clear();
                        }
                        StreamEvent::Retry { .. } => partial.clear(),
                        StreamEvent::AttemptFinished(report) => reports.push(report.clone()),
                        StreamEvent::Text(text) => partial.push_str(text),
                        _ => {}
                    }
                    on_event(SessionEvent::Stream(event));
                },
                cancel,
            );
            let model_ms = elapsed(start);
            if cancel.load(Ordering::Acquire) {
                self.commit_interrupted(committed, partial)?;
                bail!("Canceled");
            }
            let reply = match reply {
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
            let answer = if tool_calls.is_empty() {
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
            let mut results = Vec::new();
            let mut tools = Vec::new();
            let mut run_ms = 0;
            let mut output_bytes = 0;
            let mut recording_id = if self.record_tools && !tool_calls.is_empty() {
                self.log.as_mut().and_then(log::Log::recording_id)
            } else {
                None
            };
            let step = self.log.as_ref().map_or(0, |log| log.ordinal + 1);
            let mut recorded = Vec::new();
            for (index, call) in tool_calls.iter().enumerate() {
                ensure!(!cancel.load(Ordering::Acquire), "Canceled");
                if let Ok(args) = serde_json::from_str::<RunArgs>(&call.function.arguments) {
                    on_event(SessionEvent::RunStart(&args.code));
                }
                let run_start = Instant::now();
                let start_ms = recording_id.as_ref().map(|_| log::now_ms());
                let (mut result, owned) = execute(call, cancel.clone(), self.run_output_bytes);
                if let (Some(log), Some(owned)) = (&self.log, &owned)
                    && owned.needs_archive(&result)
                {
                    // Archive the masked complete output, independent of opt-in raw
                    // call recording. A failed archive must not invent a reference.
                    let (text, partial) = owned.archive_output();
                    let saved = (|| -> Result<Option<sandbox::RunResult>> {
                        let path = context::evidence_path(&log.output_directory()?, &text);
                        let label = if partial {
                            "full output (prefix)"
                        } else {
                            "full output"
                        };
                        let reference = format!("[{label}: {}]", path.display());
                        let Some(preview) =
                            owned.preview_with_reference(self.run_output_bytes, &reference)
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
                let mut content = serde_json::to_string(&result)?;
                let remaining = self.max_steps - n;
                // Preserve the prototype's JSON result; explicit limits add the reference hint.
                if self.explicit_cap && remaining <= 3 {
                    content.push_str(&format!("\n[{remaining} Steps left in this Turn]"));
                }
                let bytes = content.len() as u64;
                let ms = elapsed(run_start);
                let display = result.display();
                on_event(SessionEvent::RunEnd {
                    result: &result,
                    output: &display,
                });
                let mut record = json!({"tool_call_id":call.id,"ok":result.ok,"run_ms":ms,"tool_bytes":0,"output_bytes":bytes,"calls_omitted":0});
                if self.explicit_cap {
                    record["remaining_steps"] = json!(remaining);
                }
                if let Some(reference) = &result.full_output {
                    record["full_output"] = json!(reference);
                }
                if let (Some(id), Some(start_ms), Some(owned)) = (&recording_id, start_ms, owned) {
                    match log::encode_pure_run(
                        &mut recorded,
                        step,
                        index,
                        id,
                        start_ms,
                        self.run_output_bytes,
                        owned,
                    ) {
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
                output_bytes += bytes;
                tools.push(Message::Tool {
                    tool_call_id: call.id.clone(),
                    content,
                });
            }
            ensure!(!cancel.load(Ordering::Acquire), "Canceled");
            self.messages.push(reply.message);
            self.messages.extend(tools);
            let tokens = reply
                .usage
                .prompt_tokens
                .saturating_add(reply.usage.completion_tokens)
                .saturating_add(output_bytes / 3);
            self.context_tokens = if tokens == 0 {
                context::estimate(&self.messages)
            } else {
                tokens
            };
            let mut record = json!({"usage":reply.usage,"turn_step":n,"effort":self.effort,
                "ms":elapsed(start),"model_ms":model_ms,"run_ms":run_ms,"attempts":attempts.max(1),
                "tool_bytes":0,"output_bytes":output_bytes,"run_results":results,"calls":[],"calls_omitted":0,
                "deliveries":[]});
            log::step_metrics(&mut record, &reports);
            self.publish(*committed, record)?;
            *committed = self.messages.len();
            if let Some(log) = &mut self.log {
                log.ordinal += 1;
                log.record_runs(step, &recorded);
            }
            stats.steps += 1;
            stats.timing.model_ms += model_ms;
            stats.timing.run_ms += run_ms;
            stats.timing.output_bytes += output_bytes;
            add_usage(&mut stats.usage, &reply.usage);
            on_event(SessionEvent::Usage(&stats.usage));
            if let Some(answer) = answer {
                return Ok(answer);
            }
        }
        bail!("Turn stopped after {} steps (Step limit)", self.max_steps)
    }
}

fn execute(
    call: &ToolCall,
    cancel: Arc<AtomicBool>,
    budget: usize,
) -> (sandbox::RunResult, Option<sandbox::RunRecord>) {
    let args = if matches!(call.kind.as_str(), "function" | "custom") && call.function.name == "run"
    {
        serde_json::from_str::<RunArgs>(&call.function.arguments)
            .map_err(|_| "invalid Run arguments")
    } else {
        Err("unknown tool")
    };
    match args {
        Ok(args) => {
            let record = sandbox::run(&args.code, cancel);
            (record.preview_with_budget(budget), Some(record))
        }
        Err(error) => (
            sandbox::RunResult {
                ok: false,
                logs: String::new(),
                value: None,
                error: Some(error.into()),
                truncated: false,
                full_output: None,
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
            matches!(&session.messages[3], Message::Tool { tool_call_id, content } if tool_call_id == "r1" && content.contains("42"))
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
            record_tools: false,
            run_output_bytes: sandbox::OUTPUT_BYTES,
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
            record_tools: true,
            run_output_bytes: sandbox::OUTPUT_BYTES,
        };
        let mut reply = call("first");
        if let Message::Assistant { tool_calls, .. } = &mut reply.message {
            let mut second = tool_calls[0].clone();
            second.id = "second".into();
            tool_calls.push(second);
        }
        let mut session = Session::open(
            Mock {
                replies: [reply].into(),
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
            },
            answer(&"old".repeat(4500)).message,
            answer(&"older".repeat(3000)).message,
            call("c").message,
            Message::Tool {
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
        let mut session = Session::new(Mock {
            replies: (0..MAX_STEPS).map(|i| call(&format!("r{i}"))).collect(),
        });
        assert!(
            turn(&mut session, "loop", |_| {})
                .unwrap_err()
                .to_string()
                .contains("Step limit")
        );
        assert_eq!(session.messages.len(), 2 + 2 * MAX_STEPS);
    }
}
