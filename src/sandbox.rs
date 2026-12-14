pub mod benchmark;
mod diagnostics;
mod file_host;
pub use file_host::{FileRun, RunAccess, RunHandoff, ViewAccess, completion_summary, run_files};
mod output;
pub mod record;
pub(crate) mod redaction;
mod scheduler;

pub(crate) use output::Capture;
use rquickjs::{
    Coerced, Context, Ctx, Error, FromJs, Function, Object, Promise, Runtime, Value,
    context::EvalOptions,
};
use scheduler::{Budget, Scheduler};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub const OUTPUT_BYTES: usize = 32 * 1024;
const MEMORY_BYTES: usize = 64 * 1024 * 1024;
const SOURCE_BYTES: usize = 64 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(300);
pub const MAX_CALL_RECORDS: usize = 200;

#[derive(Clone, Copy)]
struct Limits {
    source_bytes: usize,
    memory_bytes: usize,
    stack_bytes: usize,
    time: Duration,
    pending_args: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            source_bytes: SOURCE_BYTES,
            memory_bytes: MEMORY_BYTES,
            stack_bytes: 1024 * 1024,
            time: TIME_LIMIT,
            pending_args: MEMORY_BYTES,
        }
    }
}

// This is the current CLI/model presentation envelope, not the Run's owned data.
#[derive(Debug, Serialize)]
pub struct RunResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub logs: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

impl RunResult {
    pub fn display(&self) -> String {
        let mut text = self.logs.clone();
        if let Some(value) = &self.value {
            text.push_str("result: ");
            text.push_str(value);
        }
        if let Some(error) = &self.error {
            text.push_str(error);
        }
        if let Some(reference) = &self.full_output {
            text.push('\n');
            text.push_str(reference);
        }
        text
    }

    // Session uses one textual preview for the model, log and RunEnd event.
    pub fn session_display(&self, failed: bool) -> String {
        let mut text = if self.truncated {
            self.logs.clone()
        } else {
            self.logs.trim_end_matches('\n').to_owned()
        };
        if let Some(completion) = self.value.as_ref().or(self.error.as_ref()) {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            if self.value.is_some() && !self.truncated {
                text.push_str("result: ");
            }
            text.push_str(completion);
        }
        if text.is_empty() {
            text.push_str("(no output)");
        }
        if let Some(reference) = &self.full_output {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(reference);
            text.push('\n');
        }
        if let Some(stopped) = &self.stopped {
            text.push('\n');
            text.push_str(stopped);
        } else if failed {
            text.push_str(RUN_FAILURE_GUIDANCE);
        }
        text
    }
}

const RUN_FAILURE_GUIDANCE: &str = "\n[Run script failed. Correct the script and continue the task; this error is not a reason to end the Turn.]";

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum End {
    Ok,
    Error,
    Timeout,
    Cancelled,
}

impl End {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
        }
    }
}

// In-memory Run record; Session owns durable identity, persistence, and policy.
#[derive(Debug, Serialize)]
pub struct RunRecord {
    source: String,
    source_bytes: usize,
    end: End,
    value: Option<String>,
    error: Option<String>,
    console: Capture,
    calls: CallRecords,
    elapsed_ms: u128,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    file_tools: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    process_tools: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    background_tools: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    llm_tools: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    view_tools: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    fetch_tools: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    mcp_tools: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    search_tools: bool,
}

// Exact pure computation result, independent of the preview and timing.
// Source is already committed in the main log; no host call data is supported.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PureResult {
    pub source_bytes: usize,
    pub console: String,
    pub console_bytes: usize,
    pub console_count: usize,
    pub value: Option<String>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub file_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub process_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub llm_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub view_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fetch_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mcp_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub search_tools: bool,
}

impl RunRecord {
    pub(crate) fn from_virtual(
        code: &str,
        console: Capture,
        value: Option<String>,
        error: Option<String>,
    ) -> Self {
        let error = error.map(|error| diagnostics::source_context(error, code));
        Self {
            source: code.into(),
            source_bytes: code.len(),
            end: if error.is_some() { End::Error } else { End::Ok },
            value,
            error,
            console,
            calls: Default::default(),
            elapsed_ms: 0,
            file_tools: true,
            process_tools: false,
            background_tools: false,
            llm_tools: false,
            view_tools: false,
            fetch_tools: false,
            mcp_tools: false,
            search_tools: false,
        }
    }
    pub fn llm_tools(&self) -> bool {
        self.llm_tools
    }
    pub fn background_tools(&self) -> bool {
        self.background_tools
    }
    pub fn process_tools(&self) -> bool {
        self.process_tools
    }
    pub fn created_calls(&self) -> usize {
        self.calls.created
    }
    pub fn tool_bytes(&self) -> usize {
        self.calls.tool_bytes
    }

