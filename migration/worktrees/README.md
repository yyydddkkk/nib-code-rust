# Parallel migration worktrees

These are implementation briefs, not acceptance records. First create a shared development checkpoint containing the current Rust changes and these briefs, then create all worktrees from that same commit. The baseline `progress.json` remains unchanged. The main integration branch reconciles interfaces, Cargo dependency changes and cross-slice tests, and the maintainer accepts slices in plan order.

Tell each coding session to read its assigned file and `common.md` and implement the task. All paths below are relative to the Rust repository.

| Branch | Task file |
| --- | --- |
| `migration/provider` | [`01-provider.md`](01-provider.md) |
| `migration/config-auth` | [`02-config-auth.md`](02-config-auth.md) |
| `migration/session` | [`03-session.md`](03-session.md) |
| `migration/runtime` | [`04-runtime.md`](04-runtime.md) |
| `migration/files` | [`05-files.md`](05-files.md) |
| `migration/tui` | [`06-tui.md`](06-tui.md) |

The second wave covers platform integration, background lifecycle, extensions, replay/images and CLI/release once the shared interfaces are stable. Avoid concurrent edits to the same shared module in different worktrees. Keep useful work in each branch and document deferred integration tests; do not advance the acceptance ledger from a worktree.
