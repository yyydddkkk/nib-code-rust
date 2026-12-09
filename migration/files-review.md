# File workflows slice review

Reference: nib 0.34.0, `87d4578afce2723267de4599b8df178185e200c8`.
Scope: actual Run file/search tools, workspace authority, file read/version
and coverage, atomic edits, changes, and in-process Turn undo. All execution
evidence uses isolated temporary workspaces and the local synthetic provider.

## Assertion evidence

| Contract | Evidence |
| --- | --- |
| Actual workspace Run capability | `src/sandbox/file_host.rs` binds an owned `RunFiles` scope and explicit scheduler stop flag. Session advertises only implemented file/search/timer tools, top-level await and rerun. A standalone JS diagnostic remains without host tools. |
| Read and full JS data | `test_js_round_trip_and_default_pagination` reconstructs CRLF, UTF-8, escaped data and no terminal newline, plus 4,401 lines, solely in JS before writing exact bytes. `test_full_js_read_bytes_and_actual_run_summary` verifies two 48,030-byte values, total 96,060, exact 12-byte model output, persisted and visible metadata. |
| Streaming read size and versions | Rust page matrix matches whole-file slicing at offsets/limits including zero/max, UTF-8 and long buffer boundaries. Known-size early page does bounded lookahead; unknown size drains only to the cap. Growth, truncation and changed same-size version fail verification. Driver tests preserve the inclusive 16 MiB + 1 size boundary and tail semantics. |
| Coverage and observations | Same-Run page ranges merge only for the same observed version; complete coverage remains complete, partial coverage warns once, tail-only warns, and later Runs start fresh coverage. Session observations survive Runs; an actual second independent nib process modifies a file, stale overwrite of the observed file is rejected, exact edit refreshes the observation. Owned observation transfer is independently tested. |
| Atomic replacement and concurrency | Existing direct driver tests exercise permissions, hardlink preservation, normalized and symlink aliases, cross-process concurrent edits, atomic reads, dangling links, invalid parent and loop rejection. Actual Session workers use a per-path persistent lock; SIGTERM while blocked on read/edit/write returns promptly with original bytes and lock inode. A separate locked-path fixture proves another file write finishes while the first is blocked. |
| Explicit scope and credential denial | Actual Run cwd selects a child directory without expanding root. File read/edit/write outside workspace fail before effects. Search excludes synthetic protected credential paths and aliases. Current Session artifact read access is a separate exact content-addressed file authority, not access to the home or state directory. |
| Search | Existing ignore/binary/context/UTF-8/column tests plus actual JS RegExp extraction and explicit ignore-case precedence, search exclusion of synthetic credentials, final multibyte match and bounded JSON-quoted invalid pattern. |
| Changes and summaries | Actual RunEnd change payload, cumulative diff totals, no-op and external-writer attribution, empty creation, normalized mutation operation detail, persisted changed-file count; first 200 actual creation observations with omissions, per-run/Step bytes. On a failed script, only confirmed actual changed paths enter bounded completion summary. Rust tests retain 250-operation and combined truncated-preview exact totals. |
| Compaction evidence | An actual Session with prior Run output is manually compacted, then resumes through `tools.read` of its saved content-addressed artifact and recovers the exact omitted middle text. The same Run's attempt to write the artifact is rejected; archive bytes remain unchanged. |
| Turn undo | A single active shared undo snapshot owner spans all Runs and Steps; completed or interrupted Turns retain confirmed effects. Actual line-mode /undo restores original files and deletes newly created paths, commits two private user messages, excludes local source metadata from model wire, preflights conflicts across the whole Turn, and cannot undo prior-process history. A new post-resume Turn is undoable. Cancellation after a confirmed change is covered. TUI command dispatch is wired; busy command does not queue or cancel active work. |
| Undo limits and ownership | Direct fixtures cover binary/Unicode/create/delete, first snapshot only, interference, private snapshot file mode, exact 256 path, 64 MiB Turn and 16 MiB single-file bounds, unavailable snapshot storage barrier, oversized original writes and last eight edited Turns (empty Turns do not evict). Restoring updates observations; after failure, remaining entries are retained for retry. |
| Actual file recordings | NIB_RECORD captures actual scheduler-delivered file results with full hash and committed identity. Short recorded read replays original bytes after the source file changes. A real 50,000-byte read printed under 16 KiB output budget preserves the near-limit text, omission/artifact/countdown and exact offline replay. Native replay uses the shared capture/preview renderer without opening the original or archive. Old pure and legacy replay policies remain compatible. |
| Read benchmark | `scripts/bench_read.py` ports the pinned 15 MiB file and early/late offsets, loopback model, GNU time and Linux mincore measurements. The smoke gate verifies four hot configurations using actual binary invocations; full hot/cold, matched Release comparison remains final-parity. |

