//! Attempt-local deadlines and metrics, driven on the caller's async runtime.
use super::{
    AttemptReport, AttemptResult, Failure, Limits, Message, POLL, Reply, StreamEvent,
    TransportFallback, TransportMetadata, check_cancel, metrics::AttemptMetrics,
};
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;
use std::{
    future::Future,
    sync::{Arc, Mutex, atomic::AtomicBool},
};

#[derive(Clone, Copy, Debug)]
enum Expired {
    Idle,
    Content,
    Request,
}

impl Expired {
    fn error_name(self) -> &'static str {
        match self {
            Self::Idle => "StreamIdleTimeout",
            Self::Content => "StreamContentTimeout",
            Self::Request => "ModelRequestTimeout",
        }
    }

    fn failure(self, limits: Limits) -> Failure {
        let (name, duration, detail) = match self {
            Self::Idle => ("Stream idle", limits.idle, "without receiving bytes"),
            Self::Content => (
                "Stream content idle",
                limits.content,
                "without reasoning, text or tool arguments",
            ),
            Self::Request => (
                "Model request",
                limits.request,
                "without completing the attempt",
            ),
        };
        Failure::retry(format!(
            "{name} timeout after {}s {detail}.",
            duration.as_secs_f64()
        ))
        .named(self.error_name())
    }
}

#[derive(Debug)]
struct State {
    limits: Limits,
    started: Instant,
    last_byte: Instant,
    last_content: Instant,
    monitoring: bool,
    expired: Option<Expired>,
    metrics: AttemptMetrics,
    explicit_bindings: bool,
}

impl State {
    fn new(limits: Limits, now: Instant) -> Self {
        Self {
            limits,
            started: now,
            last_byte: now,
            last_content: now,
            monitoring: false,
            expired: None,
            metrics: AttemptMetrics::default(),
            explicit_bindings: false,
        }
    }

    fn deadline(&self) -> (Instant, Expired) {
        if !self.monitoring {
            return (self.started + self.limits.request, Expired::Request);
        }
        [
            (self.last_byte + self.limits.idle, Expired::Idle),
            (self.last_content + self.limits.content, Expired::Content),
            (self.started + self.limits.request, Expired::Request),
        ]
        .into_iter()
        .min_by_key(|(when, _)| *when)
        .unwrap()
    }

    fn activate(&mut self, now: Instant) {
        if !self.monitoring {
            // Do not let an expired total request deadline be replaced by
            // an earlier content deadline at the phase transition.
            let _ = self.check(now);
            self.monitoring = true;
            self.last_byte = now;
            // last_content is deliberately anchored to attempt start.
            let _ = self.check(now);
        }
    }

    fn check(&mut self, now: Instant) -> AttemptResult<()> {
        let (deadline, kind) = self.deadline();
        if now >= deadline && self.expired.is_none() {
            self.expired = Some(kind);
        }
        if let Some(kind) = self.expired {
            Err(kind.failure(self.limits))
        } else {
            Ok(())
        }
    }
}

pub(super) struct Clock<'a> {
    state: HeaderClock,
    cancel: &'a AtomicBool,
    step_started: Instant,
    transport: std::cell::Cell<&'static str>,
    metadata: std::cell::RefCell<TransportMetadata>,
}

// Owned by the active header observer, never by an individual attempt's
// borrowed cancellation flag. The observer latches expiry at read time.
#[derive(Clone)]
pub(super) struct HeaderClock(Arc<Mutex<State>>);

impl HeaderClock {
    pub(super) fn activate(&self) {
        self.0.lock().unwrap().activate(Instant::now());
    }

    pub(super) fn received(&self) {
        let mut state = self.0.lock().unwrap();
        let now = Instant::now();
        if state.monitoring && state.check(now).is_ok() {
            state.last_byte = now;
        }
    }
}

