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

# Native Linux follow-up — current slice review

Baseline: Zig 0.34.0, `87d4578afce2723267de4599b8df178185e200c8`. The preceding Chat streaming slice was accepted with maintainer authorization in `719203a`. This review is for `provider-protocols` only. Independent read-only audits compared `responses.zig`, `anthropic.zig`, `codex_ws.zig`, `websocket.zig`, `test_providers.py`, `test_codex.py`, and `test_codex_websocket.py` with the existing Rust wire and test suites. `cases.json` now lists the current evidence and concrete later-slice owners rather than attaching an entire integration script to a narrow wire gate.

## Implemented and tested

- Reused the original Chat timing fixture for the nine Codex SSE cases (`CodexStreamingTests` in `tests/parity/test_provider_protocols.py`), retaining the pinned partial-byte, heartbeat, reasoning, idle, request, and replay semantics. The original Chat cases retain their assertions. Codex effort wire checks cover all nine values, implicit default, and both model classes for `off`. The requested-vs-effective Step label mismatch (`off` versus `none`/`low`) is explicitly due with Session effort and record behavior; it was not mistaken for a wire failure.
- Responses request encoding now includes the exact custom Run grammar, skips empty developer system messages, resolves explicit thinking without an effort to `medium` (Anthropic uses `high`), and retains an assistant phase independently of opaque continuation. Replay tests cover raw custom code including escapes and legacy arguments unchanged, full normalized output with server fields removed, two independently restored reasoning items, output/refusal text, same-service/model compatibility and portable phase when replay is not possible. Chat removes this field from its own wire format.
- Codex response errors now retain distinct terminal/transient/rate-limit and continuation classifications, bounded UTF-8 rate hint, previous-event metadata on malformed input and actual index on a semantic out-of-range event, and explicit incomplete-stream detail. Authentication errors continue to use a credential-safe generic hint rather than echoing untrusted auth rejection bodies. Real loopback tests cover temporary and truncated visible replies, terminal errors, 30ms retry, exhausted 20ms retries, and cancellation of a 10s backoff. No real credential or endpoint is used.
- Sparse Responses argument timing (indices 70–72) now retains initial nonempty and final-only samples; non-Run calls are filtered only from the report. Anthropic incomplete tool inputs cannot execute, `max_tokens` is a terminal classification even if a block is unfinished; adaptive/managed effort, restored signed content, paired results and usage tests cover the relevant wire contract. A legacy reasoning-only Anthropic adapter retains the existing same-model signature replay plus portable text; exact legacy record conversion remains session-log. The original reference only serializes full Anthropic output continuations, so this adapter is a documented Rust compatibility choice.
- Built-in provider definitions are unique; exact service-specific headers and cache identity, custom three-protocol round trips and keyless requests, safe 401 hints and `max_output` wire behavior are asserted. Readable Codex summaries are opt-in, default omits reasoning, and a real streamed >100KB opaque item is replayed without showing it to the user. Catalog selection/credential refresh remain config-auth.
- Codex WebSocket now retains one connection across Turns while clearing old turn-state, supports turn metadata arrays from events, and checks ordered input/output prefix with structural property equality. Idle preflight replaces a closed/partial connection before sending within the same attempt. Tungstenite can buffer a partial control frame ahead of a completed response, so a small raw boundary observer reuses its frame-header parser without retaining payloads. The original partial-control fixture failed with only one handshake before this change; 12 repeated pairs of stale/partial fixtures passed afterward. Explicit tests cover closed, stale after send, stale twice, mid-output, queued pings, invalid server frame types, unknown continuation, and safe incremental-only previous-response replay. A mapped native PTY probe retains the reference >50s real idle boundary (Windows needs native equivalent evidence at final parity).
- No-output WS protocol/handshake fallback now happens within the same attempt, clears argument timing and switches to SSE; visible fallback uses the ordinary 1s retry and persists SSE for that Session. Resetting cache identity resets that degradation. Tests prove no extra Retry event without visible output, sticky fallback on both following Steps and Fast routing, and a normal retry after visible output. Independent WS idle/content/request deadlines and both active and backoff cancellation are exercised against the same owned transport.

## Explicit remaining work outside this slice

- Provider configuration and auth refresh/login, raw effective effort and catalog rules (config-auth); multi-step effort scheduling and inherited cache route/summary behavior (session-context); exact persisted attempt/transport/error/phase/legacy Session schemas, statistics and diagnostic records (session-log). Rust still stores native `continuation` rather than Zig's exact opaque `reasoning.data` record representation. Earlier per-attempt record tests remain evidence for later owners rather than silently dropping their original assertions.
- Original tool capability, rerun, Run record/legacy declaration assertions (sandbox-run); host process cleanup and isolation (platform-process); child Session and LLM request/JSON schema/fork inheritance (background); image payloads and replay (replay-images); native TUI, `/fast`, `/usage`, first-run flows (tui); CLI active provider help (cli-release). Matched benchmark and cross-platform release evidence remain final-parity. The original Zig `Run` tool description is intentionally not advertised beyond actual Rust capabilities in this wire slice.
- Rust uses serde structured equality rather than copying Zig's serialized object member order and borrowed-scratch implementation. It retains provider-specific auth redaction, stricter malformed response validation, and known bounds. Wire payload structure, relevant error/replay classifications and request/response completion are the acceptance contract, not byte-for-byte implementation internals.

No slice acceptance is implied by these changes or by a passing symbol check. The final protocol migration gate is running; results will be appended after completion. No existing installation, reference worktree, credentials or release publication has been changed.

Native Linux validation: `python3 scripts/migrate.py check` passed on this implementation: formatting, strict Clippy, 181 default Rust tests plus the explicitly run native pending TCP cancellation fixture, Debug build, 3 loop tests, 18 migration runner tests, all 17 previously accepted Chat streaming tests (42.831s), and 42 multi-protocol black-box tests (133.502s, including the 51s idle socket probe). All 35 protocol-slice case groups and 41 previously accepted groups have passing evidence paths. Additional Session/TUI regressions are running. Maintainer acceptance is separate.

Additional affected-path regressions passed: Session log (6), Session metrics (8), provider summary (4), and native TUI (25), 43 tests in isolated homes. A new actual WebSocket upgrade fixture through HTTPS CONNECT and two separately verified TLS hops also passed, checking proxied CONNECT and origin credentials are separated and that the completed report identifies WebSocket. Targeted strict Clippy passed after adding this test. The complete acceptance gate will rerun the enlarged Rust test population.

Native Release build: `cargo build --locked --offline --release` passed in 20.69s (incremental build with cached dependencies, 971,996 KiB build-process peak RSS), stripped binary 12,281,008 bytes. This is a Rust-only build measurement, not equivalent-feature Zig performance evidence. Full isolated local Release-script regression started, not a release publication.

The maintainer explicitly approved acceptance of this slice after the passing gate. All 26 Python scripts ran against the actual Linux Release artifact without any script failure: 350 cases, 346 passed, 4 platform skips, including the protocol and previously accepted streaming gates. The local macOS-only packaging/benchmark skips do not constitute native macOS evidence. Acceptance will rerun the complete current gate before recording progress.

Formal `migrate.py accept` completed successfully after rerunning the current gate (182 default Rust tests, native pending TCP fixture separately, 17 streaming and 42 protocol cases, 3 loop and 18 migration checks). The maintainer's review is recorded in `progress.json`.