## Rust-specific decisions and safety boundary

The file service's original explicit workspace root containment is retained
instead of granting arbitrary external file access before the later platform
policy exists. Working-directory selection never increases write authority.
Resolved sensitive stores and their aliases are excluded, the shared private
lock directory is under the resolved nib home, and Run state is owned across
worker threads. Only current-Session generated artifact filenames receive
separate read-only authorization. Canonical path validation and cooperative
locking are not a kernel security sandbox against an unrelated adversarial
process changing symlinks concurrently; OS isolation is separately scoped.

File calls share the existing eight-worker scheduler. Read/search/atomic file
operations use per-path locks and Run-local coverage/change metadata locks,
not a whole-Run file service lock. The active Turn undo record is locked only
when recording the completed effect. A pending owned-argument bound of 64 MiB
protects the separate Rust queue outside QuickJS's own heap limit; this is
independent of full returned tool data and independent timers.

Rust uses a bounded linear-time regex implementation and explicit JSON
pattern diagnostics rather than copying Zig's QuickJS regex internals.
The accepted practical byte cap on diff previews reserves room for the
omission marker in addition to the pinned line/cell bounds.

Undo remains explicitly in-process. Private tracked-path markers ensure
created-file edits with unavailable snapshot storage form a barrier.
Snapshots and tracking state are owned by the active Session; previous
process history is not used for restoration. There is no implicit rollback
when a model request errors or the user cancels; confirmed effects remain
visible and the user may explicitly request /undo.

Native file recordings are appended after the main completed Step; identity
prevents stale artifacts from matching a later Run. Same-Step success hashes
deduplicate; Session-wide retained hash reconstruction and complete host
replay/concurrent background recording still have explicit later case owners.

## Remaining dependencies

Original shell-induced stale version test, sibling worktree cwd and OS
write-root policy belong platform-process. Child/background shared snapshot
ownership, delegation and task deliveries belong background. Full replay
edge cases, image attachments and Session-wide durable host recorder recovery
belong replay-images. Native PTY /undo rendering and interactive busy/status
assertions belong tui; basic command dispatch and actual line-mode workflow
are tested now. Full measured Release parity (including native cold-page
comparison and other platform runners) belongs final-parity.

No live model endpoint, real credential, existing installed Session store,
reference repository modification, installation replacement or publication
was used.

## Validation and acceptance

The maintainer's previous continuous acceptance authorization applies.
Official `check` and final `accept` both completed successfully, with 224
ordinary Rust tests, the separate native Linux transport cancellation test,
3 loop tests, 18 runner tests, 17 streaming tests, 42 protocol tests, 15
config/auth tests, 19 context tests, 125 log/statistics tests, 15 Run tests
and 33 file workflow tests. The gate built all three native examples.
The additional full offline replay suite passed all 18 tests. Existing
Python 3.14 SQLite ResourceWarnings from the pinned statistics suite
remain nonfatal. The Linux hot read smoke artifact is not a matched
Release performance claim. Release or replacement of the existing
installation remains separately unapproved.
