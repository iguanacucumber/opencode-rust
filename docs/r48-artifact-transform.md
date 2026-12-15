# R48 — Artifact provider removal through the Rust plugin host

Date: 2026-12-15. Base commit `29f8eaf`.

## Result

`scripts/upstream-c.sh artifact`: **1 pass / 0 fail** (24 expect calls).
The artifact test is now Rust-served end to end, including the final
provider-removal PATCH:

- plugin package setup, `ctx.experimental.artifact.transform` provider
  registration, local + `s3` providers, s3 create/get/list and local
  create/update/delete/view are Rust `plugin_host` + artifact routes;
- `Artifact.Service.transform(editor.remove("s3"))` from the upstream
  fixture forwards declarative `{op:"remove", id}` operations to Rust
  through an env-gated test seam (`OPENCODE_RUST_TEST_SEAMS=1`) that
  appends a persistent artifact transform to the location's live JS
  host;
- the subsequent PATCH reaches Rust `artifact_patch`, which sees the
  provider missing and returns Rust's protocol-complete `404
  ProviderNotFoundError` (`_tag`, `providerID: "s3"`, `message`) before
  invoking plugin `update` or mutating artifact state.

Removed from the shim: `inspectArtifactResponse` response rewriting,
`removedArtifactProviders`/`artifactRecordProviders` tracking,
`markArtifactProviderRemoved`, and fake artifact provider state. The
fixture `Artifact.Service` remains only as a thin transport adapter
because upstream `artifact.test.ts` resolves that service in-process.

## Rust changes

- `src/plugin_host_prelude.js`: `artifact_transform` host op validates
  `remove` / `default` operations, appends a synthetic transform entry
  (so later `__rebuildArtifacts` replays it after plugin transforms),
  rolls back on failure, and preserves the `local` removal guard.
- `src/plugin_host.rs`: `plugin_artifact_transform` /
  `plugin_artifact_transform_async`; unit assertion in the TypeScript
  plugin test that removing `typed-store` clears providers across
  rebuilds, makes `destination` return `{__not_found:true}`, and leaves
  `local` protected.
- `src/routes_misc/artifact.rs` + `src/routes_misc.rs`: test seam
  `POST /__rust_shim/artifact_transform` only merged when
  `OPENCODE_RUST_TEST_SEAMS=1`.
- Shim (`fixture/routes.ts`): `fakeArtifact.transform` forwards captured
  ops to the seam and keeps no provider-removal response interception;
  dedicated fixture spawn sets `testSeams: true`.

## Verification

- `cargo test --locked --bin opencode-rust typescript_plugin_loads`:
  1 passed, 0 failed (includes new removal assertions).
- `cargo test --locked --tests`: **1783 passed / 0 failed** (29 targets;
  `/tmp/opencode/r48-cargo-tests.log`).
- `scripts/upstream-c.sh artifact`: 1 passed / 0 failed.
- Full runners, exit 0 each: A **64/64** (23 files), B **42/42** (13),
  C **36/36** (15) (`/tmp/opencode/r48-a.log`, `r48-b.log`, `r48-c.log`).
- `scripts/official-full.sh --check`: OK (69 embedded = 69 on disk).
- Updated shim snapshot: `docs/r48-shim.diff` (2935 lines vs pristine).
