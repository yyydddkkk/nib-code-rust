# nib (Rust)

An independent Rust implementation of nib. The initial six parallel migration branches are integrated; behavioral parity with Zig is not yet established.

```sh
cargo build --locked
./target/debug/nib js 'console.log("hello"); 6 * 7'
```

For a Chat Completions endpoint, explicitly select the base URL and model, and supply `NIB_API_KEY` in the environment if required. The URL must use HTTPS (HTTP is accepted for localhost only). Endpoint-only invocations remain independent of the Zig configuration. For configuration testing, set both `NIB_HOME` and `CODEX_HOME` to separate temporary directories; the config/auth slice can read compatible files there. See [config/auth handoff](migration/config-auth-handoff.md) for the current integration boundary.

```sh
export NIB_BASE_URL=https://api.example.com/v1
export NIB_MODEL=your-model
# Set NIB_API_KEY separately.
./target/debug/nib ask 'Explain Rust ownership'
./target/debug/nib
```

Sessions append completed Steps to JSONL under `$NIB_HOME/sessions`. During migration, the Rust CLI deliberately differs from Zig: `NIB_HOME` defaults to `$HOME/.nib-rust`, and `CODEX_HOME` defaults to `$NIB_HOME/codex`. This keeps the existing Zig and Codex installations out of default runtime discovery. Explicit `NIB_HOME` and `CODEX_HOME` values still take precedence; use temporary directories for tests. The config library's reference-compatible home lookup is unchanged unless callers opt into the development defaults. Use `ask -c <prompt>` to continue the current directory's latest root Session or `ask --resume <id> <prompt>` to select one explicitly. `/new` starts a new log; `/quit` or EOF exits. Chat Completions requests use SSE, with non-streaming JSON response compatibility. A failed Step does not discard earlier completed Steps. `ask --json` emits incremental text and reasoning events, retry notices, usage and Turn timing. Session compatibility is still partial.

## Architecture

- `provider.rs` and `provider/`: Chat Completions, Responses, Anthropic Messages and Codex SSE/WebSocket protocol implementations, bounded responses, a reusable Hyper HTTP/1 client (rustls, Hickory DNS) on a current-thread Tokio runtime, deadline monitoring and retry/cancellation.
- `session.rs` and `session/`: Session owns its history, frozen instructions and append-only log. A Turn repeats model Steps until a final answer or Step cap (prototype default 16, `NIB_MAX_STEPS` override). Completed Run results go back to the model with their original call IDs. Context compaction requests a bounded summary without tools.
- `sandbox.rs` and `sandbox/`: fresh QuickJS runtime per Run (rquickjs), with top-level await, console output, expression results, cancellation, and separate owned Run records and presentation previews. No filesystem, process, or network host bindings. The current prototype limits JS execution to one second and 32 MiB of engine allocations; the default display budget is 32 KiB. `js --record <code>` emits an in-memory diagnostic record. See the [runtime handoff](src/sandbox/README.md) for integration gaps.
- `config.rs`, `config/`, `auth.rs`, and `auth/`: provider catalogs, resolved settings, credential stores and loopback-only mock OAuth.
- `tools/`: independent authorized-workspace file service, search and undo history; not yet bound to the model's Run runtime.
- `tui.rs` and `tui/`: event-driven terminal interface with input editing, transcript rendering, and native terminal recovery.
- `main.rs`: line interface, TUI adapter, `ask`, standalone `js`, and the minimal config/auth CLI adapter.

The Session and QuickJS execution loop remains synchronous; Tokio is scoped to network I/O. During migration, use isolated configuration, credential and Session homes. Host tools, background tasks and full product parity remain incomplete.

## Full migration

The [migration loop](migration/README.md) tracks the full Zig-to-Rust port against a pinned reference revision. Run `python3 scripts/migrate.py status` or `python3 scripts/migrate.py next` to get the next slice. It requires explicit review before advancement.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 tests/test_loop.py
cargo build --locked --release
```

The tests use local mocks and need no API key or real model. A different binary can be selected with `NIB_TEST_BIN`. Release size and build timings describe this milestone only, not a comparison against the full Zig agent.
