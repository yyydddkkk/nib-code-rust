# nib (Rust)

An independent Rust implementation of nib. Behavioral parity with Zig is not yet established. See the [migration audit and follow-up work](migration/wave16/README.md).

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

Sessions append completed Steps to JSONL under `$NIB_HOME/sessions`. During migration, the Rust CLI deliberately differs from Zig: `NIB_HOME` defaults to `$HOME/.nib-rust`, and `CODEX_HOME` defaults to `$NIB_HOME/codex`. This keeps the existing Zig and Codex installations out of default runtime discovery. The first-run guide can explicitly opt into reusing the local Codex CLI login; it saves `reuse_codex_cli = true` in the Rust configuration and reads the Codex CLI store without copying tokens. An explicit `CODEX_HOME` still takes precedence; use temporary directories for tests. The config library's reference-compatible home lookup is unchanged unless callers opt into the development defaults. Use `ask -c <prompt>` to continue the current directory's latest root Session or `ask --resume <id> <prompt>` to select one explicitly. `/new` starts a new log; `/quit` or EOF exits. Chat Completions requests use SSE, with non-streaming JSON response compatibility. A failed Step does not discard earlier completed Steps. `ask --json` emits incremental text and reasoning events, retry notices, usage and Turn timing. Session compatibility is still partial.

## Architecture

- `provider.rs` and `provider/`: Chat Completions, Responses, Anthropic Messages and Codex SSE/WebSocket protocol implementations, bounded responses, a reusable Hyper HTTP/1 client (rustls, Hickory DNS) on a current-thread Tokio runtime, deadline monitoring and retry/cancellation.
- `session.rs` and `session/`: Session owns its history, frozen instructions and append-only log. A Turn repeats model Steps until a final answer or an explicitly configured Step cap (`NIB_MAX_STEPS`). Completed Run results go back to the model with their original call IDs. Context compaction requests a bounded summary without tools.
- `sandbox.rs` and `sandbox/`: fresh QuickJS runtime per Run (rquickjs), with top-level await, console output, expression results, cancellation, and separate owned Run records and presentation previews. Standalone `js` has no host tools; Session Runs receive explicit capabilities. The default display budget is 32 KiB. `js --record <code>` emits an in-memory diagnostic record. See the [runtime handoff](src/sandbox/README.md) for integration gaps.
- `config.rs`, `config/`, `auth.rs`, and `auth/`: provider catalogs, resolved settings, credential stores and loopback-only mock OAuth.
- `tools/`: authorized-workspace file service, search, undo and image viewing. In a Session, `await tools.view({path:"shot.png"})` returns metadata and attaches the image to the Run result for a vision-capable model. Image bytes are stored separately from JSONL. Session fetch, HTTP MCP and provider search require separate opt-ins; see below.
- `tui.rs` and `tui/`: event-driven terminal interface with input editing, transcript rendering, and native terminal recovery.
- `main.rs`: line interface, TUI adapter, `ask`, standalone `js`, and the minimal config/auth CLI adapter.

Each QuickJS evaluator stays on one thread. The Session can optionally hand a waiting evaluator to its owned job registry. Tokio is scoped to network I/O. During migration, use isolated configuration, credential and Session homes. Host tools, background tasks and full product parity remain incomplete.

## Optional single-origin fetch

A Session has no `tools.fetch` by default. To allow model-directed HTTP GET
requests to one trusted origin for one invocation, set `NIB_FETCH_ORIGIN`
to a canonical HTTPS origin, for example `https://docs.example.org`.
Use only the scheme, host and optional non-default port, without userinfo,
path, query or fragment. Plain HTTP is accepted only for literal loopback
IPs. The grant covers **all paths and query strings** at that origin; the
model can send data to it. Do not opt in for a service you do not trust.
The origin is included in the new Session's instructions and log.

