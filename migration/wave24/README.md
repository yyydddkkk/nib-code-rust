# Wave 24 — integrated behavior and limits

Baseline: Rust 2475a43, Zig 0.34.0 (87d4578a). The [source matrix](extensions-evidence.md)
describes the starting point. These changes are not formal acceptance.

- HTTP MCP: explicit exact endpoint plus matching enabled current declaration.
  Session discovery, schema, calls, notification invalidation, bounded image
  attachment, disabled resume and offline replay: test_session_mcp.py (6).
  No stdio launch, plugin endpoint, environment headers or child tool dispatch.
- Search: opt-in provider-backed request path, normalized results, failures
  and replay: test_session_search.py (9). All provider tests use local mocks.
- Fetch: gzip and zlib-wrapped deflate, bounded before and after decoding:
  test_fetch_compression.py (2). No zstd or cross-origin redirects.
- TUI: test_tui.py proves two interjections in one Turn with separate or
  folded delivery, byte accounting, resume and Step limit draft recovery.
  test_plugin_completion.py (2) covers enabled package entries. Input during
  the dedicated background waiting loop remains deferred. No side request.
- Recovery: test_files.py covers interleaved orphan compaction, locked
  sidecars and partial write failure. This is not production automatic
  whole-Run background adoption or concurrent live recorder flushing.

Local checks: python3 scripts/migrate.py check exited 0, including formatting,
strict Clippy, Rust (322 passed, 2 ignored) and cumulative Python (331 passed,
26 skipped). Additional suites: session_mcp, session_search, fetch_compression,
plugin_completion, extensions, replay_images, user_images, tui, cli_release,
test_bench_record and test_ci (196 passed). No live providers or release tests
on other platforms. Background remains unaccepted.
