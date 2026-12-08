# Ninth-wave macOS integration

Base `d447ef6`. Merged m30 (`c17c8ab`), m31 (`8bfeffa`) and m32 (`39cb1e4`) without conflicts.

- TUI `/image <path>` explicitly selects an attachment for the next message, `/image` lists selections, and `/image-clear` clears them. Import occurs on submission. Historical transcript attachment labels include filename and dimensions. Ordinary pasted paths remain text; no implicit capture.
- Provider decoders validate completion fields, usage, indices and tool-call identities, bound event and cumulative payload sizes, and avoid incremental WebSocket continuation from incomplete replay history. Exact malformed-event diagnostics remain incomplete.
- Extension snapshots undergo structural validation, with bounded offline catalog and validation diagnostics. This does not establish authenticity or execute external extensions.

macOS arm64 integrated validation: format, strict Clippy, 152 Rust tests, debug build, 301 Python tests and Release build passed. Release artifact 10,170,992 bytes, 13.37 s incremental build. Full Python suite used isolated synthetic homes and loopback mocks. `migrate.py check` remains blocked by missing native TCP cancellation evidence (`transport.cancel-dns-connect`). No acceptance or cutover. Host capability integration, live delegation, external extension runtime and native Linux/Windows validation remain outstanding.
