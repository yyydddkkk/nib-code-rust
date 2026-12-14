//! Owned worker results cross threads; QuickJS values stay on the evaluator.
use super::{CallRecords, Capabilities};
use rquickjs::{Ctx, Error, Exception, Function, Promise, Result, promise::PromiseState};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const WORKERS: usize = 8;

#[derive(Clone)]
pub(super) struct Budget {
    started: Instant,
    waited: Arc<AtomicU64>,
    limit: Duration,
    pub cancel: Arc<AtomicBool>,
}

impl Budget {
    pub fn new(started: Instant, limit: Duration, cancel: Arc<AtomicBool>) -> Self {
        Self {
            started,
            waited: Arc::new(AtomicU64::new(0)),
            limit,
            cancel,
        }
    }

    pub fn timed_out(&self) -> bool {
        self.started
            .elapsed()
            .saturating_sub(Duration::from_nanos(self.waited.load(Ordering::Relaxed)))
            >= self.limit
    }

    pub fn interrupted(&self) -> bool {
        self.cancel.load(Ordering::Acquire) || self.timed_out()
    }

    fn wait<T>(&self, wait: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = wait();
        self.waited
            .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        result
    }
}

struct Pending<'js> {
    index: usize,
    name: String,
    args: String,
    arg_bytes: usize,
    resolve: Function<'js>,
    reject: Function<'js>,
}

struct Timer<'js> {
    deadline: Instant,
    pending: Pending<'js>,
}

type Delivery = (usize, std::result::Result<String, String>);

pub(super) struct Scheduler<'js> {
    queue: Rc<RefCell<VecDeque<Pending<'js>>>>,
    timers: Rc<RefCell<Vec<Timer<'js>>>>,
    active: HashMap<usize, (Pending<'js>, JoinHandle<()>)>,
    send: mpsc::Sender<Delivery>,
    recv: mpsc::Receiver<Delivery>,
    stop: Arc<AtomicBool>,
    capabilities: Arc<dyn Capabilities>,
    records: Rc<RefCell<CallRecords>>,
    recorder: Option<Rc<RefCell<super::record::Recorder>>>,
    probe: Option<Arc<super::benchmark::Probe>>,
    pending_bytes: Rc<Cell<usize>>,
    argument_limit: usize,
    budget: Budget,
}

impl<'js> Scheduler<'js> {
    pub fn new(
        capabilities: Arc<dyn Capabilities>,
        records: Rc<RefCell<CallRecords>>,
        budget: Budget,
        recorder: Option<Rc<RefCell<super::record::Recorder>>>,
        probe: Option<Arc<super::benchmark::Probe>>,
        argument_limit: usize,
    ) -> Self {
        let (send, recv) = mpsc::channel();
        let stop = capabilities
            .stop_flag()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        Self {
            queue: Default::default(),
            timers: Default::default(),
            active: Default::default(),
            send,
            recv,
            stop,
            capabilities,
            records,
            budget,
            recorder,
            probe,
            pending_bytes: Default::default(),
            argument_limit,
        }
    }

