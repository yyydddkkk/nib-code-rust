# REL-21 · Cutover decision: hold

**Not ready.** This is an offline review aid, not the final gate, acceptance,
or permission to switch or publish. The final gate and independent release
evidence are still missing. Keep the installed release unchanged.

## Reproduce the inventory

From the Rust checkout (use an existing, complete local Zig checkout):

```sh
python3 -B scripts/parity_readiness.py --reference /Users/derekyang/mycode/nib-code
python3 -B scripts/parity_readiness.py --reference /Users/derekyang/mycode/nib-code --json
python3 -B tests/test_parity_readiness.py
```

The inventory exits **1** for a report on hold, **2** for invalid input.
There is deliberately no success/override mode. The tests exit normally.
`--root` selects the Rust tree; the default reference is its sibling
`nib-code`. A missing checkout or unreadable pin yields null assignments
and an explicit warning, not a claim of zero baseline files. The script
reads the three migration ledgers, local gate and test sources, and Git
tree names at the fixed commit. It does not import evidence modules, run
gates, write reports, probe platforms or fetch results.

JSON includes the declared patterns, per-path owners (including conflicts
and unassigned paths), per-slice gate presence, recorded acceptance and
**noncumulative** due counts, all cases with their original notes and links,
unresolved reasons keyed by ID, disposition counts, possible skip sites,
review issues and missing proof. The text view summarizes the inventory
and lists blockers and exceptions. The file classes and globs follow
`scripts/migrate.py`; they do not encompass every documentation contract.
A direct case reference is one ledger field, not a list of all contributing
tests. Its absence calls for tracing, not a conclusion that a behavior is absent.

Python class/function names are collected from syntax trees; Rust function
names are lexical candidates. Neither proves test discovery, unique identity,
execution, assertion content or equivalent scope. Generated tests may need
manual tracing. Skip sites are line-based hints from directly listed gates,
mapped files and immediate `tests/parity/test_*.py` suites. Conditions,
early returns, platform compilation and runner filtering can hide more.
**Actual skips and failures are unknown**, not zero. Missing proof means
not established by these inputs, not that no historical run exists.

## Working-tree snapshot

Rust base `7cae0783b949c2941585e8a8f9ca0ce709b4af33`, Zig 0.34.0
`87d4578afce2723267de4599b8df178185e200c8`. The pin's tree has 166
source/build paths, 45 test scripts and 45 supporting artifacts in scope,
each assigned. **21** scripts lack direct case references. Of 258 case
groups, 30 have empty mappings. Eight slices have acceptance records;
13 gate paths exist. None of these counts estimates parity.

| Pending slice | Due | Unresolved | Gate file |
|---|---:|---:|---|
| background | 36 | 0 | present |
| extensions | 4 | 4 | present |
| replay-images | 9 | 9 | present |
| tui | 8 | 7 | present |
| cli-release | 3 | 3 | present |
| final-parity | 7 | 7 | missing |

There are 22 `safety-restricted-scope` and seven
`maintainer-approved-safety-divergence` entries. Preserve those boundaries.
An approved difference is not equivalent behavior; a restricted scope is
not itself an approved exclusion. For example, background links can point
to a denial or a tool-free child instead of the original child action.
See [Wave 25](wave25/evidence.md). The scan also identified 33 possible
skip/ignore sites, including native Linux transport and macOS PTY checks.
Recompute after integration; no candidate binary was exercised here.

## What must accompany a new decision

1. Review the pinned source, unit assertions, scripts, artifacts and docs
   against the integrated Rust revision. Record retained assertions and
   separately reviewed exclusions by case, including negative paths and
   persisted Session/config/record fixtures. Reconcile unlinked scripts,
   restricted dispositions and remaining mappings with reviewers. Obtain
   slice reviews through the existing process. A real
   `tests/parity/test_final_parity.py` must exercise behavior, not call this
   report or count files.
2. Attach the dependency review, CI required-result and failed-shard
   evidence, release manifest and artifact digests, and native release
   logs. Record exact revision, toolchain, runner OS/arch, command, artifact
   hash, discovered tests, outcomes, retries and skip reasons. Reconcile
   each skip with another native result or reviewed exclusion. Require full
   Linux and macOS suites and Windows preview, including isolation/jobs,
   desktop auth selection, terminal/clipboard, install, rollback, upgrade
   and live replacement. Cover both Linux musl architectures, arm64 macOS
   and both Windows PowerShell editions. Pinned
   `tests/test_windows_install_update.py` checks exact previous bytes and
   cleanup, not just archive validity. Pinned `tests/test_lite.py` can skip
   outside Linux x86-64 and disables timing even when its trial runs.
3. Follow [Wave 16 REL-17–21](wave16/release.md) for matched full-release
   measurements. Retain hashes, toolchains, profiles, feature/workload
   equivalence, verified TLS and successful Turn traces, raw repeated
   same-host samples, cold/warm builds, target disk, stripped size, idle
   and working process-tree PSS and RSS separately, latency distributions,
   scheduler stages and Lite. Include WSS continuation/reconnect memory
   and prompt/schema comparisons with a pinned tokenizer. Pinned
   `scripts/bench-record.py` alternates recording on/off over eight trials
   (omit first), 64 × 128 B and 8 × 1 MiB, checking sidecars apart from
   start time. Pinned `scripts/bench_read.py` checks residency for hot/cold
   reads at offsets 1 and 245753 with 20 samples per combination. A smoke
   run or unmatched local measurements cannot substitute.
4. Attach a separate maintainer decision identifying the reviewed revision,
   evidence, residual differences and approved targets. Switching and
   publishing require explicit authorization; a green gate cannot grant it.
