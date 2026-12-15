# R48 — Provider pending-window filtering in Rust

Date: 2026-12-15. Base commit `bc24694`.

## Change

Upstream `provider.test.ts` registers a slow SDK plugin and asserts catalog
reads do not wait, while the configured `custom` provider is not yet visible
(`/api/provider` omits it, `/api/provider/custom` answers 404
`ProviderNotFoundError`) until activation settles.

Previously the shim faked `SdkPlugins.register` and filtered/rewrote the Rust
`/api/provider` responses in `routes.ts`. Now:

- Rust owns the pending window: `src/plugin_host.rs`
  (`set_sdk_plugin_pending`, `has_pending_sdk_plugins`) tracks pending plugin
  IDs per canonical location, exposed only through the env-gated test seam
  `POST /__rust_shim/sdk_plugin_pending` (`OPENCODE_RUST_TEST_SEAMS=1`).
- `src/main.rs` `list_providers` / `get_provider` check
  `pending_config_provider_ids(dir)` (config-defined providers from
  `config::load(dir).raw` via `providers::config_provider_infos`); while any
  SDK plugin is pending those configured providers are omitted/404, while
  built-ins and `/api/agent`, `/api/model`, `/api/skill`, `/api/integration`
  continue answering.
- The shim `routes.ts` no longer maintains its pending map or intercepts
  `/api/provider`; the fake `SdkPlugins.register` simply reports pending
  start/end to the Rust seam, and `SpawnOptions.testSeams` is passed on
  dedicated spawns. The activation Effect still runs in the shim context and
  gates the test's `Deferred`/`started` sequence; only the provider visibility
  being asserted is Rust behavior.

## Verification

- `cargo test --locked --bin opencode-rust pending_sdk_plugin_window`:
  **1 passed / 0 failed** (per-location tracking unit).
- `cargo test --locked --test official_providers provider_pending_window_hides_configured_provider`:
  **1 passed / 0 failed** (black-box seam start/end, list omission, 404
  ProviderNotFoundError, catalog endpoints 200, re-visible after end).
- `scripts/upstream-c.sh provider`: **1 pass / 0 fail** (8 expect calls).
- `cargo test --locked --tests`: **1785 passed / 0 failed** (29 targets;
  `/tmp/opencode/r48b-cargo-tests.log`).
- Full runners after r48 provider changes: A **64/64** (23 files), B
  **42/42** (13), C **36/36** (15), exit 0 each
  (`/tmp/opencode/r48b-a.log`, `r48b-b.log`, `r48b-c.log`).
- `scripts/official-full.sh --check`: OK (69 embedded = 69 on disk).
- Updated shim snapshot: `docs/r48-shim.diff` (2879 lines vs pristine).