`await tools.fetch({url, raw?, timeout_ms?})` returns the final URL, status,
content type, text and truncation flag. Redirects stay on the same origin
(up to five). The client sends no provider credentials or cookies, accepts
identity, gzip and zlib-wrapped deflate, and rejects binary data. Both
the transferred body and the decoded body must fit within 5 MiB.
HTML becomes Markdown unless raw mode is requested. The text limit is
1 MiB; oversized JSON is rejected rather than returning a partial document.
The default timeout is 30 seconds. Treat returned text as untrusted data.

Session history does not grant access. The current environment controls
availability on resume, even if earlier instructions describe a different
grant. Start a new Session to refresh those instructions. Replay uses only
recorded responses, and standalone `js` has no network capability.

## Optional MCP and search tools

Both tools are off by default. Neither standalone `js`, replay nor a
tool-free child receives these network capabilities. Grant them only if
you intend to let the model send requests. Tool results are untrusted;
requests and results may be recorded when recording is enabled.

**HTTP MCP.** Enable a standalone server in the Rust home's `config.toml`:

```toml
[mcp]
docs = true
[mcp.docs]
url = "https://docs.example.org/mcp"
```

Set `NIB_MCP_HTTP=https://docs.example.org/mcp` for that invocation.
The URL must match exactly (including the path and any query). Do not
include secrets in the URL: server metadata is stored in Session logs.
Only HTTPS or literal loopback HTTP is supported. The grant permits
discovery at Session creation and calls to tools on that server, which
may have side effects. No redirects, credential forwarding, stdio
processes, plugin endpoints or environment-based headers are enabled.
Use `await tools.mcp_schema("docs.find")` to inspect a schema and
`await tools.mcp("docs.find", {q:"example"})` to call a listed tool.
Returned images share the Run's image limit with `tools.view`. Resume
requires the grant and a matching, currently enabled declaration.

**Provider search.** Set `NIB_WEB_SEARCH=on` to allow
`await tools.search({query:"example",count:5})` through the current
provider. OpenAI, Codex, Anthropic and DeepSeek use their provider-specific
routes. Search uses the resolved provider's credentials and may incur
charges. It does not use the fetch grant. Use `off` or unset the variable
to disable it.

## Optional background Runs

Set `NIB_BACKGROUND_RUNS=on` to let a waiting, read-only Session Run
continue while the next model Step proceeds. This is **off by default**.
The threshold is `[limits].run_background_after_ms` in config.toml
(default 10000 ms). A single pending operation receives an additional
twice the threshold, capped at 20000 ms of extra time. A ninth concurrent
Run stays in the foreground. The original evaluator continues; its source
is not executed twice.

A Run is eligible only while waiting on timers or scoped reads/searches.
Once transferred, only `read`, `glob`, `grep` and `sleep` are permitted.
A script that sleeps and then attempts to write may therefore fail after
transfer. Keep effects in separate foreground Runs. A Run that has already
attempted a different capability stays in the foreground, including
`tools.wait`. Use `await tools.wait(["r1"])` to consume a pending result
or `await tools.stop({id:"r1",reason:"no longer needed"})` to stop it.
Child reasoning requests separately accept a positive `timeout_ms`
(default 1800000). Neither option enables detached processes or child tools.

## Input during a Turn

In the TUI, submitting text while a Run is executing queues it without
interrupting the Run. At the next eligible Step, input is delivered in
order as separate user messages or, with `NIB_TUNE=delivery=tool`, folded
into the last tool output. Confirmation follows the log commit. A final
answer without another Step leaves pending prompts for the next Turn;
cancellation, failure or a Step limit returns uncommitted text to the editor.
Input during the background waiting phase can start the next model Step
without stopping the outstanding jobs.

Type `/btw question` for a separate, tool-free request. It sends just the
question to the selected provider and may incur a charge. Neither the
question nor the answer is added to Session history. Page Up/Down scroll
the answer; Escape closes or cancels the side request, not the main Turn.

## Lightweight terminal and offline inspection

