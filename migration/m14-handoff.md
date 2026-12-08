# m14 — TUI resume and input history

Branch `m14`, base `b169948c5244f2701a963d19281954ea8aad7d45`. Reference: `87d4578afce2723267de4599b8df178185e200c8` (`src/tui.zig` startup, `tui/editor.zig` remember/recall, `tui/transcript.zig` addHistory and `tui/transcript/run_details.zig` preview/disclosure).

## Implementation

- The interactive adapter passes `tui::History` from the selected, already locked Session log into `tui::run`. The projection is read-only; it does not execute source, acquire another lock, repair logs, or change model context. It applies complete newline-terminated message replacements, validates ordered assistant/Run result groups, and ignores diagnostic and torn records. It preserves presentation metadata that the current provider Message type discards.
- Startup reconstructs user and assistant text, folded successful Runs, automatically expanded failed Runs, and neutral waiting/undo/background/summary notices. Reasoning and system content are not rendered. Input recall starts from the committed active history, excluding synthetic notices and summaries, with editable drafts and atomic expanded paste recovery. New Sessions retain existing in-process editor history behavior.
- Live Session notices now reach the transcript separately from streamed/final answers; only a completed Turn advances the queued input. Both live and stored Rust Run envelopes use the same display formatter (without the model-only Step-limit hint). Expanded results over 20 logical lines have a preview and a clickable full-result/preview disclosure. The stored display string is not modified.
- PTY cases cover explicit and latest resume, actual persisted messages and synthetic legacy notices/Run results, torn records, draft recovery and exact multiline resubmission, successful Run folding and live/restored details, and teardown on quit, Ctrl+D and SIGHUP. Existing PTY assertions remain.

## Validation (macOS)

- `cargo fmt`, `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 109 passed (30 library, 76 binary, 3 integration); targeted model notice/preview test also passed after fixture-only newline correction.
- `cargo build --locked`: pass.
- `NIB_TEST_BIN=<assigned checkout>/target/debug/nib python3 tests/test_loop.py`: 3 passed.
- `NIB_TEST_BIN=<assigned checkout>/target/debug/nib python3 tests/parity/test_tui.py`: 11 passed.
- `python3 scripts/migrate.py check`: stops at existing `due case transport.cancel-dns-connect has no tests`. No acceptance or ledger changes.

All added PTY fixtures use temporary homes/workspaces, local mocks and synthetic records; no live credentials, services or model-facing host calls.

## Integration and gaps

The six-line main adapter change is the only shared source change. No edits to Session, Provider, sandbox, CLI parser, manifests or migration plan. Integrator should eventually provide a Session-owned read-only presentation snapshot (including the accepted record metadata) and pass that to TUI instead of deriving the log path and mirroring message boundary validation in `tui/history.rs`. This will avoid divergence on malformed optional metadata and when other branches extend the log schema. Current projection follows active replacement history, not the archive of compacted-away turns.

The stored Rust Run envelope is already bounded by sandbox presentation policy. “Full result” shows the entire available envelope, not an unavailable owned Run record or artifact; richer Run/operation summaries, changed-file diffs, background task details, image presentation, and full pinned legacy metadata restoration still depend on downstream Session/record integration. Live notices are not persisted by this slice; restored notice metadata is exercised with a synthetic record. Broader reference menus, /resume within TUI, prediction service, interjections, and Windows native PTY assertions remain outstanding. No claim of full TUI parity or migration acceptance.
