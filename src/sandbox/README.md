# Run runtime handoff

Baseline: nib 0.34.0, `87d4578afce2723267de4599b8df178185e200c8`.
The migration ledger, not this handoff, records acceptance.

## Ownership and runtime

- Each `sandbox::run` creates a fresh rquickjs Runtime and Context. The
  caller owns the cancellation token and the returned Rust record. Values,
  resolver functions, context and runtime are released before returning.
  Pending promises with no runnable jobs or outstanding calls fail rather
  than hanging. Top-level rejection and conversion callbacks drain already
  created mock work and its continuations.
- Production limits: 64 MiB QuickJS allocation, 1 MiB stack, five minutes of
  accumulated evaluator time excluding waits for tool results. The existing
  64 KiB source bound is retained for the Rust replay/log contract. The
  engine allocation limit is not a process RSS or OS security boundary.
  Short test-only Limits validate timeout, including conversion callbacks,
  without spending five minutes on an infinite loop.
- `scheduler.rs` owns an eight-slot FIFO worker admission queue, independent
  timers, and settlement on the evaluator thread. Workers receive owned
  JSON arguments and return owned serialized data. Creation and settlement
  indices are distinct. On interruption, queued work is discarded and every
  dispatched worker is joined; worker implementations must cooperatively
  observe their cancellation flag. JS resolver references are cleared before
  the context. Zero-duration timers do not starve queued or ready workers.
  Timer arguments are checked without coercion; waits do not reset the JS
  budget or take worker slots. Rejected top-level scripts discard pending
  timers while draining ordinary mock calls.
- The explicit capability interface remains private. Standalone diagnostic
  JS installs an empty frozen tools object. Session Runs now bind the
  caller's explicit workspace scope and expose read/write/edit/glob/grep
  plus the independent sleep timer. With Session image storage, view
  returns metadata and transfers up to four owned image references per
  Run (5 MiB each). A non-vision provider gets a refusal without a file read. Explicit workspace mode on Linux and macOS
  may also expose approved direct local developer commands through the
  isolated process adapter. Isolated mock tests and opt-in benchmarks
  supply their own capabilities. No unrestricted shell, ambient network,
  credential, module-loading or benchmark bridge is exposed to Session JS.
  A process-level `NIB_FETCH_ORIGIN` grant enables only same-origin GET
  in Session Runs. The scheduler propagates cancellation; every redirect
  is checked before connecting to the granted endpoint. Virtual replay
  does not install a connector or acquire authority from recorded flags.
  Separate `NIB_MCP_HTTP` and `NIB_WEB_SEARCH=on` grants enable one
  explicitly declared standalone MCP HTTP server and provider-backed
  search respectively. Native replay preserves the recorded capability
  names and consumes only recorded responses, never live transport.
  File calls use canonical path authority, per-path locks and owned results.
  User-configured hooks run separately inside the native isolation boundary.
- Call observations retain the first 200 creation indices, dispatch status,
  settlement sequence, relative timings, success/error and bytes. The total
  byte tally includes full delivered data and admitted rejections, not
  previews. The Step aggregates real observations, omissions and output
  bytes. Tool summaries count actual dispatched calls; a pure Run has an
  empty summary. Undelivered calls on interruption have bounded stopped
  facts with original creation indices.
- `RunRecord` keeps raw completion/error, source, console entries and a
  bounded full capture (16 MiB), separately from its display. Normal
  previews mask recognized credentials before clipping. Source excerpts
  mask the complete selected line before taking a bounded UTF-8 excerpt;
  syntax errors can show a caret at the parser's valid byte offset. The
  opt-in diagnostic `js --record` is raw, not a durable Session log.

## Session output and rerun

One textual payload reaches the model, main log and RunEnd event; the
standalone JS diagnostic retains its structured JSON interface. Numbered
entries retain actual head/tail bytes and report original omitted byte
counts. The resolved Run output budget excludes the Step countdown and
the failed-source locator. An empty successful output is `(no output)`;
script errors carry the continuation guidance. Full output files contain
masked bounded text, including a final newline when it fits; filenames
are content-addressed. The optional footer is inside the preview budget.
Saving failure is nonfatal and never publishes a nonexistent reference.

The main Session log commits independent source rows immediately before
and after execution, using one-based assistant Step ordinals and zero-based
Run indices. `rerun` looks up a matching completed successful or script-failed
source in the same Session; an uncommitted start row, a malformed/foreign
base, or a canceled/timeout Run is not eligible. Edits apply in order, each
requiring exactly one match including overlapping occurrences. Invalid
arguments/edits never emit RunStart or a source row. The actual patched
source and resolved cwd live in the log, not model wire metadata. Normal
optional cwd and custom first-line `// @cwd:` are validated before pure
execution; rerun revalidates the original physical path. No process-global
cwd is changed. Actual host cwd and writable-root isolation belong to the
files/platform-process owners.

