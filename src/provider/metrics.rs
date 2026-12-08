//! Attempt-local provider measurements. All timestamps are elapsed from the
//! caller's Step clock, not from the last retry or the first body byte.
use super::ToolCall;
use std::{collections::TryReserveError, time::Duration};

const MAX_SLOTS: usize = 65;
const MAX_POINTS: usize = 1024;
const FINISH_POINTS: usize = 32;

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct ArgumentTiming {
    pub(super) tool_call_id: String,
    pub(super) first_ms: u64,
    pub(super) last_ms: u64,
    /// Pairs of elapsed milliseconds and cumulative argument bytes.
    pub(super) progress: Vec<[u64; 2]>,
}

#[derive(Debug)]
pub(super) struct AttemptMetrics {
    pub(super) bytes: u64,
    pub(super) content_bytes: u64,
    pub(super) first_byte_ms: Option<u64>,
    pub(super) last_byte_ms: Option<u64>,
    pub(super) max_gap_ms: Option<u64>,
    pub(super) first_content_ms: Option<u64>,
    pub(super) last_content_ms: Option<u64>,
    pub(super) max_content_gap_ms: Option<u64>,
    slots: [Slot; MAX_SLOTS],
    used: usize,
}

#[derive(Debug)]
struct Slot {
    index: usize,
    call_index: Option<usize>,
    bytes: u64,
    points: Vec<[u64; 2]>,
    arrivals: u64,
    stride: u64,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            index: 0,
            call_index: None,
            bytes: 0,
            points: Vec::new(),
            arrivals: 0,
            stride: 1,
        }
    }
}

impl Slot {
    // Reserve before changing any counters or samples. The reserve operation
    // is a parameter so tests can exercise allocation failure deterministically.
    fn append(
        &mut self,
        ms: u64,
        total: u64,
        reserve: impl FnOnce(&mut Vec<[u64; 2]>, usize) -> Result<(), TryReserveError>,
    ) -> Result<(), TryReserveError> {
        let len = self.points.len();
        let point = [self.points.last().map_or(ms, |p| p[0].max(ms)), total];
        if len != 0 && !(self.arrivals - 1).is_multiple_of(self.stride) {
            self.points[len - 1] = point;
        } else {
            if len == MAX_POINTS {
                // Keep even positions, double the sampling stride, and then
                // record the newest point. The first arrival is never dropped.
                for i in 0..MAX_POINTS / 2 {
                    self.points[i] = self.points[i * 2];
                }
                self.points.truncate(MAX_POINTS / 2);
                self.stride *= 2;
            } else if len == self.points.capacity() {
                reserve(&mut self.points, (len * 2).max(4) - len)?;
            }
            self.points.push(point);
        }
        self.arrivals += 1;
        self.bytes = total;
        Ok(())
    }
}

fn millis(elapsed: Duration) -> u64 {
    elapsed.as_millis().min(u64::MAX as u128) as u64
}

fn mark(first: &mut Option<u64>, last: &mut Option<u64>, gap: &mut Option<u64>, ms: u64) {
    first.get_or_insert(ms);
    if let Some(prev) = *last {
        *gap = Some(gap.unwrap_or(0).max(ms.saturating_sub(prev)));
    }
    *last = Some(ms);
}

impl Default for AttemptMetrics {
    fn default() -> Self {
        Self {
            bytes: 0,
            content_bytes: 0,
            first_byte_ms: None,
            last_byte_ms: None,
            max_gap_ms: None,
            first_content_ms: None,
            last_content_ms: None,
            max_content_gap_ms: None,
            slots: std::array::from_fn(|_| Slot::default()),
            used: 0,
        }
    }
}

impl AttemptMetrics {
    /// Record nonempty body reads, excluding response headers and EOF.
    pub(super) fn received(&mut self, bytes: usize, elapsed: Duration) {
        if bytes == 0 {
            return;
        }
        self.bytes += bytes as u64;
        mark(
            &mut self.first_byte_ms,
            &mut self.last_byte_ms,
            &mut self.max_gap_ms,
            millis(elapsed),
        );
    }

    /// Record nonempty semantic deltas (text, reasoning or tool arguments).
    pub(super) fn content(&mut self, bytes: usize, elapsed: Duration) {
        if bytes == 0 {
            return;
        }
        self.content_bytes += bytes as u64;
        mark(
            &mut self.first_content_ms,
            &mut self.last_content_ms,
            &mut self.max_content_gap_ms,
            millis(elapsed),
        );
    }