On a terminal, `nib --lite` opens a line editor. Each submitted prompt runs
one short-lived worker with the same capabilities as `ask`. This can contact
the selected provider and incur charges. Ctrl+C during a Turn cancels it.
Use `/status`, `/run N`, `/new` and `/quit`. Only an explicit `/run N` displays
the saved output; it never executes the code a second time. Use `-c` or
`--resume ID` to continue. A worker may reload settings between Turns.

For inspection only, use `nib --lite --offline --resume ID` with an explicit
`NIB_HOME`. If either input or output is redirected, Lite defaults to offline.
Use `--live` before the Session selector to opt into live prompts over a pipe.

## Native macOS workspace commands

Setting `mode = "workspace"` under `[sandbox]` enables approved direct leaf
utilities such as `pwd`, `cat` and `wc` only when the native sandbox passes
a confinement probe. Use a dedicated project directory. Commands get
read-only access to granted roots, with protected paths excluded. They
cannot launch a shell, run hooks or build tools, or access the network.
This is separate from the Session's authorized file-edit tools.

## Managed offline delivery

Use only trusted, locally built archives. These checks detect corruption,
not malicious replacement of the archive and its checksums. Example for
macOS arm64; choose fresh private directories without symlink components:

```sh
cargo build --locked --release
python3 scripts/package_release.py target/release/nib target/local-package \
  --os macos --arch arm64 --version 0.1.0
mkdir target/managed-bin
python3 scripts/install_release.py install target/local-package target/managed-bin --version 0.1.0
target/managed-bin/nib-rust --version
```

For a subsequent build, use a new package directory and replace `install`
with `update`. To swap back, use `python3 scripts/install_release.py rollback
target/managed-bin --version 0.1.0` with the previous version. The installer
requires a managed receipt and will not take over an unrelated binary.
It does not modify PATH. Inspect any stale lock after an abrupt termination;
the executable is atomically replaced but the receipt and backup are separate
files. Linux and Windows archive fixtures do not certify native behavior.

## Local macOS arm64 development delivery

Build a fresh local release archive and verify it offline:

```sh
cargo build --locked --release
python3 scripts/package_macos.py target/release/nib target/macos-artifact
python3 scripts/release_artifact.py target/macos-artifact macos arm64
```

For a side-by-side trial, choose a new or empty existing directory:

```sh
mkdir -p target/local-rust-bin
python3 scripts/install_macos.py target/macos-artifact target/local-rust-bin
./target/local-rust-bin/nib-rust --version
```

The installer verifies the archive and ARM64 Mach-O payload, publishes only
`nib-rust` without overwriting an existing file or symlink, and never discovers
the installed Zig binary or changes PATH, configuration, credentials or Sessions.
The archive is unsigned and intended for local development; checksum checks are
not authenticity verification. The two implementations retain independent homes.

On an unconfigured interactive terminal, running `nib-rust` opens the first-run
sign-in guide. Select Codex and confirm reuse of the existing Codex CLI login, or
choose an API-key service and enter its key privately. The selected service is
saved in the independent Rust home and the TUI opens. Enter on an empty prompt
or Ctrl+C cancels without creating a Session. Real Codex browser sign-in and
real token-refresh integration remain unimplemented; the existing CLI login
must be usable. Noninteractive `ask` still requires a configured provider and
never prompts unexpectedly. To disable the saved Codex CLI fallback, set
`reuse_codex_cli = false` in the Rust `config.toml`.

## Full migration

The [migration loop](migration/README.md) tracks the full Zig-to-Rust port against a pinned reference revision. Run `python3 scripts/migrate.py status` or `python3 scripts/migrate.py next` to get the next slice. It requires explicit review before advancement.

## Development

Run `python3 scripts/test_all.py --dry-run` to inspect the native test plan,
then `python3 scripts/test_all.py` with cached dependencies. See the
[local integration report](migration/wave26-27/README.md) and
[cutover evidence inventory](migration/final-readiness.md). For a shorter
development loop:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 tests/test_loop.py
cargo build --locked --release
```

The tests use local mocks and need no API key or real model. A different binary can be selected with `NIB_TEST_BIN`. Release size and build timings describe this milestone only, not a comparison against the full Zig agent.
