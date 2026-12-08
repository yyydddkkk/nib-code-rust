# Run runtime handoff

Baseline: nib 0.34.0, `87d4578afce2723267de4599b8df178185e200c8`.
This module is an independent runtime slice, not an accepted migration gate.

## Ownership and interfaces

- `sandbox::run(code, Arc<AtomicBool>) -> RunRecord` creates a fresh
  rquickjs Runtime and Context. It runs async global eval, drains pending
  JS jobs before reading the completion and after conversion callbacks,
  and releases JS values, context and runtime before returning. The
  caller owns the cancellation token and the returned Rust record. A
  pending promise with no runnable jobs fails rather than hanging.
- The current one-second wall-time timeout, 32 MiB engine memory,
  256 KiB stack and 64 KiB source limits remain conservative prototype
  defaults. The reference uses 5 minutes of JS time (excluding tool
  waits), 64 MiB memory and 1 MiB stack. Resolve production limits with
  configuration and scheduler integration rather than silently increasing
  the defaults. Interrupt checks cover conversion callbacks and JS job
  execution. The engine allocator limit is not a process RSS limit.
- `RunRecord` owns terminal state, accepted source (a bounded prefix for
  rejected oversized source, with original byte count), completion/error,
  bounded full console capture (16 MiB, explicit truncation and total
  UTF-8 byte count), console entry head/tail metadata (64 entries,
  64 KiB per retained entry), mock call metadata and elapsed time.
  `RunRecord::preview()` produces the current 32 KiB presentation envelope;
  it retains short entries, labels clipped entries and reports omitted
  original bytes, preserving genuine tails. The display limit is not used
  on JS values returned by capabilities. Standalone `js --record <code>`
  emits the in-memory record as diagnostic JSON, not Zig recording JSONL.
  This opt-in command writes only stdout, and is intended for isolated
  pure scripts. The record can include user-supplied source and output.
- The default `NoCapabilities` installs an empty, frozen tools object.
  The private `Capabilities` trait has an explicit name list and a
  synchronous owned JSON-result/error interface for bounded pure
  computations. Unit tests supply echo/fail mocks. No filesystem,
  process, network, credential, module loader, or benchmark bridge is
  exposed. QuickJS is not a production OS security boundary.
- The Session call site shares its existing cancellation token with each
  foreground Run and uses the preview for the existing tool envelope.
  It still owns Step boundaries. Legacy Run effort arguments are inert.
  No Session persistence or job APIs are introduced.

## Integration work required

- **Files:** resolve and validate scope/cwd before evaluation; supply
  reviewed, explicitly permitted named capabilities at the Run boundary.
  Keep owned complete JSON data (including read pagination metadata)
  through delivery and do not route it through the preview. Associate
  file changes/read coverage/images with the Run scope and transfer
  ownership only after settlement. Do not add host access to this module.
- **Platform/process and background:** the synchronous pure mock interface
  is not suitable for blocking work. Integrate a separate owned scheduler
  with typed call creation indices, admission, cancellation, queue and
  delivery states, bounded concurrency (reference 8), and explicit
  completion events. Worker-owned result bytes transfer to the evaluator;
  pending JS resolver references must be released before the context.
  On cancellation or error, request cancellation and join workers before
  dropping their owned scope. Model background identity, stop/wait,
  timing and completion separately from JS Promise fulfillment. Configure
  JS-time budget excluding host waits. Apply OS/user-control policy outside
  the evaluator; do not interpret engine limits as sandbox policy.
- **Session log/replay:** wire RunRecord into Step/Run identity, shared
  output text, rerun source references, optional artifacts and durable
  record persistence. The current model envelope remains prototype JSON
  for existing loop compatibility; the reference shares one formatted
  text between run_end, log and provider request. Implement reference
  record format, full-result hashes/deduplication, 1 MiB UTF-8 recorded
  result bounds, creation/end markers, replay and nonfatal recording
  failures when real owned call delivery and persistence are available.
  The in-memory call tally only records successfully delivered mock
  results/error text and capped metadata (256 entries); no claim of
  durable or replay-compatible recording is made.
- **Presentation:** use the resolved Run output budget (plus Step
  countdown outside that budget). Add credential masking before
  capture, source excerpts/caret, full-output artifact retention,
  structured stop and completion summaries, and exact reference
  formatter boundaries. Current renderer intentionally retains the
  prototype envelope and reserves conservative marker space; very
  small internal budgets may collapse entries. Stack text includes
  `<run>` locations but not source excerpts. Do not persist or publish
  raw diagnostic records as a substitute for redacted Session logs.

## Case evidence and exclusions

- `src/sandbox/tests.rs`: reference pure eval, no host, top-level await,
  completion/error conversion, pending jobs on rejection, conversion
  callbacks, memory and timeout, cancellation, full data vs preview,
  tool byte tally, console entry and head/tail capture. Mock calls
  settle immediately; this does not demonstrate scheduler concurrency.
- `tests/parity/test_sandbox_run.py`: CLI-level pure runtime and
  local Chat Completions Run/Step integration. The five-Run legacy
  effort fixture follows `tests/mock_llm_tool.py`; corresponding
  proposed evidence for `effort.legacy-run` is
  `test_legacy_run_comment_and_model_preview` (Chat only).
  Codex and legacy resume remain integration work.
- `tests/test_bench_scheduler.py` retains all three pinned
  `BenchmarkStatistics` tests and raw synthetic fixtures;
  `scripts/bench_scheduler.py` ports the offline aggregator only.
  Gate runs those tests too. Native scheduler traces, timings,
  calibration and benchmark/measurement integration are deferred;
  no real scheduler performance claims.
- Every `tests/test_sandbox.py` pinned case requires OS/files/process
  access: project/outside writes, bash cwd, sibling worktree Run cwd,
  invalid Run cwd, temp/device/cache/root allowances, executable
  directories, symlinks, edit/write denial, config/env default/off,
  background bash and child inheritance. They are not counted as
  passing; downstream platform-process, files, config-auth and
  background owners should retain the original assertions.
- Other reference tests not covered: admission and queue cancellation
  with outstanding workers, creation/stopped facts, native timing,
  virtual replay, recording OOM/injection and durable JSONL format;
  redaction and bounded source diagnostic excerpts, artifact saves,
  Run job transfer/image OOM and exact Session output formatting.
  Keep those cases in the integration inventory. Do not accept the
  complete sandbox-run slice on this branch alone.
