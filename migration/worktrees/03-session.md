# Session and persistence

Suggested branch: `migration/session`.

Read and follow [shared instructions](common.md) first.

Implement the durable Session model, prompt/context management, and compatible records. Use the current Provider interface and deterministic Mock Providers, documenting changes needed from the Provider and Config branches.

Reference:
- `src/session.zig`, `src/session/compact.zig`, `history.zig`, `instructions.zig`, `profile.zig`, `prompt.zig`, `prompt_footprint.zig`, `tuning.zig`
- `src/session/log.zig`, `src/session/log/`, `events.zig`, `output.zig`, `tool_summary.zig`
- `docs/session-log.md`, `docs/ask-json.md`, `docs/model-profiles.md`

Implement:
1. Session/Turn/Step lifecycle, completed-Step commit boundary and context history.
2. System prompt and project instructions, profiles, tuning, context limits and compaction.
3. Append-only compatible JSONL records, legacy fixtures, resume and recovery.
4. Session event types, usage and timing records, stats reader compatibility.
5. Preserve completed Steps when a later Step fails; never mark unfinished Steps as completed.

Use synthetic Session fixtures and isolated homes. Do not read live Session files. Run-related record and delivery integrations can use deterministic mocks until their owning modules exist.

Tests: `test_session.py`, `test_limits.py`, `test_stats.py`, `test_stats_db.py`; record later integration requirements for background, extensions and UI.

Primary file ownership: `src/session.rs`, `src/session/` context/log/event files (not Run runtime files), `tests/parity/test_session_context.py`, `tests/parity/test_session_log.py`.
