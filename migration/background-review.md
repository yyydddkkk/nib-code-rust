# Background slice review

Reference: nib 0.34.0, `87d4578afce2723267de4599b8df178185e200c8`.
Scope: owned safe job lifecycle, creation/settlement, delivery and durable
recovery, bounded tool-free LLM and child reasoning requests, deterministic
mock job evidence. No real model endpoint or credentials are used in tests.

## Scope and safety

The maintainer previously approved the safety-first platform difference,
requested ordinary development operations remain usable with dangerous
operations constrained, and instructed that this stage be completed and
pushed directly without another per-slice review interruption. The current
background implementation retains that boundary: actual owned approved
local commands and bounded tool-free child reasoning, rather than
unrestricted or recursive child host-action workflows.

The case ledger marks safety-restricted groups explicitly. That disposition
does **not** assert that the reference's autonomous child host mutations,
shared child undo effects, automatic whole-JS-Run background transition,
arbitrary detached shell, or automatic background Run recorder flush passed
their original assertions. Deterministic owned mock Run fixtures cover the
lifecycle/threshold/capacity contracts; actual production explicit jobs and
tool-free requests are verified independently. Native TUI interjection
presentation and further replay integration retain their downstream cases.

## Evidence

| Contract | Evidence |
| --- | --- |
| Owned lifecycle | Actual `Jobs` worker ownership, bounded per-kind admission, queued work and cancellation before dispatch. Deterministic mock tests prove join, exactly-once results and no false completion on cancellation; eight mock Run slots and pinned single-pending-tool grace calculation. |
| Native safe local background | Actual configured workspace process mode starts approved isolated local commands in owned workers, wait/stop returns actual settlement, idempotent wait/stop; a synthetic out-of-workspace read cannot disclose the fixture. No detached/unrestricted shell. |
| FIFO and receipts | Actual user/tool delivery in a Session; folded own output retained separately in run_results, new UTF-8 completion bytes carry to the next Step and wait receipts do not rebill. Library commit failure retains inbox/carryover; mixed user/terminal FIFO and background-only flush preserve user text. |
| Waiting and Step limit | Actual final response received while owned local job pending is withheld, emits Waiting., settles result and requests verification. Configured Step limit settles pending work and commits result without another model request. |
| Durable recovery | Actual validated Session record reader uses Recovery; lost unfinished task messages, completed-but-undelivered results and legacy missing-terminal repair. Actual high-water/parent mapping, source tags, FIFO same-ID reuse, byte carry, and once-only resume verified; no tasks are relaunched. |
| Source and snapshots | Local user source/background/interjection metadata retained on log and history replacement; removed from Chat wire, other protocols build wire explicitly. Compaction pins a real ordinary user rather than background/undo source. Data-only fork owns parent context plus unpaired-call placeholders. |
| LLM | Actual tool-free Chat and Codex loopback request, only fixed query system and supplied prompt/input, cache route suffix, JSON-object/strict named schema format, invalid JSON retry, actual completed-attempt billing, bounded admission/input/concurrency, partial stream retry without exposing or billing discarded text. |
| Child model configuration | Actual tool-free independent child using same parent-resolved endpoint, model/key/effort/timeout; synthetic config and stored-key changes after resolution do not affect the child. Child usage counted once, actual child log and parent mapping, selected model/effort override, independent Codex WebSocket fork connection. |
| Tool-free child lifecycle | Actual foreground and background child result and safe result schema; child host-call reply actually denied without file effects, queued/running concurrency, actual cancellation of local mock child stream with failed result; root configured hook once and no child host hooks. |
| Data-only fork/reuse | Actual child prefix including unpaired tool placeholder and inherited cache route. Stable task ID and child log for same Session reuse/follow-up and after resume; foreign Session reuse refused. No child tools dispatched. |
| Redaction and bounds | Terminal completion body masked before UTF-8 clipping, bounded agent result payload, creation-order active identities; background result output/capacity bound and actual start/terminal event metadata. |
| Recorder compatibility | Actual concurrent isolated mock Recorder buffers transfer complete rows without interleaving; actual normal Run recording captures explicit background IDs/waits and tool-free results, replay uses recorded capability names/data instead of making requests. Automatic production background Run sidecar is not claimed. |

## Remaining obligations

