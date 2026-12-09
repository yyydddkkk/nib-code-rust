# Platform/process slice review

Reference: nib 0.34.0, `87d4578afce2723267de4599b8df178185e200c8`.
Scope: explicit local authority, actual safe process lifecycle, user-owned
hook execution, credential boundaries, and native compatibility requirements.

## Maintainer safety decision

The maintainer explicitly selected “同意安全优先差异，继续迁移” in response
to the question about not reproducing unrestricted model shell access.
The follow-up requested ordinary developer operations remain usable, with
dangerous operations such as rm constrained, consistent with the reference's
safety intent. The implementation therefore supports real local developer
commands and user-configured hooks, not an inert fixture-only product,
while retaining an enforced native isolation boundary.

This is an intentional safety adaptation, not a claim that the reference's
unrestricted default/off shell, complete shell grammar, implicit ambient
cache permissions or unrestricted external writes passed their original
assertions. The corresponding case entries identify the approved
divergences and test the real safer behavior instead. No shell-policy
evasion or dangerous operation execution is needed to validate it.

## Evidence and actual behavior

| Contract | Evidence |
| --- | --- |
| Explicit resolved authority | `Settings` retains resolved sandbox and hooks configuration. Canonical workspace plus existing explicitly configured roots in workspace mode; root selection never adds authority. Broad/system/credential roots refused; protected data and its canonical aliases remain excluded. Legacy off/default retains strict file workspace access and disables model process commands; environment off revokes extra roots. Tests exercise actual file effects and refusal, not simulated metadata. |
| Ordinary local developer commands | `tools.bash` is a compatibility name for approved direct argv commands in explicitly configured workspace mode with a native backend. Actual printf/pwd (including scoped cwd), false/timeout, C compilation and dependency-free Rust cargo check are tested. Standard read/inspection and build/check commands are usable; rm/privileged commands and unrestricted model shell are not. Separate calls sequence dependent operations; there is no shell expansion/detachment. |
| Trusted executable and Rust compiler | Use canonical trusted system executable paths; actual compiler symlink resolution is tested. Optional user-set `NIB_LOCAL_RUST_TOOLCHAIN` identifies an installed compiler directory that is mounted read-only, not the broader Rustup home or credentials/cache. The gate obtains the installed compiler path through the explicit Cargo build environment and checks actual `cargo check --offline` in a temporary project. |
| Native isolation | Linux system bubblewrap creates private process/network namespaces, readonly system executables, a readonly namespace root, explicit writable project/extra roots, private HOME/temp, and safe devices. Protected paths inside mounts are hidden; existing project state/credentials and ambient environment are not inherited. A synthetic external file and alias remain unchanged, and a probe toward the already-running loopback test provider cannot connect. An actual isolated local process is used, not a lexical policy claim. |
| Process ownership and output | Native tests actually merge stdout/stderr and preserve exit status, cap captured output while draining the pipe, and ensure delayed benign descendant markers never appear after normal exit, timeout or cancellation. The child owner joins/reaps; the older fixed leaf fixture tests remain. Model nonzero exits are returned data with actual process completion summary sorted by creation index, bounded operation previews and omitted counts. |
| File observations after native effects | A trusted configured isolated hook makes a same-size modification to an observed synthetic file; the subsequent stale model overwrite is refused. Process writes are not fabricated as edit/write diff or undo data. |
| Credential isolation | Actual Codex synthetic credential file is inaccessible through file and approved local process paths. User-configured hooks inherit no ambient credential variables, including arbitrary synthetic custom names; no real provider credential or public endpoint is used. |
| After-edit hooks | Actual configured commands are batched once for a settled changed Run, file values are shell-quoted, environment NIB_EVENT/NIB_FILES supplied, success silent. First failure stops later commands, produces bounded masked JSON failure payload and notice, and logs event/exit/duration. Run success is not turned into a JS failure. Replay uses saved payload and never runs hooks. Unconfigured/standalone JS remain inert. |
| Turn-end hooks | Actual root ask completed/failed/cancelled statuses and one hook record per configured attempt. Synchronous owned finalization (bounded 30 seconds) rather than detached jobs; root-only eligibility. Child and native TUI cases remain mapped to their owners. |
| Temp and cache policy | Private disposable TMPDIR and safe devices usable; actual explicitly authorized synthetic cache directory works. No ambient home/cache or executable directory write grant. Scoped cwd in a separately authorized directory aligns file read/search and local pwd but does not authorize its neighbor. |

## Compatibility and remaining obligations

Linux local process and hook execution require a usable system bubblewrap.
The native proof uses the actual host backend and harmless fixtures. If it
is unavailable, there is no unrestricted fallback. The Linux fixture
also validates a separately mounted read-only installed Rust toolchain;
no live registry cache is exposed automatically.

macOS and Windows general process/Hook execution fail closed pending
equivalent verified native isolation. The reference's Windows Jobs suite
and macOS native policy tests are **not** claimed as passing. Native
runners or explicit maintainer-reviewed platform exclusions are required
at final-parity. Background-owned local work must reuse the safe command
and process ownership contract; arbitrary detached shell is not included.
Native PTY hook presentation/status and child hook propagation have
explicit downstream cases. Final release/installation replacement remains
separately unapproved.

No real credential, real model endpoint, existing installed Session
store, reference repository change, installation replacement, or
publication was used.

## Validation and acceptance

The maintainer's continuous acceptance authorization and explicit safety
decision apply. Official `check` and final `accept` both succeeded. Final
gate passed 228 ordinary Rust tests, separate Linux transport cancellation,
3 loop, 18 migration runner, 17 streaming, 42 protocol, 15 config/auth, 19
context, 125 log/statistics, 15 Run, 33 file and 22 platform tests.
The platform gate actually used bubblewrap and the installed readonly
Rust toolchain fixture, with no platform skips on this Linux run. The
supplementary offline replay suite also passed all 18 tests. Existing
nonfatal Python SQLite ResourceWarnings remain. The approved safety
differences are explicit; unsupported native platforms are not claimed
as parity evidence.
