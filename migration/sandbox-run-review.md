# Sandbox Run slice review

Reference: nib 0.34.0, `87d4578afce2723267de4599b8df178185e200c8`.
Scope: pure Run lifecycle, explicit isolated mock capabilities, settlement,
resource limits, output, source/rerun and recording. This review does not
claim that production host filesystem/process/background tools are installed.

## Evidence

| Contract | Rust implementation and passing-test evidence |
| --- | --- |
| Fresh Runtime/Context, async evaluation, JSON completion, conversion callbacks, errors, interrupt and heap limit | `src/sandbox.rs`, `src/sandbox/tests.rs`: fresh runtime, no host, promise and error handling, limits/conversion interruption, cancellation/recovery. |
| 8 concurrent slots, owned worker data, queued cancellation, creation versus settlement, bounded stopped facts | `src/sandbox/scheduler.rs`; mock scheduler tests check peak 2..8, all 24 values, actual out-of-order settlement, queued and active cancellation, join before scope release, 600-call bounded stopped list. |
| Admission and call accounting | Admission-denial fixture never dispatches a worker and bills only returned UTF-8 error bytes; mock call summary uses dispatched calls, not source text. Creation-ordered 200-entry observations, full byte totals, omissions and actual failure count. |
| Timer contract | Independent timers validate the pinned integer domain; JS budget excludes waits and accumulates across waits; workers and timers progress independently; rejection/cancellation discard long timers, normal completion drains unawaited timers, deadline ordering and zero-sleep fairness are tested. |
| Preview and full data separation | Existing output/capture tests retained; canonical numbered entries now reserve the pinned worst-case marker size. 16/32 KiB Chat and Codex model/log/event text equality, near-limit payload, countdown outside budget, replay match and masked output files tested. |
| Source diagnostics | Actual QuickJS stack locations, UTF-8 parser excerpts, redaction before clipping, source caret and invalid locations. Old native pure recording policies retain previous diagnostic/rendering behavior. |
| Source/rerun | Actual same-Session rows before/after execution, failed source markers, ordered exact edits including overlapping matches, invalid/foreign/uncommitted source rejection, resolved cwd validation and reuse, executed-source metadata not sent to provider. Chat resume and offline replay tests, Codex custom/function wire tests. |
| Legacy effort | Chat/Codex five real Runs and six unchanged-effort Steps; legacy argument and first-line comment have no scheduling effect. Both Codex tool forms advertise typed rerun. |
| Canonical Recorder | `src/sandbox/record.rs` used on actual mock settlement; sequence distinct from creation index, full SHA-256, 1 MiB UTF-8 prefix, success aliases, error bytes, incomplete footer. Disabled mode skips capture work. Bounded write/encoding failure rolls back the current row and leaves the JS value unchanged. |
| Recorder microbenchmark | `examples/bench_record.rs` uses the same capture code, measures actual global allocator operations, time, serialized bytes and buffer hash. Smoke covers all 16 pinned size/enable/duplicate/cold configurations and checks disabled zero allocation/capture and deterministic hashes. |
| Scheduler trace artifact | `examples/bench_scheduler.rs` uses actual mock worker execution for serial/parallel/mixed/large workloads, record on/off, trace on/off. Records actual monotonic timestamps through JS receipt; producer validates stage order, 16 configs and values before emitting; raw aggregates through `scripts/bench_scheduler.py` and original three `test_bench_scheduler.py` tests. Recorded runs append/sync isolated temporary file. |
| Run result metadata | The same RunEnd tool summary and bounded text are committed with the tool message and actual Step metrics; pure calls yield a genuine empty summary. Previous native pure recording format remains readable, new records identify text policy 3. |

## Reviewed Rust-native decisions

- Production allocation, stack and evaluator-time limits now follow the pinned
  64 MiB / 1 MiB / five-minute limits. The existing 64 KiB source/replay
  input bound is retained: rejected oversize input is explicit, not silently
  truncated and executed. Short test-only limits replace the prototype's
  one-second production timeout in deterministic unit tests.
- The standard thread/channel ownership boundary is concrete, rather than
  recreating Zig's allocator/thread API. Elapsed wait time is deducted from
  the evaluator budget; this includes coordination overhead in non-wait
  evaluator time. Workers must observe cancellation. Raw data is never
  passed through the display limit.
- The optional diagnostic probe is only allocated/enabled by the benchmark;
  normal JS has no benchmark bridge. There is a small optional probe handle
  in the Rust scheduler. Matched release latency is still a final-parity
  measurement, not inferred from this implementation.
- Rust allocation reporting in the native microbenchmark counts successful
  allocation operations and requested bytes, and separately successful
  reallocations; these are actual global allocator observations, not Zig
  allocator-interface counters. Explicit bounded reservations and
  serialization failures are nonfatal to JS delivery. General process
  allocator exhaustion follows Rust's allocator semantics; no claim of
  catching arbitrary process OOM is made.
- Raw pure sidecars remain opt-in and linked to committed Steps by recording
  identity. Canonical mock recording is separate from durable host recording;
  a pure-only Session does not claim host-call evidence. Full host recording,
  restoration of committed hashes, actual virtual replay and concurrent
  background flush have explicit later cases.

## Dependency inventory

The pinned `tests/test_sandbox.py` contains fifteen OS/workspace/child
integration tests. Invalid Run cwd is validated now using real temporary
directories. The other fourteen are registered individually: one file
tool case in files, eleven platform/process cases, two background cases.
These require actual capability and platform boundaries, not fabricated
mock OS effects. The actual host-tool prompt descriptions, no-shell-search
patch, file paths/operation summary details, wait/delegation, run image
handoff and background threshold are assigned to their owning slices.
The full matched host recorder and scheduler performance workloads remain
final-parity. See `migration/cases.json` for the explicit due groups.

No real credentials, real model endpoint, existing Session store, Zig
reference modifications, installed binary replacement or publication were
used.

## Validation and acceptance

Maintainer's previously recorded continuous acceptance authorization applies
to this reviewed slice. The official `check` and the final `accept` rerun both
completed successfully. The final cumulative gate passed 213 ordinary Rust
tests, the separately executed native Linux transport cancellation test,
3 model-loop tests, 18 migration-runner tests, 17 streaming tests, 42 protocol
tests, 15 config/auth tests, 19 context tests, 125 Session/log/statistics
tests and 15 Run/benchmark tests. It also compiled the two native examples.
The supplementary full offline replay suite passed all 18 tests. The pinned
statistics tests emitted Python 3.14 SQLite ResourceWarnings, as in the
previous slice; no test failed. The user has not authorized a release or
installation replacement.
