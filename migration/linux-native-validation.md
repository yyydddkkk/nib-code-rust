# Linux native regression and transport validation

Implementation base: `eb2feb8`. Host: Linux x86_64, kernel 7.0.0-42-generic, rustc/cargo 1.97.1. Pinned reference remains Zig 0.34.0 (`87d4578afce2723267de4599b8df178185e200c8`).

## Reference location

The sibling checkout on this host is `../nibcode`, not `../nib-code`. The migration runner recognizes the renamed sibling when the configured location is absent, for both primary and linked worktrees. `status` and `next` pass; the pinned inventory still contains 166 source/build files and 45 reference test scripts. All 17 migration runner tests pass. No reference repository, plan, case or progress ledger changes.

## Native regression

Builds and tests ran with isolated temporary homes and synthetic provider settings; Cargo used its existing offline dependency cache. No real provider calls or live installation data access.

- `cargo fmt --check`, strict Clippy, `cargo test --locked --offline`: passed (161 tests passed, one native pending-connect test ignored by default; the macOS-only descriptor soak was not compiled on Linux).
- Debug and Release builds (`cargo build --locked --offline` and `cargo build --locked --offline --release`) passed. The stripped native ELF Release binary is 12,190,720 bytes; fresh Release build with cached dependencies took 55.25 seconds.
- All 26 Python regression scripts against `target/release/nib`: 323 cases, 319 passed, four macOS-specific skips, zero failures (including all 25 TUI cases). Example fixtures continue to use debug fixture drivers.
- The prior complete Debug regression had one packaging failure, `test_worktree_binary_package`: the unstripped Linux Debug binary (103,946,512 bytes) exceeds the release verifier's 64 MiB limit. The same test passed with the actual Release binary. The size limit and test assertions are unchanged. Future full migration gates using Debug for the packaging test will need a release-specific input; no gate changes made here.

## Native TCP cancellation

The existing ignored test passed on this host in 0.22 seconds:

```sh
cargo test --locked --offline --bin nib provider::transport::tests::native_pending_tcp_connect_cancellation_releases_socket -- --ignored --exact --nocapture --test-threads=1
```

The bounded loopback fixture observed a process-owned kernel TCP socket in SYN_SENT continuously for at least 200 ms, then canceled the actual Transport request. Its assertions verify cancellation within one second, retired connection state, disappearance of the owned socket descriptor, and no remaining pending handshake to the fixture. No routing, firewall, external network or privilege changes. This is native pending-handshake evidence, separate from previously validated injected connector, DNS and TLS cancellation.

## Remaining review

The initial `python3 scripts/migrate.py check` stopped at the unmapped `transport.cancel-dns-connect` case. After review, the native TCP and DNS tests are mapped to that case. The runner now executes the native fixture explicitly when the streaming gate is due on Linux, and builds a separate Release binary for the CLI/release gate. Its 18 unit tests pass, including a command/environment regression for both gate-specific choices.

The official `python3 scripts/migrate.py check` now passes for `provider-streaming`: format, strict Clippy, 161 default Rust tests, the explicit native TCP test (again passed in 0.22 seconds), Debug build, 3 loop tests, 18 migration tests and 17 streaming Python tests. The CLI/release gate is not due yet; the Release binary and all Python suites were independently validated above. All 41 first-slice case groups now have evidence mappings. Formal progress remains 0/14. This increment does not establish full provider assertion equivalence, cross-platform release parity or matched performance. No installation or publication.
