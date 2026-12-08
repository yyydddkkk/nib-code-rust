# Configuration and auth

Suggested branch: `migration/config-auth`.

Read and follow [shared instructions](common.md) first.

Implement independent configuration resolution, model catalogs and authentication data handling.

Reference: `src/config.zig`, `src/config/`, `src/auth.zig`, `src/auth/`, provider definition/configuration portions of `src/provider.zig`, `docs/config.md`, `docs/providers.md`.

Implement:
1. TOML parsing, configuration precedence and environment overrides.
2. Provider/model catalogs, capabilities, custom providers, effort, context window and limits.
3. Explicit resolved configuration types, with isolation from transport execution.
4. Compatible authentication data formats, credential source selection, redacted diagnostics and configuration persistence.
5. Sign-in protocol behavior against local mock identities and endpoints only.

Use temporary homes and synthetic credentials exclusively. Never read or modify existing nib or Codex credentials. Keep the Provider and CLI integration surface small and document it for the integrator.

Tests: `test_model.py`, `test_provider_login.py`, configuration-specific assertions from `test_effort.py` and `test_limits.py`.

Primary file ownership: `src/config.rs`, `src/config/`, `src/auth.rs`, `src/auth/`, `tests/parity/test_config_auth.py`.
