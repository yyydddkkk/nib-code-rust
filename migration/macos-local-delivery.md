# macOS arm64 local delivery

Pinned Zig reference: `87d4578afce2723267de4599b8df178185e200c8` (0.34.0). Implementation base: `7ded9bf`, plus the follow-up provider and terminal changes in the working tree. This is a macOS-focused development delivery. Native Linux/Windows verification is deferred, not passed; formal migration acceptance and cutover are unchanged.

## Product behavior

- `src/cli/macos_prompt.rs` follows `cli/input_mode.zig` / `cli/ask_prompt.zig`: when a canonical macOS terminal lacks `IUTF8`, enable it for the one-line `ask` prompt, then restore original attributes and signal dispositions before opening a Session. SIGINT, SIGTERM, SIGHUP and SIGQUIT request interruption via a lock-free atomic; the reader restores the terminal and reinstates the prior signal disposition before raising the signal. Already-correct and noncanonical terminals are unchanged. Native PTY evidence checks exact Chinese UTF-8 erase, restored terminal attributes and process signal termination (SIGINT, SIGTERM, SIGHUP); SIGQUIT handling shares the same path but was not independently tested.
- `src/cli/status.rs`, `src/main.rs` follow the one-line interactive path of `cli/turn_activity.zig`: delay transient status until 350 ms, show waiting/thinking/preparing response/retry/script/working phases, update elapsed seconds and clear the status on completion/cancellation. The status worker is joined before final output or errors. Interactive ask does not leak intermediate model text or Run output into its screen; it writes the final answer with exactly one terminating newline when needed. Explicit prompt, redirected and JSON behavior remains unchanged. Native PTY tests exercise a real mock SSE Turn with a bounded pure JS Run and SIGINT cancellation. The pinned external-command/agent/background phases are not claimed; no new model host capability is introduced.
- `scripts/package_macos.py`, `scripts/install_macos.py` produce and install verified local archives without network or changes to the installed version. The installer requires a caller-selected existing directory, verifies archive and executable hashes and Mach-O header, and uses atomic no-replace publication under the separate name `nib-rust`. Existing `nib`, existing `nib-rust`, symlinks, checksum failures and failed staging cannot overwrite the installed Zig binary. Tests use temporary directories. The actual release was staged under the ignored target directory and smoked with an isolated home. Checksums verify integrity, not signature/authenticity; no update service or public installer parity is claimed.

## Artifact and measurements

- Local directory: `target/macos-ready.IA2TQh/`
- Archive: `artifact/nib-aarch64-macos.tar.gz` (SHA256 `f903b4538f0681f41cf9d143a1be03a82012197c0342d577a28263ac88dabfe4`).
- Staged executable: `installed/nib-rust` (SHA256 `13f612c7951c73ee09610829c793853fc7aed768c8b3fa562317f152bb8dce8e`). Independently verified archive and extracted hashes agree; `file` confirms arm64 Mach-O, executable mode 0755, `otool -L` lists macOS system libraries/frameworks only. `--version` prints `nib 0.1.0` and `js '6*7'` returns value `42` in a temporary home.
- `cargo build --locked --release`: 14.99 s incremental warm build; binary 10,204,176 bytes. The local unsigned archive is about 4.3 MiB.
- `scripts/bench_macos.py`: 30 samples and three warmups, isolated homes, process wall time including spawn and time wrapper, peak RSS. Version p50/p95 5.282/5.792 ms, p50 peak RSS 6,963,200 bytes; pure JS p50/p95 5.614/7.281 ms, p50 peak RSS 8,634,368 bytes. Raw observations in `microbench.json`. This is a local Rust measurement, not a matched full-agent Zig parity comparison.

## Remaining scope

The maintainer requested macOS work first and will separately handle Linux. The native Linux pending-connect fixture in the provider follow-up remains ignored/unmapped pending its real native run; do not waive that requirement or advance `progress.json`. Existing Session, Provider, pure Run, TUI and explicit file workflows are exercised locally. Full host-tool integration, live background/delegation, external extension execution, Lite/update parity, exact reference-case coverage and feature-equivalent full-agent benchmarks remain incomplete, even on macOS. This package supports side-by-side trials, not replacement or publication of the existing Zig release.