    pub fn host(&self, ctx: &Ctx<'js>) -> Result<Function<'js>> {
        let queue = self.queue.clone();
        let timers = self.timers.clone();
        let records = self.records.clone();
        let probe = self.probe.clone();
        let started = self.budget.started;
        let capabilities = self.capabilities.clone();
        let recorder = self.recorder.clone();
        let pending_bytes = self.pending_bytes.clone();
        let argument_limit = self.argument_limit;
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: String, args: String| {
                let (promise, resolve, reject) = Promise::new(&ctx)?;
                let index = records.borrow_mut().created(
                    &name,
                    started.elapsed().as_millis() as u64,
                    capabilities.detail(&name, &args),
                );
                if let Some(probe) = &probe {
                    probe.mark(index, "enqueued");
                }
                let admission = if !(name == "sleep" && capabilities.timers_enabled())
                    && pending_bytes.get().saturating_add(args.len()) > argument_limit
                {
                    Err("Run pending argument byte limit exceeded".into())
                } else if name != "sleep" {
                    capabilities.admit(&name, &args)
                } else {
                    Ok(())
                };
                if let Err(error) = admission {
                    if let Some(recorder) = &recorder {
                        recorder
                            .borrow_mut()
                            .capture(index, &name, &args, false, &error);
                    }
                    records.borrow_mut().delivered(
                        index,
                        false,
                        error.len(),
                        started.elapsed().as_millis() as u64,
                    );
                    reject.call::<_, ()>((Exception::from_message(ctx.clone(), &error)?,))?;
                    return Ok::<_, Error>(promise);
                }
                let pending = Pending {
                    index,
                    name,
                    arg_bytes: args.len(),
                    args,
                    resolve,
                    reject,
                };
                if pending.name == "sleep" && capabilities.timers_enabled() {
                    records.borrow_mut().dispatch(index);
                    let ms = pending
                        .args
                        .parse::<u32>()
                        .ok()
                        .filter(|ms| *ms <= i32::MAX as u32)
                        .ok_or(Error::Unknown)?;
                    timers.borrow_mut().push(Timer {
                        deadline: Instant::now() + Duration::from_millis(ms.into()),
                        pending,
                    });
                } else {
                    pending_bytes.set(pending_bytes.get() + pending.arg_bytes);
                    queue.borrow_mut().push_back(pending);
                }
                Ok::<_, Error>(promise)
            },
        )
    }

