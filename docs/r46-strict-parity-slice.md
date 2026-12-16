# R46 — strict parity slice: machine-routes + Rust-served createRoutes

Date: 2026-12-15. Base commit `6d8c057`; the upstream shim lives only under
`/tmp/opencode/upstream` (test-only patches), with a full snapshot against
pristine v2.5.1 at `docs/r46-shim.diff`.

## Result (fresh binary, all commands exit 0)

| Runner | Result | Files |
|---|---|---:|
| `scripts/upstream-a.sh` | **64 pass / 0 fail** | 23 |
| `scripts/upstream-b.sh` | **42 pass / 0 fail** | 13 |
| `scripts/upstream-c.sh` | **36 pass / 0 fail** | 15 |
| `cargo test --locked --tests` | **1783 passed / 0 failed** | 29 test targets |

`scripts/official-full.sh --check`: 69 embedded = 69 on disk. Computed
table now **60 runnable-unique, 9 NOT-RUN** (r49: flag-channel +
session-instances; r50: service-status + handler-policy; r51: auth +
defect-response + request-tracing; r52: persistent-pty-handoff +
fetch-option; r54: machine-iroh joined upstream-c; was 50/19 at r46);
runner mentions A 23 / B 13 / C 25 / NOT-RUN 9 = 70 (`model` in A+B).

## Rust fixes

### Machine file read: probe, validators, Range

`src/routes_misc/machines.rs::machine_worker_file_read` now mirrors
upstream `serveFile` over the machine driver instead of returning one
whole-file 200:

- one-byte probe read (`range:{offset:0,length:1}`) establishes type,
  size, and mtime and catches refusals before headers;
- `ETag` / `Last-Modified`, `If-None-Match` / `If-Modified-Since` 304,
  `If-Range`, single `Range` 206 with `Content-Range`/`Accept-Ranges`,
  and 416 `bytes */<size>`;
- the actual read uses the requested byte range (`range:{offset,length}`)
  and rechecks size/mtime against the probe (changed-file 500);
- cache/download headers preserved (`private, no-cache, no-transform`,
  `no-referrer`, etc.).

### Machine file list: symlinks resolved to target type

`machine_worker_file_list` probes each worker `symlink` entry with a
zero-byte `read` (`range:{offset:0,length:0}`), matching upstream
`handlers/machine.ts:613-634`: `wrong_kind{actual}` maps to the actual
file/directory type, dangling links and non-transient failures are
dropped, and transient failures map to the machine-offline error.

### Machine file ticket gate: single params, method scope, empty ticket

`src/main.rs` middleware now uses `query_single_nonempty` (upstream
`singleSearchParam` semantics): a duplicated or empty query key is not a
single usable value. The file-read ticket exemption is limited to
`GET`/`HEAD` on `/api/experimental/machine/file/read` with exactly one
non-empty `path` and `ticket` whose HMAC verifies against that path;
duplicate path/ticket values and bogus ticket POSTs fall through to the
Basic gate (401) rather than exempting. Empty `ticket=` still counts as
absent in `machine_file_read`/`machine_file_write`, so Basic credentials
serve the read as upstream does. The Rust-only file/write bridge keeps
its ticket branch and existing tests.

### Rust tests updated/added

- `tests/official_experimental.rs` `machine_routes_file_via_worker_leg`
  and `machine_routes_windows_share_refused_before_asking` now answer the
  probe + ranged full read and symlink probe, asserting the new protocol
  shape (206 covered by the upstream `machine-routes.test.ts` leg too).
- `src/main.rs` unit test `single_search_param_matches_effect_semantics`.

## Upstream harness / Rust-served coverage changes

### `machine-routes.test.ts` exits NOT-RUN (upstream-a)

Added to `scripts/upstream-a.sh` FILES: **7/7 pass** via the process-shim
dedicated spawn + real WebSocket machine link. Rust serves management
routes, pairing/hello/update, worker file read/list (including Windows
share/device refusal and symlink listing), file tickets/ticket smuggling,
and file range reads. `ServerAuth` helpers in the test only mint
tickets/session tokens; Rust verifies them natively. `Iroh.Testing`
offline injection is not needed by the standalone Rust child. This closes
the r47 `machine-routes` waiver row's located S residual (Windows
share/device paths) as an active upstream test plus the existing Rust
`machine_routes_windows_share_refused_before_asking` leg.

### `src/routes.ts` createRoutes forwarder restored (v17)

`createRoutes` now returns a shim `Layer` under `NODE_ENV=test`
(`RUST_SHIM_ROUTES=0` / `RUST_SHIM=0` / real-server-boot bypass keep the
upstream TS graph). It forwards `HttpRouter` requests to a dedicated Rust
child (shared `RUST_TEST_URL` fallback), carrying test-only peer/host
headers when `RUST_SHIM_TRUST_PEER=1`, and provides minimal
`LocationServiceMap` (Location+Permission), `CodeModeApi`, and
`SdkPlugins` fakes. `options.fetch` is excluded so `fetch-option.test.ts`
remains on the upstream graph (the embedder fetch callback is its SUT).
The provider pending window drops configured providers while an SDK
plugin's activation effect is pending (pending GET → 404), and the
SdkPlugins fake forks the plugin's Effect with a minimal context.

