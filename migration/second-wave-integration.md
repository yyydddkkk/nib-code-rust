# Second-wave integration

Merged `m7` through `m11` into master, preserving their branch histories. Each was individually conflict-free against the starting master; sequential integration required reconciliation of module exports (`src/lib.rs`) and CLI registration (`src/main.rs`, `src/cli.rs`). No dependency conflicts occurred. The typed CLI retains the extension inspection and offline replay commands.

## Scope

- Platform: bounded process ownership fixtures and hook configuration validation; no model-facing process dispatch.
- Background: deterministic mock task lifecycle, delivery/accounting and recovery records; not actual child execution.
- Extensions: opt-in metadata discovery, configuration/manifest validation and snapshots; external capabilities remain unbound.
- Replay/images: offline record replay, image metadata and reference adapters; full Session and TUI integration is outstanding.
- CLI/release: typed argument parsing and offline artifact/metadata validation; no installation or update replacement.

The individual handoffs describe remaining reference assertions and cross-module dependencies. These are bounded implementation checkpoints, not accepted slices.

## Verification on macOS

Strict Clippy, `cargo test --locked` (107 tests), `cargo build --locked`, and isolated Python tests (237 tests across loop, migration, stats, scheduler and all 13 current parity suites) passed. The pinned reference path fallback for linked worktrees is now covered by the migration runner's tests. Full `migrate.py check` remains blocked by the previously documented native pending TCP connect cancellation evidence gap. No acceptance or release cutover performed.