    fn dispatch(&mut self) -> Result<()> {
        while self.active.len() < WORKERS && !self.budget.interrupted() {
            let Some(mut pending) = self.queue.borrow_mut().pop_front() else {
                break;
            };
            let index = pending.index;
            self.records.borrow_mut().dispatch(index);
            self.mark(index, "dispatch");
            let capabilities = self.capabilities.clone();
            let name = pending.name.clone();
            let args = if self.recorder.is_some() {
                pending.args.clone()
            } else {
                std::mem::take(&mut pending.args)
            };
            let send = self.send.clone();
            let stop = self.stop.clone();
            let probe = self.probe.clone();
            self.mark(index, "spawn_begin");
            let worker = thread::Builder::new()
                .spawn(move || {
                    if let Some(probe) = &probe {
                        probe.mark(index, "worker_enter");
                        probe.mark(index, "tool_begin");
                    }
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if !capabilities.names().contains(&name.as_str()) {
                            return Err("Capability unavailable".into());
                        }
                        serde_json::from_str(&args)
                            .map_err(|e| e.to_string())
                            .and_then(|args| capabilities.call(&name, args, &stop))
                            .and_then(|value| {
                                serde_json::to_string(&value).map_err(|e| e.to_string())
                            })
                    }))
                    .unwrap_or_else(|_| Err("Capability failed".into()));
                    if let Some(probe) = &probe {
                        probe.mark(index, "tool_end");
                    }
                    let _ = send.send((index, result));
                })
                .map_err(|_| Error::Unknown)?;
            self.mark(index, "spawn_end");
            self.active.insert(index, (pending, worker));
        }
        Ok(())
    }

    fn mark(&self, index: usize, stage: &str) {
        if let Some(probe) = &self.probe {
            probe.mark(index, stage);
        }
    }

    pub fn drain(
        &mut self,
        ctx: &Ctx<'js>,
        top: Option<&Promise<'js>>,
        failed: bool,
    ) -> Result<()> {
        loop {
            super::drain(ctx)?;
            if self.budget.interrupted() {
                return Err(Error::Unknown);
            }
            if failed || top.is_some_and(|promise| promise.state() == PromiseState::Rejected) {
                self.timers.borrow_mut().clear();
            }
            self.dispatch()?;
            // Give ready workers and due timers each one delivery per tick;
            // serial zero sleeps must not starve the worker queue.
            let mut progressed = false;
            if let Ok(delivery) = self.recv.try_recv() {
                self.deliver(ctx, delivery)?;
                progressed = true;
            }
            let next = {
                let timers = self.timers.borrow();
                timers
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, timer)| timer.deadline)
                    .map(|(i, timer)| (i, timer.deadline))
            };
            if let Some((index, deadline)) = next
                && deadline <= Instant::now()
            {
                let timer = self.timers.borrow_mut().remove(index);
                if let Some(recorder) = &self.recorder {
                    recorder.borrow_mut().capture(
                        timer.pending.index,
                        &timer.pending.name,
                        &timer.pending.args,
                        true,
                        "null",
                    );
                }
                self.records.borrow_mut().delivered(
                    timer.pending.index,
                    true,
                    4,
                    self.budget.started.elapsed().as_millis() as u64,
                );
                timer
                    .pending
                    .resolve
                    .call::<_, ()>((rquickjs::Value::new_null(ctx.clone()),))?;
                progressed = true;
            }
            if progressed {
                continue;
            }
            if self.active.is_empty() && next.is_none() {
                return Ok(());
            }
            self.capabilities.waiting(
                self.active.len() + self.queue.borrow().len() + self.timers.borrow().len(),
            );
            let wait = next.map_or(Duration::from_millis(5), |(_, deadline)| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(5))
            });
            if let Ok(delivery) = self.budget.wait(|| self.recv.recv_timeout(wait)) {
                self.deliver(ctx, delivery)?;
            }
        }
    }

    fn deliver(&mut self, ctx: &Ctx<'js>, (index, result): Delivery) -> Result<()> {
        if self.budget.interrupted() {
            return Err(Error::Unknown);
        }
        let (pending, worker) = self.active.remove(&index).expect("active worker");
        self.mark(index, "join_begin");
        let _ = worker.join();
        self.mark(index, "join_end");
        if self.budget.interrupted() {
            self.queue.borrow_mut().push_front(pending);
            return Err(Error::Unknown);
        }
        self.pending_bytes
            .set(self.pending_bytes.get() - pending.arg_bytes);
        let bytes = result.as_ref().map_or_else(|e| e.len(), |v| v.len());
        if let Ok(text) = &result {
            self.records
                .borrow_mut()
                .process_result(index, &pending.name, text);
        }
        self.mark(index, "deliver");
        if let Some(recorder) = &self.recorder {
            self.mark(index, "record_begin");
            let payload = match &result {
                Ok(text) | Err(text) => text,
            };
            recorder.borrow_mut().capture(
                index,
                &pending.name,
                &pending.args,
                result.is_ok(),
                payload,
            );
            self.mark(index, "record_end");
        }
        self.records.borrow_mut().delivered(
            index,
            result.is_ok(),
            bytes,
            self.budget.started.elapsed().as_millis() as u64,
        );
        self.mark(index, "bridge_begin");
        match result {
            Ok(text) => pending
                .resolve
                .call::<_, ()>((ctx.json_parse(text.as_bytes())?,))?,
            Err(text) => pending
                .reject
                .call::<_, ()>((Exception::from_message(ctx.clone(), &text)?,))?,
        }
        self.mark(index, "bridge_end");
        Ok(())
    }
}

impl Drop for Scheduler<'_> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if self.budget.interrupted() {
            let queue = self.queue.borrow();
            let timers = self.timers.borrow();
            let mut pending: Vec<_> = queue
                .iter()
                .chain(timers.iter().map(|t| &t.pending))
                .chain(self.active.values().map(|(p, _)| p))
                .collect();
            pending.sort_by_key(|p| p.index);
            let mut stopped = String::new();
            for (i, p) in pending.iter().enumerate() {
                if stopped.len() + p.name.len() + 64 > 4096 {
                    stopped.push_str(if stopped.is_empty() {
                        "[stopped before completion: "
                    } else {
                        ", "
                    });
                    stopped.push_str(&format!("..., {} more", pending.len() - i));
                    break;
                }
                stopped.push_str(if i == 0 {
                    "[stopped before completion: "
                } else {
                    ", "
                });
                stopped.push_str(&format!("{} #{}", p.name, p.index));
            }
            if !stopped.is_empty() {
                stopped.push(']');
            }
            self.records.borrow_mut().stopped = stopped;
        }
        self.queue.borrow_mut().clear();
        self.timers.borrow_mut().clear();
        for (_, (_, worker)) in self.active.drain() {
            self.budget.wait(|| worker.join()).ok();
        }
    }
}