    fn slot(&mut self, index: usize) -> Option<&mut Slot> {
        if let Some(i) = self.slots[..self.used]
            .iter()
            .position(|s| s.index == index)
        {
            return Some(&mut self.slots[i]);
        }
        if self.used == MAX_SLOTS {
            return None;
        }
        let slot = &mut self.slots[self.used];
        slot.index = index;
        self.used += 1;
        Some(slot)
    }

    /// Record an incremental argument fragment. Content counters are separate
    /// and should be updated by the caller for the same semantic delta.
    pub(super) fn arguments(
        &mut self,
        index: usize,
        bytes: usize,
        elapsed: Duration,
    ) -> Result<(), TryReserveError> {
        if bytes != 0
            && let Some(s) = self.slot(index)
        {
            s.append(
                millis(elapsed),
                s.bytes.saturating_add(bytes as u64),
                Vec::try_reserve_exact,
            )?;
        }
        Ok(())
    }

    /// Fallback for complete arguments received without incremental samples.
    /// Do not replace or duplicate streamed progress.
    pub(super) fn final_arguments(
        &mut self,
        index: usize,
        bytes: usize,
        elapsed: Duration,
    ) -> Result<(), TryReserveError> {
        if let Some(s) = self.slot(index)
            && s.points.is_empty()
        {
            s.append(millis(elapsed), bytes as u64, Vec::try_reserve_exact)?;
        }
        Ok(())
    }

    /// Map a protocol index to the position in the final tool call list.
    pub(super) fn bind(&mut self, index: usize, call_index: usize) {
        if let Some(s) = self.slot(index) {
            s.call_index = Some(call_index);
        }
    }

    /// Emit timing in final call order, only for run and rerun. The result
    /// owns its samples and IDs independently of a subsequent attempt reset.
    pub(super) fn finish(
        &self,
        tool_calls: &[ToolCall],
    ) -> Result<Vec<ArgumentTiming>, TryReserveError> {
        let mut codes = Vec::new();
        for (i, call) in tool_calls.iter().enumerate() {
            if !matches!(call.function.name.as_str(), "run" | "rerun") {
                continue;
            }
            let Some(s) = self.slots[..self.used]
                .iter()
                .find(|s| s.call_index == Some(i) && !s.points.is_empty())
            else {
                continue;
            };
            let count = s.points.len().min(FINISH_POINTS);
            let mut id = String::new();
            id.try_reserve_exact(call.id.len())?;
            id.push_str(&call.id);
            let mut progress = Vec::new();
            progress.try_reserve_exact(count)?;
            for j in 0..count {
                let index = if count == 1 {
                    0
                } else {
                    j * (s.points.len() - 1) / (count - 1)
                };
                progress.push(s.points[index]);
            }
            codes.try_reserve(1)?;
            codes.push(ArgumentTiming {
                tool_call_id: id,
                first_ms: s.points[0][0],
                last_ms: s.points[s.points.len() - 1][0],
                progress,
            });
        }
        Ok(codes)
    }

    pub(super) fn clear_arguments(&mut self) {
        for slot in &mut self.slots[..self.used] {
            *slot = Slot::default();
        }
        self.used = 0;
    }