    pub fn calls_omitted(&self) -> usize {
        self.calls.created - self.calls.entries.len()
    }

    pub fn call_records(&self, run_index: usize) -> Vec<serde_json::Value> {
        self.calls
            .entries
            .iter()
            .map(|entry| {
                let mut row = serde_json::to_value(entry).expect("call observation");
                row["run_index"] = serde_json::json!(run_index);
                row
            })
            .collect()
    }

    pub fn process_completion_summary(&self) -> Option<String> {
        if self.calls.bash_failed == 0 {
            return None;
        }
        let mut text = format!(
            "Bash: {} {} completed; ",
            self.calls.bash_completed,
            if self.calls.bash_completed == 1 {
                "command"
            } else {
                "commands"
            }
        );
        for (i, (index, code, timed)) in self.calls.bash_failures.iter().enumerate() {
            if i > 0 {
                text.push_str(", ");
            }
            if *timed {
                text.push_str(&format!("bash #{index} timed out"));
            } else {
                text.push_str(&format!("bash #{index} exit {}", code.unwrap_or(1)));
            }
        }
        let omitted = self.calls.bash_failed - self.calls.bash_failures.len();
        if omitted > 0 {
            text.push_str(&format!(", {omitted} more"));
        }
        text.push('.');
        Some(text)
    }
    pub fn tool_summary(&self, limit: usize) -> serde_json::Value {
        use serde_json::json;
        let mut counts: Vec<(&str, usize)> = Vec::new();
        let mut failures = 0;
        let mut operations = Vec::new();
        let mut files = Vec::new();
        for call in self
            .calls
            .entries
            .iter()
            .take(limit)
            .filter(|call| call.dispatched)
        {
            if let Some((_, n)) = counts.iter_mut().find(|(name, _)| *name == call.name) {
                *n += 1;
            } else {
                counts.push((&call.name, 1));
            }
            failures += usize::from(!call.ok);
            let mut operation = json!({"name":call.name,"duration_ms":call.end_ms.saturating_sub(call.start_ms),"failed":!call.ok,"truncated":false,"timed_out":false});
            if let Some(detail) = call
                .detail
                .command
                .as_ref()
                .or(call.detail.edit_path.as_ref())
                .or(call.detail.path.as_ref())
            {
                operation["detail"] = json!(detail);
            }
            if let Some(id) = &call.detail.id {
                operation["id"] = json!(id);
            }
            if call.detail.background {
                operation["background"] = json!(true);
            }
            if let Some(code) = call.detail.bash_exit {
                operation["exit_code"] = json!(code);
            }
            if let Some(output) = &call.detail.bash_output {
                operation["output"] = json!(output);
            }
            operation["timed_out"] = json!(call.detail.bash_timed_out);
            operation["truncated"] = json!(call.detail.bash_output_truncated);
            if let Some(query) = &call.detail.search_query {
                operation["query"] = json!(query);
            }
            if let Some(path) = &call.detail.path {
                let file = json!({"tool":call.name,"path":path});
                if !files.contains(&file) {
                    files.push(file);
                }
            }
            operations.push(operation);
        }
        let counts: Vec<_> = counts
            .into_iter()
            .map(|(name, count)| json!({"name":name,"count":count}))
            .collect();
        let mut summary = json!({"counts":counts,"omitted":self.calls.created-self.calls.entries.len().min(limit),"failures":failures,"files":files});
        if !operations.is_empty() {
            summary["operations"] = json!(operations);
        }
        summary
    }

    pub fn end(&self) -> &End {
        &self.end
    }

    pub fn elapsed_ms(&self) -> u128 {
        self.elapsed_ms
    }

    pub fn incomplete(&self) -> bool {
        matches!(self.end, End::Timeout | End::Cancelled)
            || self.source.len() != self.source_bytes
            || self.console.full_truncated
    }

