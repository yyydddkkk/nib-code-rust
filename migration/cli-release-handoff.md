# CLI/release second-wave handoff (m11)

Baseline: Rust f17d1da25c661648a2f944abf987e735fa6bd868, Zig 87d4578afce2723267de4599b8df178185e200c8. This is an independent implementation checkpoint, not acceptance.

## Implementation and proposed case evidence

- `src/cli.rs`: typed command parsing, Cargo package version printed as `nib <version>`, help independent of configuration, effort and resume validation, stable pre-session JSON errors, stdin prompt and invalid UTF-8 handling, terminal one-line prompt (canonical terminal mode). Retains the Rust extensions `js --record`, `config show`, multiple prompt words and `--`. Help intentionally describes available commands only; no active-provider lookup or credential access.
- `src/main.rs`: shared integration only: dispatch the parsed command, report pre-session errors, pass effort/resume into existing Session paths. No Cargo or shared library interface changes. Integrators should reconcile replay/plugin/Lite/background command registration with the new `Command` enum, not duplicate parsing.
- `scripts/ci_release_metadata.py`: committed-tree classifier ported from the pinned script, adapted to Cargo.toml and Cargo.lock root-version changes; verifies matching bilingual notes and both authored PR and tested merge diffs. Mixed changes, missing history and stale lock take the full CI path. No CI workflow is installed.
- `scripts/release_artifact.py`: local, read-only verification of release naming, stable versions, SHA256SUMS and exactly one bounded regular executable archive entry (tar.gz or ZIP). Rejects unsupported platform, duplicate/missing/malformed checksums, mismatch, links, unexpected path/extra entries. Hashes executable contents without extracting or executing them. This is **not** an installer, update command, binary ABI validator, or authenticity/signature check.
- `tests/parity/test_cli_release.py`: preserves standalone CLI argument errors, UTF-8 and terminal prompt assertions from test_cli.py; preserves all 15 committed-tree scenarios from test_release_metadata.py plus Cargo.lock-specific regressions. Retains release versions/platform/checksum and gzip single-file behavior from src/update.zig using generated local fixtures; checks invalid archive contents for both Unix and Windows packaging. Tests the actual worktree debug binary in a native package fixture and checks its CLI version and standalone JS preview separately. Fixture digest comparison is not native Windows or Linux runtime evidence.

## Outstanding reference assertions and integration dependencies

| Reference | Gap |
| --- | --- |
| test_cli.py / cli/ask_prompt.zig | IUTF8 erase/restore and signal restoration, terminal Turn activity/status cleanup and hiding intermediate text, running-command status and cancellation require terminal/host process integration. Active-provider help and exact single-argument/duplicate-option grammar differ deliberately from current Rust UX. |
| test_windows_cli.py | Basic JS uses the existing Rust JSON preview rather than Zig plain output; native Windows startup, workspace-policy failure, host writes/edits, Session contention, job teardown, idle retry and Unicode path behavior still need native smoke tests. |
| test_lite.py / cli/lite*.zig | Lite supervisor/workers, status and saved Run displays, keyboard behavior, reload and resource limits not implemented. |
| test_update.py / update.zig / update/windows.zig | No network, replacement, executable pinning, latest discovery, downgrade/same-version messages, checksum bypass, symlink replacement, unwritable-target, live Session and crashed pin behavior or Windows rollback tests. Read-only archive check is independent evidence only. |
| test_install.py / install.sh; test_windows_install_update.py / install.ps1 | Archive names and validation checked on fixtures; real installer atomic replacement, mode setting, preservation of installed binary on failures, platform shell/PowerShell and Windows version probe/rollback behavior not exercised. |
| test_dev_install.py | Local dev commit selection, temporary worktree isolation, failed build/copy/rename, interruption, concurrent installs and no stable binary overwrite remain unported; needs approved installer scripts. |
| test_ci.py / scripts/ci_matrix.py / ci_e2e_groups.py / workflows | Duration-based sharding, complete Linux/macOS/Windows coverage, concurrent group execution/logs, release builds and tag/version workflow not ported. |
| test_windows_tui.py | Native Windows terminal/TUI/ConPTY validation requires TUI integration and native runner. |
| main.zig | Agent-input envelope, replay/plugin/Lite/update dispatch and complete production auth/host hooks unavailable; integrate their owning modules. |

No installing, replacement, publishing, endpoint discovery, live credentials/config/session access or migration ledger edits. The package version stays at Cargo's existing 0.1.0; it does not claim Zig 0.34.0 parity. Python helpers use Python 3.11+ stdlib.

## Validation

All commands executed in the assigned checkout and with temporary homes; Cargo uses offline cached dependencies. The module and loop tests use the assigned checkout's `target/debug/nib`.

- Final `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked` (87 tests), `cargo build --locked`: all passed.
- Final `python3 -B tests/parity/test_cli_release.py` (30 tests, including PTY and native artifact smoke) and `python3 -B tests/test_loop.py` (3): all passed.
- `python3 -B scripts/migrate.py check`: blocked before gates, because plan's relative reference path resolves to the absent `nib-code-rust-wave2/nib-code` in this nested worktree (git exit 128). Do not change the plan or add links in another checkout. Main checkout's known native pending-connect case gap remains unresolved.
