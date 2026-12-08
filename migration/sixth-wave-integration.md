# Sixth-wave macOS integration

Base `281333d`. Merged m21 (`c969de1`), m22 (`b348590`), m23 (`d3d1b34`) without conflicts. Added the isolated process benchmark in `f5eba27`.

- Session recovery rejects unrepaired interior corruption and invalid history replacements, handles empty model-switch records, and retains recent user messages and complete assistant/tool groups during compaction. Evidence archival, manual compaction, fork and background recovery parity remain outstanding.
- TUI `/model` opens a read-only local catalog with prefix filtering, navigation, completion and metadata. It does not switch the active provider or write configuration. See `src/tui/README.md`.
- Image storage has a 100 MiB and 1,024-file per-Session quota, with content deduplication and cooperating-process directory locking. Explicit `nib images clear <session-id>` clears validated attachments for inactive Sessions and preserves logs. No automatic pruning. Partial multi-image imports may leave orphan files; arbitrary external filesystem changes are outside locking guarantees.

## Validation

macOS arm64: format, strict Clippy, 125 Rust tests, debug build, 278 Python tests and Release build passed. All Python suites used isolated synthetic homes and local mocks. Release build 13.74 s incremental, artifact 10,004,624 bytes. Migration check remains blocked by `transport.cancel-dns-connect` missing test evidence; no acceptance or native Linux/Windows checks.

## Process measurement baseline

Run `python3 scripts/bench_macos.py target/release/nib --samples 30 --warmups 3` after `cargo build --locked --release`. This records binary hash, platform, raw samples, nearest-rank percentiles and peak RSS. Workloads are version and pure JS (`console.log(40+2)`) in a temporary home with isolated environment. Wall time includes process spawn and `/usr/bin/time`; peak RSS is macOS reported bytes. These are warm repeated process launches, not cold-start or concurrent workload measurements. No Zig comparison.

Measured on macOS 27.0 arm64, 30 samples after 3 warmups each (other development activity may affect timings):

| Rust artifact | Workload | p50 wall ms | p95 wall ms | p50 RSS bytes |
| --- | --- | ---: | ---: | ---: |
| Wave 5 (9,987,552 B) | version | 5.155 | 5.907 | 6,881,280 |
| Wave 5 | pure JS | 5.241 | 5.596 | 8,585,216 |
| Wave 6 (10,004,624 B) | version | 5.400 | 9.424 | 6,897,664 |
| Wave 6 | pure JS | 5.665 | 5.908 | 8,568,832 |

Wave 5 SHA-256: `5107b93a115772115cf2f5284b9f7a8ccbac254cc87c3ffc33d4f355cf50687f`. Wave 6 SHA-256: `647fd44858783adba136edca20250127a22b9adb8d178e997a4e23a47adde356`. One measurement batch per artifact does not establish a regression or improvement. Repeat under controlled load before drawing a conclusion.
