# Shared worktree instructions

You are implementing part of the full Zig-to-Rust port of nib. Deliver working Rust code and offline tests, not just a design or investigation.

## Reference and working tree

- Reference repository: `/Users/derekyang/mycode/nib-code`.
- Baseline: nib 0.34.0, commit `87d4578afce2723267de4599b8df178185e200c8`.
- Read `AGENTS.md`, `README.md`, `migration/README.md`, `migration/execution-plan.md`, `migration/plan.json`, and `migration/cases.json` in your Rust worktree.
- Read reference files with `git -C /Users/derekyang/mycode/nib-code show 87d4578afce2723267de4599b8df178185e200c8:<path>`. Do not modify the reference.
- Start from the shared Rust development checkpoint containing the current streaming implementation. Check the branch and working tree before editing. If the checkpoint or instructions are missing, report that rather than starting from an older prototype.

## Implementation

1. Implement the assigned module, using the pinned source, documentation and tests as the behavior specification. Prefer idiomatic Rust and mature, necessary libraries over line-by-line translation or a generic agent framework.
2. Preserve the Session, Turn, Step, Run, Provider and Sandbox concepts and the existing product UX.
3. Work only in your assigned worktree. Do not merge other branches or edit a different worktree. Keep shared-interface changes minimal and record any integration needs. If a module must be registered in a common entry point or a dependency added to Cargo.toml, isolate that change so the integrator can reconcile it.
4. Preserve the useful original assertions and failure paths. Use synthetic credentials, local mocks, temporary homes and temporary workspaces. Do not access live nib configuration, credentials, sessions or model endpoints.
5. Implement independent behavior now even if other modules are incomplete. Use the real shared interface with deterministic mocks where appropriate, and list integration tests that need downstream features. Do not fake missing behavior or claim that deferred cases passed.
6. Subagents are optional: delegate bounded, non-overlapping implementation and test tasks where useful. Reuse a subagent for immediate continuations of the same task; use a fresh subagent for independent work or review. You own final integration and verification of this branch.
7. Make ordinary technical decisions independently. Stop only at a concrete blocker that prevents meaningful further work.

## Verification and handoff

Run targeted tests, then format and verify:

- `cargo fmt --check`
- `cargo clippy --locked --all-targets -- -D warnings`
- `cargo test --locked`
- `cargo build --locked`
- `python3 tests/test_loop.py` and the new module's offline tests against the correct binary.

Run the existing migration check when applicable and report its actual result. The parallel worktrees prepare implementation; the existing acceptance order and maintainer review remain unchanged. Never change the gate runner, plan, case ownership or progress ledger to manufacture a pass. Do not run `migrate.py accept`. List proposed case evidence or cross-slice dependencies in your handoff for the integrator.

Commit the independently reviewed implementation and tests on your own branch. Report the commit, implemented behavior, changed files, actual validation results, outstanding gaps, shared interface changes and dependencies. Repository documentation and fixed UI text are in English.
