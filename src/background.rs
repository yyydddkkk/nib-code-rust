//! Background task identity, owned local workers and transactional delivery.
mod jobs;
mod query;
pub use jobs::{JobOutcome, Jobs, RunTicket};
pub use query::{AgentOutcome, QueryCapability, QueryLimits, QueryOutcome, QueryUsage};
mod recovery;
pub use recovery::Recovery;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Agent,
    Bash,
    Run,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Bash => "bash",
            Self::Run => "run",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskIds {
    pub agent: u64,
    pub bash: u64,
    pub run: u64,
}

impl TaskIds {
    fn counter(&mut self, kind: Kind) -> &mut u64 {
        match kind {
            Kind::Agent => &mut self.agent,
            Kind::Bash => &mut self.bash,
            Kind::Run => &mut self.run,
        }
    }
    pub fn allocate(&mut self, kind: Kind) -> Result<String> {
        let n = self.counter(kind);
        let next = n.checked_add(1).context("task ID exhausted")?;
        // The replay contract also requires the next ID to be representable.
        ensure!(next < u64::MAX, "task ID exhausted");
        *n = next;
        Ok(format!("{}{next}", kind.name().as_bytes()[0] as char))
    }
    pub fn observe(&mut self, id: &str) -> Result<()> {
        let kind = match id.as_bytes().first() {
            Some(b'a') => Kind::Agent,
            Some(b'b') => Kind::Bash,
            Some(b'r') => Kind::Run,
            _ => return Ok(()),
        };
        let n: u64 = id[1..].parse().context("invalid task ID")?;
        ensure!(n < u64::MAX, "task ID exhausted");
        let counter = self.counter(kind);
        *counter = (*counter).max(n);
        Ok(())
    }
    fn merge(&mut self, other: Self) -> Result<()> {
        ensure!(
            other.agent < u64::MAX && other.bash < u64::MAX && other.run < u64::MAX,
            "task ID exhausted"
        );
        self.agent = self.agent.max(other.agent);
        self.bash = self.bash.max(other.bash);
        self.run = self.run.max(other.run);
        Ok(())
    }
}

/// Log lifecycle is intentionally distinct from execution status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventState {
    Started,
    Finished,
    Lost,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    pub kind: Kind,
    pub state: EventState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    // Opaque compatibility payloads, never interpreted or executed by this module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<Value>,
}

impl Event {
    fn new(id: String, kind: Kind, state: EventState, ok: Option<bool>) -> Self {
        Self {
            id,
            kind,
            state,
            ok,
            result: None,
            execution: None,
            completion: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    Insert,
    Fold,
    Wait,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Delivery {
    pub event: Event,
    pub via: Via,
    pub output_bytes: u64,
}

/// Local history representation, not a provider wire message.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Message {
    pub role: &'static str,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_kind: Option<Kind>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub interjection: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_ok: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Completion {
    pub event: Event,
    pub text: String,
    run_scope: Option<u64>,
}

impl Completion {
    pub fn lost(start: &Event) -> Self {
        Self {
            text: format!(
                "[background {} {} lost: process ended]",
                start.kind.name(),
                start.id
            ),
            event: Event::new(start.id.clone(), start.kind, EventState::Lost, None),
            run_scope: None,
        }
    }
    fn receipt(&self, via: Via) -> Delivery {
        Delivery {
            event: self.event.clone(),
            via,
            output_bytes: self.text.len() as u64,
        }
    }
    pub fn message(&self) -> Message {
        Message {
            role: "user",
            content: self.text.clone(),
            source: Some("background"),
            background_id: Some(self.event.id.clone()),
            background_kind: Some(self.event.kind),
            interjection: false,
            background_ok: self.event.ok,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Done,
    Failed,
    TimedOut,
    Canceled,
    Superseded,
}

impl Status {
    fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
    fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::TimedOut => "timed out",
            Self::Canceled => "canceled",
            Self::Superseded => "superseded",
        }
    }
}

#[derive(Clone, Debug)]
struct Task {
    kind: Kind,
    detached: bool,
    status: Status,
    creation: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub agent: usize,
    pub bash: usize,
    pub run: usize,
    /// Maximum number of task identities retained in this mock Session.
    pub tasks: usize,
    /// Maximum complete message bytes (including prefix and truncation marker).
    pub output_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            agent: 4,
            bash: 8,
            run: 8,
            tasks: 4096,
            output_bytes: 32768,
        }
    }
}