    pub fn into_pure_result(self) -> Option<PureResult> {
        if self.calls.created != 0 {
            return None;
        }
        Some(PureResult {
            source_bytes: self.source_bytes,
            console: self.console.full,
            console_bytes: self.console.bytes,
            console_count: self.console.count,
            value: self.value,
            error: self.error,
            file_tools: self.file_tools,
            process_tools: self.process_tools,
            background_tools: self.background_tools,
            llm_tools: self.llm_tools,
            view_tools: self.view_tools,
            fetch_tools: self.fetch_tools,
            mcp_tools: self.mcp_tools,
            search_tools: self.search_tools,
        })
    }

    pub fn preview(&self) -> RunResult {
        self.preview_with_budget(OUTPUT_BYTES)
    }

    pub fn preview_with_budget(&self, budget: usize) -> RunResult {
        self.preview_with_policy(budget, true)
    }

    fn session_preview_budget(&self, budget: usize) -> usize {
        if !self.calls.stopped.is_empty() {
            budget.saturating_sub(self.calls.stopped.len() + 1)
        } else if self.end != End::Ok {
            budget.saturating_sub(RUN_FAILURE_GUIDANCE.len())
        } else {
            budget
        }
    }

    pub fn session_preview(&self, budget: usize, reference: Option<&str>) -> Option<RunResult> {
        let mut budget = self.session_preview_budget(budget);
        if let Some(reference) = reference {
            budget = budget.checked_sub(reference.len() + 2)?;
            if budget < 1024 {
                return None;
            }
        }
        let mut result = self.preview_with_format(budget, true, true);
        result.full_output = reference.map(str::to_owned);
        result.stopped = (!self.calls.stopped.is_empty()).then(|| self.calls.stopped.clone());
        Some(result)
    }

    /// Masked evidence, bounded independently of the model preview.
    /// Do not append the completion after a lost console suffix: the archive
    /// is explicitly a prefix in that case.
    pub fn archive_output(&self) -> (String, bool) {
        use redaction::{Text, mask};
        const LIMIT: usize = 16 * 1024 * 1024;
        let console = self.console.presentation();
        let mut text = console.full.clone();
        if console.full_truncated {
            return (text, true);
        }
        text.truncate(text.trim_end_matches('\n').len());
        let completion = self
            .value
            .as_deref()
            .map(|value| ("result: ", value, Text::Rendered))
            .or_else(|| self.error.as_deref().map(|error| ("", error, Text::Plain)));
        if let Some((prefix, value, mode)) = completion {
            if !text.is_empty() && text.len() < LIMIT {
                text.push('\n');
            }
            let value = mask(value, mode);
            let total = text
                .len()
                .saturating_add(prefix.len())
                .saturating_add(value.len());
            let n = (LIMIT - text.len()).min(prefix.len());
            text.push_str(&prefix[..n]);
            let n = value.floor_char_boundary((LIMIT - text.len()).min(value.len()));
            text.push_str(&value[..n]);
            if total > LIMIT {
                return (text, true);
            }
        }
        if !text.is_empty() && !text.ends_with('\n') && text.len() < LIMIT {
            text.push('\n');
        }
        (text, false)
    }

    pub fn needs_archive(&self, preview: &RunResult) -> bool {
        preview.truncated || self.console.presentation().bytes > 64 * 1024
    }

    pub fn preview_with_reference(&self, budget: usize, reference: &str) -> Option<RunResult> {
        let remaining = budget.checked_sub(reference.len() + 1)?;
        // A path cannot consume the whole preview.
        if remaining < 1024 {
            return None;
        }
        let mut preview = self.preview_with_budget(remaining);
        preview.full_output = Some(reference.to_owned());
        Some(preview)
    }

    // Historical native recordings used unmasked previews. Compare them
    // privately without changing the presentation shown to the user.
    pub(crate) fn preview_with_policy(&self, budget: usize, redact: bool) -> RunResult {
        self.preview_with_format(budget, redact, false)
    }

    fn preview_with_format(&self, budget: usize, redact: bool, canonical: bool) -> RunResult {
        use redaction::{Text, mask};
        use std::borrow::Cow;
        let ok = self.end == End::Ok;
        let completion = self
            .value
            .as_deref()
            .map(|v| ("result", v, Text::Rendered))
            .or_else(|| self.error.as_deref().map(|e| ("error", e, Text::Plain)))
            .map(|(kind, text, mode)| {
                (
                    kind,
                    if redact {
                        mask(text, mode)
                    } else {
                        Cow::Borrowed(text)
                    },
                )
            });
        let console = if redact {
            self.console.presentation()
        } else {
            &self.console
        };
        let (logs, completion, truncated) = console.preview(
            completion
                .as_ref()
                .map(|(kind, text)| (*kind, text.as_ref())),
            budget,
            canonical,
        );
        let (value, error) = if ok {
            (completion, None)
        } else {
            (None, completion)
        };
        RunResult {
            ok,
            logs,
            value,
            error,
            truncated,
            full_output: None,
            stopped: None,
        }
    }
}

