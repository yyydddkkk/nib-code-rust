# Execution plan

Target: behavioral parity with Zig nib 0.34.0 at `87d4578afce2723267de4599b8df178185e200c8`, followed by a separately approved cutover. `plan.json` is the ordered slice inventory; `progress.json` is the acceptance record, not a work queue. This document describes how to implement and review those slices. It does not accept any of them.

## 0. Prepare the migration

Before starting the first implementation slice:

1. Establish a Git commit of the reviewed Rust prototype and migration planning files. Verify the working tree is clean. Do not commit build artifacts or credentials.
2. Record the offline foundation checks: format, Clippy, Rust tests, debug build, `tests/test_loop.py`, `tests/test_migration.py`, and reference inventory. `migrate.py check` is expected to fail until the first parity gate exists.
3. Agree on the shared contracts below, without building all future subsystems in advance.
4. Extend the migration planning and validation mechanism to track case-level dependencies, as described below. Review that change separately; do not use it to remove or weaken existing assertions. Do not update acceptance records during preparation.
5. Close inventory and gate-runner blind spots. Include root `install.sh` and `install.ps1`, distribution/CI scripts, test helpers and fixtures (including the shared mocks), and report duplicate owners, stale globs and duplicate gate paths. Classify docs and benchmark artifacts; inventory unit-test behaviors incrementally before their owning slices. Ensure tests run with isolated homes and synthetic credentials. Make `check` continue to run the full suite after the last acceptance. Bind review evidence to the reviewed code/plan and validation results, without recording secrets.

Keep preparation bounded: implement the case-map schema and its validation, complete the first slice's case inventory and the cross-slice assignments it discovers, then start implementation. Audit later cases immediately before their owning slice rather than trying to translate hundreds of Zig unit tests in advance.

## Architecture contracts

Use the pinned reference `CONTEXT.md`, `docs/principles.md`, relevant ADRs and tests as the specification. Translate behavior, not the Zig allocator, thread or source-file layout.

- A Session owns model context and effective configuration; a Turn owns user interaction, a Step is a model request/response and its associated Runs. A completed Step is the context commit boundary; the first completed Step commits the user message. A failed later Step does not discard completed Steps or pretend to reverse external effects. The Session log becomes the source of truth when persistence is implemented.
- A Provider consumes resolved configuration and portable messages and produces typed streaming events and a completed reply (including usage and provider/model-tagged continuation data), or an explicit error. A partial response is not a completed reply. Keep request/response encoding inside the protocol implementation, preserve continuation data without leaking it into UI, and keep transport retry semantics separate from Session commits. Distinguish received bytes, semantic content, visible deltas, tool arguments and completed replies when tracking timing and retries. Define the event contract in the first slice, then extend it only when another protocol supplies a concrete need.
- Presentation consumes Session events; text output, JSON events, logs, and TUI must not each drive their own model loop. Preserve published JSON and record schemas using pinned fixtures. A display preview is not the full model/tool result.
- Each Run has a fresh QuickJS runtime, explicit host capabilities and resource ownership. Any implementation of host access must preserve the original user-control and isolation contracts. Keep actual integration behind owned interfaces; use harmless isolated fixtures while testing the lifecycle. Background task identity and completion are independent of UI rendering.
- Keep the synchronous Provider surface and concrete Rust ownership. The transport evaluation selected the Hyper/rustls/Hickory stack on a current-thread Tokio runtime for HTTP only; direct Hyper integration provides byte-level header observation that reqwest does not expose; see [transport evaluation](transport-evaluation.md). Choose other concurrency infrastructure from measured requirements, not a generic framework. Keep QuickJS execution and cross-thread data ownership explicit.
- Preserve nib's small, quiet UX, opt-in extensions, no hidden telemetry or update checks, and single-binary distribution goal. Platform-specific code stays at platform boundaries. Do not read or switch the live Zig installation during migration.

## Work breakdown and acceptance order

Keep the existing 14 slice IDs and acceptance order. The phases below are planning milestones, not additional acceptance records. Within a slice, small implementation changes can be reviewed independently; its final acceptance is still a maintainer decision.

