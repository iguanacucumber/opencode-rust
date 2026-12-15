# R48 — SdkPlugins VCS provider seam in Rust

Date: 2026-12-15. Base commit `97fa629` (plus README-only commits).

## Change

Upstream `vcs.test.ts` registers fake SdkPlugins VCS providers in-process
(no `init`, `base()` success/failure) and asserts `POST /api/vcs/init`
and `GET /api/vcs/base` HTTP shapes. Previously the Bun shim captured the
providers and synthesized both responses itself (`runSdkPluginsVcsInit`/
`runSdkPluginsVcsBase` in `fetch.ts`, duplicated in fixture `routes.ts`).

Now the shim only *reports the selected provider's outcome* per request:
- `POST /api/vcs/init`: shim POSTs `{mode:"init", providerID, registered,
  hasInit}` to `POST /__rust_shim/vcs_override`, then forwards untouched.
  Rust (`vcs_init`): registered provider without init → 501
  `VcsInitNotSupportedError{providerID}`; otherwise native validation
  (unsupported provider → 400, git init → 204, existing repo → 409).
- `GET /api/vcs/base`: shim evaluates the provider's `base()` once and
  POSTs `{mode:"base", ok, data?}`; Rust (`vcs_base`): ok → bare
  `{data}` (no location, matching shim/protocol shape), failure → 503
  `ServiceUnavailableError{service:"vcs"}`; no report → native git base.
- Override is consume-once (`take_vcs_override`) keyed by request order:
  the seam POST immediately precedes the forwarded request. Malformed
  seam payloads → 400. `testSeams` spawn gate now includes a
  `SdkPlugins` replacement.

Deleted from shim `fetch.ts` and fixture `routes.ts`: `runSdkPluginsVcs*`
response synthesis (501/503/bare-data bodies). Provider capture
(`extractSdkPluginsVcs`, scope/defaults resolution) stays — it is the
only place the in-process fake providers exist.

Test: `official_pty.rs::vcs_override_seam_init_501_and_base_shapes`
(init 501 + consume-once native 400, base bare-data, base failure 503,
malformed seam 400).

## Verification

- `scripts/upstream-c.sh vcs`: **6 pass / 1 skip / 0 fail** (36 expects).
- `cargo test --locked --tests`: **1794 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r48h-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **36/36**
  (`/tmp/opencode/r48h-a.log`, `r48h-b.log`, `r48h-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69).
- Shim snapshot regenerated: `docs/r48-shim.diff` (no
  `runSdkPluginsVcs*` remains).
