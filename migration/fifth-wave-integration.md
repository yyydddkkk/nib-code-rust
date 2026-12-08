# Fifth-wave macOS integration

Roadmap: `macos-next.md`. Integrated m18 (`bcadba4`), m19 (`6b9998d`) and m20 (`e6ae4c9`) into master. Resolved overlapping provider wire edits by retaining bounded image parts and explicit summary request mode; Session compaction converts attachments to metadata placeholders without transmitting pixels.

- `nib ask --image ./image.png "Describe this image"` now supports explicit attachments in Chat, Responses and Anthropic requests. Four attachments per ask, 5 MiB each, private deduplicated storage, reference-only logs, confined resume access, placeholders for unavailable or unsupported historical images. Header validation only; lifetime quota, orphan cleanup, TUI and Codex-specific image validation remain outstanding.
- Session records now use actual attempt timing/gap reports and distinguish idle, content and request timeouts. Failed attempt content is discarded on retry. See `session-metrics-handoff.md` for unresolved schema cases.
- Summary mode removes tool definitions, selects provider-compatible reasoning and output budget settings, and permits retry of buffered partial text without exposing it. Responses output length remains advisory, Anthropic retains the reference minimum, and Codex WS compaction continuation requires further tests.

Integrated macOS arm64 validation: format, strict Clippy, 120 Rust tests, debug build, all 265 Python tests (including 4 image, 8 metrics and 3 summary tests), Release build. Release artifact: 9,987,552 bytes; 13.36 s incremental build. Tests used temporary homes/synthetic credentials and loopback services. No matched reference performance comparison.

Migration check exits 1: `due case transport.cancel-dns-connect has no tests`. No changes to acceptance records, no release cutover, and no native Linux/Windows validation.
