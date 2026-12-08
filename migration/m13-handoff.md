# m13 — Session extension metadata integration

Branch `m13`, based on `b169948c5244f2701a963d19281954ea8aad7d45`. Reference: `87d4578afce2723267de4599b8df178185e200c8`, especially `docs/skills.md`, `docs/plugins.md`, `docs/mcp.md`, `src/session/skills.zig`, `src/session/log/schema.zig`, `tests/test_skills.py`, `tests/test_skill_mentions.py`, and `tests/test_plugins.py`.

## Implemented

- New Sessions load the existing local metadata service with the same project root as AGENTS.md. Only explicitly enabled native skills and model-invocable entries in enabled packages enter the sorted, escaped index, after instructions. With nothing selected the system bytes are unchanged. Index guidance requests explicit user selection rather than advertising unavailable host reads.
- `Session` owns a metadata `Snapshot`. The initial JSONL header stores it as `extensions`, along with reference-shaped `skills` summary, `plugin_skills`, and `mcp_servers` declaration projections. No full skill bodies enter the header; no environment values are resolved. As with the reference, literal values already supplied in declarations are metadata, so declarations must not contain secrets. Resume restores the snapshot and existing system message without extension rediscovery. A missing legacy `extensions` field yields an empty invocation catalog; malformed snapshots fail instead of consulting current files. `/new` rebuilds context and snapshots current switches with the existing Session model/tuning and limits.
- Only explicit user `$name` tokens or exact enabled-package slash entries expand prompt bodies. Manual-only native entries remain available by mention, even without a switch. Mentions are deduplicated, bounded per source file, and frontmatter is stripped. Package root and slash argument substitutions are text-only; shell interpolation remains literal. Missing/invalid entries are skipped; package entries cannot follow a replacement link to a different path. Committed expanded user messages are restored from the normal Step record without rereading their contents. Future explicit mentions read the selected file at its recorded location; the snapshot freezes the catalog, not the entire contents of files. No model output triggers expansion.
- Extension config parsing uses the TOML structure when valid, so section-looking strings cannot masquerade as opt-ins. The existing nonstandard MCP switch/definition parser remains for diagnostic compatibility.

Changes are confined to `src/extensions*`, `src/session/context.rs`, `src/session.rs`, `tests/parity/test_extensions.py`, and this handoff. No dependencies, CLI registrations, provider, log reader/writer or ledger changes.

## Validation (macOS, assigned worktree)

- `cargo fmt` and `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 108 passed (31 library, 74 binary, 3 integration).
- `cargo build --locked`: pass.
- With `NIB_TEST_BIN=$PWD/target/debug/nib`: `python3 tests/parity/test_extensions.py` (12), `python3 tests/test_loop.py` (3), `python3 tests/parity/test_session_context.py` (4), `python3 tests/parity/test_session_log.py` (5): all pass. Tests use temporary homes/workspaces, synthetic metadata and local model mocks. New cases exercise byte-identical default-off prompts, selected index/summary, explicit manual mentions, committed-body replay after deletion, plugin command text and disabled/reinstalled package snapshot resume, `/new` and old headers. Retained existing diagnostic CLI assertions.
- `python3 scripts/migrate.py check`: blocked before validation by existing due case `transport.cancel-dns-connect has no tests`. No gate or ledger edits; no acceptance requested.

## Cross-slice gaps / review boundary

- `config-auth`: the shared `FileConfig` still uses strict TOML and rejects the pinned standalone `[mcp]` switch plus `[mcp.id]` definition collision. That syntax remains covered only by the diagnostic metadata CLI; package declarations are covered end-to-end. Unified configuration snapshot/resolution and configuration-write ownership remain separate. General provider config is still resolved by the existing CLI on resume.
- `session-log` / `background`: legacy Zig headers have only the summary and plugin/MCP declarations, not the Rust full native catalog; they retain recorded context but cannot expand new mentions on resume. Reference-compatible declaration schema audit and child/fork inheritance remain outstanding. Compaction and transport retain the existing Session semantics; no extension runtime is installed.
- `tui`: skill/plugin/MCP menus, completion, status counts, explicit switch commands, and reference PTY assertions are not implemented here. User text expansion occurs at the Session boundary; no new UI events.
- `cli-release` / `extensions`: package installation, uninstall/list/toggles and Git package sources remain out of scope; tests construct synthetic registered store metadata directly. No plugin execution, MCP discovery/transport/calls, remote tools, host bindings, hooks, or automatic host operations were added. MCP declarations remain outside conversation and Run capability schemas. Reference MCP runtime and plugin installation cases are not claimed as passing.

This is a bounded integration checkpoint for maintainer review, not acceptance or full extension parity.