// Workers own their inputs/results and must observe cancellation. Production
// host capabilities are not installed until their isolation boundary exists.
trait Capabilities: Send + Sync {
    fn waiting(&self, _pending: usize) {}
    fn names(&self) -> &[&str];
    fn stop_flag(&self) -> Option<Arc<AtomicBool>> {
        None
    }
    fn timers_enabled(&self) -> bool {
        true
    }
    fn detail(&self, _name: &str, _args: &str) -> CallDetail {
        CallDetail::default()
    }
    fn admit(&self, _name: &str, _args: &str) -> Result<(), String> {
        Ok(())
    }
    fn call(
        &self,
        name: &str,
        args: serde_json::Value,
        cancel: &Arc<AtomicBool>,
    ) -> Result<serde_json::Value, String>;
}

struct NoCapabilities;
impl Capabilities for NoCapabilities {
    fn names(&self) -> &[&str] {
        &[]
    }
    fn call(
        &self,
        _: &str,
        _: serde_json::Value,
        _: &Arc<AtomicBool>,
    ) -> Result<serde_json::Value, String> {
        Err("Capability unavailable".into())
    }
}

struct VirtualFileNames {
    names: Vec<&'static str>,
}
impl Capabilities for VirtualFileNames {
    fn names(&self) -> &[&str] {
        &self.names
    }
    fn timers_enabled(&self) -> bool {
        false
    }
    fn call(
        &self,
        name: &str,
        _: serde_json::Value,
        _: &Arc<AtomicBool>,
    ) -> Result<serde_json::Value, String> {
        Err(format!("not recorded: {name}"))
    }
}

#[derive(Debug, Default, Serialize)]
struct CallDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    edit_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    search_query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    background: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    bash_exit: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bash_output: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    bash_timed_out: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    bash_output_truncated: bool,
}
#[derive(Debug, Serialize)]
struct CallRecord {
    index: usize,
    name: String,
    #[serde(flatten)]
    detail: CallDetail,
    dispatched: bool,
    start_ms: u64,
    end_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    seq: Option<usize>,
    ok: bool,
    result_bytes: Option<usize>,
}

#[derive(Debug, Default, Serialize)]
struct CallRecords {
    created: usize,
    count: usize,
    tool_bytes: usize,
    entries: Vec<CallRecord>,
    #[serde(skip_serializing_if = "String::is_empty")]
    stopped: String,
    #[serde(skip)]
    bash_completed: usize,
    #[serde(skip)]
    bash_failed: usize,
    #[serde(skip)]
    bash_failures: Vec<(usize, Option<i32>, bool)>,
    #[serde(skip)]
    bash_preview_bytes: usize,
}

impl CallRecords {
    fn created(&mut self, name: &str, ms: u64, detail: CallDetail) -> usize {
        let index = self.created;
        self.created += 1;
        if self.entries.len() < MAX_CALL_RECORDS {
            self.entries.push(CallRecord {
                index,
                name: name.into(),
                detail,
                dispatched: false,
                start_ms: ms,
                end_ms: ms,
                seq: None,
                ok: false,
                result_bytes: None,
            });
        }
        index
    }

    fn dispatch(&mut self, index: usize) {
        if let Some(entry) = self.entries.get_mut(index) {
            entry.dispatched = true;
        }
    }