Rust-served route-layer results:

- `integration-policy.test.ts` (B) — createRoutes HTTP now reaches Rust;
  policy filters `/api/integration`, credentials, wellknown and providers.
- `codemode-api.test.ts` (C) — `CodeModeApi.Service.fetch` forwards to
  Rust main routes with the server's injected Basic credential; all three
  assertions are answered by Rust.
- `remote-access.test.ts` (C) — first two tests reach Rust with trusted
  peer/host headers; native HMAC session tokens/cookies and pair-policy
  403/200 behavior. Third test (`ServerProcess.start` policy report)
  remains an upstream TS boot because C clears `RUST_SHIM_PROCESS`.
- `provider.test.ts` (C) — `SdkPlugins.register` runs the activation
  effect to its Deferred gate; r48 moves the pending-window filter and
  pending `/api/provider/custom` 404 into Rust (`docs/r48-provider-pending.md`),
  with the shim reporting pending start/end through the env-gated seam.

`createEmbeddedRoutes` forwards to Rust only for the allowlisted core
replacement set containing `SessionExecution` (r48:
`session-admit-location`, routes + session create/inbox/compact/inbox
list served by Rust; Location keys read Rust `/api/debug/location`).
`rpc-handler-errors`, `session-instances` and `flag-channel` remain
TS-graph/shared-fixture evidence; see
`docs/r48-session-admit-forwarder.md`. `client-mcp` is
forced to `RUST_SHIM_ROUTES=0` in `scripts/upstream-c.sh` because its fake
Mcp/Tool/LocationLifecycle services are constructed in the upstream route
graph (unchanged from the prior baseline).

## Still open (honest ledger)

- **19 upstream files NOT-RUN** (`auth`, `defect-response`, `event-feed`,
  `fetch-option`, `flag-channel`, `handler-policy`, `machine-iroh`,
  `machine-link`, `options`, `persistent-pty-handoff`, `pty-socket*` ×2,
  `request-tracing`, `service-status`, `session-instances`, `space-store`,
  `sse-failure`, `workerd*` ×2).
- **7 pending ported official tests** unchanged: 5 in
  `tests/official_events.rs` (4 TS-internal EventFeed/SSE injection forms +
  live-xAI entitlement), 2 in `tests/official_experimental.rs`
  (Iroh-fixture placeholder, workerd WebSocketPair).
- **Still shim/intercept-assisted C/B legs:** none remaining in B/C
  runners. flag-channel is Rust-served via exact-shape
  embedded gate + stored_state seam (`docs/r49-flag-channel-seam.md`);
  session-instances is Rust-served via Instance-selector transport +
  outcome seams (`docs/r49-session-instances-seam.md`); service-status +
  handler-policy are Rust-owned via env-gated seams
  (`docs/r50-service-status-handler-policy.md`); auth + defect-response
  are Rust-owned via sync/seam delegation (`docs/r51-auth-defect-seams.md`);
  request-tracing is Rust-owned via verify seam + tracer proxy
  (`docs/r51-request-tracing.md`); persistent-pty-handoff is Rust-owned
  via per-instance seam (`docs/r52-pty-handoff-seam.md`); fetch-option
  is Rust-served via reverse embedder-fetch bridge
  (`docs/r52-fetch-option-seam.md`); machine-iroh is Rust-served via
  gated endpoint injection over real QUIC (`docs/r54-machine-iroh-seam.md`).
  `session-admit-location` routes now reach Rust through the r48
  `createEmbeddedRoutes` forwarder (Session create/inbox remain shim
  HTTP proxies); `artifact` is Rust-served end to end through the r48
  plugin-host transform seam, including the PATCH-after-removal 404;
  `provider` pending-window filtering/404 is Rust-owned through the r48
  seam; `generate`/`usage`/`schema-error` outcomes are Rust-owned through
  r48 env-gated seams (`docs/r48-generate-usage-seam.md`), and the
  video fake-provider leg is Rust-owned via the `video_override` seam
  (`docs/r48-video-seam.md`); voice (boot-probe) and job (per-request
  snapshot) outcomes are Rust-owned via env-gated seams
  (`docs/r48-voice-job-seam.md`); session-diff fake-execution turns are
  Rust-owned via per-prompt seam and session-shell is Rust-served behind
  shim spawn-env translation only (`docs/r48-session-diff-seam.md`);
  vcs SdkPlugins provider outcomes are Rust-owned via per-request seam
  (`docs/r48-vcs-seam.md`); rpc-handler-errors is Rust-served via
  zero-override embedded forwarding + RPC outcome seam
  (`docs/r48-rpc-handler-seam.md`); client-mcp is Rust-served via WS
  bridge + MCP seams (`docs/r48-client-mcp-seam.md`); remote-access
  leg 3 is Rust-owned via denied-message seam (`docs/r48-remote-access-seam.md`);
  `worktree` is Rust-served through the r48 plugin-host worktree
  engine (`ctx.worktree`/`ctx.storage`, delegate setup create, strategy
  list/remove, Rust inventory merge) with the Bun-side shim engine
  removed. Runner green is not Rust-only evidence.