impl Clock<'_> {
    pub(super) fn header_clock(&self) -> HeaderClock {
        self.state.clone()
    }

    pub fn check(&self) -> AttemptResult<()> {
        check_cancel(self.cancel)?;
        self.state.0.lock().unwrap().check(Instant::now())
    }

    // A deadline can expire while obtaining a protocol diagnostic. Keep the
    // already sanitized error detail, but let cancellation take precedence.
    pub(super) fn check_result<T>(&self, result: AttemptResult<T>) -> AttemptResult<T> {
        match self.check() {
            Ok(()) => result,
            Err(mut expired) => {
                if expired.error_name != "Canceled"
                    && let Err(previous) = result
                {
                    if previous.error_name == expired.error_name {
                        return Err(previous);
                    }
                    expired.reason.push('\n');
                    expired.reason.push_str(&previous.reason);
                }
                Err(expired)
            }
        }
    }

    // Cancellation and total deadline apply before upload completion too.
    // The future owns the pending I/O; a cancellation/deadline drops it.
    // Check again after readiness so late progress cannot revive an attempt.
    pub async fn wait<T>(&self, future: impl Future<Output = T>) -> AttemptResult<T> {
        tokio::pin!(future);
        loop {
            self.check()?;
            let deadline = self.state.0.lock().unwrap().deadline().0;
            let delay = deadline.saturating_duration_since(Instant::now()).min(POLL);
            tokio::select! {
                biased;
                _ = tokio::time::sleep(delay) => {},
                value = &mut future => {
                    self.check()?;
                    return Ok(value);
                }
            }
        }
    }

    // Non-model error detail renews idle only.
    pub fn network_progress(&self) -> AttemptResult<()> {
        check_cancel(self.cancel)?;
        let mut state = self.state.0.lock().unwrap();
        let now = Instant::now();
        state.check(now)?;
        state.last_byte = now;
        Ok(())
    }

    pub fn bytes(&self, count: usize) -> AttemptResult<()> {
        check_cancel(self.cancel)?;
        let mut state = self.state.0.lock().unwrap();
        let now = Instant::now();
        state.check(now)?;
        if count > 0 {
            state.last_byte = now;
            state.metrics.received(count, self.step_started.elapsed());
        }
        Ok(())
    }

    pub fn content(&self, count: usize) -> AttemptResult<()> {
        check_cancel(self.cancel)?;
        let mut state = self.state.0.lock().unwrap();
        let now = Instant::now();
        state.check(now)?;
        if count > 0 {
            state.last_content = now;
            state.metrics.content(count, self.step_started.elapsed());
        }
        Ok(())
    }

    pub fn arguments(&self, index: usize, count: usize) -> AttemptResult<()> {
        self.state
            .0
            .lock()
            .unwrap()
            .metrics
            .arguments(index, count, self.step_started.elapsed())
            .map_err(|_| {
                Failure::terminal("argument timing allocation failed").named("OutOfMemory")
            })
    }

    pub fn clear_arguments(&self) {
        let mut state = self.state.0.lock().unwrap();
        state.metrics.clear_arguments();
        state.explicit_bindings = false;
    }

    pub fn bind_arguments(&self, index: usize, call_index: usize, len: usize) -> AttemptResult<()> {
        let mut state = self.state.0.lock().unwrap();
        state.explicit_bindings = true;
        state
            .metrics
            .final_arguments(index, len, self.step_started.elapsed())
            .map_err(|_| {
                Failure::terminal("argument timing allocation failed").named("OutOfMemory")
            })?;
        state.metrics.bind(index, call_index);
        Ok(())
    }

    fn report(&self, result: &AttemptResult<Reply>) -> AttemptResult<AttemptReport> {
        let mut state = self.state.0.lock().unwrap();
        let start_ms = state.started.duration_since(self.step_started).as_millis() as u64;
        let explicit_bindings = state.explicit_bindings;
        // The failure carries its classification independently of display text.
        let error_name = result.as_ref().err().map(|failure| failure.error_name);
        let metrics = &mut state.metrics;
        let codes = if let Ok(Reply {
            message: Message::Assistant { tool_calls, .. },
            ..
        }) = result
        {
            for (index, call) in tool_calls.iter().enumerate().filter(|_| !explicit_bindings) {
                // A Chat call without argument bytes has no arrival sample.
                // Protocols with final-only inputs bind those explicitly.
                if !call.function.arguments.is_empty() {
                    metrics
                        .final_arguments(
                            index,
                            call.function.arguments.len(),
                            self.step_started.elapsed(),
                        )
                        .map_err(|_| {
                            Failure::terminal("argument timing allocation failed")
                                .named("OutOfMemory")
                        })?;
                }
                metrics.bind(index, index);
            }
            metrics.finish(tool_calls).map_err(|_| {
                Failure::terminal("argument timing allocation failed").named("OutOfMemory")
            })?
        } else {
            Vec::new()
        };
        let report = AttemptReport {
            start_ms,
            end_ms: self.step_started.elapsed().as_millis() as u64,
            bytes: metrics.bytes,
            content_bytes: metrics.content_bytes,
            first_data_ms: metrics.first_byte_ms,
            first_content_ms: metrics.first_content_ms,
            last_content_ms: metrics.last_content_ms,
            max_gap_ms: metrics.max_gap_ms,
            max_content_gap_ms: metrics.max_content_gap_ms,
            error: result.as_ref().err().map(|e| e.reason.clone()),
            error_name,
            transport: self.transport.get(),
            metadata: Box::new(self.metadata.borrow().clone()),
            codes,
        };
        metrics.reset();
        Ok(report)
    }
}

impl<'a> Clock<'a> {
    pub(super) fn new(limits: Limits, cancel: &'a AtomicBool, step_started: Instant) -> Self {
        Self {
            state: HeaderClock(Arc::new(Mutex::new(State::new(limits, Instant::now())))),
            cancel,
            step_started,
            transport: std::cell::Cell::new("sse"),
            metadata: std::cell::RefCell::new(TransportMetadata::default()),
        }
    }

    pub(super) fn with_websocket(self, enabled: bool) -> Self {
        if enabled {
            self.transport.set("websocket");
        }
        self
    }

