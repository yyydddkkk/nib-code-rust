# Rust migration handoff

## Goal and working agreement

Continue the independent Zig nib 0.34.0 to Rust port, macOS arm64 first. The maintainer wants autonomous execution until a verified delivery, not a report after each batch. Use the ordered checklist in `macos-completion-plan.md`; this document tells the next session where to resume. Native Linux/Windows validation is deferred, not waived. Only the maintainer accepts a migration slice. Do not replace the installed Zig binary.

Repository: `/Users/derekyang/mycode/nib-code-rust`, branch `master`. Last implementation checkpoint `6f0264d` (clean before this handoff). Pinned read-only reference `/Users/derekyang/mycode/nib-code`, commit `87d4578afce2723267de4599b8df178185e200c8`. Use `git -C ../nib-code show <commit>:<path>`; never modify the reference or access existing installation credentials, configuration, or sessions. Read both AGENTS.md and `migration/README.md` before acting. Runtime defaults are isolated (`~/.nib-rust`, `CODEX_HOME=$NIB_HOME/codex`). Tests must use temporary homes/workspaces, synthetic credentials and loopback mocks.

## Evidence and current state

- `f32c238`: ninth-wave integration, all 152 Rust and 301 Python tests passed, strict Clippy and debug/Release builds passed. macOS arm64 Release 10,170,992 bytes, 13.37 s incremental build (not matched Zig performance).
- `68f4274`: explicitly release scoped image-storage locks; Rust suite and 7 image regression tests passed.
- `aa80938`: bound Session record reads/writes to 64 MiB; reject oversized recovery input without mutating log. Rust suite and 24 targeted Python tests passed; added one test.
- `6f0264d`: explicit offline `nib session fork <id>`, copies committed history into a new inactive Session, retains parent and cache identity, omits image pixels and task state. Rust suite, 13 Session compatibility, 6 Session log, 30 CLI/release tests passed; added two tests. No fresh full Python run since `f32c238` (current suite expected 304 tests, not a measured full pass).
- 32 implementation branches merged through m32; Git and integration reports preserve history. No active background work is assumed. Check status before creating worktrees.
- Formal acceptance: 0/14. `python3 scripts/migrate.py check` exits 1 with `Migration stopped: due case transport.cancel-dns-connect has no tests`. Of 79 currently catalogued cases, 40 have test mappings (40/41 for first slice); mappings alone do not prove assertion equivalence. Inventory covers 166 source/build files and 45 reference Python scripts, not equivalent behavior of every file.

## Latest development delivery

See [macOS local delivery](macos-local-delivery.md): native IUTF8 prompt restoration, quiet interactive ask status, verified arm64 archive and no-overwrite local `nib-rust` installer. The maintainer requested macOS first and will handle native Linux separately; formal parity and acceptance remain open.

