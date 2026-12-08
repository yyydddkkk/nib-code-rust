# m8 background lifecycle handoff

Implementation checkpoint only, not acceptance. Base: Rust `f17d1da`, Zig `87d4578afce2723267de4599b8df178185e200c8`. Source contracts: `docs/adr/0014-session-background-jobs.md`, `docs/session-log.md`, `src/session/{delivery,inbox,events}.zig`, `src/session/log/{schema,replay}.zig`, `src/tools/{background,stop}.zig`, and the reference background test assertions. No reference, ledger, dependency or production CLI changes.

## Delivered

- `src/background.rs`: independent, synchronous state and record types. Separate a/b/r high-water counters; queued/running/terminal states distinct from started/finished/lost record states; admission and occupancy limits, terminal settlement once, explicit detached-bash distinction, normal Turn blocking set, teardown cancellation and reason-required idempotent stop. No actual jobs execute. Limits are mock-policy defaults, not resolved config. There is no worker, thread, model delegation, shell, network, host binding or scheduler.
- FIFO completion queue (finish order); bounded UTF-8 message text with preserved outcome metadata; insert/fold/wait delivery receipts; one-time claim by scope, nested wait receipt transfer and aborted-wait cleanup. `commit` prepares a batch and leaves queue, claims and accounting untouched if the supplied persistence callback fails. The callback must append a complete record or fail without committing it. A successful insert adds carryover without a Step; a successful Step bills previous carryover + own Run bytes; a new fold adds next-Step carryover, waits add no extra charge. Tool bytes are not altered. These are local log/diagnostic types, not provider wire messages.
- `src/background/recovery.rs`: projection over the Session reader's committed JSON records. Independent start/terminal events, calls IDs, bash ID records, task_ids and agent_session mappings; old same-ID invocations settle in start order; legacy tagged messages repair absent terminal records without duplicating delivery. Structured deliveries take precedence, including an empty array. Replay carryover skips compaction/inherited fork history and diagnostic records, reconstructs unbilled inserted/folded bytes, excludes waits. Torn JSONL tail is not committed; a repair marker can clear damage. Resume produces lost messages (never restarts anything) and new high-water IDs, not active jobs. Projection does not replace Session history validation, locking or repair writer.
- Bound: at most 4096 retained mock identities (including recovered lost identities) and a combined configured completion-body cap of 128 MiB; no terminal eviction or runtime reuse. Replay bounds pending starts and mappings by count; caller owns record/input size bounds; the fixture binary caps input at 1 MiB. Opaque completion/execution payloads decode as JSON, not execution instructions. Test data are synthetic, not sanitized production artifacts.
- `src/lib.rs`: one-line module export, the only shared registration change. `examples/background_fixture.rs`: separate test-only executable, fixed synthetic lifecycle and JSONL projection, no user-facing command. `tests/parity/test_background.py` uses this worktree's fixture binary, not a production `nib ask` path.

## Evidence and outstanding cross-slice gaps

| Reference assertions | Independent evidence | Deferred |
| --- | --- | --- |
| `test_background_agent.py`, `test_background_bash.py`: returns/data errors, completion order, ninth-job rejection, detached survival, nonblank/unknown/repeated stop, output budget | Rust transitions, caps, FIFO, cancellation and UTF-8 tests; Python lifecycle/stop | No join/process tree, real timeouts, elapsed/exit-code envelopes, artifact redaction, foreground shared occupancy, task concurrency across Runs, process cleanup, live progress or real dispatch |
| Same suites: failed/canceled receiving requests, max-Step carryover, resume one-time billing, lost process and high-water IDs | Rust recovery/commit tests; Python insert/fold/failed-Step and resume fixture assertions, including UTF-8 byte size | Actual provider requests, waiting without new requests, cap behavior, Session output/Turn timing, `/js`, TUI notifications, signals and subprocess exit |
| `test_background_run.py`: insert/fold/wait, nested waits, persisted fold, completed resume, truncation, cancellation | Rust scope receipt tests, bounded output, rollback, recovery tests; Python torn/committed structured delivery and wait byte fixtures | Automatic threshold, grace, suspended Run, wait API status/timeout/billing, Run metadata creation, real bash supersession, Run source/replay, independent file changes and output formatting |
| `test_agent_reuse.py`, `test_agent_fork.py`: mapping/history and high-water restore | Same-ID legacy start pairing, mapping preservation and fork header billing exclusion | No runtime same-ID reentry/occupancy, child log locks, fork context and file/version snapshots, child inheritance, child processes or model calls |
| `test_agent.py`, `test_limits.py`, `test_interjections.py`, undo, provider login | Mock caps, stop and completion records only | Actual child/parent configuration snapshots and credentials, foreground paths, FIFO user interjections (not in the background-only queue), cancellation, UI and file/undo ownership all remain dependencies |
| Cases due from provider-streaming: `test_tools_llm_retries_after_partial_reply`, `test_child_inherits_timeout_without_rereading_config`, `openai.json-object` | None; not migrated | Require LLM/provider integration; no assertion weakened or case evidence claimed |

The original reference E2E tests are not replaced with a passing mock of model execution. The tests in this branch cover only the independently implemented contracts, not full reference parity.

## Integration boundary

The current `src/session/log.rs` uses `serde_json::Value` and owns the log; the independent record structs serialize to compatible fields without changing that reader. The Session owner would need to decide where to project committed records, append independent lifecycle records, append repairs/lost results, preserve local source metadata, and attach deliveries to the same commit as carried messages. The mock persistence callback is not a durable log implementation; partial writes/repair behavior belong to the existing log writer. The `Batch` includes fold suffix and messages for inspection, not a complete `Record`; `from`, `context_tokens`, `at`, Step metadata and Run own output belong to Session. The Session record writer must not treat a failed callback that already committed a line as an ordinary uncommitted failure. No live Session or Run adapter added. Full TUI, stats, replay and process ownership integration remain outside this slice. No autonomous execution interface proposed here.

## Validation

Performed in the assigned checkout, with offline Cargo, separate target directory, temporary HOME/NIB_HOME/CODEX_HOME and synthetic fixtures (existing loop tests use their own temporary homes and local HTTP mocks).

- `cargo fmt --check`: passed.
- `cargo clippy --locked --all-targets -- -D warnings`: passed after correcting two test-only cloned-slice lint failures.
- `cargo test --locked`: 94 passed (18 library, 73 binary, 3 integration; 8 new background Rust tests).
- `cargo build --locked`: passed.
- `cargo build --locked --example background_fixture`: passed.
- `NIB_TEST_BIN=<m8>/target/debug/nib python3 tests/test_loop.py`: 3 passed.
- `NIB_BACKGROUND_TEST_BIN=<m8>/target/debug/examples/background_fixture python3 tests/parity/test_background.py`: 4 passed.
- `python3 scripts/migrate.py check`: stopped before gates, because plan's relative `../nib-code` resolves to missing `/Users/derekyang/mycode/nib-code-rust-wave2/nib-code` in this worktree. The pinned source was read separately at the specified absolute reference path. No runner, plan or path workaround outside the worktree was made. Integrated baseline already documents pending `transport.cancel-dns-connect` evidence; it was not re-evaluated here.

No acceptance, merge, performance or full parity claim. Maintainer review remains required.
