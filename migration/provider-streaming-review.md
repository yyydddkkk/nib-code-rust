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