pub const STOP_NOTICE: &str =
    "Task canceled; unfinished validation has no passing result. Restarting repeats its work.";
/// A single pending operation receives the same bounded foreground grace as
/// the reference. The native whole-Run transition is not enabled by this helper.
pub fn auto_background_threshold(limit_ms: u64, pending: usize) -> u64 {
    if pending == 1 {
        limit_ms.saturating_add(limit_ms.saturating_mul(2).min(20_000))
    } else {
        limit_ms
    }
}
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Stop {
    pub id: String,
    pub reason: String,
    pub stopped: bool,
}
impl Stop {
    pub fn notice(&self) -> Option<&'static str> {
        self.stopped.then_some(STOP_NOTICE)
    }
}

/// Only contention is a recoverable reservation failure for a resumed agent.
#[derive(Debug)]
pub(crate) struct AgentBusy(&'static str);

impl std::fmt::Display for AgentBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for AgentBusy {}

enum InboxItem {
    Completion(Completion),
    User(String),
}

/// Only bookkeeping: callers manually supply mock outcomes. No callbacks launch work.
pub struct TaskBook {
    limits: Limits,
    ids: TaskIds,
    tasks: BTreeMap<String, Task>,
    inbox: VecDeque<InboxItem>,
    waited: Vec<(u64, Completion)>,
    pending_bytes: u64,
    recovered_slots: usize,
    next_creation: usize,
}

impl TaskBook {
    pub fn new(limits: Limits, ids: TaskIds) -> Result<Self> {
        ensure!(
            limits.tasks > 0 && limits.tasks <= 4096,
            "invalid task capacity"
        );
        ensure!(
            (128..=1024 * 1024).contains(&limits.output_bytes),
            "invalid output capacity"
        );
        ensure!(
            limits.tasks * limits.output_bytes <= 128 * 1024 * 1024,
            "combined task/output capacity exceeds bound"
        );
        let mut validated = TaskIds::default();
        validated.merge(ids)?;
        Ok(Self {
            limits,
            ids,
            tasks: BTreeMap::new(),
            inbox: VecDeque::new(),
            waited: vec![],
            pending_bytes: 0,
            recovered_slots: 0,
            next_creation: 0,
        })
    }
    /// Resume bookkeeping only; lost invocations never regain execution occupancy.
    pub fn resume(limits: Limits, recovery: &Recovery) -> Result<Self> {
        let mut book = Self::new(limits, recovery.ids)?;
        let lost = recovery.lost();
        ensure!(
            lost.len() <= limits.tasks,
            "task capacity reached on resume"
        );
        book.recovered_slots = lost.len();
        book.inbox
            .extend(lost.into_iter().map(InboxItem::Completion));
        book.pending_bytes = recovery.pending_bytes;
        Ok(book)
    }
    pub fn ids(&self) -> TaskIds {
        self.ids
    }
    pub fn status(&self, id: &str) -> Option<Status> {
        self.tasks.get(id).map(|t| t.status)
    }
    fn limit(&self, kind: Kind) -> usize {
        match kind {
            Kind::Agent => self.limits.agent,
            Kind::Bash => self.limits.bash,
            Kind::Run => self.limits.run,
        }
    }
    /// Register first; the returned started event is intended for an independent log record.
    /// Bash/Run admission rejects above capacity. Agent reservations may queue.
    pub fn register(&mut self, kind: Kind, detached: bool) -> Result<Event> {
        ensure!(
            !detached || kind == Kind::Bash,
            "only background bash may be detached"
        );
        ensure!(
            self.tasks.len() + self.recovered_slots < self.limits.tasks,
            "task capacity reached"
        );
        let active = self
            .tasks
            .values()
            .filter(|t| t.kind == kind && t.status.active())
            .count();
        ensure!(
            self.limit(kind) > 0 && (kind == Kind::Agent || active < self.limit(kind)),
            "concurrency limit reached"
        );
        let id = self.ids.allocate(kind)?;
        let creation = self.next_creation;
        self.next_creation += 1;
        self.tasks.insert(
            id.clone(),
            Task {
                kind,
                detached,
                status: Status::Queued,
                creation,
            },
        );
        Ok(Event::new(id, kind, EventState::Started, None))
    }
    pub fn register_agent_reuse(&mut self, id: &str) -> Result<Event> {
        let number = id
            .strip_prefix('a')
            .and_then(|n| n.parse::<u64>().ok())
            .context("invalid agent id")?;
        ensure!(number > 0 && number <= self.ids.agent, "unknown agent id");
        ensure!(
            !self.status(id).is_some_and(Status::active),
            AgentBusy("agent is already active")
        );
        ensure!(
            !self.queued().any(|c| c.event.id == id),
            AgentBusy("wait for the previous agent result before reuse")
        );
        ensure!(
            self.tasks.contains_key(id)
                || self.tasks.len() + self.recovered_slots < self.limits.tasks,
            "task capacity reached"
        );
        let creation = self.next_creation;
        self.next_creation += 1;
        self.tasks.insert(
            id.into(),
            Task {
                kind: Kind::Agent,
                detached: false,
                status: Status::Queued,
                creation,
            },
        );
        Ok(Event::new(
            id.into(),
            Kind::Agent,
            EventState::Started,
            None,
        ))
    }
    pub fn start(&mut self, id: &str) -> Result<()> {
        let task = self.tasks.get(id).context("unknown background task")?;
        ensure!(task.status == Status::Queued, "task is not queued");
        let running = self
            .tasks
            .values()
            .filter(|t| t.kind == task.kind && t.status == Status::Running)
            .count();
        ensure!(running < self.limit(task.kind), "concurrency limit reached");
        self.tasks.get_mut(id).unwrap().status = Status::Running;
        Ok(())
    }
    /// Terminal settlement frees occupancy immediately. The completion remains queued
    /// until a delivery commits. Duplicate and out-of-order completions reject.
    pub fn finish(
        &mut self,
        id: &str,
        state: Status,
        body: &str,
        run_scope: Option<u64>,
    ) -> Result<()> {
        let t = self.tasks.get_mut(id).context("unknown background task")?;
        ensure!(
            !state.active()
                && (t.status == Status::Running
                    || (t.status == Status::Queued && state == Status::Canceled)),
            "invalid task transition"
        );
        ensure!(
            run_scope.is_none() || t.kind == Kind::Run,
            "only a Run owns wait receipts"
        );
        ensure!(
            state != Status::Superseded || t.kind == Kind::Bash,
            "only bash may be superseded"
        );
        let prefix = if t.kind == Kind::Bash {
            format!("[background bash {id} finished · {}]\n", state.label())
        } else {
            format!("[background {} {id} finished]\n", t.kind.name())
        };
        let body = crate::sandbox::redaction::mask(body, crate::sandbox::redaction::Text::Plain);
        let text = bounded_text(prefix, &body, self.limits.output_bytes);
        let mut event = Event::new(
            id.into(),
            t.kind,
            EventState::Finished,
            Some(state == Status::Done),
        );
        event.result = Some(text.clone());
        t.status = state;
        self.inbox.push_back(InboxItem::Completion(Completion {
            event,
            text,
            run_scope,
        }));
        Ok(())
    }
    /// Synchronous cancellation of an inert mock task. There is no worker to join.
    pub fn stop(&mut self, id: &str, reason: &str) -> Result<Stop> {
        ensure!(!reason.trim().is_empty(), "nonblank stop reason required");
        let stopped = self.status(id).context("unknown background task")?.active();
        if stopped {
            self.finish(id, Status::Canceled, "Task canceled", None)?;
        }
        Ok(Stop {
            id: id.into(),
            reason: reason.into(),
            stopped,
        })
    }
    /// Ordinary tasks must settle before normal Turn completion; detached tasks
    /// are excluded. A failed/aborted Turn or Session exit uses cancel_all.
    pub fn blocking(&self) -> Vec<String> {
        let mut tasks = self
            .tasks
            .iter()
            .filter(|(_, task)| !task.detached && task.status.active())
            .collect::<Vec<_>>();
        tasks.sort_by_key(|(_, task)| task.creation);
        tasks.into_iter().map(|(id, _)| id.clone()).collect()
    }
    /// Teardown cancels outstanding identities without promising a result delivery.
    /// Already queued completions are retained until the owner discards the book.
    pub fn cancel_all(&mut self) -> Vec<String> {
        let mut canceled = vec![];
        for (id, task) in &mut self.tasks {
            if task.status.active() {
                task.status = Status::Canceled;
                canceled.push(id.clone());
            }
        }
        canceled
    }
    pub fn queued(&self) -> impl Iterator<Item = &Completion> {
        self.inbox.iter().filter_map(|item| match item {
            InboxItem::Completion(c) => Some(c),
            InboxItem::User(_) => None,
        })
    }
    pub fn queue_user(&mut self, text: String) -> Result<()> {
        ensure!(
            !text.trim().is_empty() && text.len() <= 1024 * 1024,
            "invalid queued user input"
        );
        ensure!(
            self.inbox.len() < self.limits.tasks,
            "inbox capacity reached"
        );
        self.inbox.push_back(InboxItem::User(text));
        Ok(())
    }
    /// Withdraw only uncommitted input in FIFO order, leaving results and claims intact.
    pub fn take_users(&mut self) -> Vec<String> {
        let mut users = Vec::new();
        self.inbox.retain_mut(|item| match item {
            InboxItem::User(text) => {
                users.push(std::mem::take(text));
                false
            }
            InboxItem::Completion(_) => true,
        });
        users
    }
    /// Claim the oldest queued result by ID once. Receipts follow the consuming
    /// Run's scope, including when the owner Run is itself subsequently claimed.
    pub fn claim(&mut self, id: &str, scope: u64) -> Option<Completion> {
        let index = self
            .inbox
            .iter()
            .position(|item| matches!(item,InboxItem::Completion(c) if c.event.id==id))?;
        let InboxItem::Completion(c) = self.inbox.remove(index).unwrap() else {
            unreachable!()
        };
        if !self.tasks.contains_key(id) {
            self.recovered_slots = self.recovered_slots.saturating_sub(1);
        }
        if let Some(owner) = c.run_scope {
            for (by, _) in &mut self.waited {
                if *by == owner {
                    *by = scope;
                }
            }
        }
        self.waited.push((scope, c.clone()));
        Some(c)
    }
    pub fn discard_aborted_waits(&mut self) {
        self.waited.retain(|(scope, _)| {
            self.inbox
                .iter()
                .any(|item| matches!(item,InboxItem::Completion(c) if c.run_scope==Some(*scope)))
        });
    }
    pub fn pending_bytes(&self) -> u64 {
        self.pending_bytes
    }

    /// Prepare a commit without mutating the inbox. The owner persists the batch
    /// using its own Session log and only a successful callback consumes it.
    /// insert/fold drains the queue in completion order; wait commits only receipts
    /// for selected scope(s). A model Step charges previous carryover, never a new fold.
    pub fn commit(
        &mut self,
        via: Via,
        scopes: &[u64],
        model_step: bool,
        own_output_bytes: u64,
        persist: impl FnOnce(&Batch) -> Result<()>,
    ) -> Result<Batch> {
        self.commit_selected(via, scopes, model_step, own_output_bytes, true, persist)
    }
    pub fn commit_background_only(
        &mut self,
        persist: impl FnOnce(&Batch) -> Result<()>,
    ) -> Result<Batch> {
        self.commit_selected(Via::Insert, &[], false, 0, false, persist)
    }
    fn commit_selected(
        &mut self,
        via: Via,
        scopes: &[u64],
        model_step: bool,
        own_output_bytes: u64,
        include_users: bool,
        persist: impl FnOnce(&Batch) -> Result<()>,
    ) -> Result<Batch> {
        ensure!(
            via != Via::Insert || !model_step,
            "insertion requires an independent commit"
        );
        let mut selected_scopes = scopes.to_vec();
        let mut selected_users = 0;
        let mut batch = Batch {
            committed_users: 0,
            deliveries: vec![],
            messages: vec![],
            fold_text: String::new(),
            output_bytes: if model_step {
                Some(
                    own_output_bytes
                        .checked_add(self.pending_bytes)
                        .context("output byte overflow")?,
                )
            } else {
                None
            },
        };
        let mut pending = if model_step { 0 } else { self.pending_bytes };
        if via != Via::Wait {
            for item in &self.inbox {
                let InboxItem::Completion(c) = item else {
                    if include_users && let InboxItem::User(text) = item {
                        selected_users += 1;
                        match via {
                            Via::Insert => batch.messages.push(Message {
                                role: "user",
                                content: text.clone(),
                                source: None,
                                background_id: None,
                                background_kind: None,
                                background_ok: None,
                                interjection: true,
                            }),
                            Via::Fold => {
                                batch.fold_text.push_str("\n\n[user message]\n");
                                batch.fold_text.push_str(text);
                            }
                            Via::Wait => unreachable!(),
                        }
                    }
                    continue;
                };
                let receipt = c.receipt(via);
                pending = pending
                    .checked_add(receipt.output_bytes)
                    .context("background byte overflow")?;
                batch.deliveries.push(receipt);
                match via {
                    Via::Insert => batch.messages.push(c.message()),
                    Via::Fold => {
                        batch.fold_text.push_str("\n\n");
                        batch.fold_text.push_str(&c.text);
                    }
                    Via::Wait => unreachable!(),
                }
                if let Some(scope) = c.run_scope {
                    selected_scopes.push(scope);
                }
            }
        }
        for (scope, c) in &self.waited {
            if selected_scopes.contains(scope) {
                batch.deliveries.push(c.receipt(Via::Wait));
            }
        }
        persist(&batch)?;
        if via != Via::Wait {
            if include_users {
                self.inbox.clear();
            } else {
                self.inbox.retain(|item| matches!(item, InboxItem::User(_)));
            }
            self.recovered_slots = 0;
        }
        self.waited
            .retain(|(scope, _)| !selected_scopes.contains(scope));
        self.pending_bytes = pending;
        batch.committed_users = selected_users;
        Ok(batch)
    }
}

#[derive(Debug, Serialize)]
pub struct Batch {
    /// FIFO user inputs consumed by this commit. Zero during persistence;
    /// only the successful return value acknowledges input to the caller.
    #[serde(skip)]
    pub committed_users: usize,
    pub deliveries: Vec<Delivery>,
    pub messages: Vec<Message>,
    /// Suffix appended to the last tool message, excluding own output.
    pub fold_text: String,
    /// None for independent commits; complete Steps charge own output + carryover.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_bytes: Option<u64>,
}

fn bounded_text(mut prefix: String, body: &str, limit: usize) -> String {
    if body.len() <= limit - prefix.len() {
        prefix.push_str(body);
        return prefix;
    }
    const MARKER: &str = "\n[truncated]";
    let mut end = limit - prefix.len() - MARKER.len();
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    prefix.push_str(&body[..end]);
    prefix.push_str(MARKER);
    prefix
}

#[cfg(test)]
mod tests;
