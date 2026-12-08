# Platform/process second-wave handoff (m7)

Implementation only; not slice acceptance. Baseline Rust checkpoint `f17d1da`, pinned Zig `87d4578afce2723267de4599b8df178185e200c8`. Reviewed the platform-process plan, CONTEXT.md, principles, ADRs 0004/0005/0023, config hook contract, session/hooks.zig, process test inventory and test_hooks.py at the pinned revision.

## Delivered

- `src/platform/process.rs`: a trusted host caller explicitly selects one fixed, harmless leaf fixture (complete, bounded wait, or test for a fixed marker in its working directory). No caller-supplied executable, shell, arguments, environment, output forwarding, or Run binding. The sole owner polls, waits with a deadline/cancel flag, stops, caches terminal outcomes, and attempts cleanup on Drop. Explicit stop/wait reports cleanup errors. Normal completion, timeout, cancellation, explicit stop and Drop tests verify actual child reaping with waitpid on the owned PID, not just a returned status.
- `Workspace`: explicit existing absolute root; canonical cwd (relative to that root or absolute), directory and component containment checks. Tests cover missing/file directories, adjacent same-prefix sibling, parent traversal, an outward symlink, an inward symlink and the actual cwd of a fixture with a marker. Platform diagnostics report only fixed error classes, not path text or OS error strings. The child inherits no environment, and all three standard streams are null.
- `src/platform/hooks.rs`: typed event/status labels, default-empty ordered command arrays, nonempty single-line command validation, rejection of wrong types, unknown and duplicate keys, safe count-only Debug and static error diagnostics. Eligibility predicates distinguish changed-file settlement, root TUI/ask Turns, child Sessions and replay. They are pure decisions, not scheduling or exactly-once delivery. Commands are retained opaquely; no expansion or execution.
- Shared registration is limited to `src/lib.rs` and `src/config.rs`. The existing config Hooks type is re-exported from platform; callers should use count/commands rather than public fields. Resolved configuration serialization omits raw hook commands; explicit Hooks serialization remains available for config handling only. No Cargo/lockfile changes or binary entry registration.
- `tests/parity/test_platform_process.py` exercises real CLI config loading/validation, synthetic credential non-disclosure, inert configured/unconfigured hooks in standalone JS, and absence of process/hook model capabilities. It is not an integrated hook-execution gate.

## Pinned assertion audit and integration gaps

The original `tests/test_hooks.py` is unchanged in the reference. Its nine integration cases are not represented as passing by this branch:

| Reference case | Independent evidence here | Remaining cross-slice boundary |
| --- | --- | --- |
| test_batch_and_silent_success | ordered config and one eligibility decision per changed Run | files/Run dispatch: actual batching, space/apostrophe/Unicode relative paths, environment, once-only invocation and absence of success payload |
| test_failure_reaches_model_and_ask | static safe diagnostics, nonzero marker exit | Run/Session/CLI: first-failure stop, exit/output payload, display and following command not executed |
| test_turn_end_status | completed status label and root/ask eligibility | Session/CLI: actual completion delivery |
| test_unconfigured | empty config in Rust, inert standalone CLI | files/Run: no side effects after real edit |
| test_failed_ask_turn_status | failed status label | Session/CLI: max-step failure and status delivery |
| test_child_hooks_report_once_and_only_root_turn_end | root-only turn eligibility | background/child and Run: child after-edit delivery exactly once, no extra child turn-end |
| test_cancelled_tui_turn_status | cancelled label | TUI/Session: ESC cancellation and delivery |
| test_sandbox_denies_external_write | fixture cwd containment, including symlink | platform: OS write enforcement on actual hook effects, denied-write result |
| test_tui_hooks_and_status | counts and labels, no raw command diagnostics | TUI/Session log: notices, /status, durable ordered hook records |

The Zig hook unit tests for timeout/failure JSON, quoting and batched tracked paths, and redaction of command/output while leaving executed input unchanged are not claimed: raw hook input/output is never executed or published here. Hook timeout (30 seconds, shared across turn-end sequence), failure-only output, threading/join, project-root discovery and exactly-once events remain integration contracts. Command strings cannot contain newline, CR or NUL; the existing Rust TOML parser still accepts multiline array syntax (unlike the pinned single-line TOML subset).

The pinned process tests beyond leaf lifecycle remain open: inherited ordinary environment and selected credential forwarding/stripping, blocked stdin and streamed output, shell exit with live descendants or retained pipes, unbounded (zero timeout) waits, and child Session forwarding. The fixed-fixture owner instead clears the entire environment, closes stdio, supports an immediate zero deadline and does not launch descendants. No general-purpose process, shell, hook, job or model dispatch is implemented. No process-group/Windows Job Object, platform policy/deny-list, Landlock/macOS sandbox, filesystem race-hardening or whole-Session shutdown guarantee is supplied. Cwd validation is not sandboxing; it assumes trusted fixture directories and does not enforce permissions on subsequent accesses. Non-Unix fixture launch fails closed. Only macOS was exercised; Linux and Windows native checks remain outstanding.

No migration ledger edits. The integrator should reconcile the two narrow shared registration/config changes; retain these independent native and CLI tests while tracking the above gaps under the appropriate slices. Do not infer native process/sandbox parity from the fixture results.

## Validation

Executed in m7 with clean synthetic/temporary HOME, NIB_HOME and CODEX_HOME, offline Cargo, and NIB_TEST_BIN pointing to m7's own target/debug/nib:

- cargo fmt --check: pass
- cargo clippy --locked --all-targets -- -D warnings: pass
- cargo test --locked: 91 passed (15 library including 5 new platform tests, 73 binary, 3 integration)
- cargo build --locked: pass
- python3 tests/test_loop.py: 3 passed
- python3 tests/parity/test_platform_process.py: 4 passed
- python3 scripts/migrate.py check: exit 1 before validation, because the unmodified plan resolves ../nib-code to the nonexistent /Users/derekyang/mycode/nib-code-rust-wave2/nib-code. Pinned reference was read directly at its authorized location; no symlink, plan edit, or gate change was made. The prior integrated checkpoint also documents the outstanding streaming cancellation case.

No acceptance run or merge.