    pub(super) fn reset(&mut self) {
        self.clear_arguments();
        self.bytes = 0;
        self.content_bytes = 0;
        self.first_byte_ms = None;
        self.last_byte_ms = None;
        self.max_gap_ms = None;
        self.first_content_ms = None;
        self.last_content_ms = None;
        self.max_content_gap_ms = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::FunctionCall;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: String::new(),
            },
        }
    }

    #[test]
    fn argument_arrival_samples_cap_at_1024_and_finish_at_32_with_actual_endpoints() {
        let mut m = AttemptMetrics::default();
        for i in 0..1024 {
            m.arguments(142, 3, ms(i + 20)).unwrap();
        }
        assert_eq!(m.slots[0].points.len(), 1024);
        for i in 1024..10000 {
            m.arguments(142, if i % 2 == 0 { 1 } else { 5 }, ms(i + 20))
                .unwrap();
            assert!(m.slots[0].points.len() <= 1024);
        }
        fn monotonic(points: &[[u64; 2]]) {
            for pair in points.windows(2) {
                assert!(pair[1][0] >= pair[0][0]);
                assert!(pair[1][1] > pair[0][1]);
            }
        }
        let s = &m.slots[0];
        assert!(s.stride > 1);
        assert_eq!(s.points[0], [20, 3]);
        assert_eq!(s.points.last(), Some(&[10019, 30000]));
        monotonic(&s.points);

        m.arguments(142, 1, ms(0)).unwrap();
        m.bind(142, 0);
        let codes = m.finish(&[call("streamed", "run")]).unwrap();
        assert_eq!(codes.len(), 1);
        let code = &codes[0];
        assert_eq!(code.progress.len(), 32);
        assert_eq!(code.first_ms, 20);
        assert_eq!(code.last_ms, 10019);
        assert_eq!(code.progress[0], [20, 3]);
        assert_eq!(code.progress[31], [10019, 30001]);
        monotonic(&code.progress);
        let points = &m.slots[0].points;
        for (i, point) in code.progress.iter().enumerate() {
            assert_eq!(*point, points[i * (points.len() - 1) / 31]);
        }
    }

    #[test]
    fn attempt_reset_drops_argument_slots_and_preserves_step_clock() {
        let mut m = AttemptMetrics::default();
        let step_elapsed = ms(5000);
        for i in 0..3000 {
            m.arguments(100, 9, ms(i + 10)).unwrap();
        }
        m.bind(100, 1);
        m.reset();
        assert_eq!(m.used, 0);
        assert_eq!(m.slots[0].points.capacity(), 0);

        // The Step clock is external to AttemptMetrics; reset must not rebase
        // the elapsed times from that clock.
        m.arguments(100, 2, step_elapsed).unwrap();
        let s = &m.slots[0];
        assert_eq!(s.bytes, 2);
        assert_eq!(s.points[0][0], 5000);
        assert_eq!(s.points.len(), 1);
        assert_eq!(s.arrivals, 1);
        assert_eq!(s.stride, 1);
        assert_eq!(s.call_index, None);
    }

    #[test]
    fn sparse_indices_final_only_fallback_and_run_filtering() {
        let mut m = AttemptMetrics::default();
        m.arguments(200, 2, ms(10)).unwrap();
        m.arguments(200, 3, ms(20)).unwrap();
        m.final_arguments(200, 5, ms(80)).unwrap();
        m.bind(200, 1);
        m.final_arguments(150, 8, ms(30)).unwrap();
        m.bind(150, 0);
        m.final_arguments(201, 9, ms(40)).unwrap();
        m.bind(201, 2);
        let calls = [
            call("final", "run"),
            call("streamed", "run"),
            call("other", "search"),
        ];
        let codes = m.finish(&calls).unwrap();
        assert_eq!(codes.len(), 2);
        assert_eq!(codes[0].tool_call_id, "final");
        assert_eq!(codes[0].first_ms, 30);
        assert_eq!(codes[0].last_ms, 30);
        assert_eq!(codes[0].progress, [[30, 8]]);
        assert_eq!(codes[1].tool_call_id, "streamed");
        assert_eq!(codes[1].first_ms, 10);
        assert_eq!(codes[1].last_ms, 20);
        assert_eq!(codes[1].progress, [[10, 2], [20, 5]]);
    }

    #[test]
    fn fixed_slots_cover_all_accepted_chat_indices_and_ignore_excess_safely() {
        let mut m = AttemptMetrics::default();
        for i in 0..66 {
            m.arguments(i + 100, 1, ms(i as u64)).unwrap();
        }
        assert_eq!(m.used, 65);
        assert_eq!(m.slots[64].index, 164);
        m.arguments(100, 1, ms(100)).unwrap();
        assert_eq!(m.slots[0].bytes, 2);
        m.bind(165, 0);
        m.bind(100, 0);
        assert_eq!(
            m.finish(&[call("first", "run")]).unwrap()[0].progress,
            [[0, 1], [100, 2]]
        );
    }

    #[test]
    fn progress_storage_is_lazy_and_failed_growth_preserves_samples() {
        let mut m = AttemptMetrics::default();
        m.received(10, ms(0));
        m.content(10, ms(0));
        m.arguments(12, 0, ms(0)).unwrap();
        assert_eq!(m.used, 0);
        m.bind(13, 0);
        assert_eq!(m.used, 1);
        assert!(m.slots.iter().all(|s| s.points.capacity() == 0));

        for i in 0..4 {
            m.arguments(12, 3, ms(i)).unwrap();
        }
        let slot = &mut m.slots[1];
        // Substitute a real TryReserveError (capacity overflow) for allocator
        // exhaustion at the next growth. No global allocator manipulation.
        assert_eq!(slot.points.capacity(), 4);
        assert!(
            slot.append(4, 17, |v, additional| {
                assert_eq!(additional, 4);
                v.try_reserve_exact(usize::MAX)
            })
            .is_err()
        );
        assert_eq!(slot.points, [[0, 3], [1, 6], [2, 9], [3, 12]]);
        assert_eq!(slot.bytes, 12);
        assert_eq!(slot.arrivals, 4);
        assert_eq!(slot.stride, 1);
        // The next successful append must start from the preserved total.
        m.arguments(12, 5, ms(4)).unwrap();
        assert_eq!(m.slots[1].points.last(), Some(&[4, 17]));
        m.clear_arguments();
        assert_eq!(m.used, 0);
        assert!(m.slots.iter().all(|s| s.points.capacity() == 0));
        assert_eq!(m.bytes, 10);
        assert_eq!(m.content_bytes, 10);
    }

    #[test]
    fn byte_gaps_exclude_first_wait_and_reset_between_attempts() {
        let mut m = AttemptMetrics::default();
        assert_eq!(m.max_gap_ms, None);
        m.received(0, ms(100));
        assert_eq!(m.first_byte_ms, None);
        m.received(1, ms(10000));
        assert_eq!(m.first_byte_ms, Some(10000));
        assert_eq!(m.max_gap_ms, None);
        m.received(2, ms(10015));
        m.received(3, ms(10015));
        m.received(4, ms(10030));
        assert_eq!(m.max_gap_ms, Some(15));
        m.received(5, ms(10100));
        assert_eq!(m.max_gap_ms, Some(70));
        assert_eq!(m.last_byte_ms, Some(10100));
        assert_eq!(m.bytes, 15);

        m.reset();
        assert_eq!(m.max_gap_ms, None);
        assert_eq!(m.last_byte_ms, None);
        assert_eq!(m.first_byte_ms, None);
        assert_eq!(m.bytes, 0);
        m.received(2, ms(50000));
        m.received(1, ms(50000));
        assert_eq!(m.max_gap_ms, Some(0));
        assert_eq!(m.first_byte_ms, Some(50000));
        assert_eq!(m.bytes, 3);
    }

    #[test]
    fn content_gaps_and_counts_are_independent_and_reset_between_attempts() {
        let mut m = AttemptMetrics::default();
        m.received(10, ms(100));
        m.content(0, ms(150));
        assert_eq!(m.first_content_ms, None);
        m.content(2, ms(200));
        assert_eq!(m.first_content_ms, Some(200));
        assert_eq!(m.max_content_gap_ms, None);
        m.received(20, ms(250));
        m.content(3, ms(260));
        m.content(4, ms(260));
        m.content(5, ms(250)); // saturating gap subtraction
        assert_eq!(m.max_content_gap_ms, Some(60));
        assert_eq!(m.last_content_ms, Some(250));
        assert_eq!(m.content_bytes, 14);
        assert_eq!(m.bytes, 30);
        assert_eq!(m.max_gap_ms, Some(150));

        m.reset();
        assert_eq!(m.content_bytes, 0);
        assert_eq!(m.first_content_ms, None);
        assert_eq!(m.last_content_ms, None);
        assert_eq!(m.max_content_gap_ms, None);
        m.content(1, ms(1000));
        assert_eq!(m.first_content_ms, Some(1000));
        assert_eq!(m.max_content_gap_ms, None);
        assert_eq!(m.first_byte_ms, None);
    }

    #[test]
    fn finish_includes_rerun_and_ignores_unbound_or_unsampled_slots() {
        let mut m = AttemptMetrics::default();
        m.arguments(11, 5, ms(10)).unwrap();
        m.bind(12, 0);
        m.final_arguments(13, 0, ms(30)).unwrap();
        m.bind(13, 1);
        m.final_arguments(14, 1, ms(40)).unwrap();
        m.bind(14, 99);
        let codes = m
            .finish(&[call("empty", "run"), call("rerun", "rerun")])
            .unwrap();
        assert_eq!(codes.len(), 1);
        m.reset();
        assert_eq!(codes[0].tool_call_id, "rerun");
        assert_eq!(codes[0].progress, [[30, 0]]);
    }
}
