# Waves 26–27: local macOS integration

Runtime and delivery revision `2abf09f`; an additional live replacement
fixture was committed at `51f54b0`. The migration target remains Zig
0.34.0 at `87d4578afce2723267de4599b8df178185e200c8`. This is not a
release, a cutover recommendation or acceptance of a migration slice.

## Integrated behavior

- Live Lite uses an owned worker per prompt and shares saved Run navigation
  with the offline viewer. Pipes remain read-only unless explicitly enabled.
  PTY fixtures exercise Unicode editing, cancellation, cleanup and continued
  use. Saved Session headers include the short build commit when available.
- Terminal transcript layout indexes wrapped blocks. PTY tests exercise
  long streams, editable drafts, atomic paste, pinned Run headings, mouse
  selection and repeated resize/reflow, including resumed Sessions.
- macOS workspace commands require a working sandbox-exec probe. Only
  approved read-only leaf utilities are exposed. The tests exercise
  protected paths, missing backend, timeout, cancellation and cleanup.
- Local packaging verifies bounded archives, target headers and checksums.
  Managed updates preserve a previous executable. A disposable test updates
  a running debug installation to Release, resumes the same Session, rolls
  back and replays a recorded file read after the input file is removed.
  Both builds have the same package version.
- The local CI driver discovers top-level and parity tests, uses isolated
  homes, aggregates failures and retains per-script logs and timings. The
  workflow needs disposable pre-provisioned runners; remote CI was not run.

## Native validation

On macOS arm64, `python3 scripts/migrate.py check` passed for background
without acceptance. `python3 scripts/test_all.py` passed locked offline
checks, formatting, strict Clippy, debug and Release builds, 335 Rust tests,
one separately enabled macOS transport soak, and 740 Python tests across
42 scripts. The Linux transport test remained ignored; 26 Python cases
were skipped (files 1, platform 18, background 7). The additional
`python3 tests/parity/test_delivery_session.py` passed separately after
correcting the fixture to distinguish the log from its recording sidecar.
The cumulative migration run overlaps these tests and is not added again.

## Release measurements

The warm-cache Release build reported 21.57 s. Binary: 13,026,128 bytes,
SHA-256 `caaaf74ffc95d2d4e3c1c46fc92e07c551b40f50b3149673c59e255b6649041f`.
Raw observations: [Session](session.json), [microbenchmarks](micro.json).
Absolute binary paths have been made repository-relative.

```sh
python3 scripts/bench_session.py --binary target/release/nib
python3 scripts/bench_macos.py target/release/nib
```

Five loopback trials each checked 32 initial Turns and one resumed Turn,
66 requests and 33 actual file reads. Median elapsed time and peak RSS:
962.10 ms and 15,269,888 bytes for the initial process; 37.69 ms and
14,417,920 bytes for resume. These are process measurements with synthetic
inference, not production latency, process-tree memory or a matched Zig
comparison. Microbenchmarks include process and timing-wrapper overhead.

## Hold cutover

See the [pre-integration inventory](../final-readiness.md). Native Linux
and Windows verification, full-agent matched benchmarks, assertion-level
reconciliation, independent release checks and maintainer acceptance remain
open. Restricted background adoption, child permissions, MCP transports,
terminal differences and macOS command limits are not Zig equivalence.
The local updater is not an online self-update mechanism. No existing
installation or migration ledger was changed.
