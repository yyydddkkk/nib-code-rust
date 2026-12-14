# Wave 16 — Zig parity audit and repair queue

**Decision: keep Zig as the reference. Do not cut over.** This is a source
audit plus local regression evidence, not an acceptance record. The pinned
reference is nib 0.34.0 (`87d4578afce2723267de4599b8df178185e200c8`).
All four reports describe Rust `d2632b1` **before** the fixes below. Read
the follow-up table before acting on a finding.

## Coverage and limits

The inventory covers 166 reference source/build files and 45 reference
test scripts. For M1–M8 we checked the recorded reviews, inventory and
cumulative gates, not every assertion afresh. The four parallel reviews
examined the remaining 29 assigned scripts and 67 due case groups, including
inherited obligations. They used targeted source and assertion inspection,
not differential execution of the complete Zig and Rust products.

| Scope | Assigned scripts | Due groups | Groups without a test mapping | Report |
| --- | ---: | ---: | ---: | --- |
| M1–M8 | 16 | 191 | 0 | [Accepted scope and exclusions](../progress.json) |
| M9 | 8 | 36 | 0 | [Background](background.md) |
| M10 | 5 | 4 | 4 | [Extensions](extensions.md) |
| M11 | 2 | 9 | 9 | [Replay and images](presentation.md) |
| M12 | 4 | 8 | 7 | [Terminal UX](presentation.md) |
| M13 | 10 | 3 | 3 | [CLI and distribution](release.md) |
| M14 | 0 | 7 | 7 | [Native evidence and cutover](release.md) |

The reports contain **70 findings**, not 70 independent defects: 11 traced
as implemented in the stated scope, 34 partial, 13 missing, 7 intentional
differences and 5 unverified. They overlap (e.g. BG16-05 and PRES-17).
Counts describe the audit baseline, not a feature completion percentage.

The 30 empty test lists in `migration/cases.json` are evidence gaps, not
proof of missing implementations. All 31 groups due after M9 are inherited;
direct behavior from 21 scripts assigned to M10–M13 still needs case-level
inventory. Conversely, 22 of M9's 36 groups are marked safety-restricted.
A green gate or a mapped symbol cannot be substituted for original assertions.
Do not change the acceptance ledger or remove exclusions to make a gate pass.

## First repair batch

| Finding | Mainline change | Regression evidence / remaining scope |
| --- | --- | --- |
| BG16-01 | `c1be0a2` — fork snapshots use placeholders for every sibling Run in the current Step. | `test_fork_second_run_omits_current_real_results` failed before the fix. The child wire and child log omit a parent-only file result; earlier committed output remains. Tool-free child policy unchanged. |
| BG16-02 | `992f4f2` — serialize lifecycle and Session appends; persist registration before dispatch and bind the child before the first request. | `failed_registration_never_launches_or_leaves_a_reservation` and `test_registration_and_binding_are_durable_before_child_request` cover rejected append, prefix recovery, a single lost delivery, no relaunch and advanced IDs. A copied prefix is not an OS crash or native process teardown test. |
| EX-08 | `987590f` — require a command token immediately after the slash. | `frozen_package_catalog_inherited_even_after_registration_removed` checks space, tab, newline, CR and valid arguments. |
| PRES-02 | `fb98b31` — explain original-Run opt-in on absent replay evidence. | `test_missing_recording_explains_opt_in` and `test_invalid_recording_is_not_reported_as_missing` distinguish missing from malformed input. |
| PRES-03 (partial) | `5bc02fb` — restore verified successful native literal hashes on first recorded Run after resume. | `test_resume_restores_only_committed_literal_hashes` failed before the fix. `test_resume_does_not_alias_unverified_results` covers mismatched identity, altered data and incomplete/absent metadata. No claim for legacy interleaving or concurrent Run adoption. |
| REL-02 | `1f2f444` — report configured provider in help, with invalid-config fallback. | `test_help_active_provider` uses isolated fixtures. No credential-dependent fallback or transport lookup. |

## Integrated local evidence at `1f2f444`

- `python3 scripts/migrate.py check` exited 0: formatting, strict Clippy,
  locked builds, Rust 255 passed / 2 ignored; cumulative Python 321 passed /
  26 skipped (files 1, platform 18, background 7). The runner reported
  **background not yet accepted**.
- Additional debug-binary suites: extensions 20, replay_images 32, user_images
  11, tui 35, cli_release 40 and test_ci 9 passed. These are test executions,
  not distinct reference assertions. No live model, release or cutover.

## Follow-up integration (Waves 17–18)

