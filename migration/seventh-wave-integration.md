# Seventh-wave macOS integration

Base `cd9c36c`. Merged m24 (`7f6fd06`), m25 (`133dc24`), and m26 (`33bdb50`) without conflicts. Local development packaging added in `3ddc9fb`.

- TUI `/model` now supports explicit confirmed same-provider model changes at idle Turn boundaries. Selection commits the resolved model identity before replacing the provider, and resume restores it even without an intervening Turn. Existing instructions, profiles and origin-tagged continuations remain intact. Cross-provider changes, effort selection and remote availability discovery remain outstanding.
- Session resume supports persisted fork histories, inherited cache identity and first-child context retention. `/compact [focus]` works in the line interface and TUI. A failed summary leaves committed history intact. Live child creation, archival and automatic failure backoff remain outstanding.
- `workspace_inspect` provides explicit offline read, tail and diff preview for existing text files. This is an example, not a product CLI or model binding; see `m26-workspace-inspection.md` for limits.
- `scripts/package_macos.py` produces a deterministic local arm64 Mach-O development archive and checksum manifest in a new directory. It verifies the contained binary hash before publishing. No installer, signing, notarization or upload.

## Validation

macOS arm64: formatting, strict Clippy, 128 Rust tests, debug build and all 293 Python tests passed. Release build took 15.16 s incremental. Binary size 10,021,088 bytes; verified local archive size 4,464,408 bytes. Package test used a temporary destination; no installed files changed.

To reproduce: `cargo build --locked --release`, then `python3 scripts/package_macos.py target/release/nib <new-output-directory>` and `python3 scripts/release_artifact.py <output-directory> macos arm64`.

Migration check remains blocked by `transport.cancel-dns-connect` without mapped tests. No acceptance, native Linux/Windows validation or release cutover performed.
