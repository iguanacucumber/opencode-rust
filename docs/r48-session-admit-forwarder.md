# R48 — `createEmbeddedRoutes` Rust forwarder for `session-admit-location`

Date: 2026-12-15. Base commit `dd100b8`. Shim-only changes remain under
`/tmp/opencode/upstream`; updated snapshot: `docs/r48-shim.diff`
(vs pristine v2.5.1; line count advances with later r48 shim edits).

## Result

`scripts/upstream-c.sh session-admit-location`: **1 pass / 0 fail**
(8 expect calls), with the route layer now served by Rust instead of the
upstream TS graph. Full `scripts/upstream-c.sh`: **36 pass / 0 fail**
across 15 files, exit 0 (`/tmp/opencode/r48-c1.log`).

## What changed in the upstream shim (`packages/server/src/routes.ts`)

- `createEmbeddedRoutes` now forwards to `rustShimRoutes` when the test is
  under `NODE_ENV=test` (unless `RUST_SHIM=0` / `RUST_SHIM_ROUTES=0`),
  `options.fetch` is unset, no deprecated `instances` arg is passed, and
  every replacement targets the allowlist
  `Global`, `Database`, `Bus`, `App`, `ModelsDev`, `Watcher`,
  `SessionExecution` with a `SessionExecution` replacement present.
  Other embedded-graph tests (`rpc-handler-errors`, `session-instances`,
  `flag-channel`) stay on the upstream graph because their replacement
  sets/services are SUT-specific.
- `rustShimRoutes` provides the existing fake `LocationServiceMap`,
  `Permission`, `CodeModeApi`, and `SdkPlugins` context, plus a `Session.Service`
  fake whose `create` / `inbox` methods proxy to Rust HTTP
  (`POST /api/session`, `GET /api/session/{id}/inbox`). The fake
  `LocationServiceMap.keys` / `has` now query Rust's actual
  `GET /api/debug/location` (excluding the shim's boot-cwd entry) instead
  of returning a hard-coded `[]`, so the test's "no location loaded"
  assertions exercise Rust's location tracker.

## Test path now exercised by Rust

- `Session.Service.create` issues Rust `POST /api/session` for the active
  and deleted worktree locations.
- `POST /api/session/{id}/synthetic` and
  `POST /api/session/{id}/compact` hit Rust handlers; `compact` enqueues
  the `compaction` inbox item.
- `Session.Service.inbox` reads Rust `GET /api/session/{id}/inbox`,
  asserting `["synthetic", "compaction"]` order after the deleted
  location.
- `LocationServiceMap.keys` reads Rust `/api/debug/location` and confirms
  no location was loaded by the synthetic/compact requests.

Remaining shim nature: the in-process `Session.Service` and
`LocationServiceMap.get` context are shim fakes (HTTP proxies/context
wrappers), and the test's direct `sessions.create/inbox` calls cross
those proxies; all route behavior and state checked are Rust's.

## Ledger outside the repo

No remaining NOT-RUN or pending-ported-test count changed (still 19
NOT-RUN upstream files, 7 pending ported tests). `session-admit-location`
is removed from the "TS-graph" note in `r46-strict-parity-slice.md` and
recorded here; the shim snapshot advances to `docs/r48-shim.diff`.
