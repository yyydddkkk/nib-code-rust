# Sandbox and Run runtime

Suggested branch: `migration/runtime`.

Read and follow [shared instructions](common.md) first.

Implement QuickJS Run runtime behavior. Keep the existing rquickjs engine.

Reference: `src/sandbox.zig`, `src/sandbox/`, `src/session/run.zig`, `src/session/run_job.zig`, `docs/run-output.md`, `docs/recording-data-path.md`, ADRs 0002–0004.

Implement:
1. Fresh runtime per Run, top-level await, promise settlement and JavaScript error handling.
2. Console output, result serialization, memory/time/source limits, output budgets and truncation.
3. Cancellation, deterministic resource ownership and cleanup.
4. Run records and the distinction between full results and presentation previews.
5. Explicit capability interfaces exercised by harmless isolated mocks and pure calculations. Do not expose unverified host access or assume that a JavaScript runtime is a production security boundary.

File workflows and process/job integrations are outside this branch; record their required interfaces. Keep Session integration minimal and separate.

Tests: runtime-specific cases from `test_sandbox.py`, `test_bench_scheduler.py` and reference unit tests. Do not treat deferred host capability or scheduler integration assertions as passing.

Primary file ownership: `src/sandbox.rs`, `src/sandbox/`, `src/runtime/`, `tests/parity/test_sandbox_run.py`.
