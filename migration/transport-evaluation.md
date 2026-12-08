# Provider transport evaluation

Status: direct Hyper integration implemented and locally validated, not parity acceptance. The experiments used loopback HTTP mocks and no live providers. Measurements are on macOS arm64 with Rust 1.100.1, stripped release binaries and thin LTO. The harnesses are local experiments under the ignored `target/` directory; they are not the production acceptance tests.

## Measured results

| Harness | Release bytes | Initial release build | Accepted TCP sockets for two requests |
| --- | ---: | ---: | ---: |
| ureq with pooled Agent | 3,740,576 | 15.03 s | 1 |
| System libcurl Multi | 341,776 | 2.12 s | 1 |
| Async reqwest + rustls + Hickory | 5,248,816 | 19.42 s | 1 |

The current attempt-local ureq design used two sockets instead of one. System libcurl's size excludes the system HTTP/TLS/resolver libraries; reqwest's initial build included dependency downloads, unlike the other cached builds. These are not matched whole-agent performance comparisons. The Rust ureq-based agent before the metrics change was 5,130,672 release bytes (warm release build 4.64 s).

A paced 1 MiB upload was rejected by the local server after receiving 16,384 bytes. ureq received the rejection after roughly 1,532–1,544 ms and sent the full upload. Multi returned the rejection in 23–24 ms and stopped the upload at 16,384 bytes. Reqwest also returned the rejection in 23–24 ms, but continued uploading in its connection task unless the body producer cooperatively stopped. With cooperative abort the server observed only 16,384 bytes and connection closure 12–13 ms after rejection. Established-socket cancellation was verified by server-side EOF, not merely client future completion.

## Initial decision

Evaluate async reqwest with rustls and the asynchronous Hickory resolver as the production candidate, behind the existing synchronous Provider trait and a current-thread Tokio runtime. This is preferred to system libcurl because of the single-binary distribution goal and consistent TLS/resolver dependencies across platforms. It is not a claim of lower memory or better performance. Keep the runtime scoped to HTTP transport, not the Session or QuickJS execution loop. The additional runtime is justified only if actual transport tests establish the improved behavior.

- Reuse one HTTP client per Provider and require actual socket reuse in regression tests.
- Stop a request body producer when an early HTTP status is received; retain the received status and bounded sanitized detail. Test an actual partially uploaded body, not only a rejection before `100 Continue`.
- Preserve all earlier SSE, deadline, retry and usage tests, and attempt instrumentation.
- Pending DNS/connect and TLS cancellation cleanup are not established by either experiment. Hickory avoids default blocking system resolution, but shared DNS tasks and connection teardown require separate verification; do not mark those cases complete merely because a future can be dropped.
- Partial-header byte activity and explicit completion versus HTTP framing completion also need to be reviewed against the pinned reference. Do not weaken the existing idle and completion tests.

The native libcurl Multi alternative remains available. Its small system-linked harness is not evidence of a small independently distributable Linux/macOS/Windows artifact. A bundled c-ares-enabled build would require distinct measurement and distribution validation.

## Final transport selection for this slice

Reqwest's public interfaces do not expose partial header reads. The production candidate now uses its underlying Hyper ecosystem directly: hyper-util HTTP/1 pool, hyper-rustls, Hickory and current-thread Tokio. The custom connector observes TCP byte activity and decrypted header boundaries, not payload logs; decoded body progress remains separate. Failure/cancellation drops the client and runtime, rather than using a fixed cleanup grace interval. Plain HTTP proxies, authenticated forwarding and HTTPS CONNECT are tested; unsupported matched schemes fail explicitly. The normal byte-idle activation boundary is successful local flush of the request, or the first decrypted response byte if the server replies during upload. This concurrent early-response boundary is not identical to Zig's sequential implementation.

The resulting full Rust prototype release artifact is 5,574,336 bytes (incremental dependency build 7.91 s), compared with 5,986,992 bytes for the preceding reqwest prototype. Both are macOS builds, not full-agent parity comparisons. All offline tests passed including actual connection reuse, early upload rejection, partial header deadlines, certificate-verified TLS over CONNECT and actual Hickory cancellation with UDP socket release. Native continuously pending TCP establishment was not reproduced on this host; the cancellation test uses an owned pending connector future and must not be described as a kernel handshake test. See [review](provider-streaming-review.md).
