# nib (Rust)

An independent Rust implementation of nib. The first milestone is a working Session loop, not feature parity with nib's Zig implementation.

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

The line interface keeps conversation history in memory. `/new` clears it, `/quit` or EOF exits. Chat Completions requests use SSE, with non-streaming JSON response compatibility. A failed Step does not discard earlier completed Steps. `ask --json` emits incremental text and reasoning events, retry notices and usage; full JSON and persisted Session compatibility are not implemented yet.

## Architecture

- `provider.rs` and `provider/`: typed Chat Completions requests, incremental SSE decoding, bounded responses, a reusable Hyper HTTP/1 client (rustls, Hickory DNS) on a current-thread Tokio runtime, deadline monitoring and retry/cancellation.
- `session.rs`: Session owns its history; a Turn repeats model Steps until a final answer or a 16-Step limit. One Run per Step; its result goes back to the model with the original call ID.
- `sandbox.rs`: fresh QuickJS runtime per Run (rquickjs), with console output and expression results. No filesystem, process, or network host bindings. JS execution is limited to one second, 32 MiB of engine allocations, and a bounded output preview. Promise results are supported; top-level await is not implemented yet.
- `config.rs`, `config/`, `auth.rs`, and `auth/`: provider catalogs, resolved settings, credential stores and loopback-only mock OAuth.
- `main.rs`: line interface, `ask`, standalone `js`, and the minimal config/auth CLI adapter.

The Session and QuickJS execution loop remains synchronous; Tokio is scoped to HTTP transport and mock sign-in I/O. During migration, use isolated configuration and credential homes; do not point this binary at the installed Zig nib's files or credentials. The current loop has no persistence, file tools, shell integration, background tasks, or TUI. These are not feature parity claims or production sandbox guarantees.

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