## Recording and offline replay

- Recording remains opt-in (`NIB_RECORD`, configuration). The main log is
  authoritative. Native pure Run recording appends bounded sidecar footers
  after the main Step commit; matching recording IDs prevent stale or
  ahead-of-main evidence from being reused. A crash between the main
  commit and sidecar sync can lose evidence, never invent a match.
  The sidecar is private on Unix, raw and not sent to the provider.
- New pure records use output policy 3 (canonical textual preview and source
  diagnostics). Policies 0 and 2 retain old native envelope comparison and
  private replay behavior. Pure replay compares exact captured data, terminal
  state, bounded text and metadata, including whether the original pure Run
  had the file capability names. It never opens or recreates output
  artifacts. Replacement scripts do not claim a match. Date/random accesses
  are flagged; historical time/random samples and exact interruption points
  are not captured.
- `record.rs` is the canonical host call capture buffer used by the actual
  mock scheduler: settlement sequence, raw arguments, result/error,
  complete SHA-256, success aliases, a 1 MiB UTF-8 prefix bound and an
  incomplete footer. Disabled capture does not parse/hash/copy results.
  Serialization failure rolls back the partial row and disables capture.
  Session file Runs now use this actual capture path. Newly recorded host
  footers carry the committed Run identity and policy 3. Within an open
  Session, Steps reuse successful result hashes only after the main log
  commits and the sidecar syncs. An abandoned Step drops the in-memory
  index; later captures can safely write literal results again. On resume,
  the first opt-in Run restores hashes only for successful untruncated
  literals with verified SHA-256 and a complete native footer matching the
  main log's Step, Run and recording identity. Legacy and uncertain results
  are written literally. The recorder does not retain the last Run's output
  buffer between Steps.
  Offline virtual replay of native file rows uses the same bounded
  formatter, without opening original files or output artifacts. Legacy
  hash restoration and complete virtual replay edge cases remain separate.
  A read-only evaluator can fork a recorder sharing only committed aliases.
  The Session writer admits each completed group after matching its native
  identity to a committed Step and Run, including late, out-of-order groups.
- `examples/bench_record.rs` measures the actual canonical capture buffer's
  time, allocations, bytes, reallocations and hash across the pinned 16
  configurations. `examples/bench_scheduler.rs` emits actual queue, thread,
  worker, record, join, bridge and JS acknowledgement timestamps, validates
  stage order, and writes recorded bytes to an isolated temporary file.
  Both support `--smoke` for correctness checks; defaults use the larger
  pinned workloads. `scripts/bench_scheduler.py` consumes the raw trace.
  The smoke gate is not a matched Release performance comparison.

## Downstream integration

- **Files (integrated):** Run files are scoped by explicit workspace/cwd,
  share Session observations and a Turn undo store, and retain independent
  per-Run page coverage and diff tracking. The current root boundary is
  intentionally narrower than the reference's configurable OS policy.
  Current-Session content-addressed output artifacts have a separate narrow
  read-only authority; no broader state directory access is granted.
- **Platform/process (integrated on Linux):** native bubblewrap isolation
  confines approved direct commands and user-configured hooks to explicit
  roots, private temp, trusted executables and no ambient network or secrets.
  Nonzero exit/timeout and bounded merged output are actual process data;
  process completion summaries use creation indices, not source text.
  On macOS the probed sandbox-exec backend permits only read-only leaf
  utilities, not hooks, Git, compilers or interpreters. There is no fallback
  to unrestricted commands. Unsupported native platforms fail closed.
  Maintainer-approved safety differences are recorded in the platform review.
- **Background:** Session owns an actual bounded local job registry with
  cancel/join, stable identities, transactional FIFO and wait receipts.
  Approved isolated local commands and tool-free child requests may run
  in owned background jobs; no detached/unrestricted or recursive child
  host-action loop. Data-only fork/reuse and actual durable recovery are
  implemented. Automatic handoff is opt-in and read-only; timer and file
  read continuations retain the original evaluator. Runs with other host
  capabilities stay in the foreground; attempts to start such work after
  transfer are rejected.
  See the background review for exact limitations.
- **Replay/images:** tool and user image references share the request
  budget. Chat and non-OpenAI Responses hosts receive a follow-up after
  the last tool in a group. OpenAI and Codex Responses use multipart
  tool outputs, and Anthropic nests images in the tool result. Resuming
  binds references to the owning Session directory and validates bytes;
  missing images become text. Offline replay uses recorded metadata only
  and never needs the original file or stored pixels.
- **Final parity:** native platform suites and matched full Release
  scheduler/recorder/memory/latency measurements. The isolated mock shell
  and file permission cases are not marked as passing; their assertion
  owners are listed in `migration/cases.json`.

See `migration/sandbox-run-review.md` for current slice evidence.
