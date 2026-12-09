//! Quiet transient status for the one-line interactive ask command.
use crate::{provider::StreamEvent, session::SessionEvent};
use std::{
    io::{self, IsTerminal, Write},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const CLEAR: &str = "\r\x1b[2K";

pub(crate) struct AskStatus {
    phase: Arc<Mutex<Option<&'static str>>>,
    worker: Option<JoinHandle<()>>,
}

impl AskStatus {
    pub(crate) fn start() -> Option<Self> {
        if !io::stderr().is_terminal() || std::env::var("TERM").as_deref() == Ok("dumb") {
            return None;
        }
        let phase = Arc::new(Mutex::new(Some("Waiting for model")));
        let shared = phase.clone();
        let worker = thread::Builder::new()
            .spawn(move || {
                let start = Instant::now();
                let mut shown = None;
                loop {
                    let current = *shared.lock().unwrap();
                    let Some(label) = current else { break };
                    let elapsed = start.elapsed();
                    let line = (label, elapsed.as_secs());
                    if elapsed >= Duration::from_millis(350) && shown != Some(line) {
                        let mut stderr = io::stderr().lock();
                        if write!(stderr, "{CLEAR}{label} · {}s", line.1)
                            .and_then(|_| stderr.flush())
                            .is_err()
                        {
                            break;
                        }
                        shown = Some(line);
                    }
                    thread::park_timeout(Duration::from_millis(100));
                }
                if shown.is_some() {
                    let mut stderr = io::stderr().lock();
                    let _ = write!(stderr, "{CLEAR}").and_then(|_| stderr.flush());
                }
            })
            .ok()?;
        Some(Self {
            phase,
            worker: Some(worker),
        })
    }

    pub(crate) fn event(&self, event: SessionEvent<'_>) {
        let next = match event {
            SessionEvent::Step(_) | SessionEvent::Stream(StreamEvent::AttemptStarted) => {
                "Waiting for model"
            }
            SessionEvent::Stream(StreamEvent::Reasoning(_)) => "Thinking",
            SessionEvent::Stream(StreamEvent::Text(_)) => "Preparing response",
            SessionEvent::Stream(StreamEvent::Retry { .. }) => "Retrying model request",
            SessionEvent::RunStart(_) => "Running script",
            SessionEvent::RunEnd { .. } => "Working",
            _ => return,
        };
        let mut phase = self.phase.lock().unwrap();
        if *phase != Some(next) {
            *phase = Some(next);
            self.worker.as_ref().unwrap().thread().unpark();
        }
    }
}

impl Drop for AskStatus {
    fn drop(&mut self) {
        *self.phase.lock().unwrap() = None;
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}
