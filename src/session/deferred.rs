//! A foreground evaluator may transfer ownership once, only while it is
//! waiting for read-only work. QuickJS and all JS values stay on one thread.
use super::*;
use anyhow::Context;
use nib::background::{JobOutcome, RunTicket, Status};
use sandbox::{FileRun, RunAccess, record::Recorder};
use std::{sync::mpsc, thread, time::Duration};

type Groups = Vec<(usize, Vec<u8>)>;

#[derive(Default, Clone)]
pub(super) struct Recordings(Arc<Mutex<Groups>>);

impl Recordings {
    fn push(&self, step: usize, rows: &[u8]) {
        let mut queue = self.0.lock().unwrap();
        let used: usize = queue.iter().map(|(_, bytes)| bytes.len()).sum();
        if rows.len() <= log::RECORD_LIMIT.saturating_sub(used) {
            queue.push((step, rows.to_vec()));
        }
    }

    // Only the Session owner writes the sidecar. Never publish a group
    // before its parent Step or carry a discarded Step into a later Turn.
    pub(super) fn flush(&self, log: &mut log::Log, discard_uncommitted: bool) {
        let mut queue = self.0.lock().unwrap();
        queue.retain(|(step, rows)| {
            if *step > log.ordinal {
                return !discard_uncommitted;
            }
            log.flush_runs(*step, rows);
            false
        });
    }
}

pub(super) struct Execution {
    pub code: String,
    pub cwd: PathBuf,
    pub workspace: Arc<Workspace>,
    pub undo: Option<Arc<Mutex<UndoTurn>>>,
    pub access: RunAccess,
    pub step: usize,
    pub index: usize,
    pub budget: usize,
    pub identity: Option<(String, u64)>,
    pub recordings: Recordings,
}

pub(super) enum Outcome {
    Foreground(Box<FileRun>),
    Background(String),
}

enum Signal {
    Waiting(mpsc::SyncSender<Option<RunTicket>>),
    Finished(Box<(Result<FileRun>, Option<Recorder>)>),
}

impl Execution {
    pub fn execute(
        mut self,
        delay: u64,
        parent: &AtomicBool,
        recorder: Option<&Rc<RefCell<Recorder>>>,
    ) -> Result<Outcome> {
        let jobs = self.access.jobs.clone().context("missing Run registry")?;
        let capture = recorder.map(|r| r.borrow().fork());
        let (sender, receiver) = mpsc::channel();
        let signal = sender.clone();
        let ticket = Arc::new(Mutex::new(None));
        let slot = ticket.clone();
        self.access.handoff = Some(sandbox::RunHandoff::new(delay, move || {
            let (tx, rx) = mpsc::sync_channel(1);
            if signal.send(Signal::Waiting(tx)).is_err() {
                return false;
            }
            let Ok(Some(owner)) = rx.recv() else {
                return false;
            };
            *slot.lock().unwrap() = Some(owner);
            true
        }));
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let worker = thread::Builder::new().name("nib-run".into()).spawn(move || {
            let capture = capture.map(|mut r| {
                r.begin(self.step, self.index);
                Rc::new(RefCell::new(r))
            });
            let files = sandbox::run_files(&self.code, stop, &self.workspace, &self.cwd,
                self.undo, capture.clone(), self.access);
            let capture = capture.and_then(Rc::into_inner).map(RefCell::into_inner);
            let Some(owner) = ticket.lock().unwrap().take() else {
                let _ = sender.send(Signal::Finished(Box::new((files, capture))));
                return;
            };
            let Ok(files) = files else { return }; // dropped ticket reports worker failure
            let record = files.record;
            let status = match record.end() {
                sandbox::End::Ok => Status::Done,
                sandbox::End::Cancelled => Status::Canceled,
                sandbox::End::Timeout => Status::TimedOut,
                sandbox::End::Error => Status::Failed,
            };
            let preview = record.session_preview(self.budget, None).expect("unreferenced preview");
            let text = preview.session_display(!preview.ok);
            let completion = json!({"step":self.step,"run_index":self.index,"ok":preview.ok,
                "output":text,"run_ms":record.elapsed_ms(),"tool_bytes":record.tool_bytes(),
                "calls":record.call_records(self.index),"tool_summary":record.tool_summary(sandbox::MAX_CALL_RECORDS)});
            if let (Some((id, start)), Some(mut capture)) = (self.identity, capture) {
                capture.finish_run(&record, start, self.budget, &id);
                if capture.enabled() {
                    self.recordings.push(self.step, capture.rows());
                }
            }
            owner.finish(JobOutcome { status, body:text, execution:Some(completion) });
        })?;
        let mut join = Some(worker);
        loop {
            if parent.load(Ordering::Acquire) {
                cancel.store(true, Ordering::Release);
            }
            match receiver.recv_timeout(Duration::from_millis(10)) {
                Ok(Signal::Waiting(resume)) => {
                    if cancel.load(Ordering::Acquire) {
                        let _ = resume.send(None);
                        continue;
                    }
                    match jobs.adopt_run(&mut join, cancel.clone()) {
                        Ok(Some(ticket)) => {
                            let id = ticket.id().to_owned();
                            resume
                                .send(Some(ticket))
                                .map_err(|_| anyhow::anyhow!("Run handoff interrupted"))?;
                            return Ok(Outcome::Background(id));
                        }
                        Ok(None) => {
                            let _ = resume.send(None);
                        }
                        Err(err) => {
                            cancel.store(true, Ordering::Release);
                            drop(resume);
                            let _ = join.take().unwrap().join();
                            return Err(err);
                        }
                    }
                }
                Ok(Signal::Finished(result)) => {
                    join.take()
                        .unwrap()
                        .join()
                        .map_err(|_| anyhow::anyhow!("Run worker failed"))?;
                    let (files, capture) = *result;
                    if let (Some(dest), Some(capture)) = (recorder, capture) {
                        *dest.borrow_mut() = capture;
                    }
                    return Ok(Outcome::Foreground(Box::new(files?)));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = join.take().unwrap().join();
                    bail!("Run worker disconnected");
                }
            }
        }
    }
}
