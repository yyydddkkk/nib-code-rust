# Explicit model selection (m24 increment)

`/model` opens the local catalog in the terminal UI. Type a provider/model or bare model prefix to filter (case-insensitive); Up/Down moves the selection, Tab completes a qualified ID, and Enter opens details. Enter again explicitly confirms a switch; Esc dismisses without applying it. A complete qualified ID outside the compiled catalog can also be entered, for example `/model chat_completions/my-model` with a configured Chat Completions endpoint. Its context window and provider configuration must resolve. An unmatched bare prefix is not a model request.

This increment supports **switching models within the current service**, including before the first Turn. The worker (not the UI) resolves the selection through the existing startup/resume config and credential lookup, prepares a replacement provider and effective settings, and commits a model-only JSONL checkpoint on the existing Session. Only then does it install the replacement and acknowledge the new qualified label. Confirmation during a Turn is rejected, never queued. While acknowledgement is pending, pressing Enter does not send the draft. There is no model discovery or probe, sign-in, Run, or automatic Turn caused by selection.

The immutable first row still identifies the original service and profile; the latest committed model row identifies the active model. The checkpoint has `from` equal to history length, empty `messages`, the resolved `model`, and an updated context estimate; it does not count as a Step. The existing log reader restores the latest identity, even when no Step has been made on the selected model. Completed Steps also record their resolved model. Frozen system instructions, profile/tuning, extension snapshot, message history, and origin-tagged continuation data remain intact. Wire compatibility filtering replays Chat reasoning within the same service across models, while opaque non-Chat continuations require the original service and model. Switching back preserves the original provenance. The transport is reconstructed, so old model-specific connection state is not carried over.

A locally unavailable candidate (missing credentials, invalid configuration, unusable provider initialization) does not replace the working provider or write a selection checkpoint. A failed append does not install the replacement; the existing log writer's rollback/poisoning semantics apply. Remote service/model availability cannot be established without a request; no probe is performed. Config and auth files are not modified, and new Sessions launched in another invocation still follow normal startup precedence. `/new` in the current process retains its effective model. Existing environment and CLI effort precedence is retained. Endpoint-only invocations continue to use the isolated resolution path.

## Reference and boundaries

Pinned Zig baseline: `87d4578afce2723267de4599b8df178185e200c8`. Relevant behavior: `src/tui/commands.zig` (model selection and idle guard), `src/session.zig` (`switchConfig`, same-service model checkpoint and retained profile), `docs/tui-ux.md`, and `tests/test_model.py`. This builds on m22's read-only picker. The extra explicit confirmation retains the earlier details interaction, making cancellation a no-op.

The m27 increment adds explicit cross-service selection: it creates a fresh Session rather than transferring history between services. `/effort` is available in the TUI and line interface, with Session-level persistence and startup override precedence. Line-interface model selection also uses the explicit resolution path. Remaining gaps include retaining the empty Session ID on a pre-first-Step service change, provider sign-in, availability/current badges, custom model discovery/listing, global config persistence and signed-out startup. Same-service pre-first-Turn switching preserves the original frozen profile rather than regenerating it as Zig does. Native Linux and Windows validation is not included. No new host capability or dependency is introduced.

## Offline evidence

- `tui::catalog::tests::prefixes_preserve_qualified_identity_and_catalog_metadata`: duplicate IDs stay qualified, prefix behavior, command boundary, no match.
- `tui::tests::catalog_selection_never_submits_or_queues_even_during_turn` and `confirmed_selection_waits_for_session_ack_before_sending_draft`: local browsing, explicit command, pending acknowledgement, unchanged label on failure and no automatic send.
- `tests/parity/test_tui.py`: existing catalog browsing/cancellation and active-Turn cases, now including rejected confirmation during an active Turn; `test_model_switch_is_durable_at_idle_and_retains_context` (model-only checkpoint, no request on switch, immutable header/config/auth, resume before next Step despite startup override, retained system/text history, same-service Chat reasoning replay and retained provenance); `test_explicit_endpoint_model_selection_before_first_turn` (arbitrary qualified model, endpoint-only isolation, resume before first Step); `test_model_switch_unavailable_leaves_old_provider_and_log` (unknown context window, removed synthetic credential and continued use of the original provider).
- Existing `test_session_compat.py` verifies model-only checkpoint replay and Step ordinal; `test_session_context.py`, `test_session_log.py`, and `test_config_auth.py` provide additional regression evidence. These are partial evidence for pinned `test_model.py`, not equivalent acceptance of all its assertions.

