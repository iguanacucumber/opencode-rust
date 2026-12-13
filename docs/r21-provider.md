# R21-8 — `provider.test.ts` attempt: NOT-RUN, exact blocker, no shim landed

Round 21, subagent 8. **Docs only: this file is the only file owned or changed.**
No shim edits (see §3 for why the owned files cannot reach this test), no Rust
edits, no cargo builds. One baseline bun run + one manual Rust probe,
sequential under `nice -n 10`.

Sources:

- `docs/r19-notrun.md` provider row (`:107`, §4.2 `:257-281`) and
  `docs/r18-createroutes.md:109,167,201`.
- `/tmp/opencode/upstream/packages/server/test/provider.test.ts` (88 lines,
  1 test body, 4 `expect(` sites).
- Patched shim: `packages/server/src/{routes.ts,fetch.ts}`,
  `packages/server/test/fixture/routes.ts` (upstream worktree, read-only here).
- Upstream core/plugin sources for the service and plugin shapes.
- `scripts/upstream-c.sh` FILES `:95-105`, port pattern `:80-82,263-296,547-549`.

## 0. One-screen answer

- **Baseline (unchanged shim): 0 pass / 1 fail.** The test dies at
  `provider.test.ts:40` with `Service not found: @opencode/SdkPlugins`
  before any HTTP request. It never reaches the provider assertions.
- **Correction to the round brief's premise:** the test does **not** register
  a provider via `Plugin.define`. The plugin registers nothing; its effect
  only blocks on a `Deferred`. The `custom` provider comes from
  `config.content` (`provider.test.ts:26-36`), and the assertion is that it
  stays **hidden** while that plugin is pending (`:74-84`). Translating a
  plugin-contributed provider into Rust config (the VCS/artifact pattern)
  therefore solves a problem this test does not have, and materializing
  `custom` into the dedicated server — already done by the shim — is
  precisely what must be gated off.
- **`Plugin.define` shape is compatible.** It is the identity function
  (`packages/plugin/src/effect/plugin.ts:72-74`); the descriptor is
  `{id, effect(ctx)}` (`:67-70`), trivially forkable. The blocker is not
  shape.
- **Exact blocker:** the injection point lives in `src/routes.ts`, which is
  outside this round's owned files. `rustShimRoutes`
  (`src/routes.ts:193-298`) returns a context with only `HttpRouter`,
  `CodeModeApi`, and `LocationServiceMap` (`:293-296`) — no
  `SdkPlugins.Service`. This test boots via `createRoutes`
  (`provider.test.ts:8,17-39`), not via `serveRoutes`
  (`test/fixture/routes.ts`) or `ServerFetch.makeWithContext`
  (`src/fetch.ts`), the only two paths the owned shim files can affect.
  `extractSdkPluginsVcs` (`src/fetch.ts:1361-1401`) is unreachable here for
  three independent reasons (§3).
- **Second layer (verified by probe, §5):** even with a fake
  `SdkPlugins.Service`, Rust lists `custom` immediately
  (`src/main.rs:359-389,391-410`), so the pending gate must filter
  `/api/provider` and synthesize the 404 in the shim forward path while a
  registered plugin effect is pending.
- **Recommendation:** do **not** add `provider` to `scripts/upstream-c.sh`
  (nor to upstream-b) until the `routes.ts` wiring in §6 lands. Post-fix
  placement per r19 §4.2 is `scripts/upstream-b.sh` (next to the other
  provider-family files `model`/`usage`/`integration-policy`,
  `scripts/upstream-b.sh:80-94`), expected 1/0. Runner scripts not edited
  this round.

## 1. What the test actually does