- Safety-restricted original child host mutation/undo/after-edit assertions,
  arbitrary detached shell, and automatic whole-Run backgrounding are not
  counted as equivalent behavior. The implementation exposes explicit
  owned safe jobs and tool-free children instead.
- Native TUI mixed interjection/draft/working-progress rendering and
  side-request interaction are separately mapped to tui.
- Full host replay/image and Session-wide recording restoration, native
  macOS/Windows exclusions or supporting implementations, CLI/release
  behavior and matched performance remain downstream.
- Direct push of the completed stage is authorized. It is not a release or
  authorization to replace any existing installation.

## Validation and status

`python3 scripts/migrate.py check` passed the cumulative Linux gate:
format, Clippy with warnings denied, 236 Rust test executions (including the
separate native pending-connect cancellation check), debug/example builds,
and 342 Python test executions, including 33 background tests. The summary
provider fixtures retain their exact conversation-budget assertions with a
larger synthetic context window to accommodate the expanded tool guidance.
The 36 due background case groups have explicit evidence or restrictions.

The safe implementation is delivered and checked, but the formal background
slice remains pending in the migration ledger: the production automatic
whole-Run transition/recording assertions in particular are not equivalent
and the safety-restricted child host assertions are not reproduced. Do not
interpret a successful local gate as full reference parity.

## Parallel follow-up (macOS)

Three independent worktrees at `edbdbfc` were used for focused implementation
and regression checks, followed by serial integration into the main checkout:

- `src/background/jobs.rs`: preserve the complete diagnostic when waiting for
  a recovered lost task whose text has no result separator. The receipt still
  identifies the lost task and does not rebill its output. Three focused tests
  passed in the worktree.
- `src/background/recovery.rs`: restore durable terminal results in completion
  order before synthetic lost results, which stay in creation order. Keep the
  underlying generation order for legacy and reused-ID receipts. Fourteen
  background library tests passed in the worktree.
- `src/sandbox/file_host.rs` and `tests/parity/test_background.py`: return
  the cancellation notice only for an actual stop, not a repeated stop; retain
  the existing durable `task_stop` shape. The real mock-child cancellation
  black-box test passed in the worktree.

The integration owner also corrected the deprecated atomic method for the local
Rust toolchain and canonicalized three test path expectations and the prompt
footprint fixture root for macOS's `/var` alias. These changes do not advance
the acceptance ledger or change the previously recorded background scope
restrictions.

The final integrated macOS arm64 run of `python3 scripts/migrate.py check`
exited successfully: format and strict Clippy, 235 Rust tests passed (two
ignored), debug and example builds, and 342 Python cases (316 passed, 26
platform-specific skips). The background gate ran 33 cases (26 passed, seven
skipped). The runner reported `Local checks passed for background; not yet
accepted.` This is local evidence, not a repeat of the earlier native Linux
gate or a claim of complete parity.

## Prepared parallel work after the review boundary

Read-only investigations identified independent packages for later slices.
Use fresh worktrees from the reviewed main commit, not the old preparation
branches. Keep the shared Session/provider integration and acceptance serial.

| Slice | Isolated package | Main integration dependency |
| --- | --- | --- |
| extensions | Config parser/editor compatibility for `[mcp]` switches and nested definitions; preserve strict validation, comments and CRLF. | Config resolution and explicit settings UI. |
| extensions | Explicit local plugin install/uninstall, bounded regular files and immutable frozen catalog references. | CLI dispatch and shared config switches. |
| replay-images | Offline replay timer validation, microtask ordering, result escaping and recorded failure fixtures in `src/replay/` and its parity gate. | Session-wide committed-record deduplication and recovery. |
| replay-images | Explicit user-selected image compatibility and Codex WebSocket history tests. | Provider/Session wire placement and image record handoff. |
| tui | Escape cancellation restores queued input before the draft, with exact separators and no automatic resend; editor and PTY tests. | Session event wiring. |
| tui | Background status and own-Run output display from durable records; history/model projection tests. | Shared live event adapter. |

This table records the original preparation scope. Waves 10–15 integrated
these packages, including cross-Step aliases within an open Session, not
restoration of the digest index on reopen. Integration is not acceptance.
External MCP or plugin execution, implicit image acquisition and unrestricted
host replay are not included in these packages.