    fn process_result(&mut self, index: usize, name: &str, text: &str) {
        if name == "agent" {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
                && let Some(entry) = self.entries.get_mut(index)
            {
                entry.detail.id = value["id"].as_str().map(str::to_owned);
                entry.detail.background = value["background"] == true;
            }
            return;
        }
        if name != "bash" {
            return;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return;
        };
        if value["background"] == true {
            if let Some(entry) = self.entries.get_mut(index) {
                entry.detail.id = value["id"].as_str().map(str::to_owned);
                entry.detail.background = true;
            }
            return;
        }
        self.bash_completed += 1;
        let code = value["exit_code"].as_i64().map(|n| n as i32);
        let timed = value["timed_out"].as_bool() == Some(true);
        if timed || code != Some(0) {
            self.bash_failed += 1;
            self.bash_failures.push((index, code, timed));
            self.bash_failures.sort_by_key(|failure| failure.0);
            self.bash_failures.truncate(4);
        }
        if let Some(entry) = self.entries.get_mut(index) {
            entry.detail.bash_exit = code;
            entry.detail.bash_timed_out = timed;
            if let Some(output) = value["output"].as_str() {
                let cap = 8192usize.min(32768usize.saturating_sub(self.bash_preview_bytes));
                let n = output.floor_char_boundary(output.len().min(cap));
                self.bash_preview_bytes += n;
                entry.detail.bash_output = Some(output[..n].to_owned());
                entry.detail.bash_output_truncated = n < output.len();
            }
        }
    }
    fn delivered(&mut self, index: usize, ok: bool, bytes: usize, ms: u64) {
        let seq = self.count;
        self.count += 1;
        self.tool_bytes = self.tool_bytes.saturating_add(bytes);
        if let Some(entry) = self.entries.get_mut(index) {
            entry.seq = Some(seq);
            entry.ok = ok;
            entry.result_bytes = Some(bytes);
            entry.end_ms = ms;
        }
    }
}

pub fn run(code: &str, cancel: Arc<AtomicBool>) -> RunRecord {
    run_with(code, cancel, Limits::default(), Arc::new(NoCapabilities))
}

fn run_with(
    code: &str,
    cancel: Arc<AtomicBool>,
    limits: Limits,
    capabilities: Arc<dyn Capabilities>,
) -> RunRecord {
    run_inner(code, cancel, limits, capabilities, None, None, None)
}

// Replay uses the same empty capability set, limits, capture and formatter.
// Only the clock/random substitutions differ from live pure evaluation.
pub fn replay(
    code: &str,
    start_ms: i64,
    legacy_diagnostics: bool,
    recorded: &PureResult,
) -> (RunRecord, bool, bool) {
    let clock = ReplayClock {
        start_ms,
        legacy_diagnostics,
        accessed: Rc::new(Cell::new((false, false))),
    };
    let record = run_inner(
        code,
        Arc::new(AtomicBool::new(false)),
        Limits::default(),
        if recorded.file_tools {
            Arc::new(VirtualFileNames {
                names: file_host::capability_names(
                    recorded.process_tools,
                    recorded.background_tools,
                    recorded.llm_tools,
                    recorded.view_tools,
                    recorded.fetch_tools,
                    recorded.mcp_tools,
                    recorded.search_tools,
                ),
            })
        } else {
            Arc::new(NoCapabilities)
        },
        Some(&clock),
        None,
        None,
    );
    let (time, random) = clock.accessed.get();
    (record, time, random)
}

struct ReplayClock {
    start_ms: i64,
    legacy_diagnostics: bool,
    accessed: Rc<Cell<(bool, bool)>>,
}

fn run_inner(
    code: &str,
    cancel: Arc<AtomicBool>,
    limits: Limits,
    capabilities: Arc<dyn Capabilities>,
    clock: Option<&ReplayClock>,
    recorder: Option<Rc<RefCell<record::Recorder>>>,
    probe: Option<Arc<benchmark::Probe>>,
) -> RunRecord {
    let started = Instant::now();
    let file_tools = capabilities.names().contains(&"read");
    let process_tools = capabilities.names().contains(&"bash");
    let background_tools = capabilities.names().contains(&"wait");
    let llm_tools = capabilities.names().contains(&"llm");
    let view_tools = capabilities.names().contains(&"view");
    let fetch_tools = capabilities.names().contains(&"fetch");
    let mcp_tools = capabilities.names().contains(&"mcp");
    let search_tools = capabilities.names().contains(&"search");
    let budget = Budget::new(started, limits.time, cancel.clone());
    let console = Rc::new(RefCell::new(Capture::default()));
    let calls = Rc::new(RefCell::new(CallRecords::default()));
    let result = if cancel.load(Ordering::Acquire) {
        Err("Error: run canceled".into())
    } else if code.len() > limits.source_bytes {
        Err(format!(
            "Run source exceeds {} KiB",
            limits.source_bytes / 1024
        ))
    } else {
        evaluate(
            code,
            budget.clone(),
            limits,
            console.clone(),
            calls.clone(),
            Environment {
                capabilities,
                clock,
                recorder,
                probe,
            },
        )
    };
    let (end, value, error) = if cancel.load(Ordering::Acquire) {
        (End::Cancelled, None, Some("Error: run canceled".into()))
    } else if budget.timed_out() {
        (End::Timeout, None, Some("Error: run timed out".into()))
    } else {
        match result {
            Ok(value) => (End::Ok, value, None),
            Err(error) => {
                let error = if clock.is_some_and(|c| c.legacy_diagnostics) {
                    error
                } else {
                    diagnostics::source_context(error, code)
                };
                (End::Error, None, Some(error))
            }
        }
    };
    RunRecord {
        source: code[..code.floor_char_boundary(code.len().min(limits.source_bytes))].into(),
        source_bytes: code.len(),
        end,
        value,
        error,
        console: std::mem::take(&mut *console.borrow_mut()),
        calls: std::mem::take(&mut *calls.borrow_mut()),
        elapsed_ms: started.elapsed().as_millis(),
        file_tools,
        process_tools,
        background_tools,
        llm_tools,
        view_tools,
        fetch_tools,
        mcp_tools,
        search_tools,
    }
}