Validation on macOS from branch `m24`, base `cd9c36ca2448acfa59cc1c0a7d1ca29ef59b2c04`:
- `cargo fmt`, `cargo fmt --check`, strict `cargo clippy --locked --all-targets -- -D warnings`: passed.
- `cargo test --locked`: 126 passed (51 library, 72 binary, 3 integration); `cargo build --locked`: passed.
- `tests/test_loop.py`: 3 passed; `tests/parity/test_tui.py -v`: 16 passed; session compatibility 6, context 4, log 6, config/auth 7 passed. Rust and Python tests used isolated synthetic homes and stripped outer environment; Python tests used this worktree's debug binary.
- `python3 scripts/migrate.py check`: stopped before gates with `due case transport.cancel-dns-connect has no tests` (current acceptance slice is provider-streaming). No acceptance, plan, case map, progress, gate runner or reference changes.

## Local extension switches

Reference: Zig release 0.34.0, commit `87d4578afce2723267de4599b8df178185e200c8`.
The following source comparison uses the sibling of the primary Rust checkout,
not the Zig working tree. To reproduce, substitute each path below, for example:

```sh
primary=$(git worktree list --porcelain | head -1 | cut -d' ' -f2-)
zig=$(dirname "$primary")/nib-code
pin=87d4578afce2723267de4599b8df178185e200c8
git -C "$zig" show "$pin:src/tui/commands.zig" | nl -ba | sed -n '331,375p;404,420p;482,517p'
```

- **Inventory and status.** Zig `src/tui/commands.zig:331–375` and
  `src/config.zig:56–68` read the saved configuration, not the Session's
  frozen list. Rust `switches.rs` reads `FileConfig` to retain MCP declaration
  order (`src/config/parse.zig:230–233`). Plugins use sorted installed records,
  not every switch in the file (`src/plugin.zig:36–54`). Rows show saved
  checkboxes, enabled/total counts, package counts and unsupported or unavailable
  details. An unavailable package may be disabled but not enabled. MCP rows
  follow the no-client branch: no command, arguments, environment, URL, tool
  discovery, or connection attempt. Zig can also show existing client failures
  or tool counts (lines 350–356); this local-only UI has no such runtime state.
- **Interaction.** Bare `/mcp` and `/plugins` open the list; `list` and
  `status` are not subcommands. Type to filter names, use Up/Down to wrap,
  Space or Enter to toggle, and Esc to dismiss. The menu reloads while keeping
  the filter and selection, and retains warnings on toggles. See
  `src/tui/commands.zig:378–445`, `src/tui/menu.zig:98–110,207–212`,
  and `src/tui/view.zig:193`. Rust presents retained notices in the input
  frame rather than a separate Zig panel; long notices are fitted to its width.
- **Persistence.** `src/tui/commands.zig:482–517`, `src/plugin.zig:26–34`,
  and `src/config/edit.zig:218–269` correspond to `/mcp on|off <id>` and
  `/plugins on|off <name>`. Rust rejects undeclared MCP IDs before
  `save_mcp`. The CLI and TUI share `set_plugin_enabled`: enabling requires a
  loadable installation, but disabling a valid name can repair stale settings.
  Writers replace the boolean or append a switch at section end in
  `config.toml`, preserving unrelated definitions and comments.
- **Session boundary.** Zig `src/tui/commands.zig:573–583` calls
  `Session.reopen(null)` for `/new`; `src/session.zig:266–285` reloads switches
  for a new Session. Rust leaves the current Session untouched and relies on
  the existing `Session::reset` to rebuild its extension snapshot. The menus
  do not submit a prompt, change the running tool set, or start a server.

Offline PTY evidence in `tests/parity/test_tui.py`:
`test_local_extension_switches_only_change_new_sessions` checks empty lists,
order, filtering, toggles, explicit commands, preserved config, the frozen
header versus `/new`, and no provider requests.
`test_unavailable_plugin_can_only_be_disabled` exercises recovery and rejection.