| Phase | Slice | Deliverable and boundary | Main prerequisites |
| --- | --- | --- | --- |
| 1: Model loop | `provider-streaming` | Chat Completions streaming, completion, retry/timeout/cancellation, usage and shared event contract; minimal Step commit semantics; offline transport cases | Preparation |
| | `provider-protocols` | Responses, Anthropic and Codex wire contracts, protocol continuation and fallback with synthetic fixtures | Streaming contract |
| | `config-auth` | Effective provider/model/effort/limits, config precedence and auth formats; isolated homes only | Provider contracts |
| 2: Durable Session | `session-context` | Prompt construction, profiles/tuning, limits and compaction | Effective configuration and Provider |
| | `session-log` | Compatible append-only logs, completed-Step boundaries, resume and stats; validate legacy fixtures | Session context, Provider timings and schemas |
| 3: Run and host boundaries | `sandbox-run` | Run lifecycle, resource limits, settlement and record contract; isolated capability fixtures | Session events and logs |
| | `files` | Workspace file behavior, conflict checks, undo and search contract | Run/record interfaces |
| | `platform-process` | Platform ownership, permission boundaries, cleanup and hooks; harmless fixtures | Run and file boundaries |
| | `background` | Job identity, lifecycle, cancellation and delivery contracts under deterministic mock jobs | Session, Run and process ownership |
| 4: User-facing integrations | `extensions` | Opt-in discovery/configuration and local fixture integration contracts | Configuration and Run interfaces |
| | `replay-images` | Offline replay and image-reference compatibility | Logs and Run records |
| | `tui` | Transcript, editor, input/layout, streaming and menus; native PTY checks | Session event contract, records and image references |
| 5: Release | `cli-release` | Complete CLI/Lite, install/update and distribution compatibility | All previous interfaces |
| | `final-parity` | Close all remaining case-level gaps, native release tests and matched performance measurements | All preceding slices |

Minimal CLI and configuration adapters needed to exercise a current slice may be implemented early; the later owning slice still reviews the full contract. Prefer testing an actual shared interface over inventing a parallel test-only implementation. Do not expand an early slice to implement all its downstream dependents.

## Case-level dependency tracking

The original 45 test scripts are an inventory, not 45 indivisible tasks. For example, `test_stream_idle.py` combines provider deadlines with Codex, JSON output, persistent metrics, resume, compaction and child Sessions. Requiring all of these in the first slice leads to a circular acceptance dependency.

During preparation, introduce a machine-readable case coverage map, with stable reference test/case identifiers, applicable provider/platform variants, owning slice, due slice, and Rust test path/identifier. For parameterized or standalone scripts, identify meaningful assertion groups rather than inventing test methods. Include reference unit-test behavior and documentation contracts as the audit progresses. Pin the reference identifiers to the baseline revision.

- A case due now must have a real passing test. A test may be ported as multiple assertions against the relevant interface, with a later black-box check for CLI/log integration.
- A deferred assertion must have a concrete reason and a named later due slice; it must not be silently skipped or treated as passing. Deferring an in-scope contract just because it is difficult is not permitted.
- The gate runner should validate coverage identifiers, valid owners/due dates and test paths; it should reject overdue cases, missing gates and undisclosed skips. Human review still verifies assertion equivalence. Do not claim that file existence or a green exit code proves parity.
- Each accepted slice must keep all earlier gates passing. Update the case map with evidence before accepting, not afterward. The final slice requires every case mapped to passing evidence or an explicit, maintainer-reviewed platform exclusion; no unresolved deferrals.

First-slice decomposition (initial audit, not a completed coverage map):

| Reference case/group | Due slice(s) |
| --- | --- |
| `test_stream_idle.py`: Chat stream idle/content/request deadlines, retry exhaustion, short pauses, heartbeats, partial bytes, delayed first body, reasoning progress, visible-partial replay boundary | `provider-streaming` for wire/timing/retry semantics; `session-log` for persisted timing, attempts and diagnostics; `config-auth` for limit precedence |
| Same cases on Codex | `provider-protocols`; persisted assertions in `session-log` |
| `test_summary_retries_without_committing_failed_text` | `session-context` for compaction, `session-log` for continued history |
| `test_resume_log_without_max_gap` | `session-log` |
| `test_tools_llm_retries_after_partial_reply`, `test_child_inherits_timeout_without_rereading_config` | `background` for child/LLM integration and inherited effective limits |
| `test_effort.py`: effort wire encoding and precedence | `provider-streaming` for Chat wire behavior, `provider-protocols` for Codex, `config-auth` for precedence |
| `test_effort.py`: constant effort across six Steps, no scheduling instructions in system prompt or Run schema | `session-context`; preserve the complete integration scenario once Run and log dependencies are available |
| `test_effort.py`: legacy Run effort argument/comment is inert, expected Run outcomes | `sandbox-run`; current Rust `RunArgs` rejects unknown fields, which differs from the pinned behavior |
| `test_effort.py`: Step events and stored effort, legacy log resume | `session-log` (with full CLI option/event parity checked in `cli-release`) |
| `test_providers.py`: `test_chat_completion_consistency`, `test_chat_preserves_http_rejection_during_upload` | `provider-streaming`; remaining protocol-specific cases in `provider-protocols` |