const PRELUDE: &str = r#"
(() => {
    const log = globalThis.__log, host = globalThis.__host;
    const names = JSON.parse(globalThis.__names);
    delete globalThis.__log; delete globalThis.__host; delete globalThis.__names;
    const stringify = JSON.stringify, str = String, integer = Number.isInteger;
    const fmt = x => {
        if (typeof x === 'string') return x;
        try { return stringify(x) ?? str(x); } catch { return str(x); }
    };
    const out = (...args) => log(args.map(fmt).join(' ') + '\n');
    globalThis.console = Object.freeze({log:out, info:out, warn:out, error:out});
    globalThis.tools = Object.freeze(Object.fromEntries(names.map(name => [
        name, async (args, parameters = {}) => {
            if (name === 'mcp') args = {tool: args, arguments: parameters};
            if (name === 'sleep') {
                if (!integer(args) || args < 0 || args > 2147483647)
                    throw new Error('sleep: ms must be an integer in 0..2147483647');
                return await host(name, stringify(args));
            }
            if (name==='grep' && args?.pattern instanceof RegExp)
                args={...args,pattern:args.pattern.source,ignore_case:args.ignore_case??args.pattern.ignoreCase};
            try { return await host(name, stringify(args ?? {})); }
            catch (error) { throw new Error(name + ': ' + error.message); }
        }
    ])));
})();
"#;

struct Environment<'a> {
    capabilities: Arc<dyn Capabilities>,
    clock: Option<&'a ReplayClock>,
    recorder: Option<Rc<RefCell<record::Recorder>>>,
    probe: Option<Arc<benchmark::Probe>>,
}

fn evaluate(
    code: &str,
    budget: Budget,
    limits: Limits,
    console: Rc<RefCell<Capture>>,
    calls: Rc<RefCell<CallRecords>>,
    environment: Environment<'_>,
) -> Result<Option<String>, String> {
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_memory_limit(limits.memory_bytes);
    rt.set_max_stack_size(limits.stack_bytes);
    let interruption = budget.clone();
    rt.set_interrupt_handler(Some(Box::new(move || interruption.interrupted())));
    let context = Context::full(&rt).map_err(|e| e.to_string())?;
    context.with(|ctx| {
        let mut scheduler = Scheduler::new(
            environment.capabilities.clone(),
            calls,
            budget,
            environment.recorder,
            environment.probe.clone(),
            limits.pending_args,
        );
        let result = install(
            &ctx,
            console,
            environment.capabilities,
            &scheduler,
            environment.probe,
        )
        .and_then(|()| {
            if let Some(clock) = environment.clock {
                install_replay_clock(&ctx, clock)?;
            }
            let mut options = EvalOptions::default();
            options.promise = true;
            options.filename = Some("<run>".into());
            let promise: Promise = ctx.eval_with_options(code, options)?;
            // Drain even on a rejected top-level promise or a fulfilled script
            // with unawaited microtasks.
            scheduler.drain(&ctx, Some(&promise), false)?;
            let completion: Object = promise.result().ok_or(Error::WouldBlock)??;
            let mut value: Value = completion.get("value")?;
            // Retain the prototype's implicit awaiting of a final Promise.
            if let Some(promise) = value.as_promise() {
                value = promise.result().ok_or(Error::WouldBlock)??;
            }
            if value.is_undefined() {
                return Ok(None);
            }
            match ctx.json_stringify(value.clone()) {
                Ok(Some(text)) => Ok(Some(text.to_string()?)),
                Ok(None) => Ok(Some(Coerced::<String>::from_js(&ctx, value)?.0)),
                Err(Error::Exception) => {
                    // Match the reference's fallback for non-JSON values.
                    ctx.catch();
                    Ok(Some(Coerced::<String>::from_js(&ctx, value)?.0))
                }
                Err(e) => Err(e),
            }
        })
        .map_err(|e| describe_error(&ctx, e));
        // Conversion callbacks (toJSON, toString, stack getters) may have
        // queued further jobs. Preserve the original error if both fail.
        let after = scheduler
            .drain(&ctx, None, result.is_err())
            .map_err(|e| describe_error(&ctx, e));
        result.and_then(|value| after.map(|()| value))
    })
}

