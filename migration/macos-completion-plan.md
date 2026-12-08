# Completion plan (macOS first)

Starting point: `aa80938`. The plan is a development checklist, not acceptance. Keep the pinned inventory and case ledger intact. The maintainer reviews acceptance; native Linux/Windows are deferred, not passed.

| Order | Work | Exit evidence |
| --- | --- | --- |
| 0 | Audit source/test inventory and remaining behavior gaps | Explicit case-level evidence and unresolved assertions |
| 1 | Native transport cancellation and lifecycle | Pending kernel TCP handshake, cancellation and release; separate DNS/TLS/proxy/WS evidence |
| 2 | Run lifecycle and bounded runtime integration | Durable commit, cancellation, result and replay tests |
| 3 | Explicit user file workflows | Read, preview, authorized change and rollback tests; reviewed isolation |
| 4 | Platform/background lifecycle | Ownership, cancellation, recovery, bounded resource and delivery evidence; no unrestricted execution |
| 5 | Extensions | Local catalog, snapshot, opt-in and lifecycle validation; external execution remains distinct |
| 6 | Session compatibility | Fork, compaction, history recovery, record and attachment fixtures |
| 7 | Provider/config/auth | Protocol, catalog, precedence and isolated credential fixtures |
| 8 | TUI/CLI | User interaction, error paths, PTY and machine output |
| 9 | Replay/images | Reference formats, storage, recovery and preview |
| 10 | Integrated macOS tests | Format, strict Clippy, Rust/Python offline suites, long-running resource checks |
| 11 | Matched performance | Repeated same-host feature-equivalent workload measurements |
| 12 | Release and review | Verified local package, compatibility and gap report, maintainer review |
| 13 | Deferred platform and cutover | Native Linux/Windows checks and separately authorized installation replacement |

## Current transport result

Rechecked the first gate. The ledger has 79 cases, of which 40 have mapped tests; of the first slice's 41 due cases, 40 have mappings. Mapping is not assertion equivalence. A bounded local socket experiment on macOS used IPv4/IPv6 loopback, listen backlogs 0, 1 and 2, four nonblocking connections each, and a readiness window up to 500 ms per connection. Of 24 attempts, 21 connected and 3 reset. None stayed pending; no native handshake cancellation evidence obtained. Existing owned connector, DNS and TLS tests remain distinct. The gate remains blocked; do not map a substitute as native evidence. A controlled isolated native network fixture is still needed.

## Current safe integration increment

Explicit `nib session fork <id>` creates an inactive history branch without contacting a Provider or starting a child task. It preserves the parent bytes, effective model and cache route, rejects damaged or locked parent histories, does not copy task state, and represents historical images by metadata placeholders. This is user-controlled history creation, not full child-agent lifecycle parity. Added offline fork/resume and torn-parent tests. Format, strict Clippy, 152 Rust tests, debug build, 13 Session compatibility, 6 Session log and 30 CLI/release Python tests passed. No full new Python run for this increment.

No acceptance or installation changes. Remaining host capability and external execution integration require separate reviewed contracts; do not count fixture-only implementations as completed product features.