    pub(super) fn fallback_to_sse(&self) {
        self.clear_arguments();
        self.transport.set("sse");
        let mut metadata = self.metadata.borrow_mut();
        metadata.incremental = false;
        metadata.full_reason = Some("sse_fallback");
        metadata.input_items = None;
        metadata.input_bytes = None;
        metadata.mismatch_index = None;
        self.restart_header_monitor();
    }

    pub(super) fn set_full_reason(&self, reason: &'static str) {
        self.metadata.borrow_mut().full_reason = Some(reason);
    }
    pub(super) fn set_fallback(&self, fallback: TransportFallback) {
        self.metadata.borrow_mut().fallback = Some(fallback);
    }
    pub(super) fn ws_input(
        &self,
        incremental: bool,
        full_reason: Option<&'static str>,
        mismatch_index: Option<usize>,
        input: &serde_json::Value,
    ) {
        let mut metadata = self.metadata.borrow_mut();
        metadata.incremental = incremental;
        metadata.full_reason = full_reason;
        metadata.mismatch_index = mismatch_index;
        metadata.input_items = input.as_array().map(Vec::len);
        metadata.input_bytes = Some(input.to_string().len());
    }

    pub(super) fn restart_header_monitor(&self) {
        self.state.0.lock().unwrap().monitoring = false;
    }

    pub(super) fn finish(
        &self,
        result: AttemptResult<Reply>,
        emit: &mut dyn FnMut(StreamEvent),
    ) -> AttemptResult<Reply> {
        emit(StreamEvent::AttemptFinished(self.report(&result)?));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_and_content_have_independent_deadlines() {
        let now = Instant::now();
        let limits = Limits {
            idle: Duration::from_secs(2),
            content: Duration::from_secs(3),
            request: Duration::from_secs(5),
        };
        let mut s = State::new(limits, now);
        s.activate(now);
        s.last_byte = now + Duration::from_secs(2);
        let (deadline, kind) = s.deadline();
        assert_eq!(deadline, now + Duration::from_secs(3));
        assert!(matches!(kind, Expired::Content));
        assert!(
            s.check(deadline)
                .unwrap_err()
                .reason
                .contains("content idle")
        );
        // Late progress may not resurrect a timed-out attempt.
        s.last_content = deadline;
        assert!(s.check(deadline).is_err());
        let mut s = State::new(limits, now);
        s.activate(now);
        s.last_byte = now + Duration::from_secs(4);
        s.last_content = s.last_byte;
        assert!(matches!(s.deadline().1, Expired::Request));
    }

    #[test]
    fn timeout_diagnostic_retains_prior_protocol_detail_and_cancel_wins() {
        let cancel = AtomicBool::new(false);
        let clock = Clock::new(Limits::default(), &cancel, Instant::now());
        let prior = || Failure::retry("Codex stream diagnostic").named("InvalidResponse");
        let failure = clock.check_result::<()>(Err(prior())).unwrap_err();
        assert_eq!(failure.reason, "Codex stream diagnostic");
        assert_eq!(failure.error_name, "InvalidResponse");

        clock.state.0.lock().unwrap().expired = Some(Expired::Idle);
        let failure = clock.check_result::<()>(Err(prior())).unwrap_err();
        assert_eq!(failure.error_name, "StreamIdleTimeout");
        assert_eq!(
            failure.reason,
            "Stream idle timeout after 300s without receiving bytes.\nCodex stream diagnostic"
        );
        let reason = failure.reason.clone();
        assert_eq!(
            clock.check_result::<()>(Err(failure)).unwrap_err().reason,
            reason
        );
        cancel.store(true, std::sync::atomic::Ordering::Release);
        let failure = clock.check_result::<()>(Err(prior())).unwrap_err();
        assert_eq!(failure.error_name, "Canceled");
        assert_eq!(failure.reason, "provider request canceled");
    }

    #[test]
    fn monitoring_starts_at_upload_boundary_without_resetting_content_or_request() {
        let now = Instant::now();
        let limits = Limits {
            idle: Duration::from_secs(2),
            content: Duration::from_secs(3),
            request: Duration::from_secs(8),
        };
        let mut state = State::new(limits, now);
        assert!(state.check(now + Duration::from_secs(4)).is_ok());
        assert!(matches!(state.deadline().1, Expired::Request));
        state.activate(now + Duration::from_secs(4));
        assert_eq!(state.last_byte, now + Duration::from_secs(4));
        assert_eq!(state.last_content, now);
        assert!(matches!(state.expired, Some(Expired::Content)));

        let mut state = State::new(limits, now);
        state.activate(now + Duration::from_secs(1));
        let last = state.last_byte;
        state.activate(now + Duration::from_secs(2));
        assert_eq!(state.last_byte, last);

        let mut state = State::new(limits, now);
        state.activate(now + Duration::from_secs(8));
        assert!(matches!(state.expired, Some(Expired::Request)));
    }
}
