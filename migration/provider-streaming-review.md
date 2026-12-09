# Provider streaming review (in progress)

Baseline: Zig 0.34.0, `87d4578afce2723267de4599b8df178185e200c8`. No slice has been accepted.

## Implemented

- Chat Completions SSE text, reasoning, fragmented tool arguments, usage and explicit `[DONE]`; non-stream JSON compatibility retained for the original mock loop.
- Independent byte/content/request deadlines, retry up to five attempts, visible-delta replay boundary, cancellation during established socket I/O and backoff. Bounded decoding and controlled error output.
- Attempt-local metrics with Step-relative clock, byte/content counts and gaps, argument progress samples (1,024 per slot, 32 retained in final record), sparse binding and run filtering. Attempt activity is observable before retry notices. Persistence remains a later slice.
- Minimal JSON Session events, effort flag, stdin prompt, completed-Step commit boundary. Environment limit settings are adapters, not the full Zig configuration contract.
- Reusable Hyper HTTP/1 pool + rustls/Hickory, scoped to current-thread Tokio. Custom observed connector counts raw header-stage reads (including TLS) separately from decoded body bytes. Plain HTTP proxy forwarding, Basic proxy authentication, HTTPS CONNECT and verified TLS, pooling and NO_PROXY tested. Unsupported matched proxy schemes fail explicitly.
- Local request-flush boundary activates byte/content idle monitoring; early decrypted response activates it even during concurrent upload. Absolute request timeout covers the entire attempt. Content clock stays anchored to attempt start. Tests exercise slow upload, delayed resolution, early partial response and independent deadlines. This is not a claim of identical sequential send/receive internals.
- On failure/cancellation, destroy the runtime-owned client, pool and asynchronous tasks before returning; rebuild lazily. Actual loopback Hickory DNS UDP socket release, pending TLS closure, owned pending connector future destruction, and established socket closure are tested. Successful requests preserve reuse.
- Migration runner validates artifact ownership, case due dates and test evidence, isolates subprocess environments, and can rerun gates after final acceptance.

## Local validation

On macOS: format, strict Clippy, 56 Rust tests, debug build, 3 original loop tests, 15 migration runner tests and 17 streaming black-box tests all passed (91 tests). Release build passed, 5,574,336 bytes, 7.91 s incremental dependency build. Early HTTP rejection regressed during the first Hyper integration; after pausing writes at the observed rejection status line the original targeted test passed 30 consecutive runs, then 20 more after the upload timing change, and the full suite passed. No original assertions were removed. All runtime tests use offline mocks or pure computation. See [transport evaluation](transport-evaluation.md) for the measured alternatives.

## Remaining current-slice evidence and limitations

- Native pending TCP connect cancellation remains unverified. A separate loopback experiment on macOS Darwin 27.0.0 tried 18 nonblocking connections against backlog 0/1/2 listeners (IPv4 and IPv6). Seven connected, eleven reset, and none remained pending after the readiness check. Initial EINPROGRESS is not proof of a pending handshake. No reliable native test was added. The owned connector future and actual DNS/TLS tests are not a substitute for this specific condition. A controlled native Linux runner or an equivalent isolated network fixture is needed. The due case stays open.
- HTTPS-to-proxy and SOCKS schemes are explicitly unsupported; plain HTTP proxies carrying HTTPS CONNECT work. Proxy discovery precedence and native platform compatibility require review against the reference. The concurrent early-response timing boundary differs from sequential Zig behavior; no exact scheduling parity claim.
- Protocol-neutral continuation, full JSON reporting and persisted records remain partial. The implementation retains Chat-specific Message representation. Later assigned integrations must not be treated as migrated.

`migration/cases.json` records the evidence and the outstanding current-slice case. The passing tests are not a completed parity gate. This review does not approve or advance the slice. The reference and installed Zig nib remain unchanged.

## Follow-up wire and native fixture review

Re-audited the nine Chat variants of `test_stream_idle.py`, both Chat consistency/rejection cases from `test_providers.py`, and the pinned `openai.zig` request-body and `idle.zig` first-read tests. The observable Chat wire cases retain their original assertions. Persisted metrics and Codex variants have their own later-slice ownership; `test_session_metrics.py` already exercises several record scenarios but does not change that ownership.

- The shared Chat encoder now treats tools, output limit and thinking independently. It omits an absent assistant content field instead of serializing `null`; nonempty and explicitly empty strings are still retained. Provider/model provenance and the durable record representation are unchanged. The exact tool-free JSON body, enabled/disabled thinking, matching and foreign reasoning, and bounded summary shape are asserted. The Session loop, compaction and resume tests independently require omission on the wire while preserving explicit null in the original records.
- The SSE parser trims all trailing carriage returns, as the pinned parser does. An empty streamed argument is not recorded as a zero-byte arrival sample. The first-body timeout test now asserts the actual error name, prompt return, zero body bytes and absence of first-data/gap measurements. Added case-map links to these tests and the existing retry ordering and request-deadline cleanup tests; no cases were removed or moved.
- Added `native_pending_tcp_connect_cancellation_releases_socket` as an explicitly ignored, opt-in native Linux fixture. It uses only a bounded loopback listener and owned sockets; it requires observation of the real request's owned kernel socket in `SYN_SENT` for at least 200 ms before cancellation, then asserts a canceled result, prompt return, released runtime, closed descriptor and no remaining pending socket. No external targets or machine-wide networking changes. The fixture compiles on macOS, but was **not executed on Linux**. A Linux runner with `/proc` and an accept-queue policy that leaves the connection pending is required. It fails if that state is not observed; the case remains unmapped until the native run and review.

Native fixture command (on a suitable isolated Linux host, no privileged changes):

```sh
cargo test --locked native_pending_tcp_connect_cancellation_releases_socket -- --ignored --test-threads=1
```

`migrate.py check` still stops at `transport.cancel-dns-connect`. Do not remove the ignore or map the native test as passing evidence until it has been run and reviewed on Linux; the local gate and native platform acceptance remain separate. The generic tool-free encoder now has direct exact-shape unit evidence, but later public LLM integration is not implemented by this change. Remaining retry/diagnostic classifications, proxy/platform differences and later-slice integrations still require review. No acceptance, reference changes, installation or publication.

Validation on macOS arm64: `cargo fmt --check`, `cargo check --locked`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked` (161 passed, two explicitly ignored: existing resource soak and the new native fixture), `cargo build --locked` and all 315 Python tests across 26 scripts passed with the updated debug binary and isolated mock environments. This includes 17 streaming gate cases and the loop/Session record regressions. `cargo build --locked --release` passed (17.43 s warm build, 10,187,728-byte local binary); not a matched Zig benchmark or release approval. The official `python3 scripts/migrate.py check` still exits 1 on the unmapped native TCP case; `status` remains 0/14 accepted.
