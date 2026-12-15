# R48 — Generate / usage / schema-error service seams in Rust

Date: 2026-12-15. Base commit `0d73328`.

## Change

Upstream `generate.test.ts`, `usage.test.ts`, and `schema-error.test.ts`
inject in-process Effect service replacements (`Generate.node`,
`UsageLimits.node`) and assert HTTP shapes. Previously the Bun shim
intercepted those routes in `fetch.ts`: it synthesized the config-model
text response, the response-encoding `UnknownError` 500, and the usage
limits/null/503 bodies itself.

Now the shim only *reports the injected service outcome* to Rust through
env-gated test seams (`OPENCODE_RUST_TEST_SEAMS=1`, dedicated spawns only,
same pattern as artifact/provider/worktree seams):

- `POST /__rust_shim/generate_override` (`src/routes_misc/artifact.rs`,
  `src/routes_misc.rs`): mode `encoding_failure` (zero-dependency fake
  Generate, mirroring upstream non-string `text` response-encoding failure)
  or `config_model` (config-backed fake Generate returning the base
  config's `model`).
- `POST /__rust_shim/usage_override`: mode `limits` (object `data`),
  `null` (signed-out), or `unavailable` (`message`).
- `src/routes_misc/media.rs` `generate_text_handler`: prompt decode
  failure stays Rust `400 InvalidRequestError{kind:"Payload"}`; encoding
  failure returns Rust `500 UnknownError` with the exact upstream message
  and `err_*` ref (via `types::err_body` auto-ref); config-model returns
  Rust `{data:{text: JSON.stringify({model:{providerID,model}})}}` from
  `config::base_config_for(s.directory)` (never `process.cwd()`).
- `src/routes_misc.rs` `usage_limits`: limits/null return through the
  located envelope; unavailable maps through
  `providers::usage_unavailable_wire` (503 `ServiceUnavailableError`,
  `service:"opencode"`).

Removed from shim `fetch.ts`: `latestModel` helper, the
`/api/experimental/usage/limits` intercept block, and the
`/api/experimental/generate[/text]` intercept block (video routes under
`generateReplacement` remain Bun-side; see below). The shim keeps only
transport: detect replacements by layer-graph shape (zero-dep Generate =>
encoding failure; otherwise config-model), evaluate the injected
UsageLimits outcome once at build time, and POST the seam records.

Black-box Rust coverage (`tests/official_events.rs`, seams enabled):
`generate_override_seams_encoding_failure_and_config_model`,
`usage_override_seams_limits_null_and_unavailable`.

## Verification

- `scripts/upstream-b.sh generate usage`: **generate 2/2, usage 3/3** PASS.
- `scripts/upstream-c.sh schema-error`: **1/1** PASS.
- `cargo test --test official_events generate_override_seams_encoding_failure_and_config_model`: PASS.
- `cargo test --test official_events usage_override_seams_limits_null_and_unavailable`: PASS.
- `cargo test --locked --tests`: **1788 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r48d-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64** (23 files), B **42/42** (13),
  C **36/36** (15) (`/tmp/opencode/r48d-a.log`, `r48d-b.log`, `r48d-c.log`).
- `scripts/official-full.sh --check`: OK (69 embedded = 69 on disk).
- Shim snapshot regenerated: `docs/r48-shim.diff` (2361 lines vs pristine;
  no `latestModel`/usage/generate intercept remains).

## Still shim-assisted in this area

`video-generate`: the `Generate.video` replacement leg still runs through
Bun-side `handleVideoRoutes` in `fetch.ts` (job/blob lifecycle synthesized
in-process); Rust blob/Range/ETag routes are already Rust-owned and pinned
by `official_events.rs` (`video_generate_lifecycle_and_blob_range`), but the
upstream fake-provider leg is not yet seam-reported to Rust. Left for a
follow-up slice; do not claim video as Rust-served here.