`provider.test.ts` (single test, "catalog reads answer while plugins are
still activating", `:10-88`):

1. `Layer.build(createRoutes({...}))` (`:17-39`) with password `secret`,
   `:memory:` DB, `models.fetch: false`, filewatcher off, and in-memory
   config content declaring provider `custom` (`:27-34`) and agent
   `reviewer` (`:35`) in a scoped tmpdir.
2. `Context.get(context, SdkPlugins.Service)` (`:40`), then
   `sdk.register(Plugin.define({id: "slow-plugin", effect: ...}))`
   (`:41-50`). The effect succeeds `started`, then awaits `release`. It
   never touches its `ctx` argument, never calls `ctx.provider.transform`,
   registers no provider/model/agent.
3. Handler from `HttpRouter` (`:51-53`); requests carry Basic auth and
   `location[directory]=tmp` (`:54-65`).
4. `GET /api/provider` answers within 2s (`:68`); `Deferred.await(started)`
   (`:69`) proves the plugin effect actually started while `release` is
   still pending.
5. While pending: `GET /api/{provider,agent,model,skill,integration}` all
   200 (`:70-73`); `GET /api/provider` data does **not** contain
   `id: "custom"` (`:74-78`); `GET /api/provider/custom` → 404
   `{_tag: "ProviderNotFoundError", providerID: "custom"}` (`:79-84`).
6. `release` succeeds at the end (`:85`). **No post-release visibility
   assertion exists** — the seam is bounded to the pending window.

Upstream semantics being asserted: config providers/agents activate only
after SDK plugins finish activating (comment `:66-67`). In the real graph,
`SdkPlugins.register` only stores the descriptor and publishes an update
(`packages/core/src/plugin/sdk.ts:35-38`); activation runs
`plugin.effect(host)` separately (`packages/core/src/plugin.ts:80` in
`load`, `:62-102`), and catalog reads serve the pre-activation snapshot
until then.

## 2. Boot path under the current shim

`createRoutes` dispatch (`src/routes.ts:300-307`): when the shim is enabled
(`:147-150`), returns `rustShimRoutes(options)` — note the shim branch
**drops the `overrides` argument entirely** (`:305`). `rustShimRoutes`
(`:193-298`):

- dynamically imports `./fetch` (`:196`);
- materializes `config.content` into `<directory>/opencode.json` via
  `materializeContentIntoDirectory` (`:206-209`; implementation
  `src/fetch.ts:141-182`) — so the brief's "materialize a config provider
  into the dedicated server's opencode.json" **already happens** for
  `custom`;
- spawns a dedicated Rust server for that directory (tmp DB for
  `:memory:`, retry once, shared `RUST_TEST_URL` fallback)
  (`:210-244`; `spawnDedicatedRust` at `src/fetch.ts:265-440`);
- forwards via `server.rustForwardTo(base, request)` (`:246`);
- returns `Context.make(HttpRouter.HttpRouter, ...)` plus `CodeModeApi`
  and a fake `LocationServiceMap` (`:293-296`). **No `SdkPlugins.Service`.**

Hence `Context.get(context, SdkPlugins.Service)` at
`provider.test.ts:40` throws `Service not found: @opencode/SdkPlugins`.
The registered-plugin, pending-gate, and all HTTP legs are never reached.

## 3. Why the owned files cannot fix it (capture-path audit)

The brief allowed shim edits only in `test/fixture/routes.ts` and
`src/fetch.ts`, with other server-`src/` edits as follow-up notes only.
Neither owned file is on this test's boot path:

- `test/fixture/routes.ts` (`serveRoutes`, `:106-158`) is not imported by
  `provider.test.ts` (imports are `:1-8`). Its fake context carries only
  `Artifact` + `LocationServiceMap` (`:83-102`) — even there,
  `SdkPlugins` is absent — and its handler intercepts only VCS routes
  (`:138-149`).
- `src/fetch.ts` is loaded by the shim, but only through the exports
  `src/routes.ts` already calls (`materializeContentIntoDirectory`,
  `spawnDedicatedRust`, `rustForwardTo`, `rustTestURL`). No export can
  inject a service into the context `rustShimRoutes` returns; the throw at
  `:40` happens before any request reaches `rustForwardTo`
  (`src/fetch.ts:443-462`).

The existing capture pattern, `extractSdkPluginsVcs`
(`src/fetch.ts:1347-1401`, the VCS analogue of the artifact capture at
`:751-756,784-839`), is unreachable for three independent reasons:

1. **No replacement to extract from.** It requires a
   `LayerNode.Replacement` whose source is `SdkPlugins.node`
   (`sdkPluginsReplacement`, `:1354-1366`); absent → `undefined`. This test
   passes no overrides (`createRoutes({...})` only, `provider.test.ts:18`)
   and registers **after** `Layer.build`, via `Context.get`. The two
   call sites that use it are `serveRoutes` overrides
   (`test/fixture/routes.ts:132-135`) and `ServerFetch.makeWithContext`
   boot overrides (`src/fetch.ts:1746-1749`) — neither is this test's path.
2. **Sequential await would deadlock.** The capture runs
   `yield* plugin.effect(ctx)` to completion in order (`:1394-1396`). This
   plugin's effect blocks on `release`, which the test only succeeds after
   its pending-window assertions (`provider.test.ts:85`). Awaiting it
   during capture hangs until scope interruption. The minimal shim must
   **fork**, not await (see §6).
3. **Wrong ctx domain.** The VCS capture ctx offers only `vcs.transform`
   (`:1382-1393`); the artifact capture offers only
   `experimental.artifact` (`:814-826`). A provider-contributing plugin
   would need `ctx.provider.transform` with a `ProviderEditor`
   (`packages/plugin/src/effect/provider.ts:15-32`). For *this* plugin the
   ctx is ignored, so this is not the blocker — but a generic
   provider-capture helper cannot reuse the VCS ctx as-is.

Conclusion: implementing capture/intercept helpers in `fetch.ts` /
`fixture/routes.ts` this round would be dead code for this file (provider
still 0/1, §4) and was therefore **not** done. The one-line injection point
is `src/routes.ts:293-296`, owned by a follow-up round (§6).

## 4. Validation — baseline single-file run (unchanged shim)

Pattern per `scripts/upstream-c.sh` (temp DB, `RUST_TEST_URL`, `:547-549`
invocation), port **14397** to avoid parallel-round collisions:

```sh
# shared Rust: OPENCODE_RUST_PORT=14397, OPENCODE_RUST_DB=<tmp>/shared.db,
# OPENCODE_RUST_DIRECTORY=<tmp>, nice -n 10 target/debug/opencode-rust
cd /tmp/opencode/upstream/packages/server
RUST_TEST_URL=http://127.0.0.1:14397 \
RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust \
  nice -n 10 bun run ../core/script/test.ts test/provider.test.ts
```

Result: **0 pass / 1 fail** (`Ran 1 test across 1 file`):

```
error: Service not found: @opencode/SdkPlugins
(fail) catalog reads answer while plugins are still activating [131.58ms]
 0 pass
 1 fail
```

Matches r19's prediction (`docs/r19-notrun.md:259-264`). Shared server
killed afterwards; ports 14397/14398 verified free. No cargo build run
(binary pre-existing); no other bun run executed.

## 5. Second layer — Rust has no activation gate (probe)

To size the post-injection work, the test's exact config was materialized
by hand into a scratch directory and served by a dedicated Rust on
port 14398 (password `secret`, temp DB, killed after):

| Request (`location[directory]=<scratch>`) | Rust answer | Test expects while pending |
|---|---|---|
| `GET /api/provider` | 200, ids `[openrouter, opencode-go, custom]` | 200, no `custom` |
| `GET /api/provider/custom` | 200, `Configured Custom Provider` | 404 `ProviderNotFoundError` |
| `GET /api/model` | 200 | 200 |
| `GET /api/agent` | 200 | 200 |
| `GET /api/skill` | 200 | 200 |
| `GET /api/integration` | 200 | 200 |

Root cause: config providers are catalogued at startup
(`src/providers/config_provider.rs:3-5`) into the registry that
`list_providers`/`get_provider` serve unconditionally
(`src/main.rs:359-389,391-410`; routes registered `:2206-2207`).
There is no plugin-activation phase in Rust to hide behind — consistent
with `tests/official_providers.rs:13-16,415-425`, which asserts `custom`
listed and deliberately omits the slow-plugin case. So the pending filter
must live in the shim forward path (or a Rust test-header seam, r19 §4.2
option 2 — not recommended: a test-only header in a production handler,
plus a cargo build under flock, for a gate real Rust activation would
never produce).

## 6. Follow-up patch (not applied — routes owner)

Minimal wiring, two files, both already importing what they need
(`SdkPlugins` at `src/routes.ts:49` and `src/fetch.ts:8`):

**a) `src/routes.ts` — `rustShimRoutes` context (`:293-296`).** Add a fake
`SdkPlugins.Service` whose `register` stores the descriptor, forks
`plugin.effect(fakeCtx)` scoped (never awaited — §3.2), and tracks
per-directory pending ids in a registry exported from `fetch.ts`
(pattern: `artifactPluginProviders`, `src/fetch.ts:751-756`):

