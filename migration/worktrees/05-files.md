# File workflows

Suggested branch: `migration/files`.

Read and follow [shared instructions](common.md) first.

Implement independent workspace file workflows, operating only within explicitly authorized workspaces and temporary fixtures.

Reference: `src/tools/atomic_file.zig`, `changes.zig`, `diff.zig`, `file_state.zig`, `files.zig`, `grep.zig`, `read_coverage.zig`, `regex.zig`, `search.zig`, `undo.zig`, `walk.zig`, `working_dir.zig`; `docs/undo.md`, `docs/read-streaming.md`.

Implement:
1. File reading and pagination, UTF-8/line semantics and bounded previews.
2. Exact text edits, atomic writes, conflict detection and file state.
3. Ignore-aware directory traversal, glob and text search.
4. Reviewable diffs, change attribution and undo.
5. Working directory and explicit file access boundaries, tested with temporary workspaces and harmless fixtures.

Keep the module independent of Provider, Session and QuickJS. Define a concrete API that can be integrated by the main branch; do not expand the scope to process execution.

Tests: `test_files.py`, `test_undo.py` and reference unit tests. Record cross-Run, resume and background integration dependencies.

Primary file ownership: `src/tools/files.rs`, `src/tools/files/`, `src/tools/search/`, `src/tools/undo/`, `tests/parity/test_files.py`. Coordinate common module registration with the integrator.
