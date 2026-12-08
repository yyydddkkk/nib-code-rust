# Config/auth implementation handoff

Reference: nib 0.34.0, `87d4578afce2723267de4599b8df178185e200c8`. This worktree prepares the config-auth slice; it does not accept it.

## Interfaces

- `nib::config::Env` is a caller-owned environment snapshot. `home` and `codex_home` resolve explicit overrides or the user home; the library never reads the process environment itself.
- `FileConfig::parse/load`, `resolve`, `startup`, `resume` and `model_entries` separate TOML validation, pure selection and explicit credential lookup. `config::load` is the convenience adapter that reads configuration and credential stores. `Resolved` owns the selected service/model/protocol, endpoint, reasoning state, capabilities, limits and credential. Provider transport owns wire encoding. Session creation should keep the resolved settings rather than reread files. For custom services the actual configured ID is the service identity; session-log must translate this to the pinned custom-provider fields.
- `Reasoning` preserves thinking and requested effort separately. CLI, environment and file precedence is resolved before transport. The existing Chat Completions adapter now distinguishes DeepSeek thinking from custom Chat effort, and carries a credential-source-only 401 hint. Responses and Messages should use the same effective settings and their own protocol-specific effort mappings.
- `save_effort`, `save_model`, `add_endpoint` edit only configuration, not credentials. `save_model` takes an optional explicit effort; otherwise a changed saved model/service resets the saved effort. The caller owns confirmation, live Session changes and coordinating config/credential edits.
- `auth::Store` reads/writes the compatible keys/tokens/last_refresh JSON fields, retains unknown root fields, bounds file sizes, and uses same-directory private atomic writes. `Lookup` implements environment > nib store > Codex CLI (Codex only); `Credential` has a redacted Debug implementation. Pass only its source/description to UI. Never serialize tokens into Session logs or inherited Session config.
- `auth::models` builds model-list request metadata (sensitive key header) and parses the result. Integrate the GET in the add-endpoint flow; no background discovery.
- `auth::oauth::MockIssuer` supports local-only device codes, browser PKCE + state verified callback, token exchange, and refresh to the selected source store. It accepts numeric loopback HTTP issuers only, with no redirects, proxies or DNS. The CLI presents the mock URL; it does not launch a browser. No real OAuth issuer or real credential store was used. Production sign-in transport and browser opening require later integration/review.
- `src/lib.rs` exports the independent modules. `src/main.rs` has a minimal adapter for current Chat Completions, `login`/`logout`, and provisional `config show` (redacted JSON diagnostic). Explicit prototype endpoint-only invocations still work without opening ambient config/credential files. Other providers resolve but are not executed. Keep these adapters small when merging the protocol and CLI branches.

Dependencies: `toml` and `toml_edit` for parsing/comment-aware editing, `tempfile` for atomic same-directory replacement, `base64`, `ring`, `url`, `time` for OAuth and timestamps, Unix `nix/term` for hidden CLI input, and Tokio `io-util` for loopback callback I/O. Several were already transitive dependencies. Reconcile Cargo.toml and Cargo.lock when merging.

## Evidence proposed for maintainer review (not ledger updates)

| Due case | Tests |
| --- | --- |
| effort.precedence | `tests/parity/test_config_auth.py::test_effort_precedence_and_limits` |
| openai.custom-effort | `tests/parity/test_config_auth.py::test_custom_chat_effort_and_api_key_precedence` |
| provider.explicit-effort | `src/config/tests.rs::provider_model_catalogs_and_explicit_effort`, `test_effort_precedence_and_limits` |
| provider.model-catalogs | `src/config/tests.rs::provider_model_catalogs_and_explicit_effort`, `startup_model_entries_and_resume_isolate_provider_overrides`, `test_catalogs_and_credentialed_startup` |

Additional evidence: atomic model/effort edits, endpoint validation, credential precedence, key sign-out, redacted invalid input and rejected requests, permission/unknown-field preservation, mock browser/device sign-in, cancellation, refresh and fallback. Tests use temporary homes, loopback endpoints and fabricated tokens.

## Cross-slice dependencies and known differences

- `test_model.py`: model catalog, save/reset and resume-selection assertions are tested at the configuration interface. TUI selection/filter/cancel, running-Turn guard, same-service history retention vs cross-service Session creation, resume logs and retained Profiles need TUI / session-context / session-log / provider-protocols.
- `test_provider_login.py`: CLI key and mock OAuth flow assertions are ported. Menu, masked TUI entry, fresh-install TUI, usage/status limits, add-endpoint discovery UI and deferred selection need TUI and protocol integration. Codex refresh is tested at the explicit local issuer API, not yet the model request/401 retry path. Child agents and credential inheritance need background. The current CLI does not yet replicate all error prefixes, service labels or Windows terminal masking.
- `test_effort.py`: explicit/implicit precedence and Chat wire fields are covered. The existing streaming gate expects implicit `NIB_REASONING_EFFORT=high` on the compatibility `chat_completions` identity to send enabled thinking. The pinned resolver leaves thinking unset in this case. The library retains the pinned tri-state; the legacy CLI adapter retains the checkpoint wire behavior until the integrator reconciles the gate with the reference. Codex/Anthropic/Responses mappings, constant effort across Runs, legacy Run scheduling inertness, Step records and resume require provider-protocols, session-context, sandbox-run and session-log.
- `test_limits.py`: limits are resolved and range validated; only the three transport durations are consumed by the prototype loop. Actual Step limits/countdown, background concurrency/inheritance, Run output budgeting, prompt rendering and replay remain with their owning slices.
- TOML parsing uses the standard Rust parser, a wider syntax than the Zig subset. Exact semantic error line/text parity and byte-identical preservation of every formatting/CRLF case are not complete. MCP is retained as a parsed table; MCP semantic validation/snapshots, NIB_TUNE validation, extension toggles, UI/Codex Fast persistence and hook execution need downstream integration. Standard TOML integer range is signed 64-bit.
- Library sign-in is intentionally local mock only; no production identity endpoints. Current Chat adapter retains its checkpoint HTTPS/loopback HTTP and non-loopback key policy. Broader protocol integration is owned by the provider worktree.

## Validation in m2

- `cargo fmt --check`: passed.
- `cargo clippy --locked --all-targets -- -D warnings`: passed.
- `cargo test --locked`: 66 passed (10 library, 56 existing binary tests).
- `cargo build --locked`: passed.
- `python3 tests/test_loop.py`: 3 passed.
- `python3 tests/parity/test_config_auth.py`: 6 passed.
- `python3 tests/parity/test_provider_streaming.py`: 17 passed after preserving the legacy implicit effort wire contract.
- `python3 tests/test_migration.py`: 14 passed, one inventory test errored on the missing sibling reference repository.
- Python black-box tests ran against the worktree debug binary with a cleared environment and temporary HOME/NIB_HOME/CODEX_HOME.

Migration `next` and `check` currently stop because the runner expects the reference repository at the sibling path `../nib-code`; this worktree reads the pinned reference from `/Users/derekyang/mycode/nib-code` instead. No reference tree, gate runner, plan, case ownership or progress file was modified.