```ts
// fetch.ts (exported): pendingSdkPlugins: Map<string(directory), Set<string(pluginID)>>
// routes.ts rustShimRoutes return value:
return Context.make(HttpRouter.HttpRouter, rustShimRouter(forward)).pipe(
  Context.add(CodeModeApi.Service, api),
  Context.add(LocationServiceMap.Service, locations as never),
  Context.add(SdkPlugins.Service, fakeSdkPlugins(directory)), // NEW
)
```

`register(plugin)`: `Effect.sync` add to pending + store, then
`Effect.forkScoped(plugin.effect(fakeCtx).pipe(Effect.onExit(...delete from pending)))`.
`fakeCtx` minimal for this test: `{location: {directory, project: {...}},
options: {}, provider: {transform: editor}, vcs: {transform: editor}}`
— the editor capture doubles as the generic provider-capture path
(`editor.add({info, models})` per `provider.ts:19`) for future
plugin-contributed providers, layered over Rust answers the way
`handleArtifactRequest` layers artifact providers (`src/fetch.ts:892-900`).

**b) `src/fetch.ts` — `rustForwardTo` (`:443-462`).** While the request's
`location[directory]` has pending plugins, intercept only the two
provider legs (everything else forwards untouched):

- `GET /api/provider`: forward, parse, drop `data[]` entries whose `id`
  is a config-provider key of `<directory>/opencode.json` (`providers`
  section — `custom` here; read via the materialized file). Preserve the
  `{location, data}` wrapper.
