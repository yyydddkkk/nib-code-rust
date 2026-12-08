# macOS-first remaining work

This is a development roadmap, not an acceptance record. Native Linux and Windows checks remain deferred as requested; keep existing fixtures and the final cross-platform gate intact. Base: `72cffe0`.

## Current product gaps

| Area | Existing implementation | Remaining work |
| --- | --- | --- |
| Provider | Typed Chat, Responses, Anthropic, Codex SSE/WS and resume | Complete reference cases, summary wire semantics, native pending TCP cancellation evidence, authentication/transport differences |
| Session | Durable context, compaction, resume, opt-in snapshots | Exact record timing/error schema, context/prompt parity, committed output and recovery cases |
| Run and files | Pure QuickJS, bounded preview and recording, independent workspace library | Explicit capability boundaries, full result/record compatibility and reviewed integration |
| Platform/background | Fixture ownership and mock lifecycle | Actual user-controlled lifecycle integration, task delivery and resource guarantees remain outstanding |
| Extensions | Frozen opt-in metadata/skills | External capability integration remains unbound; preserve explicit selection |
| Replay/images | Read-only replay and reference adapters | Explicit user attachments, wire placement, record and presentation parity |
| TUI | Editor, transcript, resumed history | Original layout/interaction cases, model selection and UI integration |
| CLI and release | Typed parsing, offline artifact checks | macOS packaging, performance measurements, reference test inventory closure |

## Next implementation batch

- `m18`: explicit user-selected image attachments, reference storage and provider wire handling, with synthetic fixtures.
- `m19`: Session attempt metrics and durable record integration, based on actual transport reports.
- `m20`: tool-free summary request semantics and offline provider compaction tests.

Integrate independently reviewed commits, retain existing regression assertions, and run the current macOS offline tests. Subsequent work should be driven by specific outstanding reference cases and user-visible behavior, not estimated percentages. Do not claim full parity from mock fixtures. Keep actual host execution and external integrations explicitly outstanding until their contracts and safety boundaries have been reviewed.

## Readiness

Run format, strict Clippy, Rust tests, debug and Release builds, and all current offline Python tests on macOS. Compare release measurements only on matched workloads and features. The maintainer owns acceptance; native TCP cancellation evidence is still an open gate. No installation replacement or release publication is part of this batch.
