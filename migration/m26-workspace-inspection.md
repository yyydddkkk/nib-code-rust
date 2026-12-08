# Offline workspace inspection (m26)

This is a small macOS-first development increment, not a new product CLI command or an acceptance gate. The pinned Zig reference (`87d4578afce2723267de4599b8df178185e200c8`) has no direct read-only file CLI in `src/main.zig`; `src/tools/files.zig` exposes file operations as sandbox tools, while `src/tools/diff.zig` and `src/tools/changes.zig` build previews for recorded mutations. `tests/test_files.py` exercises them through mock-model Sessions. The existing Rust `file_workflows` example delegates reads, mutations and undo to the workspace library for parity tests; it is not an appropriate user-facing read-only interface.

## Explicit offline example

Build `cargo build --locked --example workspace_inspect`. The separate executable `target/debug/examples/workspace_inspect` accepts only `read`, `tail` and `diff`, with an explicitly supplied absolute workspace and relative file names. For example, from the checkout, create a disposable synthetic workspace:

```sh
fixture=$(mktemp -d)
mkdir "$fixture/workspace"
printf 'first\nold\nlast\n' > "$fixture/workspace/before.txt"
printf 'first\nnew\nlast\n' > "$fixture/workspace/after.txt"
./target/debug/examples/workspace_inspect "$fixture/workspace" read before.txt 1 2
./target/debug/examples/workspace_inspect "$fixture/workspace" tail before.txt 1
./target/debug/examples/workspace_inspect "$fixture/workspace" diff before.txt after.txt
rm -r "$fixture"
```

Read results are JSON objects with `text` and `next_offset` (null at EOF), with exact line endings and a default page of 2000 lines. Explicit offsets are 1-based; limits and tail counts are 1–2000. Diff reads **two existing files** and reports `identical` (byte equality of the snapshots), `before_trailing_newlines`, `after_trailing_newlines`, `added`, `removed`, and `diff`. The latter is a display preview with one line of context, gaps, and omission markers, not an applyable patch. As in Zig, the comparison trims trailing LF bytes before counting lines; the equality flag and newline counts expose differences this comparison does not show. Large changed regions fall back to replacement counts. The existing Rust renderer limits the preview to 200 displayed lines and approximately 32 KiB, plus a bounded omission marker. JSON serialization escapes control characters, including DEL and C1, so raw terminal controls are not emitted. Errors are JSON on stderr with nonzero status and no result on stdout.

## Boundary

`src/tools/files/inspection.rs` uses the existing `WorkspacePaths`, bounded regular-file reads, file pagination and diff comparison. It accepts UTF-8 text without NUL bytes up to 256 KiB per file, rejects absolute file arguments and parent traversal, and respects workspace containment and the caller's explicit denial list (the example supplies an empty list). No HOME lookup, configuration, credential discovery, recursive search, Run state, lock files, filesystem mutations, model tool bindings, processes or network access are added. The root is explicitly selected by the human; use only a trusted, stable workspace containing authorized files. Canonical containment checks and size/version checks are not a security sandbox: hard-link aliases and adversarial concurrent changes are outside their protection, and two file snapshots are not atomic across the pair. Do not use this example on live credential or Session directories. It has no automatic credential exclusions or product-level permission policy. This is deliberately not a model-directed capability.

## Evidence and gaps

`tests/workspace_inspection.rs` checks caller exclusions and option validation; `tests/test_workspace_inspect.py` exercises the actual example on isolated synthetic homes and workspaces, including read/tail, exact text, bounded diff and size, newline-only differences, control characters, nonregular and binary files, traversal, external symlinks, invalid operations, and unchanged source files/no state creation. Run `cargo test --locked --test workspace_inspection`, then `cargo build --locked --example workspace_inspect` and `python3 tests/test_workspace_inspect.py`. The example does not replace the existing file workflow tests or qualify as reference CLI parity. Search, actual Run/Session attribution, edits, undo, process safety, and all model-facing file services remain outside this increment. Native non-macOS validation is deferred. No migration plan, case map, or progress changes are required.

Validation on Darwin arm64: `cargo fmt`, `cargo fmt --check`, strict Clippy, `cargo test --locked` (127 tests), `cargo build --locked`, both example builds, `tests/test_workspace_inspect.py` (4 cases), `tests/test_loop.py` (3 cases), and `tests/parity/test_files.py` (12 cases) passed. Cargo used its offline cache and synthetic test homes. The migration-wide acceptance check was not run for this example-only increment; these are independent development checks, not slice acceptance.
