# Provider

Suggested branch: `migration/provider`.

Read and follow [shared instructions](common.md) first.

Implement the remaining Provider protocols and complete the existing Chat Completions foundation. The checkpoint already uses Hyper, rustls, Hickory and current-thread Tokio. Do not restart the transport-library selection unless a concrete failing contract requires it.

Reference:
- `src/provider.zig`, `src/provider/`
- `docs/providers.md`, `docs/codex.md`
- ADRs 0011, 0017, 0020

Implementation order:
1. Review the existing streaming implementation and open obligations in `migration/provider-streaming-review.md`. Preserve transport regression tests; do not claim unverified native cancellation behavior.
2. Define portable messages, replies, usage, stream events and provider/model-tagged reasoning continuation.
3. Implement OpenAI Responses, Anthropic Messages, Codex Responses SSE and Codex WebSocket with fallback, using synthetic fixtures.
4. Keep common request execution, retry, cancellation, continuation and usage semantics consistent while isolating wire-specific encoding and decoding.
5. Validate request fixtures, normal responses, tool call assembly, completion and error paths.

Use explicitly resolved configuration and synthetic credentials; config discovery, credential storage and Session persistence belong to other worktrees.

Tests: `test_providers.py`, `test_codex.py`, `test_codex_websocket.py`, `test_stream_idle.py`, `test_effort.py`; preserve existing streaming tests. Record deferred resume, compaction, image and UI integration assertions.

Primary file ownership: `src/provider.rs`, `src/provider/`, `tests/parity/test_provider_*.py`.
