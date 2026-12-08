# nib (Rust)

This is an independent Rust implementation of nib; the existing Zig repository is a reference, not a build dependency. Keep the core concepts Session, Turn, Step, Run, Provider, and Sandbox. Prefer small concrete types, explicit ownership, and the existing Rust ecosystem where it replaces maintained infrastructure without unnecessary runtime cost. Avoid adding a generic agent framework or a runtime dependency just for convenience.

- Build: `cargo build --locked`; check: `cargo check --locked`; format: `cargo fmt`; lint: `cargo clippy --locked --all-targets -- -D warnings`.
- Tests: `cargo test --locked`, then `cargo build --locked` and `python3 tests/test_loop.py`. Tests never contact a real model or use real credentials.
- Keep `Cargo.lock` tracked. Keep model requests and host capabilities explicit. Do not read or overwrite the existing nib installation's credentials, configuration or session files.
- Measure runtime size, memory, latency and build times rather than inferring performance from language choice. Do not compare a partial prototype against the full Zig binary as if feature sets were equal.
- Full-port work follows `migration/README.md` and `migration/plan.json`. Use `python3 scripts/migrate.py next` for the current slice and `python3 scripts/migrate.py check` for validation. Only the maintainer accepts a slice. Do not edit the reference Zig repository or the migration ledger to manufacture progress.
- Use English for fixed UI text and repository documentation. Preserve the user's language in conversation.
