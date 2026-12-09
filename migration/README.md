# Zig to Rust migration loop

The target is full behavioral parity with nib 0.34.0, followed by a separately approved cutover. The independent Rust implementation contains both reviewed slices and work awaiting acceptance; `migrate.py status` reports their authoritative state. The Zig reference is the sibling `../nib-code` at `87d4578afce2723267de4599b8df178185e200c8`. Read committed reference files with `git -C ../nib-code show <commit>:<path>` so the reference does not drift while Zig development continues. Do not edit the Zig repository.

For linked Git worktrees, the runner first looks for the configured reference relative to that checkout, then falls back to the primary checkout's directory if the local path is absent. At each location, if `../nib-code` is absent, the runner also recognizes the renamed sibling `../nibcode`. The pinned commit and inventory checks are unchanged.

The [execution plan](execution-plan.md) defines preparation, shared contracts, slice dependencies, case-level coverage and the review/delegation workflow. Keep preparation separate from acceptance. `cases.json` now records case ownership, due slices and planned test symbols; the runner checks due evidence, but assertion equivalence requires review.

## One iteration

```sh
python3 scripts/migrate.py status
python3 scripts/migrate.py next
```

`next` emits a self-contained implementation brief for the next unfinished slice. Give the brief to a coding session, implement the scope and its parity gate, then run:

```sh
python3 scripts/migrate.py check
```

The check requires the slice's actual parity test file, runs format, Clippy, all Rust unit tests, a debug build, existing black-box tests and every previously accepted parity gate. On Linux, the provider streaming gate additionally runs the opt-in native pending TCP cancellation test. The sandbox gate builds the two native benchmark examples and validates their smoke artifacts. The files gate builds the independent file workflow driver and also exercises actual Session file tools; on Linux it validates the native read benchmark hot-page fixture. The background gate builds its offline bookkeeping fixture and exercises real Session delivery plus safe owned local jobs and tool-free child/LLM loopback requests. The Linux platform gate requires an available native bubblewrap isolation backend; user-configured hooks and approved direct developer commands fail closed without it. An installed Rust compiler fixture is explicitly mounted read-only for the dependency-free local build test (not a credential or cache mount). The CLI/release gate uses a separately built Release binary for its archive validation; other gates retain the Debug binary. A failure stops the iteration; no progress is recorded. Review the diff and reference assertions, then explicitly accept:

```sh
python3 scripts/migrate.py accept --review 'Specific evidence from review and tests'
```

Acceptance reruns the checks and atomically records the review in `progress.json`. The next invocation selects the next slice. Keep each accepted slice in a separate Git commit after review. Do not edit the progress file to bypass the gate.

For an interactive handoff and check in one command:

```sh
python3 scripts/migrate.py loop
```

Or explicitly opt in to one coding Turn using the installed Zig nib:

```sh
python3 scripts/migrate.py loop --agent ~/.local/bin/nib
```

This uses the existing nib's configured provider and may incur model costs. It runs exactly one Turn in the Rust repository, and validates afterward; it neither auto-accepts nor starts another slice. No actual model is needed to run status, next, check or accept. The migration runner is not a runtime dependency.

## Plan and acceptance

`plan.json` is the ordered inventory of slices, reference source globs, reference tests, supporting fixtures and distribution artifacts, and required Rust parity gates. `cases.json` maps pinned behavior groups to owning and due slices and planned Rust test symbols; extend the map before each slice. `status` checks that every tracked baseline source/build file, test script, and supporting artifact in the declared inventory is accounted for. A reference test assigned to a slice may depend on later slices; retain its cases and record such dependencies explicitly rather than deleting or weakening assertions. Slice acceptance is based on the declared scope, not on a count of translated lines.

A parity gate is an offline Python black-box test suite that uses `NIB_TEST_BIN`. Port the original cases it covers, including error paths, and retain their useful fixtures. `check` requires the gate and the test path/symbol for every due case; this is a mechanical check, not proof that it contains all meaningful assertions. It isolates subprocess home and provider environments and continues to run all gates after the final acceptance. Review the original suite and the implementation before accepting; record gaps and withhold acceptance when the slice's scope is incomplete. Never replace a failing assertion with an unconditional pass. Tests must use temporary homes/workspaces, mock providers and synthetic credentials. Do not access the live nib auth/config/session store.

The product principles and UI/log behavior in the reference docs apply. Use Rust libraries when they remove real maintenance cost. Keep concrete types and direct ownership; measure optional features, TLS, runtime, rendering, and binary size. Do not add a heavyweight framework simply to port a small component.

## Final gate

The final slice is more than a local green check:

- Audit all 45 original Python test scripts, all reference unit-test behaviors, and documentation contracts. Retain equivalent tests or explicitly reviewed platform exclusions. Check persisted Session/config/record compatibility with pinned fixtures.
- Validate Linux and macOS full suites and Windows preview on native runners, with the actual release artifact. Attach runner results to the final review.
- Measure the full Rust and Zig agents on the same host, same workload and equivalent features using the reference memory, scheduler and prompt fixtures. Record cold/warm builds and target disk usage as well as release bytes, idle and working PSS/RSS, and latency. Never treat prototype measurements as parity measurements.
- Preserve the dependency audit and release/install checks. Do not replace the installed Zig binary or publish a release without separate approval.

`progress.json` records accepted slices, not an estimated completion percentage. See [Linux validation](linux-native-validation.md) and the [streaming](provider-streaming-review.md) and [protocol](provider-protocols-review.md) reviews for the recorded evidence. Assertion-equivalence review and maintainer acceptance remain separate.
