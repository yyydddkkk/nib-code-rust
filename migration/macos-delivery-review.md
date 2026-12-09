# macOS development artifact review

Implementation base: `d3e5970`. Pinned Zig reference: `87d4578afce2723267de4599b8df178185e200c8` (0.34.0). Host: Darwin/macOS 27.0, arm64; rustc 1.100.1, Zig 0.17.0. This is a verified development increment, **not** full port acceptance or a cutover candidate.

## Transport first

The previous 18- and 24-attempt loopback handshake probes are still the available native observations. Neither captured a continuously pending TCP handshake. Checked this host for an isolated fixture runner: no QEMU, Docker, Podman, Lima or Tart executable was available, nor a vmnet device available to the current user. Did not repeat backlog probes, send traffic to external targets, change routes/firewall or use elevated privileges. The outstanding prerequisite is an isolated native network fixture with a known pending connection, independent observation of that state, cancellation, and evidence that the kernel socket and owning runtime are released. Initial EINPROGRESS, DNS, TLS, and an injected pending connector future are not substitutes.

`python3 scripts/migrate.py status`: 166 source/build files and 45 reference scripts inventoried, 0/14 slices accepted. `python3 scripts/migrate.py check`: exit 1, `Migration stopped: due case transport.cancel-dns-connect has no tests`. The plan, cases and progress ledgers remain unchanged.

### First-slice assertion review

A read-only audit compared the 41 due case groups with pinned reference assertions; 40 have mapped tests, but mapping does not establish equivalence. The following changes address the strongest concrete gaps, not the entire gate.

| Reference behavior | Current evidence and remaining differences |
| --- | --- |
| `openai.zig:104–113`, `retry.zig:267–280` | Ordinary HTTP rejections now preserve complete UTF-8 detail up to 64 KiB, strip control characters and redact the request key. 401 retains the credential hint; forward-proxy error detail stays suppressed; malformed, incomplete and oversized detail is discarded. 429/5xx remain retryable. New `http_rejection_detail_is_bounded_and_preserves_status_class` covers 400, 429, 503, redaction and size. Existing 413 early-upload, 401 and retry-cancel tests retained. Exact diagnostic text and full pinned terminal error taxonomy still differ. |
| `retry.zig:233–246`, `openai.zig:367–390` | New `argument_only_stream_retries_with_fresh_timing_and_ordered_attempts` checks three attempts, 1/2 s retry notices, exact start/finish/retry order, data on all attempts, no visible text or reasoning, argument samples [1,2], fresh usage and final call identity. It tests actual loopback Chat transport, not a Codex replay or a count of individual OS reads. |
| `openai.zig:329–340` | General tool-free interactive request shape still missing; summary mode omits tools, not equivalent to an interactive request without tools. |
| `cancel.zig:33–52` | Existing deadline and transport teardown tests establish substantial cleanup evidence. Direct arbitrary-pending-work deadline cleanup and unchanged external cancel flag assertion not separately reproduced. |
| `idle.zig:150–160` | Existing deadline diagnostics tested; exact concatenation with prior protocol detail remains unverified. |
| Other mapped stream, metric, SSE and transport cases | Existing Chat wire, argument metrics, partial-header progress, retry/backoff, early rejection, connection reuse, established socket, DNS, TLS, proxy and WS fixtures run. Some record assertions are exercised in Session metrics and summary suites; exact reference assertion fidelity is not established for every case. HTTPS-to-proxy/SOCKS and sequential upload/response timing differences remain. |

New isolated `macos_transport_resource_soak` ran 64 cycles of eight reusable requests plus cancellation, then recovery (577 requests total). It asserts peer closure, no retained connection after cancellation, at most the listener and peer socket above baseline fd count at each cycle, and exact process descriptor baseline after teardown. Passed in 5.39 s. This is repeated ownership/resource evidence, not continuous long-duration RSS stability or native pending handshake evidence.

## Explicit user file workflow

`nib files <absolute-workspace> read <file> [<offset> <limit>]`, `tail <file> <lines>`, `diff <before> <after>`, and `replace <target> <candidate>` are offline product CLI commands. The first three use the existing bounded snapshot/inspection service. Replacement shows the diff and trailing-newline counts, requires an interactive terminal and exact `apply` confirmation, uses the approved candidate snapshot (not a later reread), and offers `undo` before exiting. EOF before confirmation makes no change; exiting after apply keeps it. Revalidation refuses ordinary intervening target changes before apply or undo. Writes preserve existing mode. No persistent rollback after exit, no model-side binding, no Session Run attribution, no new host process/network capability. Files must be within the human-selected trusted stable workspace, UTF-8, non-NUL, and at most 256 KiB; mutations require existing regular files and refuse symlink aliases and Unix hard-link targets. Canonical path and content/version checks are not an adversarial concurrent filesystem sandbox.

New `tests/test_user_files.py` exercises the actual binary, including nonterminal denial, PTY consent/decline/apply/undo/keep, external edits, candidate snapshot retention, permissions and path exclusions. Existing example and workspace tests remain intact. There is no corresponding direct CLI in the pinned Zig; this is an explicit user-controlled integration increment, not reference model-tool parity.

## Validation

- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked` (154 passed, one isolated test ignored in the default invocation), explicit resource soak (one more passed), `cargo build --locked` and example builds passed.
- Debug Python regression initially failed two PTY tests: a partial OSC clipboard escape and sending a model selection before the Turn was idle. Corrected synchronization, retaining all application assertions; three repeated full 20-case TUI suites and seven image cases passed. Release regression exposed a partial synchronized frame in a catalog assertion; the fixture now observes complete frames and waits for both expected entries. Three more complete TUI suites and seven image cases passed with the extracted release binary. No production TUI logic changed.
- Final complete Python regression against the extracted verified artifact: **310 tests across 26 scripts, all passed**, with `NIB_TEST_BIN` set to the extracted Release executable. The Python utility/fixture tests that target example drivers still use their debug examples; those are not product-CLI tests. Full run log: `target/macos-delivery.S1tz5L/release-regression-final.log`. This supersedes the failed partial regression attempts above.
- All regression child homes and workspaces are temporary; provider credentials are synthetic and servers are loopback fixtures. No installed nib credential/config/Session storage was read or changed.

## Build, package and matched microbenchmarks

Zig was built from a scratch `git archive` of the pinned source, with copied cached Zig dependency packages, fresh global/local build cache, isolated HOME and explicit output prefix (no reference modification). Rust was built in a fresh target directory with cached Cargo dependencies, isolated HOME and `cargo build --locked --offline --release`. Each build was immediately repeated with the same directories. This measures current build costs, not equal feature implementations; optimization, compilers, dependencies and linking differ.

| Measurement | Zig | Rust |
| --- | ---: | ---: |
| Stripped executable bytes | 5,126,464 | 10,204,992 |
| Cold local build, wall s | 89.96 | 27.75 |
| Warm no-change build, wall s | 0.33 | 0.18 |
| Build disk usage (du -sh) | 78 MiB local + 81 MiB global + 4.9 MiB output | 532 MiB target |
| Cached dependency package size (Zig only, separate) | 13 MiB | not measured |

Measured `scripts/bench_macos.py` workload definitions with a Zig output validator adapter (exact `42\\nundefined\\n` versus Rust JSON `logs == "42\\n"`). Two rounds in reverse order, 30 measured samples and three warmups per binary/workload/round, same host, isolated temporary homes. Wall time includes process spawn and /usr/bin/time wrapper; RSS is peak recorded by macOS time, not idle or working agent PSS.

| Workload | Zig p50 ms (rounds 1/2) | Rust p50 ms (rounds 1/2) | Zig p95 ms | Rust p95 ms | Zig/Rust p50 peak RSS bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| --version | 3.212 / 3.231 | 5.270 / 5.138 | 3.676 / 3.342 | 9.990 / 5.415 | 2,064,384 / 6,881,280 |
| js console.log(40+2) | 4.041 / 4.093 | 6.171 / 5.345 | 4.611 / 4.389 | 16.930 / 5.538 | 3,440,640 / 8,552,448 |

Rust's current binary is larger and uses more peak RSS on these two workloads. Rust cold build is faster in this experiment. The pure-JS CLI initialization and output formats differ. This is not evidence of whole-agent parity or performance. Reference scheduler, Recorder, prompt footprint and full active/idle agent workloads need equivalent integrated operations; Linux-specific memory scripts require their native runner. Reference build SHA256: `e14117d630a842de8f72239ee2c8d83752695959f1427b53705a63aac75d05a9`.

Local artifact directory (ignored build output): `target/macos-delivery.S1tz5L/artifact/`. `package_macos.py` and independent `release_artifact.py` passed; extracted file hash matches the manifest verification and `file` confirms arm64 Mach-O. `otool -L` lists only macOS system libraries/frameworks. No signing/notarization, publication or installation attempted.

- Archive `nib-aarch64-macos.tar.gz` SHA256: `09c3b1886f14beeece0ce8d5720316ac77c51d52d704f7acff1f94521884606e`
- Executable SHA256: `85880016df38374ea5e2be71886d16364d9e89820b1fe8e5aadd36f25b04870c`
- Raw observations: `target/macos-delivery.S1tz5L/matched-microbench.json`

## Remaining release blockers

| Area | Outstanding |
| --- | --- |
| Transport | Native pending kernel TCP cancellation, exact due-case assertion fidelity, unsupported proxy modes. |
| Run/files | Full reference Run result/record semantics, integrated model file and search operations with reviewed authority boundaries, durable Session-attributed rollback. |
| Platform/background | Existing fixtures and recovery bookkeeping are not live delegation, native external process execution or integrated scheduler parity. No unrestricted host execution added. |
| Extensions | Metadata and validated snapshots are not external MCP/web/plugin execution. |
| Session/provider/auth | Full case inventory and exact record, compaction, continuation, configuration/auth precedence and error semantics audit outstanding. Existing regression coverage not sufficient for all reference behaviors. |
| TUI/replay/images/CLI | Remaining reference interaction, legacy record/attachment and UI behavior equivalence, Lite and update/installation workflows. |
| Resource/performance | Sustained full-agent resource evidence, comparable scheduler/Recorder/prompt/active-agent workloads. |
| Distribution | Signed public release, native Linux/Windows verification and separately authorized cutover. |

No acceptance recorded; maintainer review remains independent. This artifact can be inspected and tested locally, but is not ready to replace the installed Zig nib.
