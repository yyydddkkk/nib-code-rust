//! Quiet transient status for the one-line interactive ask command.
use crate::{provider::StreamEvent, session::SessionEvent};
use nib::background::{EventState, Kind};
use std::{
    io::{self, IsTerminal, Write},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const CLEAR: &str = "\r\x1b[2K";

const INITIAL_DELAY: Duration = Duration::from_millis(350);
const COMMAND: &str = "Running command";
const AGENT: &str = "Running agent";
const SCRIPT: &str = "Running script";
const BACKGROUND: &str = "Waiting for background work";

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
                    // Serialize drawing with phase changes, including shutdown.
                    let current = shared.lock().unwrap();
                    let Some(label) = *current else { break };
                    let elapsed = start.elapsed();
                    let line = (label, elapsed.as_secs());
                    if elapsed >= INITIAL_DELAY && shown != Some(line) {
                        let mut stderr = io::stderr().lock();
                        if write!(stderr, "{CLEAR}{label} · {}s", line.1)
                            .and_then(|_| stderr.flush())
                            .is_err()
                        {
                            break;
                        }
                        shown = Some(line);
                    }
                    drop(current);
                    // Changes and shutdown unpark us; otherwise only redraw
                    // at first visibility and elapsed-second boundaries.
                    let deadline = if elapsed < INITIAL_DELAY {
                        INITIAL_DELAY
                    } else {
                        Duration::from_secs(line.1 + 1)
                    };
                    thread::park_timeout(deadline.saturating_sub(start.elapsed()));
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
        let mut phase = self.phase.lock().unwrap();
        let next = match event {
            SessionEvent::Step(_) | SessionEvent::Stream(StreamEvent::AttemptStarted) => {
                "Waiting for model"
            }
            SessionEvent::Stream(StreamEvent::Reasoning(_)) => "Thinking",
            SessionEvent::Stream(StreamEvent::Text(_)) => "Preparing response",
            SessionEvent::Stream(StreamEvent::Retry { .. }) => "Retrying model request",
            SessionEvent::RunStart(_) => SCRIPT,
            SessionEvent::RunEnd {
                background_id: Some(_),
                ..
            } => BACKGROUND,
            // Only report work the host has actually started. RunStart's
            // JavaScript source is not evidence that a tool was called.
            SessionEvent::Background(job) => {
                let Some(next) = background_phase(*phase, job.kind, job.state) else {
                    return;
                };
                next
            }
            SessionEvent::RunEnd { .. } => "Working",
            _ => return,
        };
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

fn background_phase(current: Option<&str>, kind: Kind, state: EventState) -> Option<&'static str> {
    match (state, current, kind) {
        (EventState::Started, Some(SCRIPT | COMMAND | AGENT | BACKGROUND), _) => Some(match kind {
            Kind::Bash => COMMAND,
            Kind::Agent => AGENT,
            Kind::Run => SCRIPT,
        }),
        (EventState::Finished | EventState::Lost, Some(COMMAND), Kind::Bash)
        | (EventState::Finished | EventState::Lost, Some(AGENT), Kind::Agent) => Some("Working"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_activity_preserves_unrelated_phases() {
        for (kind, label) in [(Kind::Bash, COMMAND), (Kind::Agent, AGENT)] {
            assert_eq!(
                background_phase(Some(SCRIPT), kind, EventState::Started),
                Some(label)
            );
            assert_eq!(
                background_phase(Some(label), kind, EventState::Finished),
                Some("Working")
            );
            assert_eq!(
                background_phase(Some(label), Kind::Run, EventState::Finished),
                None
            );
            assert_eq!(
                background_phase(Some("Thinking"), kind, EventState::Started),
                None
            );
        }
    }
}
