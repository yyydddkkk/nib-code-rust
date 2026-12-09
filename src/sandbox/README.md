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
  pure scripts. The record can include raw user-supplied source and output.
  Normal previews mask recognized credential forms before clipping;
  diagnostic `--record` remains raw.
- The default `NoCapabilities` installs an empty, frozen tools object.
  The private `Capabilities` trait has an explicit name list and a
  synchronous owned JSON-result/error interface for bounded pure
  computations. Unit tests supply echo/fail mocks. No filesystem,
  process, network, credential, module loader, or benchmark bridge is
  exposed. QuickJS is not a production OS security boundary.
- The Session call site shares its existing cancellation token with each
  foreground Run and uses the preview for the existing tool envelope.
  Session owns Step boundaries and optional pure Run persistence. Legacy
  Run effort arguments are inert. No job APIs are introduced.

## Pure Run recording and offline replay

Recordings are off by default. `NIB_RECORD=on` enables the resolved
`record_tools` setting; `NIB_RECORD=off` disables it. As in Zig, any
other explicitly set value enables recording. Resume uses the current
setting. Disabled execution does not read, write or repair sidecars.

An eligible Run has valid Run arguments and no host calls. After all
Runs in a Step finish and Session commits the main JSONL row, it appends
zero or more newline-terminated metadata rows to
`<session_id>.calls.jsonl` (mode 0600 on Unix). Assistant ordinals are
1-based across Turns, including Run-free and interrupted assistant
messages; Run indices are 0-based original tool-call array indices.
Interrupted/incomplete Steps are not recorded; a later model failure
does not discard an already committed Step. Each footer includes the
start epoch, elapsed milliseconds, end state, budget, incomplete flag,
and Rust-only `meta.rust_pure` with a recording ID and exact captured
console bytes/count, source byte count, error or completion value.
The main-log `run_results[].rust_recording_id` links the footer to its
committed Step. This additive schema is not a Zig writer-parity claim.

The main log remains authoritative. A crash after main commit but before
sidecar sync can lose recording evidence, never invent a match. When
first appending on enabled resume, the recorder removes an ahead-of-main
suffix and an unterminated tail. Malformed complete rows and interleaved
legacy orphan/committed rows disable recording rather than rewriting
them. A native footer without its matching main-log ID is undetermined,
even when a disabled resume has since reused its locator. Size and I/O
failures disable recording nonfatally for that open Session. Both Step
buffer and sidecar have a 64 MiB byte limit (the reader limit).

`nib replay <id> --run 1:0 --json` or `--all --json` reads existing
logs independently of the recording setting and without provider
initialization. Native pure records use the same bounded sandbox,
empty frozen tools object and preview renderer as Session. Strict replay
compares the exact captured data, terminal state and model JSON envelope
(including explicit Step countdown). Report output uses the normal
Run display, with the existing replay masking policy. Replacement scripts
do not claim a match. Legacy Zig-shaped replay fixtures still use the
existing virtual recorded-call reader; no actual tool dispatch is added.

Remaining differences:
- Original time/random samples are not recorded. Replay freezes Date APIs
  at the saved start epoch and substitutes deterministic Math.random;
  accesses are flagged and outputs can diverge. Introspection of these
  substituted APIs, resource timing and cancellation positions may differ.
- Preview truncation alone need not lose evidence: if the full capture is
  retained, replay compares both exact data and the bounded preview.
  Source rejection, capture loss, timeout or cancellation mark a native
  record incomplete; an unfinished footer is not a recording. Session saves
  a masked, content-addressed output (up to 16 MiB) for truncated previews
  or console output beyond 64 KiB, including when raw recording is off.
  A reference is included within the preview budget and persisted with its
  Run result. Saving failure is nonfatal and no reference is published.
  Replay compares the recorded preview and raw result without reading or
  recreating the artifact; replacement scripts do not reference old output.
- The sidecar contains raw captured JS data, not encrypted or redacted.
  It is opt-in and never sent to the provider or read into resume context.
  New native footers use output policy 2: console entries, completions and
  errors are masked before presentation clipping using the pinned credential
  families and token boundaries. Old native policy 0 recordings retain the
  historical private comparison; replay reports masked output. This is
  accidental-disclosure protection, not a security boundary. Source, raw
  values and old logs remain untouched. Exact Zig diagnostic/source excerpt
  and formatted output parity remain incomplete.
- No durable host-call rows, call hashes, deduplication, settlement order,
  background/child recording, rerun sources or image integration are
  implemented here. These need downstream owned interfaces and tests.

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
- **Session log/replay:** the bounded pure record path is described above.
  The current model envelope remains prototype JSON for existing loop
  compatibility; the reference shares one formatted text between run_end,
  log and provider request. Implement reference call record format,
  full-result hashes/deduplication, 1 MiB UTF-8 recorded call-result
  bounds, source references, artifacts, creation/delivery accounting
  and replay once real owned call delivery is available. The in-memory
  call tally only records delivered mock results/error text and capped
  metadata (256 entries); no durable call recording is claimed.
- **Presentation:** the resolved Run output budget (plus Step
  countdown outside that budget), pre-clipping credential masking and
  bounded full-output artifacts are integrated. Remaining work includes
  source excerpts/caret, structured stop and completion summaries, and exact
  reference formatter boundaries. Current renderer intentionally retains the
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
  legacy host-call replay, recording OOM/injection and full Zig JSONL format;
  redaction and bounded source diagnostic excerpts, artifact saves,
  Run job transfer/image OOM and exact Session output formatting.
  Keep those cases in the integration inventory. Do not accept the
  complete sandbox-run slice on this branch alone.