fn install_replay_clock(ctx: &Ctx<'_>, clock: &ReplayClock) -> rquickjs::Result<()> {
    let accessed = clock.accessed.clone();
    ctx.globals().set(
        "__replay_mark",
        Function::new(ctx.clone(), move |random: bool| {
            let (t, r) = accessed.get();
            accessed.set((t || !random, r || random));
        })?,
    )?;
    ctx.globals().set("__replay_start", clock.start_ms as f64)?;
    ctx.eval(r#"
        (() => {
            const start = __replay_start, mark = __replay_mark, NativeDate = Date;
            delete globalThis.__replay_start; delete globalThis.__replay_mark;
            function ReplayDate(...args) {
                if (!new.target) { mark(false); return new NativeDate(start).toString(); }
                if (!args.length) { mark(false); args = [start]; }
                return Reflect.construct(NativeDate, args, new.target);
            }
            ReplayDate.prototype = NativeDate.prototype;
            Object.defineProperty(ReplayDate.prototype, 'constructor', {value:ReplayDate,writable:true,configurable:true});
            ReplayDate.now = () => { mark(false); return start; };
            ReplayDate.parse = NativeDate.parse;
            ReplayDate.UTC = NativeDate.UTC;
            globalThis.Date = ReplayDate;
            let seed = 1;
            Math.random = () => {
                mark(true);
                seed = (Math.imul(seed,1664525)+1013904223)>>>0;
                return seed/4294967296;
            };
        })()
    "#)
}

fn drain(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    ctx.drain_jobs().map_err(|e| match e.into_value(ctx) {
        Ok(value) => ctx.throw(value),
        Err(error) => error,
    })
}

pub(crate) fn describe_error(ctx: &Ctx<'_>, error: Error) -> String {
    if matches!(error, Error::WouldBlock) {
        return "Error: script is still awaiting something that can never settle".into();
    }
    if !matches!(error, Error::Exception) {
        return error.to_string();
    }
    let value = ctx.catch();
    let message = Coerced::<String>::from_js(ctx, value.clone())
        .map(|s| s.0)
        .unwrap_or_else(|_| {
            ctx.catch();
            "<unprintable>".into()
        });
    let stack = value
        .as_object()
        .and_then(|o| o.get::<_, Option<Coerced<String>>>("stack").ok().flatten());
    match stack {
        Some(stack) if !stack.0.is_empty() => {
            format!("{message}\n{}", stack.0.trim_end_matches('\n'))
        }
        _ => message,
    }
}

fn install<'js>(
    ctx: &Ctx<'js>,
    console: Rc<RefCell<Capture>>,
    capabilities: Arc<dyn Capabilities>,
    scheduler: &Scheduler<'js>,
    probe: Option<Arc<benchmark::Probe>>,
) -> rquickjs::Result<()> {
    let log = Function::new(ctx.clone(), move |line: String| {
        console.borrow_mut().append(&line)
    })?;
    let names = serde_json::to_string(capabilities.names()).expect("serialize names");
    if let Some(probe) = probe {
        ctx.globals().set(
            "__benchReceived",
            Function::new(ctx.clone(), move |index: usize| {
                probe.mark(index, "received")
            })?,
        )?;
    }
    ctx.globals().set("__log", log)?;
    ctx.globals().set("__host", scheduler.host(ctx)?)?;
    ctx.globals().set("__names", names)?;
    ctx.eval(PRELUDE)
}

#[cfg(test)]
mod tests;
