# Wave 25 — runtime integration

Baseline: Rust `37577a8`, Zig 0.34.0 `87d4578a`. The [evidence map](evidence.md)
is the pre-integration M9–M12 review. This report adds the changes tested at
`769c239`; it is not migration acceptance or a release decision.

## Delivered paths

- BG16-07/08: opt-in `NIB_BACKGROUND_RUNS=on` uses the configured
  `limits.run_background_after_ms`, with the pinned one-pending-operation
  grace period. An idle evaluator offers a transfer once. The registry
  journals the start before taking its existing thread handle. Saturation
  keeps the ninth Run in the foreground. A transferred Run cannot enter
  the task registry, write files, launch processes or use provider/network
  tools. This is deliberately narrower than general Zig Run adoption.
  Cancellation joins workers before Turn undo ownership is reclaimed.
  See `tests/parity/test_auto_runs.py` (8 real mock-provider CLI cases).
- PRES-03: independent capture sees only committed aliases. The Session
  owner validates each completed group against the committed parent Step,
  Run index and recording identity, including out-of-order flushes. A
  crash between Step commit and sidecar sync can still lose evidence.
  Replay refuses to claim a match for missing or incompatible evidence.
  See `src/session/log.rs` tests and `tests/parity/test_replay_images.py`.
- BG16-05/06 and PRES-17: input during the waiting phase can reach the next
  Step before the workers finish. Step-limit and failure paths retain user
  input. Live Run completions update the original block. The TUI's
  `/btw` uses separate cancellation, a tool-free provider snapshot and
  a scrollable transient panel; no main-history insertion. See
  `test_tui.py` and `test_side_request.py`.
- BG16-10/11: child deadlines cover request retries, completed usage is
  retained on later failure, and continuation checks ownership and log
  availability. See `test_agent_lifecycle.py`; no recursive host execution.
- EX-11: modern and legacy MCP HTTP request sequences over JSON and SSE,
  bounded discovery and calls, cancellation, page refresh and error
  classification. See `test_session_mcp.py`. Endpoint grants are unchanged.

## Verification

Local macOS run: `python3 scripts/migrate.py check` exited 0. Formatting,
strict Clippy and locked builds passed. Rust: 331 passed, 2 ignored.
Cumulative Python: 331 passed, 26 skipped (files 1, platform 18, background 7).
Additional Python suites: 229 passed. Test executions are not feature counts.
The full TUI suite passed again after preventing an intentionally canceled
loopback handler from writing to an already closed connection.

Additional offline commands, with the debug binary built:

```sh
set -e
for suite in auto_runs side_request agent_lifecycle session_mcp session_search \
  fetch_compression plugin_completion extensions replay_images user_images tui cli_release; do
    python3 "tests/parity/test_${suite}.py"
done
python3 tests/test_bench_record.py
python3 tests/test_ci.py
```

## Limits

No automatic transfer of effectful Runs, command supersession across edits,
detached shell, child host mutation or shared child undo. No stdio MCP
execution or credential forwarding. No claim of native Linux or Windows
validation for this revision, matched release performance or cutover readiness.
The acceptance ledger is unchanged.
