# Masked Run output and archive integration

Base: `6715b11`. Pinned reference: Zig 0.34.0, `87d4578afce2723267de4599b8df178185e200c8`. This is a development increment, not acceptance.

## Reference contracts and implementation

- `src/sandbox/redaction.zig`: matched the six credential families, complete ASCII-token boundaries, exact 36-character GitHub suffix and at-least-24-character OpenAI suffix, and rendered JSON escape handling. Rust returns the original borrowed string when nothing changes, masks console entries before capture clipping, and masks completion/error text before budget rendering. No mutation of JS values, source or prior logs. This is accidental-disclosure mitigation, not a general secret detector or security boundary.
- `docs/run-output.md`, `src/session/output.zig`: normal Run previews, provider tool-result envelope, Session log, and TUI presentation use masked output. Raw opt-in diagnostic `js --record` and `NIB_RECORD=on` sidecars intentionally remain raw and must not be shared unreviewed. The second console capture is allocated only when masking changes an entry; raw and presentation capture retain independent bounded counters and head/tail data.
- Native footers now use `output_policy: 2`; the Rust-only data schema is unchanged except for optional archive reference metadata. Offline replay still compares policy-0 native records privately against their historic unmasked envelope, but displays masked output. New native records compare raw captured results and the masked envelope. Legacy replay also uses the shared matcher and masks before report-budget clipping. Full legacy Zig formatting and diagnostic location adjustment remain unported.
- Truncated Run previews or console output beyond 64 KiB now trigger Session-owned UTF-8 output archives, capped at 16 MiB, with a prefix label if the full output cannot be retained. This extends the existing content-addressed evidence storage used by compaction. The archive contains masked logs plus completion/error, not Run source, and is independent of raw recording opt-in. Atomic regular-file publication, existing-file byte validation, 0700 directory and 0600 file modes use the existing Unix implementation. No new model filesystem binding. An optional reference is persisted in the Run envelope and metadata; it consumes preview budget. Failed archive writes do not fail the Step and publish no phantom reference. A crash or uncommitted Step can leave an unreferenced archive; no pruning introduced. TUI live/restored views show the reference, but do not load arbitrary paths. Native replay reproduces the envelope, not a verification of artifact availability or content; script overrides do not point to the original output.
- New Python cases exercise the actual model loop with local mocks: dynamic synthetic credential strings absent from events, provider context and main log; raw sidecar retention; current and historical policy replay; archive contents, permissions, deduplication, bounded preview, opt-out of raw recording, and nonfatal unavailable archive storage. Existing large-result assertions now additionally check the exact stored artifact and reference.

## Transport

Added direct request-deadline ownership evidence for the pinned `cancel.zig:33–52` assertion: a pending future and a spawned runtime-owned task drop before return, the external cancellation flag remains unset, the runtime is retired, and timeout is bounded. This is not native TCP handshake evidence. Extended the isolated descriptor soak from 64 to 512 cycles: eight reused requests plus cancellation per cycle, one final recovery request (4,609 requests). Passed in 44.22 s, including peer closure, runtime retirement, per-cycle descriptor bound and exact final descriptor baseline. Sustained full-agent memory stability remains unverified.

No new isolated pending-handshake fixture became available. `python3 scripts/migrate.py check` still stops at `transport.cancel-dns-connect`. No ledger edits or acceptance.

## Validation and artifact

On macOS 27.0 arm64, format check, strict Clippy, 158 Rust default tests (one isolated test ignored), explicit 512-cycle soak (one more passed), debug and example builds passed. Release build passed in 12.64 s (incremental cached dependency build), 10,121,376 executable bytes. Previous cold/warm and matched pure workload numbers describe the prior artifact, not this binary.

A new local package was generated and independently verified; its extracted executable hash matched verification. **Complete extracted-Release Python regression: 312 tests across 26 scripts passed.** Example-driver tests still exercise their debug examples. No real provider services or installed credentials/config/Session storage accessed.

- Artifact directory: `target/macos-run-output.1jajjq/artifact/`
- Archive SHA256: `63dcddade56f8c59fc6b323a4fe46c2c88c59106288f279b234f9e9515926e9b`
- Executable SHA256: `a5ef996077b256f02afee82751638555a04448e37086088a9c2d6a6db3d0293a`
- Full regression log: `target/macos-run-output.1jajjq/release-regression.log`

## Remaining work

The native connect gate, exact reference assertion coverage, full model-tool Run/Session integration, scheduler and background lifecycle, external extension runtime, complete Session/Provider/TUI/CLI compatibility, matched full-agent benchmarks, Linux/Windows validation and authorized cutover remain open. Refer to `macos-delivery-review.md` for the prior artifact and full remaining-work table. No installation, publication or reference changes.