## Completed native validation

- `cargo fmt --check`, `cargo check --locked`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked` (161 passing, two isolated tests ignored), `cargo build --locked`, and `cargo build --locked --release` passed. `Cargo.lock` is unchanged.
- Complete offline regression against the extracted release binary: **317 Python tests across 26 scripts passed** (including both native PTY additions, 17 streaming cases and the Session compatibility suite). Example-driver tests target their debug fixture drivers. After adding the local installer, its updated package/installation suite passed all four cases, including two new cases (319 distinct currently exercised Python tests). Logs: `release-regression.log`, `install-regression.log` in the artifact directory.
- Explicit 512-cycle macOS transport descriptor/socket soak: passed in 41.32 seconds (4,609 requests, per-cycle descriptor bounds and exact final descriptor baseline). Log: `resource-soak.log`. This is native connection reuse and established-request cleanup evidence, not pending TCP SYN cancellation proof.
- `python3 scripts/migrate.py status`: 166 reference source/build paths, 45 reference Python scripts inventoried; 0/14 slices accepted. `python3 scripts/migrate.py check`: still exits 1 at the intentionally unmapped `transport.cancel-dns-connect`. The maintainer's platform scope decision does not modify the formal ledger.

No real model calls, credential/config/Session access in the installed Zig store, publication, or replacement. All runtime tests use isolated homes and local mocks.

## First-run sign-in and Codex CLI reuse

A later user trial exposed the missing unauthenticated startup path. Native interactive `nib-rust` now opens the first-run provider guide on a typed missing-provider error. Invalid choices reprompt; the chosen API-key service is persisted, with terminal echo disabled before the key prompt. Empty input and SIGINT cancel before creating a Session or writing credentials. The key is only stored in the separate Rust auth store. Noninteractive and explicit resume errors retain their existing semantics; the installed alias uses `nib-rust login` in the missing-provider diagnostic.

The first-run Codex option explicitly offers reuse of the local Codex CLI login and displays the source home and resolved service endpoint before confirmation. It probes the default CLI auth store only after the user's affirmative consent, never copies its tokens, and persists `reuse_codex_cli = true` and the selected provider/model in the Rust config. Subsequent launches reuse that store; explicitly supplied `CODEX_HOME` always takes precedence. Until opt-in, the development default remains isolated. Set `reuse_codex_cli = false` to disable the fallback. The independent Zig nib store remains untouched. Real OAuth browser sign-in/token refresh is still not implemented; a reusable CLI token must be valid for real model requests.

Synthetic native PTY cases exercise pristine cancellation (menu/key/SIGINT), correct hidden API-key entry and model request, Codex consent decline/accept, reuse without copying or rewriting CLI auth data, request authentication to a loopback mock, restart and explicit home precedence. No actual credential files were inspected or real model endpoints contacted in validation.

Updated release artifact: `target/macos-login-reuse.xmXM5k/artifact/nib-aarch64-macos.tar.gz` (archive SHA256 `ce5a6e0baf03b471585f2d5eb558f1450a74c4d11e87c8e5f35e56a6fe8d9935`, executable SHA256 `5982f2fd2855a9339908f97b2bbf3ce24316ff81e712e609113c4f7d94611a0c`). With the user's explicit request to launch the Rust alias, the known previous `~/.local/bin/nib-rust` build was atomically upgraded after checksum validation; `~/.local/bin/nib` is unchanged. The prior local artifacts remain available. No parity acceptance or public release.

First-run increment validation: format/check/strict Clippy, 161 Rust tests, Release build and archive verification passed. The updated release passed all seven config/auth tests; the actual installed `nib-rust` passed all 25 native PTY tests and 16 provider protocol tests with isolated synthetic homes. One old PTY expectation was updated to require the actual alias in unavailable-provider errors; the error still preserves the original provider and log. Formal migration check remains blocked by the previously documented native Linux evidence case.

## Current installed-binary comparison

Measured on the Apple M5 (24 GiB, macOS 27.0 arm64). The actual installed Zig binary reports 0.35.0 (`2d60b66951379f50001ce791b049524cfcad1b03fc03230d96016f455321199f`), whereas the migration pin is 0.34.0; the installed Rust binary reports 0.1.0 (`5982f2fd2855a9339908f97b2bbf3ce24316ff81e712e609113c4f7d94611a0c`). Also measured the pinned Zig scratch build. All processes used new temporary homes and explicit synthetic credentials/endpoints, never the live installations' data. CLI workloads used 60 samples (two 30-sample rounds in reverse order, three warmups per round); wall time includes process creation and the macOS `time -l` wrapper. Each model workload used a loopback SSE mock with no artificial inference delay, with exact final text, request count and semantic Run result checked. Different record/wire schemas remain; this is not full-feature parity. TUI memory is median per-process RSS from three native controlling PTY runs, five samples in each idle and waiting-for-model phase; these are not PSS measurements.

| Metric | Installed Zig 0.35 | Rust 0.1 | Pinned Zig 0.34 |
| --- | ---: | ---: | ---: |
| Executable MiB | 4.90 | 9.88 | 4.89 |
| `--version` p50 / p95 ms | 3.44 / 3.63 | 5.68 / 6.01 | 3.74 / 10.20 |
| Pure JS p50 / p95 ms | 4.38 / 6.09 | 5.87 / 6.33 | 4.34 / 4.56 |
| One-Step SSE ask p50 / p95 ms | 5.29 / 5.81 | 21.15 / 31.36 | 5.32 / 5.67 |
| Two-Step (pure Run) ask p50 / p95 ms | 6.03 / 6.39 | 35.61 / 54.94 | 6.10 / 6.48 |
| One-Step first text p50 ms | 4.75 | 10.49 | 4.73 |
| Two-Step first final text p50 ms | 5.46 | 24.67 | 5.52 |
| `--version` peak RSS p50 MiB | 2.00 | 6.61 | 1.97 |
| Pure JS peak RSS p50 MiB | 3.23 | 8.27 | 3.30 |
| One-Step ask peak RSS p50 MiB | 3.84 | 9.75 | 3.89 |
| Two-Step ask peak RSS p50 MiB | 4.89 | 11.14 | 4.97 |
| TUI idle RSS MiB | 3.95 | 9.25 | 3.98 |
| TUI waiting-model RSS MiB | 4.86 | 10.22 | 4.94 |

Current fresh-target `cargo build --locked --offline --release`: 34.08 s with cached dependencies, immediate no-change build 0.10 s, 533 MiB target disk; binary 10,356,144 bytes. Earlier pinned 0.34.0 Zig build measured 89.96 s cold and 0.33 s warm, approximately 164 MiB build/output cache excluding dependency packages (see [earlier review](macos-delivery-review.md)). This is not a measurement of the installed 0.35.0 source/build. Raw current observations and build logs under `target/bench-installed.4PJNsz/` (`results.json`, `build-results.json`). No real model calls. The observed 16–30 ms absolute extra local turn latency should not be expressed as a 4–6x slowdown of actual inference. The Rust HTTP transport includes a deliberate 5 ms successful-request wait for connection recycling; its cost is a candidate for profiling, not a proof of all latency differences.

A second native PTY measurement distinguished RSS from macOS `vmmap -summary` physical footprint (three isolated launches per binary, median, idle after 800 ms and while waiting on a gated loopback model). Installed Zig 0.35.0: 1.75 MiB idle and 2.64 MiB waiting; Rust: 2.81 MiB idle and 3.00 MiB waiting. These are OS footprint measurements, not RSS or PSS and not full-agent feature-equivalent memory usage. Raw summaries and `physical-footprint.json` are in the same benchmark directory. The dynamic link inspection shows Zig links only libSystem, while Rust also links Objective-C/Foundation/SystemConfiguration/CoreFoundation/libiconv. Cargo dependency inspection identifies system proxy support (`hyper-util` -> `system-configuration`) and signal dispatch (`ctrlc` -> `dispatch2`) as candidates for measurement; do not remove required proxy/cancellation semantics solely to lower memory figures.
