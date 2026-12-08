# First-wave integration

All six first-wave branches (`m1` through `m6`) are merged into master with their original commits and merge history retained. This is an implementation checkpoint, not slice acceptance.

The integrator reconciled Cargo dependencies and the shared config, Provider, durable Session, Run presentation, and TUI adapters. The merged CLI resolves configuration before constructing protocol-specific transport settings, uses the actual Session model for the TUI label, and retains protocol-specific synthetic credential fixtures. The Session preserves structured model results separately from human-readable Run previews. The independent file service remains unbound to the Run runtime.

## Validation on macOS

- `cargo fmt --check`, strict Clippy, `cargo test --locked` (86 tests: 10 library, 73 binary, 3 integration), `cargo build --locked`.
- Isolated Python tests: loop (3), migration runner (15), stats (73), stats_db (11), bench_scheduler (3), config/auth (6), file workflows (12), provider protocols (12), streaming (17), Sandbox/Run (9), Session context (4), Session log (5), TUI (9). Total Python: 179 tests; all passed in the integrated build before the TUI model-label follow-up.
- `migrate.py check` remains blocked by `transport.cancel-dns-connect`, the previously documented native pending-connect evidence gap. No progress record changed.

See the individual handoffs for unresolved reference assertions. In particular, file-service integration, complete protocol/record continuation and resume semantics, full production authentication, background tasks, extensions, replay/images, remaining UI and platform/release parity are not established. Preserve the explicit maintainer acceptance boundary.
