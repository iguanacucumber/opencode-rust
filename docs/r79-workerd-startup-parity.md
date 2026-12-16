# R79 — workerd profile startup/embedder parity

Date: 2026-12-16. Base commit `7764367`.

This slice closes the remaining bounded `workerd.test.ts` startup
legs and removes idle background work from the profile:

- **W3** (`workerd.test.ts:114`): the workerd profile serves the
  bundled models.dev snapshot with no host cache and no network
  unless model fetching is explicitly enabled. Rust previously
  loaded `$XDG_CACHE_HOME/opencode-rust/models.json` and ran
  config-provider `GET /models` discovery at boot. `src/main.rs`
  now skips both when `workerd_profile` is set; explicit config
  models still merge (`registry.merge_config`), and the background
  catalog refresh was already profile-gated.
- **W12** (`workerd.test.ts:401`): booting the profile leaves zero
  pending idle timers. The unconditional 150 ms automation
  scheduler (which wrote the DO SQL snapshot lease every tick) is
  now spawned only on the default profile; the profile runs no
  scheduler task, matching upstream's `models.fetch:false` /
  Iroh-disabled / no-PluginUpdate-loop posture.
- **W10** (`workerd.test.ts:335`): profile PTY create now answers
  the upstream message `"PTY sessions are not available in this
  runtime"` (503 `service:"pty"`), while list is `[]` and get
  missing is 404 `PtyNotFoundError{ptyID}`.
- **W4/W13** (`workerd.test.ts:122/:430`): plugin update empty
  targets `204`, non-empty targets 503 `ServiceUnavailableError`
  `service:"npm"` with `"Npm.add is not supported in this runtime"`;
  no installer or 24-hour update loop exists.

Tests (`tests/workerd_profile.rs`, BB-PROF labelled):

- Each spawned child now gets isolated `XDG_CACHE_HOME` /
  `XDG_CONFIG_HOME` directories so tests never read host caches or
  global config.
- `workerd_profile_serves_bundled_models_without_host_cache` seeds
  a host cache sentinel plus an explicit config model and checks
  `/api/model`: sentinel is absent, bundled fallback and explicit
  config model are present.
- `workerd_profile_no_idle_timers_and_plugin_update_npm_error`
  checks the DO snapshot bytes are unchanged across 650 ms after
  boot (the default scheduler would rewrite its lease every 150 ms)
  and asserts both plugin-update responses.
- `workerd_profile_bare_location_fs_and_pty_unavailable` now also
  checks PTY list/get shapes and the exact create message.

Remaining workerd.test.ts non-wire legs are service-graph/TestClock
forms with no HTTP surface (environment descriptor, image resizer,
PluginUpdate 24 h clock, hibernated binary wake state); documented
in `docs/r80-waiver-audit.md`.

## Verification

- Targeted: `cargo test --locked --test workerd_profile` **8/8** pass
  (`/tmp/opencode/r79-workerd-profile.log`).
- `cargo test --locked --tests`: **1841 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r79a-cargo-tests.log`).
