//! Explicitly owned local job lifecycle. Callers supply a bounded trusted job;
//! no model provider, shell dispatch or detached execution lives here.
use super::*;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub struct JobOutcome {
    pub status: Status,
    pub body: String,
    pub execution: Option<Value>,
}
type Job = Box<dyn FnOnce(&AtomicBool) -> JobOutcome + Send + 'static>;

/// A paused Run transfers its existing thread, rather than replaying its source.
/// Even an unwinding evaluator must wake waiters and release its slot.
pub struct RunTicket {
    id: String,
    send: Option<mpsc::Sender<(String, JobOutcome)>>,
}

impl RunTicket {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn finish(mut self, result: JobOutcome) {
        if let Some(send) = self.send.take() {
            let _ = send.send((self.id.clone(), result));
        }
    }
}

impl Drop for RunTicket {
    fn drop(&mut self) {
        if let Some(send) = self.send.take() {
            let _ = send.send((
                self.id.clone(),
                JobOutcome {
                    status: Status::Failed,
                    body: "Run worker ended without a result".into(),
                    execution: None,
                },
            ));
        }
    }
}

struct Worker {
    cancel: Arc<AtomicBool>,
    join: JoinHandle<()>,
}

type Journal = Box<dyn Fn(&Event, TaskIds) -> Result<()> + Send>;

struct State {
    book: TaskBook,
    journal: Option<Journal>,
    workers: BTreeMap<String, Worker>,
    queued: VecDeque<(String, Job)>,
    send: mpsc::Sender<(String, JobOutcome)>,
    recv: mpsc::Receiver<(String, JobOutcome)>,
    events: VecDeque<Event>,
    stops: VecDeque<Stop>,
}

pub struct Jobs {
    state: Mutex<State>,
}

impl Jobs {
    pub fn new(book: TaskBook) -> Self {
        let (send, recv) = mpsc::channel();
        Self {
            state: Mutex::new(State {
                book,
                journal: None,
                workers: BTreeMap::new(),
                queued: VecDeque::new(),
                send,
                recv,
                events: VecDeque::new(),
                stops: VecDeque::new(),
            }),
        }
    }

    /// Persist lifecycle events in order. The callback runs under the Jobs
    /// lock and must never call back into this registry.
    pub fn with_journal(
        mut self,
        journal: impl Fn(&Event, TaskIds) -> Result<()> + Send + 'static,
    ) -> Self {
        self.state.get_mut().unwrap().journal = Some(Box::new(journal));
        self
    }

    pub fn submit(
        &self,
        kind: Kind,
        job: impl FnOnce(&AtomicBool) -> JobOutcome + Send + 'static,
    ) -> Result<String> {
        self.submit_named(kind, move |_, cancel| job(cancel))
    }
    pub fn submit_named(
        &self,
        kind: Kind,
        job: impl FnOnce(&str, &AtomicBool) -> JobOutcome + Send + 'static,
    ) -> Result<String> {
        self.submit_inner(kind, None, job)
    }
    pub fn submit_agent_reuse(
        &self,
        id: &str,
        job: impl FnOnce(&str, &AtomicBool) -> JobOutcome + Send + 'static,
    ) -> Result<String> {
        self.submit_inner(Kind::Agent, Some(id), job)
    }
    fn submit_inner(
        &self,
        kind: Kind,
        reuse: Option<&str>,
        job: impl FnOnce(&str, &AtomicBool) -> JobOutcome + Send + 'static,
    ) -> Result<String> {
        let mut state = self.state.lock().unwrap();
        state.poll()?;
        let prior_ids = state.book.ids();
        let previous = reuse.and_then(|id| state.book.tasks.get(id).cloned());
        let event = if let Some(id) = reuse {
            state.book.register_agent_reuse(id)?
        } else {
            state.book.register(kind, false)?
        };
        let id = event.id.clone();
        // Admission is not visible to another caller until we release this
        // lock. On append failure no job may launch or remain pending.
        if let Err(error) = state.publish(event) {
            state.book.ids = prior_ids;
            state.book.next_creation -= 1;
            if let Some(previous) = previous {
                state.book.tasks.insert(id, previous);
            } else {
                state.book.tasks.remove(&id);
            }
            return Err(error);
        }
        let task = id.clone();
        state
            .queued
            .push_back((id.clone(), Box::new(move |cancel| job(&task, cancel))));
        state.launch_ready()?;
        Ok(id)
    }

