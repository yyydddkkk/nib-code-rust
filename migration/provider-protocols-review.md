# Provider protocols worktree handoff

Baseline: `fa0517a` (Rust development checkpoint), Zig behavior reference
`87d4578afce2723267de4599b8df178185e200c8`. Implementation only; neither
`provider-streaming` nor `provider-protocols` is accepted by this branch.

## Implementation

- `src/provider.rs`: explicit resolved `WireConfig` and `Protocol` separate
  service identity from wire protocol. The existing `ChatCompletions` type
  name and constructor are retained for source compatibility; its
  `resolved` constructor is the common HTTP provider. `Message::Assistant`
  carries an optional `Continuation` tagged with service, protocol and model,
  ordered output items, effort and optional response ID. Chat reasoning stays
  backward-compatible, and continuation is stripped from Chat requests.
- `wire.rs`: Responses and Anthropic request framing, matching-model
  continuation reconstruction, historical tool call/output types, developer
  system messages, cache breakpoints, effort, custom/function Run definitions,
  Responses encrypted content, Codex summaries/Fast and Anthropic budget
  versus adaptive/managed effort.
- `protocols.rs`: bounded SSE event decoding, explicit terminal events,
  complete output item/block assembly, refusal/text/reasoning progress,
  encrypted and signed continuation, usage/cache read/write merging,
  transient/fatal stream errors, redacted credentials and Codex retry hints.
  Incomplete tools do not produce a committed reply.
- `transport.rs`, `websocket.rs`: Hyper HTTP upgrade through the existing
  verified TLS/DNS/proxy connector; tungstenite handles RFC 6455 framing,
  masking, fragmentation and control frames. A Session-exclusive connection
  remembers completed input/output prefixes and non-input properties,
  sending incremental input only on matching history. Previous-response cache
  misses resend full input on the same connection; stale connections
  reconnect with full input; handshake/frame incompatibility degrades to SSE.
  Cancellation and request clocks apply to both transports; failed attempts
  destroy owned connection/runtime state. Ordinary visible-partial replies
  cannot be automatically replayed; Codex retries do not commit failed text.
- `timing.rs`: explicit sparse output-index binding to final tool calls,
  including raw custom-input byte lengths. Existing Chat metrics/tests retained.
- Cargo: `tokio-tungstenite` with handshake only, and futures-util sink
  support; no additional TLS stack or async runtime.
- Minimal shared adaptations: `main.rs` selects resolved wire config from
  explicit NIB_* variables for offline CLI testing, not configuration discovery.
  `session.rs` executes normalized custom Run arguments with the same existing
  pure-JavaScript sandbox. These two files need reconciliation with the
  config-auth and session worktrees. No new host capabilities.

## Evidence for case-map integration

- `tests/parity/test_provider_protocols.py`:
  - `test_responses_round_trip`, `test_anthropic_signed_continuation_and_usage`:
    wire portions of pinned test_providers.py, Codex SSE with synthetic account,
    cache usage across two Steps, pure Run results, opaque continuation and phase.
  - `test_gpt_62_minimum_reasoning`: Responses off mapping from test_providers.py
    and test_effort.py.
  - `test_errors_and_retry`, `test_partial_visible_not_replayed`,
    `test_partial_arguments_without_done`,
    `test_codex_replay_discards_failed_text`: error classification, retries,
    incomplete replies and completed-Step boundary.
  - `test_responses_independent_deadlines`: byte/content/absolute deadlines
    on Responses, including SSE heartbeat traffic.
  - `test_websocket_incremental_and_turn_state`,
    `test_websocket_previous_missing_and_stale`,
    `test_websocket_fallback`, `test_websocket_cancellation_closes_socket`:
    handshake/account headers, fragmented messages, Ping/Pong, prefix reuse,
    connection-local turn state, stale reconnect, cache miss, fallback before
    and after visible text, actual loopback socket termination on cancellation.
- `src/provider/protocol_tests.rs`: matching provider/model continuation,
  mixed historical custom/function types, sparse argument timing and raw
  custom bytes, Anthropic budgets and adjacent tool results, Codex rate-limit
  hints and fatal error classification.
- Original Chat regression gate and Rust transport tests are preserved.

These are independent offline assertions rather than a claim that every
assertion across the original Python suites was ported.

## Validation (macOS)

- cargo fmt / strict Clippy: pass.
- cargo test --locked: 61 passed.
- cargo build --locked: pass.
- cargo build --release --locked: pass, 18.18 s wall (first release build
  in this worktree), 5,958,128 bytes. This is a Rust checkpoint measurement,
  not a matched-feature comparison against Zig.
- tests/test_loop.py: 3 passed.
- tests/parity/test_provider_streaming.py: 17 passed (43.679 s).
- tests/parity/test_provider_protocols.py: 12 passed (20.900 s).
- tests/test_migration.py: 14 passed, 1 error: the expected sibling
  reference path in this worktree does not exist.
- python3 scripts/migrate.py check: fails at that same missing reference path.
  Direct invocation of the unchanged Migration object's inventory/check
  with its in-memory reference set to the pinned absolute repository
  returned inventory (166, 45), then failed on the pre-existing due case
  `transport.cancel-dns-connect` (no tests). No plan or ledger edits.

## Remaining evidence and integration obligations

- The checkpoint's native pending TCP connect cancellation case is still
  open; real loopback DNS/TLS/socket cancellation and an owned connector
  future do not prove that condition. Native Linux/Windows and WS over
  verified TLS/HTTP proxies have not been independently exercised in this
  branch. Proxy scheme limitations in provider-streaming-review.md remain.
- WS transport metrics currently report decoded message bytes, not the
  complete reference frame-level/persisted transport diagnostics. The
  nonblocking idle probe uses the library's buffered frame reader; exact
  native partial-frame preflight, reconnect-attempt accounting, and
  handshake fallback-within-attempt differ from the pinned implementation.
  SSE fallback is a separate immediate attempt and emits a retry event.
  Full history is used on prefix/property mismatch; explicit Session
  reset/compaction/scope invalidation and transport metadata need integration.
- The CLI adapter is not service discovery or actual login support. Config
  precedence, real Codex credential refresh/reread after 401, provider key
  hints, cache-key lifetime and service catalogs belong to config-auth.
  No live credentials or endpoints were used.
- Persistent records, legacy reasoning/phase migration, resuming and
  forking, child and llm configuration inheritance, compaction/summary
  retry, tool-free structured requests, image blocks, user-facing
  error/transport events and TUI/CLI options require the owning worktrees.
  This branch retains the prototype single-Run Step restriction.
- Provider-specific malformed/large response and WebSocket edge cases,
  cross-platform behavior, and the remaining pinned unit-test and
  test_stream_idle.py combinations need further differential coverage before
  acceptance. Keep the existing case ownership/due dates and review assertion
  equivalence before changing the evidence map.
