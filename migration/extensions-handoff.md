# Extensions (m9) handoff

Baseline: Zig `87d4578afce2723267de4599b8df178185e200c8`. Wave-2 starting point `f17d1da`. This is a read-only, opt-in metadata slice, not extensions parity or slice acceptance.

## Independent interfaces

- `nib::extensions::Settings::parse`: extension switches and standalone MCP definitions. The pinned config's `[mcp]` switch and `[mcp.id]` declaration can coexist with the same name; this is not a valid single TOML table. Parse those line-oriented extension sections independently with TOML value parsing. This does not validate the rest of config.toml and is not wired to the config/auth resolver.
- `Package::load`: local package manifest, namespaced skills and commands, custom paths, canonical confinement, duplicate component rejection, nested MCP JSON (deduplicated by canonical path; cycles rejected), environment-template validation without reading environment values, unsupported component reporting. Metadata files are bounded (64 KiB for skill files, 1 MiB JSON/config, bounded directory enumeration and MCP nesting); no installation, copying or Git invocation.
- `Snapshot::load`: caller-supplied homes and project root, native discovery precedence, diagnostics, explicit switches, installed registration names, enabled package catalog and enabled standalone/package MCP **declarations**. It reads the pinned installed/store registration shape; fixtures construct this shape directly. Disabled packages are not loaded. The snapshot owns its metadata, is cloneable and serializable, and need not rediscover files to render an index or match explicit mentions. It stores locations, not skill bodies or discovered MCP schemas. `append_index` is a pure renderer matching the pinned skill index; nothing injects this into a live Session. `mentioned` and `command` only resolve catalog entries, not expand or execute them.
- Minimal explicit diagnostic CLI, no provider configuration or transport required: `nib extensions snapshot <nib-home> <user-home> <project>` or `nib extensions manifest <directory>`. Outputs local JSON metadata; do not pass live homes for fixture tests. No implicit extension scan on normal startup, no host tools, credential lookup, subprocess execution, MCP calls, remote requests or web crawling. JSON describes declared template strings, not resolved environment data. As in the reference, literal values in declarations are metadata; fixtures use no real secrets.
- Shared files: a single module export in `src/lib.rs` and a single diagnostic command arm in `src/main.rs`. No Cargo dependency changes.

## Proposed evidence and withheld assertions

| Pinned reference | Independent evidence | Remaining integration |
| --- | --- | --- |
| `src/session/skills.zig`, `test_skills.py` | Rust frontmatter forms/limits, selection, XML escaping, base byte identity, diagnostics/missing, serialized frozen index; Python four-root precedence, hidden/loose/invalid/oversize/manual and symlink discovery | session-context/session-log: system construction, root derivation, logged counts and resume of the actual system prompt. TUI toggle/status/menu and atomic config editing remain. |
| `test_skill_mentions.py` | Rust exact, deduplicated, whitespace-bound native and namespaced mention matching and manual-only entries | Session prompt body expansion (relative paths, XML wrapper, old expanded messages on resume), TUI completion and scroll. No expansion into model context here. |
| `test_plugins.py` default-off, unsupported, custom paths and validation cases | Python package opt-in, namespaced automatic/manual entries, unsupported diagnostics, path confinement, named MCP conflicts, recursive and duplicate JSON paths, disabling unavailable registration | cli-release/extensions: installer and uninstall/store retention, duplicate install, file-copy budget/special file check, atomic switches, local/Git install and list UX. No installation or arbitrary command execution in this slice. |
| `test_plugins.py` snapshots, child/fork, commands | Rust owned/copyable snapshot, off package not in catalog, old catalog still available after deregistration; command match exact. Python root templates stay declarations | Session-log/background: persistent plugin invocation catalog, child/fork inheritance and actual resume/reinstall with immutable store; no slash argument/body interpolation, shell hooks or execution. TUI menus remain. |
| `src/mcp/config.zig`, `src/mcp/templates.zig`, `src/config/parse.zig`, `test_mcp.py` | Rust standalone config good/bad cases; Python off/enabled declarations, header names and no environment resolution; plugin templates and unsupported MCP fields excluded | No actual server discovery/index/schema lookup, stdio/HTTP/legacy protocol, credential forwarding, sandbox, tool calls/results, pagination, cancellation, image/replay, child or TUI Run integration. Disabled wire-context equivalence not tested here; only metadata absence is tested. Keep external capabilities unbound. |
| `src/tools/web.zig` | None | Web runtime intentionally excluded; no remote crawling. |

Neither the original reference scripts nor the migration ledger were changed. The Python module tests use only synthetic metadata and the assigned worktree binary; Rust tests cover the pure interfaces including snapshot round trip. The integration owner must preserve the above remaining assertions and decide future authorization boundaries before enabling any external capability.

## Validation

Passed in the assigned worktree with temporary HOME, NIB_HOME and CODEX_HOME and Cargo offline, using its own debug binary:

- `cargo fmt --check`
- `cargo clippy --locked --all-targets -- -D warnings`
- `cargo test --locked`: 90 passed (14 library including 4 extension tests, 73 binary, 3 integration)
- `cargo build --locked`
- `python3 tests/test_loop.py`: 3 passed
- `python3 tests/parity/test_extensions.py`: 8 passed

The migration runner's fixed relative reference path resolves to `/Users/derekyang/mycode/nib-code-rust-wave2/nib-code`, which does not exist in this checkout layout. `python3 scripts/migrate.py check` exited 1 at inventory (Git exit 128). Did not alter the runner, reference, worktree siblings or ledger to fix this.