- `GET /api/provider/{id}` for a config-provider id: synthesize
  `404 {"_tag":"ProviderNotFoundError","providerID":id}` (test asserts
  exactly these fields, `provider.test.ts:81-84`).
- `GET /api/{model,agent,skill,integration}`: plain forward (Rust 200s,
  §5).

Evidence quality: the 200s and the underlying provider bodies remain
Rust-served; only the pending-window *absence* is shim-synthesized. That
is the honest ceiling for this file — Rust has no activation model to
gate (`docs/r19-notrun.md:372`). Mark partial if/when runner-added.

**Acceptance when landed:** single-file run as in §4 → expected **1/0**;
then add `provider` to `scripts/upstream-b.sh` FILES (`:80-94`) per r19
§4.2 and run `scripts/upstream-b.sh provider`.

## 7. Recommendation on `upstream-c.sh`

**Do not add `provider` to `scripts/upstream-c.sh` this round** (no runner
scripts edited). It fails 0/1 today at `provider.test.ts:40`; adding it
would only add a red row. After the §6 wiring lands, prefer upstream-b
(r19 §4.2; provider family `model`/`usage`/`integration-policy` already
runs there) — upstream-c's current FILES (`:95-105`) are
`serveRoutes`/`ServerFetch`-booted files, a different substrate from this
`createRoutes` file. If the parent prefers keeping all C-class files in
one ledger, c is acceptable post-fix, but b is the precedent.

## 8. Verification record

- Baseline run (§4): **0 pass / 1 fail**, `Service not found:
  @opencode/SdkPlugins` at `provider.test.ts:40`. ✔ reproduced
  r19/r18 prediction.
- Rust probe (§5): list contains `custom`, get 200, four catalog legs 200.
  ✔ confirms second-layer filter requirement; no Rust change made.
- No edits to `src/fetch.ts`, `test/fixture/routes.ts`, `src/routes.ts`,
  any Rust source, or any runner script (upstream worktree diff for the
  three shim files is the pre-existing r19 harness patch, untouched).
- No cargo builds; bun only, single sequential `nice -n 10` run; both
  scratch servers terminated, ports 14397/14398 free afterwards.