    /// The evaluator is parked at a scheduler boundary. It cannot reenter
    /// Jobs after transfer, so stop and teardown may join under the lock.
    pub fn adopt_run(
        &self,
        join: &mut Option<JoinHandle<()>>,
        cancel: Arc<AtomicBool>,
    ) -> Result<Option<RunTicket>> {
        let mut state = self.state.lock().unwrap();
        state.poll()?;
        ensure!(join.is_some(), "missing Run worker");
        let prior_ids = state.book.ids();
        let Ok(event) = state.book.register(Kind::Run, false) else {
            return Ok(None); // saturation leaves this Run in the foreground
        };
        let id = event.id.clone();
        if let Err(error) = state.book.start(&id).and_then(|_| state.publish(event)) {
            state.book.tasks.remove(&id);
            state.book.ids = prior_ids;
            state.book.next_creation -= 1;
            return Err(error);
        }
        state.workers.insert(
            id.clone(),
            Worker {
                cancel,
                join: join.take().unwrap(),
            },
        );
        Ok(Some(RunTicket {
            id,
            send: Some(state.send.clone()),
        }))
    }

    pub fn has_user_input(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .book
            .inbox
            .iter()
            .any(|item| matches!(item, InboxItem::User(_)))
    }

    pub fn poll(&self) -> Result<()> {
        self.state.lock().unwrap().poll()
    }

    pub fn drain_events(&self) -> Result<(Vec<Event>, Vec<Stop>)> {
        let mut state = self.state.lock().unwrap();
        state.poll()?;
        Ok((
            state.events.drain(..).collect(),
            state.stops.drain(..).collect(),
        ))
    }

    pub fn ids(&self) -> TaskIds {
        self.state.lock().unwrap().book.ids()
    }

    pub fn blocking(&self) -> Result<Vec<String>> {
        let mut state = self.state.lock().unwrap();
        state.poll()?;
        Ok(state.book.blocking())
    }

