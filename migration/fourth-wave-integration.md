# Fourth-wave integration (macOS)

Merged m15 (opt-in pure Run recording and offline replay), m16 (isolated Rust development homes) and m17 (explicit Unicode-safe preview budgets). The integrator connected the resolved Run budget to Session preview rendering and native recording metadata, and replay uses the recorded budget. A regression verifies that a 16 KiB preview is bounded while its complete captured result and replay match are preserved. Default CLI homes are separate from the existing Zig installation; explicit configuration-library callers retain the reference defaults.

On macOS arm64, format, strict Clippy, 120 Rust tests, debug build and all 250 current Python tests passed. Release build passed: 9,970,144 bytes, 18.47 s incremental dependency build. This is a partial-product measurement, not a matched Zig comparison. See `macos-first.md` for validation scope.

Actual host capability integration and complete recording-format parity are outstanding. The native recording format remains a Rust extension. Full migration check still requires the previously documented native TCP cancellation evidence. No slice acceptance, existing installation access, or release cutover performed.