| Finding | Change and evidence | Remaining boundary |
| --- | --- | --- |
| BG16-12 | `9d70d1a`: retry with JSON correction, separate Codex instructions, cumulative usage and redacted 512-byte UTF-8 diagnostics. See `ToolFreeQueries` retry and exhaustion tests. | No general schema validator or live service testing. |
| EX-01 | `26983e8`: standalone server order survives parsing and Session freezing; `test_standalone_mcp_header_preserves_declaration_order` checks mixed switches. | Not runtime server discovery. |
| EX-05 | `51f66ff`: cursor-aware native skill completion, Enter/Tab insertion and scrolling in PTY tests. | Plugin skill completion is separate. |
| BG16-11 | `ad0ea8e`: own-child `resume` and legacy `id`, conflicts, admission and parent binding checks. The integrated host distinguishes busy reservations by error type, not message text. | Tool-free only; unclaimed results still block reuse. |
| EX-04 | `f948afa`: explicit expansion and authorized read guidance. `test_indexed_skill_reads_obey_workspace_roots` covers both permitted and denied reads. | No additional workspace rights or plugin execution. |
| REL-19 | `698b8d6`: `scripts/bench_record.py` pairs isolated Rust Sessions, validates output and sidecars, and omits warmups. | Instrumentation only, not a matched Zig/Release performance comparison. |

## Waves 19–20: offline components and Session image handoff

- EX-11 (`cd25f55`) and EX-12 (`70068c4`) have offline MCP catalog and
  bounded HTML rendering primitives. Neither exposes live network access
  or starts an MCP server. Transport and explicit Session binding are open.
- PRES-08/09 (`1e72d8c`, `89c075a`): explicit workspace view stores bounded
  images, reports metadata, and hands owned references to Session. Chat
  groups sibling tool results before a user image follow-up. Responses uses
  multipart tool output for OpenAI and Codex and a follow-up for other hosts.
  Anthropic nests the attachment. The budget spans user and tool images;
  child snapshots and summaries omit pixels. Offline replay uses metadata
  only, with separate flags to preserve old capability lists.
- Evidence: `tests/parity/test_user_images.py` covers the four-image
  concurrent cap, provider placement, no-vision refusal, resume after file
  removal and replay without pixels. `test_websocket_view_incremental_and_full_replay`
  checks Codex reuse and fallback. This does not verify clipboard acquisition,
  background Run adoption, MCP image results or Windows storage.
- Local cumulative migration check at the integrated code: 282 Rust tests
  passed / 2 ignored, 329 Python tests passed / 26 skipped. Additional suites:
  extensions 22, replay_images 34, user_images 17, tui 38, cli_release 40,
  bench_record 6, ci 9. The initial additional TUI run hit a selection
  timing failure; after `42d45c0` waited for idle before model/effort changes,
  the full TUI suite passed. No acceptance, publishing or cutover.

## Waves 21–22: protocol work and opt-in fetch

- EX-11 (`b13377d`): modern MCP discovery, legacy initialization and
  JSON/line/SSE reply handling now drive the catalog over a caller-supplied
  exchange. Scripted tests verify ID matching, cached schemas, pagination,
  invalidation and error handling. No live Session MCP binding or child launch.
- EX-12 (`918c050`, `93440c7`): only an explicit process-level
  `NIB_FETCH_ORIGIN` enables Session fetch. Tests cover actual GETs to a
  loopback fixture, same-origin redirects, rejection before cross-origin
  dispatch, raw and rendered content, cancellation, timeouts, size bounds,
  absence on resume without the grant and replay without network access.
  Identity encoding only; no public HTTPS or proxy parity is claimed.
- EX-13 (`55fd560`): offline request and response contracts for Codex,
  OpenAI, Anthropic and DeepSeek, not live provider search.
- Integrated macOS validation: cumulative check passed (304 Rust tests,
  329 Python tests; 2 ignored and 26 skipped). Additional suites passed:
  extensions 26, replay_images 36, user_images 17, tui 38, cli_release 40,
  bench_record 6, ci 9. Background remains unaccepted.

## Remaining work, in dependency order

1. **Session boundaries** (BG16-05/07/08/11/12, PRES-17). Align reuse
   syntax and LLM retry behavior. Design acknowledged interjection delivery
   before changing TUI queues. Keep whole-Run adoption and concurrent sidecar
   flushing together; explicit jobs do not establish that contract.
2. **Extensions** (EX-01/04/05/10–13). Preserve declaration order and make
   skill guidance truthful. Test enabled vs disabled contexts separately.
   MCP discovery, schema/call dispatch, fetch and provider search require
   explicit capability contracts and isolated fixtures. Do not enable child
   host access, arbitrary plugin execution or detached processes as a shortcut.
3. **Images and presentation** (PRES-08/09/12–22). Extend the foreground
   image path to future background and MCP handoffs. Keep clipboard and
   native PTY evidence distinct from explicit workspace view.
4. **Release blockers** (REL-06/07/08/10/12/14/16/17/21). Live Lite, update
   and install transactions, Windows terminal behavior, CI orchestration,
   platform isolation, native memory evidence and a real final gate remain.
   Match feature sets and workloads before comparing performance. Native
   Windows and Linux results cannot be inferred from a macOS run.

Reproduce locally with `python3 scripts/migrate.py status` and
`python3 scripts/migrate.py check`, then run the extensions, replay_images,
user_images, tui and cli_release scripts under `tests/parity/` plus
`python3 tests/test_ci.py`. The latter scripts are **additional** checks;
a debug CLI smoke run is not release-artifact validation. Use isolated fixture
homes only. Final acceptance and cutover are separate maintainer decisions.