    /// Admit bounded input behind already completed workers without launching work.
    pub fn queue_user(&self, text: String) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.drain_finished()?;
        state.book.queue_user(text)
    }

    /// Recover still-queued input on cancellation, even if the journal failed.
    pub fn take_users(&self) -> Vec<String> {
        self.state.lock().unwrap().book.take_users()
    }

    /// Reports background results only, not queued user input.
    pub fn pending(&self) -> Result<bool> {
        let mut state = self.state.lock().unwrap();
        state.poll()?;
        Ok(state.book.queued().next().is_some())
    }

    pub fn stop(&self, id: &str, reason: &str) -> Result<Stop> {
        let mut state = self.state.lock().unwrap();
        state.drain_finished()?;
        ensure!(!reason.trim().is_empty(), "nonblank stop reason required");
        let mut canceled_execution = None;
        if let Some(worker) = state.workers.remove(id) {
            worker.cancel.store(true, Ordering::Release);
            let _ = worker.join.join();
            while let Ok((task, result)) = state.recv.try_recv() {
                if task == id {
                    if result.status == Status::Canceled {
                        canceled_execution = result.execution;
                    } else {
                        state.settle(&task, result)?;
                    }
                } else if let Some(worker) = state.workers.remove(&task) {
                    let _ = worker.join.join();
                    state.settle(&task, result)?;
                }
            }
        }
        state.queued.retain(|(task, _)| task != id);
        let stop = state.book.stop(id, reason)?;
        if stop.stopped {
            if let Some(execution) = canceled_execution
                && let Some(InboxItem::Completion(completion)) = state.book.inbox.back_mut()
            {
                if completion.event.kind == Kind::Run {
                    completion.event.completion = Some(execution);
                } else {
                    completion.event.execution = Some(execution);
                }
            }
            let event = state.book.queued().last().unwrap().event.clone();
            state.publish(event)?;
        }
        state.stops.push_back(stop.clone());
        state.launch_ready()?;
        Ok(stop)
    }

    pub fn cancel_all(&self) {
        // First signal all active workers, then join. Never leave owned work detached.
        let mut state = self.state.lock().unwrap();
        let _ = state.drain_finished();
        for worker in state.workers.values() {
            worker.cancel.store(true, Ordering::Release);
        }
        let workers = std::mem::take(&mut state.workers);
        state.queued.clear();
        for (_, worker) in workers {
            let _ = worker.join.join();
        }
        while let Ok((id, result)) = state.recv.try_recv() {
            if state.book.status(&id).is_some_and(Status::active) {
                let _ = state.settle(&id, result);
            }
        }
        for id in state.book.blocking() {
            if state.book.stop(&id, "Turn cancelled").is_ok() {
                let event = state.book.queued().last().unwrap().event.clone();
                let _ = state.publish(event);
            }
        }
    }

    pub fn wait(&self, ids: Option<Vec<String>>, scope: u64, cancel: &AtomicBool) -> Result<Value> {
        use serde_json::json;
        let mut remaining = if let Some(ids) = ids {
            ids
        } else {
            let mut state = self.state.lock().unwrap();
            state.poll()?;
            let mut ids = state.book.blocking();
            ids.extend(state.book.queued().map(|c| c.event.id.clone()));
            ids
        };
        let mut results = Vec::new();
        let mut not_pending = Vec::new();
        while !remaining.is_empty() {
            ensure!(!cancel.load(Ordering::Acquire), "canceled");
            {
                let mut state = self.state.lock().unwrap();
                state.poll()?;
                let mut i = 0;
                while i < remaining.len() {
                    let id = &remaining[i];
                    if let Some(c) = state.book.claim(id, scope) {
                        let output = c
                            .text
                            .split_once('\n')
                            .map_or(c.text.as_str(), |(_, text)| text);
                        let mut result = json!({"id":id,"kind":c.event.kind.name(),"ok":c.event.ok,"output":output});
                        if c.event.kind == Kind::Bash
                            && let Some(execution) = &c.event.execution
                        {
                            result["bash"] = execution.clone();
                        }
                        if c.event.kind == Kind::Agent
                            && let Some(execution) = &c.event.execution
                            && let Some(agent) = execution.get("agent_result")
                        {
                            result["agent"] = agent.clone();
                        }
                        results.push(result);
                        remaining.remove(i);
                    } else if !state.book.status(id).is_some_and(Status::active) {
                        not_pending.push(remaining.remove(i));
                    } else {
                        i += 1;
                    }
                }
            }
            if !remaining.is_empty() {
                thread::sleep(Duration::from_millis(10));
            }
        }
        let mut result = json!({"ok":true,"results":results});
        if !not_pending.is_empty() {
            result["not_pending"] = json!(not_pending);
        }
        Ok(result)
    }

    /// Flush results without consuming input reserved for the next Turn.
    /// As with commit, the persistence callback must not reenter Jobs.
    pub fn commit_background_only(
        &self,
        persist: impl FnOnce(&Batch) -> Result<()>,
    ) -> Result<Batch> {
        let mut state = self.state.lock().unwrap();
        state.poll()?;
        state.book.commit_background_only(persist)
    }

    /// Persistence runs under the inbox lock. Acknowledge input only from
    /// the returned batch, after the lock is released.
    pub fn commit(
        &self,
        via: Via,
        scopes: &[u64],
        model_step: bool,
        own_output_bytes: u64,
        persist: impl FnOnce(&Batch) -> Result<()>,
    ) -> Result<Batch> {
        let mut state = self.state.lock().unwrap();
        state.poll()?;
        state
            .book
            .commit(via, scopes, model_step, own_output_bytes, persist)
    }

    /// A capped final Step can still fold background completions, but there
    /// is no receiving model request for user input.
    pub fn commit_step(
        &self,
        via: Via,
        scopes: &[u64],
        include_users: bool,
        own_output_bytes: u64,
        persist: impl FnOnce(&Batch) -> Result<()>,
    ) -> Result<Batch> {
        let mut state = self.state.lock().unwrap();
        state.poll()?;
        state
            .book
            .commit_selected(via, scopes, true, own_output_bytes, include_users, persist)
    }

    pub fn discard_aborted_waits(&self) {
        self.state.lock().unwrap().book.discard_aborted_waits();
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

impl State {
    fn publish(&mut self, event: Event) -> Result<()> {
        if let Some(journal) = &self.journal {
            journal(&event, self.book.ids())?;
        }
        self.events.push_back(event);
        Ok(())
    }

    fn settle(&mut self, id: &str, result: JobOutcome) -> Result<()> {
        self.book.finish(id, result.status, &result.body, None)?;
        let InboxItem::Completion(completion) = self.book.inbox.back_mut().expect("settled job")
        else {
            unreachable!()
        };
        if completion.event.kind == Kind::Run {
            completion.event.completion = result.execution;
        } else {
            completion.event.execution = result.execution;
        }
        let event = completion.event.clone();
        self.publish(event)
    }

    fn poll(&mut self) -> Result<()> {
        self.drain_finished()?;
        self.launch_ready()
    }
    fn drain_finished(&mut self) -> Result<()> {
        while let Ok((id, result)) = self.recv.try_recv() {
            if let Some(worker) = self.workers.remove(&id) {
                let _ = worker.join.join();
                self.settle(&id, result)?;
            }
        }
        Ok(())
    }

    fn launch_ready(&mut self) -> Result<()> {
        let mut i = 0;
        while i < self.queued.len() {
            let id = self.queued[i].0.clone();
            if self.book.start(&id).is_err() {
                i += 1;
                continue;
            }
            let (_, job) = self.queued.remove(i).unwrap();
            let cancel = Arc::new(AtomicBool::new(false));
            let signal = cancel.clone();
            let task = id.clone();
            let send = self.send.clone();
            match thread::Builder::new().spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&signal)))
                        .unwrap_or_else(|_| JobOutcome {
                            status: Status::Failed,
                            body: "Local job failed".into(),
                            execution: None,
                        });
                let _ = send.send((task, result));
            }) {
                Ok(join) => {
                    self.workers.insert(id, Worker { cancel, join });
                }
                Err(_) => self.settle(
                    &id,
                    JobOutcome {
                        status: Status::Failed,
                        body: "Cannot start local job".into(),
                        execution: None,
                    },
                )?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn book() -> Jobs {
        Jobs::new(
            TaskBook::new(
                Limits {
                    agent: 1,
                    ..Limits::default()
                },
                TaskIds::default(),
            )
            .unwrap(),
        )
    }
    fn outcome(text: &str) -> JobOutcome {
        JobOutcome {
            status: Status::Done,
            body: text.into(),
            execution: None,
        }
    }
    #[test]
    fn failed_registration_never_launches_or_leaves_a_reservation() {
        let jobs = book().with_journal(|event, ids| {
            assert_eq!(event.state, EventState::Started);
            assert_eq!(ids.agent, 1);
            anyhow::bail!("fixture append failure")
        });
        let launched = Arc::new(AtomicBool::new(false));
        let worker = launched.clone();
        let error = jobs
            .submit(Kind::Agent, move |_| {
                worker.store(true, Ordering::Release);
                outcome("unexpected")
            })
            .unwrap_err();
        assert!(error.to_string().contains("fixture append failure"));
        assert!(jobs.blocking().unwrap().is_empty());
        assert_eq!(jobs.ids(), TaskIds::default());
        assert_eq!(jobs.drain_events().unwrap(), (vec![], vec![]));
        drop(jobs);
        assert!(!launched.load(Ordering::Acquire));
    }

    #[test]
    fn wait_preserves_lost_task_text_without_a_result_separator() {
        let mut recovery = Recovery::default();
        recovery
            .observe(&serde_json::json!({
                "background": {"id": "a1", "kind": "agent", "state": "started"}
            }))
            .unwrap();
        let jobs = Jobs::new(TaskBook::resume(Limits::default(), &recovery).unwrap());
        let waited = jobs
            .wait(Some(vec!["a1".into()]), 1, &AtomicBool::new(false))
            .unwrap();
        let result = &waited["results"][0];
        assert_eq!(result["id"], "a1");
        assert!(result["ok"].is_null());
        assert_eq!(
            result["output"],
            "[background agent a1 lost: process ended]"
        );
        let batch = jobs.commit(Via::Wait, &[1], true, 5, |_| Ok(())).unwrap();
        assert_eq!(batch.deliveries.len(), 1);
        assert_eq!(batch.deliveries[0].event.state, EventState::Lost);
        assert_eq!(batch.output_bytes, Some(5));
    }

    #[test]
    fn owned_mock_workers_queue_cancel_join_and_deliver_exactly_once() {
        let jobs = book();
        let (entered, arrived) = mpsc::channel();
        let running = Arc::new(AtomicBool::new(false));
        let active = running.clone();
        let a = jobs
            .submit(Kind::Agent, move |cancel| {
                active.store(true, Ordering::Release);
                entered.send(()).unwrap();
                while !cancel.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
                active.store(false, Ordering::Release);
                JobOutcome {
                    status: Status::Canceled,
                    body: "canceled".into(),
                    execution: None,
                }
            })
            .unwrap();
        arrived.recv_timeout(Duration::from_secs(1)).unwrap();
        let b = jobs.submit(Kind::Agent, |_| outcome("second")).unwrap();
        assert_eq!(jobs.blocking().unwrap(), [a.clone(), b.clone()]);
        assert!(jobs.stop(&a, "fixture stop").unwrap().stopped);
        assert!(!running.load(Ordering::Acquire));
        let wait = jobs
            .wait(Some(vec![a.clone(), b.clone()]), 1, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(wait["results"].as_array().unwrap().len(), 2);
        assert_eq!(wait["results"][0]["ok"], false);
        assert_eq!(wait["results"][1]["output"], "second");
        let again = jobs
            .wait(Some(vec![b]), 2, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(again["not_pending"].as_array().unwrap().len(), 1);
        let batch = jobs.commit(Via::Wait, &[1], true, 7, |_| Ok(())).unwrap();
        assert_eq!(batch.deliveries.len(), 2);
        assert_eq!(batch.output_bytes, Some(7));
        assert!(
            jobs.commit(Via::Wait, &[1], true, 9, |_| Ok(()))
                .unwrap()
                .deliveries
                .is_empty()
        );
    }

    #[test]
    fn queued_cancellation_never_launches_work_and_completed_work_is_not_canceled() {
        let jobs = book();
        let gate = Arc::new(AtomicBool::new(false));
        let release = gate.clone();
        let a = jobs
            .submit(Kind::Agent, move |cancel| {
                while !release.load(Ordering::Acquire) && !cancel.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
                outcome("first")
            })
            .unwrap();
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        let b = jobs
            .submit(Kind::Agent, move |_| {
                flag.store(true, Ordering::Release);
                outcome("should not run")
            })
            .unwrap();
        assert!(jobs.stop(&b, "cancel queued").unwrap().stopped);
        assert!(!ran.load(Ordering::Acquire));
        gate.store(true, Ordering::Release);
        let result = jobs
            .wait(Some(vec![a.clone()]), 1, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(result["results"][0]["ok"], true);
        assert!(!jobs.stop(&a, "already completed").unwrap().stopped);
    }
}

#[cfg(test)]
mod capacity_tests {
    use super::*;
    #[test]
    fn deterministic_owned_run_workers_enforce_eight_slots_and_join_on_cancel() {
        let jobs = Jobs::new(TaskBook::new(Limits::default(), TaskIds::default()).unwrap());
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for _ in 0..8 {
            let active = active.clone();
            jobs.submit(Kind::Run, move |cancel| {
                active.fetch_add(1, Ordering::AcqRel);
                while !cancel.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
                active.fetch_sub(1, Ordering::AcqRel);
                JobOutcome {
                    status: Status::Canceled,
                    body: "mock Run canceled".into(),
                    execution: None,
                }
            })
            .unwrap();
        }
        assert!(jobs.submit(Kind::Run, |_| unreachable!()).is_err());
        assert_eq!(jobs.blocking().unwrap().len(), 8);
        assert_eq!(auto_background_threshold(50, 0), 50);
        assert_eq!(auto_background_threshold(50, 1), 150);
        assert_eq!(auto_background_threshold(50, 2), 50);
        assert_eq!(auto_background_threshold(15000, 1), 35000);
        jobs.cancel_all();
        assert_eq!(active.load(Ordering::Acquire), 0);
        assert!(jobs.blocking().unwrap().is_empty());
    }
}
