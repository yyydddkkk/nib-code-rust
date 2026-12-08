# Terminal UI

Suggested branch: `migration/tui`.

Read and follow [shared instructions](common.md) first.

Implement nib's terminal UI with the existing product UX as the specification. Evaluate Ratatui/Crossterm where useful rather than adopting framework defaults blindly.

Reference: `src/tui.zig`, `src/tui/`, `third_party/vaxis/`, `docs/tui-ux.md`, `docs/ui-style.md`, `docs/principles.md`.

Implement:
1. Terminal lifecycle, recovery on exit, layout and transcript rendering.
2. Input editor, Unicode, wrapping, cursor and scroll behavior.
3. Markdown, streaming text/reasoning, Run result display and status bar.
4. Keyboard/mouse/resize handling, slash menus and file selection/completion UI.
5. Presentation model consuming synthetic Session events without independently driving model requests.

Use synthetic transcripts and local PTY fixtures. Do not depend on live providers or modify the Session/Provider loop to fit the UI. Record the event and command interfaces required for integration.

Tests: `test_tui_mouse.py`, `test_tui_stream.py`, `test_at_files.py`, UI-specific `test_prediction.py` and reference TUI unit tests. Preserve native-platform distinctions.

Primary file ownership: `src/tui.rs`, `src/tui/`, `tests/parity/test_tui.py`.