The first implementation slice should cover explicit SSE completion, incremental text/reasoning/tool argument assembly, usage, transport errors, three separate deadlines (byte-idle, semantic content-idle and total request), retry limits and visible-output boundaries, cancellation, and attempt timing. Include a minimal real Session event output path for black-box tests. Extend the existing mock loop to cover streaming and Step commit semantics; retain the original assertions. Use the pinned `sse.zig`, `idle.zig`, `cancel.zig`, `retry.zig`, `timing.zig` unit-test behaviors and the shared HTTP fixtures, not only the two originally assigned Python scripts.

### Cross-slice audit checkpoints

Review these ownership issues while filling case maps; these are planning notes, not acceptance exceptions:

- `provider-protocols`: wire behavior before config discovery; WebSocket TUI cases in `tui`, persistence in `session-log`, provider image serialization with `replay-images`.
- `config-auth` / `session-context`: separate resolved model identity and precedence from profiles, tuning, resume and interactive menus. Split `test_limits.py` by Step limits, Run output limits and background concurrency/inheritance.
- `session-log`: include the stats reader scripts (`scripts/stats.py`, `scripts/stats_db.py`) in behavioral ownership rather than waiting until distribution. Check legacy fixtures and synthetic records without waiting for all host integrations.
- `sandbox-run` / `files` / `platform-process` / `background`: split lifecycle and record assertions from integrated behavior; file-change attribution, undo after background completion, scheduler fixtures, and cancellation are shared contracts. Track deferred assertions explicitly.
- `extensions` / `replay-images` / `tui`: preserve skill and plugin snapshot semantics, provider image compatibility, and terminal UI cases inherited from earlier tests. The four directly assigned TUI scripts alone are insufficient.
- `cli-release`: separate product CLI and Lite tests from distribution engineering evidence; explicitly track installers, CI and release metadata. Preserve the reference Linux-only and Windows preview test populations rather than assuming a local debug check covers all platforms.

## Execution loop and use of subagents

One main integration owner is responsible for slice scope, shared types, Rust dependency decisions, edits to shared code, validation and the final review brief. Keep acceptance sequential, even when independent investigation is parallel.

For each slice:

1. Run `python3 scripts/migrate.py next`. Read the pinned reference implementation, docs, relevant tests and earlier decisions. Establish the exact scope and acceptance cases before implementation.
2. Use subagents for independent read-only investigations: reference behavior and edge cases, test/fixture inventory, library or platform trade-offs, and implementation review. Give each a bounded scope and the baseline revision. Collect findings in the main session; they are not acceptance evidence by themselves. Do not inspect live credentials or endpoints.
3. Implement shared contracts first, then the slice's implementation and tests. Keep integration changes serial. If independent implementation work is explicitly delegated, assign non-overlapping files in separate worktrees and review each diff before integrating; no concurrent edits to `Cargo.toml`, shared Session/Provider types, the migration runner or progress record. Delegation is optional, never a replacement for main-loop review.
4. Run targeted tests, finish fixtures and formatting, then execute `python3 scripts/migrate.py check`. On failure retain the assertions, fix the cause and rerun. Use local mocks and synthetic credentials, isolated homes/workspaces, and a deterministic binary path. No real model calls in tests.
5. Produce a review brief: changed files, reference behaviors, exact passing commands, remaining scoped dependencies, known differences, and any performance/size measurements. A read-only reviewer may compare the diff with the original assertions.
6. Stop. Only the maintainer runs `python3 scripts/migrate.py accept --review 'specific evidence'`. Acceptance reruns checks; commit the reviewed slice including its acceptance record separately. Start another slice only after this boundary.

The installed Zig agent is not a required dependency of the migration runner. Any use of it for a coding Turn remains explicit opt-in. Subagents may help with planning/review, but no unattended multi-slice run or automatic acceptance is planned.

## Final readiness

Before proposing a cutover, complete the final gate in `migration/README.md`: original case coverage (including reference unit tests and documentation contracts), persisted data compatibility, full Linux/macOS and Windows preview native release validation, dependency and distribution checks, and equivalent-workload performance measurements. Record binary bytes, cold/warm build and target disk use, idle/working memory, model-stream and scheduling latency. Prototype numbers may be recorded early for Rust regressions but are not Zig parity comparisons. Keep both installations independent until the maintainer explicitly approves a switch.
