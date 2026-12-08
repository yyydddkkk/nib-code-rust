# Local model catalog (m22 increment)

`/model` opens a **read-only** picker in the terminal UI. It lists model IDs from `config::catalog::DEFINITIONS`, qualified by provider. Type a provider/model or bare model prefix to filter (case-insensitive). Up/Down moves the selection; Tab completes the qualified ID in the editor; Enter opens details (catalog context window, maximum output, and whether reasoning can be disabled). Esc dismisses the menu or details without changing the active model. Ctrl+U clears the command. No matches is a local result, not a prompt to the model.

The active Session is unchanged, including while a Turn is running. Catalog interactions neither send nor queue a Turn, cancel a running Turn, request model discovery, read credentials/configuration, nor persist a model choice. The existing startup behavior is unchanged. There is no new shared interface or dependency.

## Reference and boundary

Pinned Zig baseline: `87d4578afce2723267de4599b8df178185e200c8`. The menu/filter/qualified identity/keyboard behavior follows `src/tui/commands.zig`, `docs/tui-ux.md`, and the opening interactions in `tests/test_model.py`. This is a smaller usable interaction, not model-switch parity: live switching would require a coordinated update to the Session-owned provider, effective limits, retained profile and persisted model identity, as well as credential and configuration handling. In particular, no model/effort persistence, effort choice, current-provider availability badge, custom endpoint listings, provider sign-in, cross-service new Session, or same-service/resume continuation adaptation is implemented here. Catalog defaults are metadata, not the active configuration or proof of availability. The full Zig model-switch assertions remain outstanding; do not treat the new PTY tests as equivalent acceptance evidence. The read-only picker is available in the full TUI, not the line interface.

## Offline evidence

- `tui::catalog::tests::prefixes_preserve_qualified_identity_and_catalog_metadata`: duplicate IDs stay qualified, qualified/bare prefixes, no match, command boundary and metadata.
- `tui::tests::catalog_selection_never_submits_or_queues_even_during_turn`: no command callback, no queue, no cancellation, active label unchanged.
- `tests/parity/test_tui.py`: `test_local_model_catalog_is_read_only` exercises keyboard selection, Tab, Enter, Esc, unmatched filters, bracketed paste, unchanged synthetic home and zero requests. `test_model_catalog_during_turn_does_not_cancel_or_queue` holds a single explicit text request at a loopback fixture while browsing, then verifies successful completion with no further request. Both check terminal restoration.

Validation on macOS from `m22`, base `281333d`: `cargo fmt` and `cargo fmt --check` passed; strict `cargo clippy --locked --all-targets -- -D warnings` passed; `cargo test --locked` passed 122 tests (48 library, 71 binary, 3 integration); `cargo build --locked` passed; `tests/test_loop.py` passed 3 tests and `tests/parity/test_tui.py -v` passed 13 PTY tests using this worktree's debug binary. `scripts/migrate.py check` stopped before running gates: `due case transport.cancel-dns-connect has no tests` (the current acceptance slice is provider-streaming). No plan, progress, case map or gate runner changes; no acceptance or merge. Linux and Windows native validation remains outstanding.