See the [follow-up provider streaming review](provider-streaming-review.md#follow-up-wire-and-native-fixture-review) for the unaccepted wire encoding, SSE and timing fixes and the new opt-in native Linux pending-connect fixture. The fixture is compiled on macOS, not executed on Linux; the missing evidence remains open and the formal migration gate still fails. Use the documented native test command instead of repeating macOS backlog probes.

See [Session picker integration](session-picker-integration.md) for the increment after `324c2cf`: live `/resume` with full ID or project prefix, recent Session picker, failure-safe acknowledgement, restored recall, corrected `-c` and origin profile/status semantics, and fresh profile/tuning on `/new`. A new extracted Release artifact passed 315 Python tests across 26 scripts; 159 default Rust tests passed. Native pending TCP handshake cancellation remains unverified; acceptance unchanged. This supersedes the artifact/test counts below.

See [Run output integration](run-output-integration.md) for the newer increment after `6715b11`: reference credential masking before clipping, masked full-output archives and live/restored presentation, historical native replay compatibility, request-deadline cleanup, and 512-cycle resource soak. The new extracted Release artifact passed 312 Python tests across 26 scripts; 158 default Rust tests and the separate soak passed. This supersedes the artifact/test counts below. Native pending TCP handshake evidence remains unavailable and acceptance is unchanged.

See [macOS development artifact review](macos-delivery-review.md) for the increment after this handoff: bounded HTTP error detail, retry and argument-only timing assertions, explicit offline user file CLI with confirmation and same-process rollback, PTY fixture synchronization, descriptor soak, same-host Zig/Rust microbenchmarks, and a verified local macOS arm64 archive. The complete extracted-Release Python regression passed 310 tests across 26 scripts; the Rust default suite passed 154 plus one explicitly run soak. Native pending TCP handshake cancellation still has no acceptable fixture or evidence; full feature and assertion parity remains incomplete. Do not redo these delivered changes or treat the local archive as a cutover candidate. The remaining work table in the review supersedes the older counts below.

## Next actions in dependency order

1. **Transport evidence first.** Read `provider-streaming-review.md`, `transport-evaluation.md`, `eighth-wave-integration.md`, transport tests and pinned cancellation semantics. Native pending TCP handshake remains unverified: former 18 loopback attempts and most recent 24 attempts established or reset, never continuously pending. Do not repeat identical probes indefinitely or substitute initial EINPROGRESS / injected pending future / TLS stall as native evidence. Seek a controlled isolated native network fixture with demonstrable pending state and cancellation/resource release; no external targets or host-wide network modifications. If unavailable, keep the blocker open and record the prerequisite. Review all first-slice assertions separately.
2. **Run and files.** Pure QuickJS, promise handling, cancellation, previews, native recording and replay already exist. Independent workspace library and `workspace_inspect` example exist. Close record compatibility and explicit user-controlled file workflows (preview, consent, change, rollback, path isolation); do not expose unrestricted model-side shell/files/network execution. Distinguish independently tested service from integrated product behavior.
3. **Platform/background.** Fixture process ownership and mock task bookkeeping/recovery exist; actual delegation and external execution are outstanding. Continue bounded lifecycle, accounting, recovery, user-visible diagnostics and resource guarantees. Do not turn simulated execution into unrestricted autonomous host capabilities or offensive workflows. Document any unimplemented capability accurately.
4. **Extensions.** Local opt-in skill/plugin metadata and frozen validated snapshots exist. Improve explicit local configuration, diagnostics and lifecycle; external MCP/web/plugin execution remains unbound. Keep declaration support distinct from runtime support.
5. **Session, Provider, auth, TUI, replay, images, CLI.** Audit pinned cases and fill concrete behavior gaps, including exact record semantics, compaction evidence/recovery, continuation protocols, auth precedence, interactive edge cases and replay formats. Offline fork creation, manual compaction, effort and model selection, TUI image selection, image quotas and clearing, decoder bounds and local metadata diagnostics are already implemented. Read the wave reports before duplicating work.
6. **Integrated validation, performance, packaging and review.** Run all checks below, add actual stable long-running resource tests, audit original assertions and update evidence only when warranted. Use matched workloads for Zig/Rust comparison; current microbenchmarks only measure Rust. Prepare local artifact and review report with explicit gaps. Do not mark acceptance or publish/install without maintainer approval. Full cross-platform parity remains deferred.

## Execution workflow

The user approved independent worktrees and parallel coding for separable modules. Main agent owns shared interfaces, conflict resolution and final validation. Use explicit absolute file paths and explicit bash cwd in delegated tasks (default cwd remains master). Verify each branch base and clean status, commit implementation and its tests, review then merge. Do not delegate unsafe capabilities or production credential access. Avoid more fixture-only batches merely to increase branch/test counts. Keep notes in repository; continue useful independent work without pause, but never claim completion of missing functionality or promise background progress after a session ends.

## Validation commands

```sh
python3 scripts/migrate.py status
python3 scripts/migrate.py next
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 scripts/migrate.py check
cargo build --locked --release
```

Full offline Python regression (run from repository root after debug build):

```python
import os, pathlib, subprocess, sys, tempfile
sys.path.insert(0, 'scripts')
from migrate import Migration
root = pathlib.Path.cwd()
with tempfile.TemporaryDirectory(prefix='nib-regression-') as home:
    env = Migration().test_environment(pathlib.Path(home))
    env['NIB_TEST_BIN'] = str(root / 'target/debug/nib')
    for key, default in [('CARGO_HOME', '.cargo'), ('RUSTUP_HOME', '.rustup')]:
        env[key] = os.environ.get(key, str(pathlib.Path.home() / default))
    for path in sorted(root.glob('tests/test_*.py')) + sorted(root.glob('tests/parity/test_*.py')):
        subprocess.run([sys.executable, str(path)], env=env, check=True)
```

The Cargo/Rustup variables are for example fixture builds only; never inherit provider tokens or model endpoint overrides. `scripts/bench_macos.py target/release/nib --samples 30 --warmups 3` measures bounded pure workloads; `scripts/package_macos.py target/release/nib <new-output-directory>` and `scripts/release_artifact.py <output-directory> macos arm64` produce/verify local unsigned development artifacts, not installation.

## Completion rule

All supported target capabilities must have real integration and equivalent reviewed assertions, complete macOS regression/resource and compatibility evidence, matched performance results, verified artifact and maintainer review. Keep unavailable or unsafe functionality, unproven cases and deferred native platform requirements explicit. See `macos-completion-plan.md` for the complete dependency checklist, `ninth-wave-integration.md` for last full run, and earlier integration/handoff reports for details. The current checkpoint is not final delivery.
