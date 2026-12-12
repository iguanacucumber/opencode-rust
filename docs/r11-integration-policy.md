# R11 integration-policy B-fail proof — shim-structural (docs only)

Scope: prove `integration-policy.test.ts` upstream-B failure (0 pass / 1 fail)
cannot involve Rust, verify Rust policy behaviour via ported Rust-native
tests, and state what a `make`-based test rewrite would need. No code edits.

## Verdict

**Shim-structural + class-C harness. Rust never under test.** The test builds
the real TypeScript server in-process via `createRoutes` and drives it through
a web handler function. No shim entry point (`ServerFetch.make`,
`makeWithContext`, `serveRoutes`, `startServer`) is imported or called, so
`spawnDedicatedRust` / `rustForwardTo` are unreachable and Rust observes
nothing — no requests, no config, no password, no DB. The only shim symbol
the test touches is `pluginsLoaded`, stubbed to a no-op; that stub alone
explains the failure at `:71`. Classification stands: wontfix-C for
`upstream-b.sh`; Rust behaviour is covered (partially) by active tests in
`tests/official_mcp.rs`, listed below.

## 1. How the handler is constructed (upstream test, verbatim trace)

`packages/server/test/integration-policy.test.ts` (upstream checkout
`/tmp/opencode/upstream`):

- Imports only `createRoutes` (`../src/routes`, `:6`) and `pluginsLoaded`
  (`./fixture/routes`, `:7`). No `ServerFetch`, no `serveRoutes`, no
  `startServer` import anywhere in the file.
- `:12-39`: `Layer.build(createRoutes({ password: "secret",
  database: { path: ":memory:" }, models: { fetch: false },
  fs: { filewatcher: false }, config: { directory: tmp.path, project: false,
  content: JSON.stringify({ providers: {custom…}, mcp: {servers: {wiki…}},
  policies: [integration.connect deny *"*" / allow "opencode",
  integration.use deny "*" / allow "opencode#org_…"] }) } }).pipe(
  Layer.provide(HttpServer.layerServices)))`.
- `:41-43`: `handler = Context.get(context, HttpRouter.HttpRouter)
  .asHttpEffect().pipe(HttpEffect.toWebHandlerWith(context))` — the handler
  is the TS router's effect piped to a web handler over the built context.
- `:44-60`: every request is `handler(new Request(url…))` in-process, with
  `location[directory]=<tmp>` query param and `Basic opencode:secret`
  header added by the test itself. No socket, no `fetch()` transport.
- `:62`: `yield* pluginsLoaded(context, tmp.path)` — the boot-wait discussed
  in §3.

`createRoutes` (`packages/server/src/routes.ts:138-144` →
`makeRoutes:166-287`) is **unshimmed upstream code**: `git -C
/tmp/opencode/upstream diff --stat` shows only 3 shimmed files
(`src/fetch.ts`, `test/fixture/routes.ts`, `test/fixture/server.ts`);
`src/routes.ts` is untouched. `makeRoutes` builds the full TS service graph
via `AppNodeBuilder.build(applicationServices, …)` (`:231-232`) with
`Database.configured(:memory:)` (`:196`), `Config.configured({content})`
(`:207-214`, in-memory string — never written to disk), `SdkPlugins`,
`Mcp.configured`, then `HttpApiBuilder.layer(Api, {handlers…})` with
`handlers/integration.ts` (`requireConnectable`, `ManagedPolicy` matching)
doing the policy work in TS. The SUT's policy engine, credential store and
MCP registration are all TS objects in the bun process.

## 2. Shim entry points are never invoked

| Shim surface | Where it would spawn/forward Rust | Reachable from this test? |
|---|---|---|
| `ServerFetch.make` / `makeWithContext` | `src/fetch.ts:645-733` (`makeWithContext`), `make` at `:795-797`; dedicated spawn at `:715-721` via `spawnDedicatedRust(directory, dbPath, channel, password, flags, version…)` | **No** — never imported/called |
| `spawnDedicatedRust` | `src/fetch.ts:453-544` (env: `OPENCODE_RUST_DIRECTORY/DB/PORT/PASSWORD…` `:486-499`, readiness probe `:525-536`) | **No** — only called from `makeWithContext`, `serveRoutes`, `startServer` |
| `serveRoutes` | `test/fixture/routes.ts:31-60` (dedicated spawn `:45-52` when `config.directory` + Scope) | **No** — fixture imported for `pluginsLoaded` only; `serveRoutes` never called |
| `startServer` | `test/fixture/server.ts` (dedicated spawn) | **No** — never imported |
| `rustForwardTo` / `rustTestURL` | `src/fetch.ts:29-40` | **No** — no forwarding handler is ever constructed |

Corollaries — what Rust could never observe in this B-run:

- Any HTTP request: `/api/integration`, `…/connect/key`, `/api/credential`,
  `/api/experimental/integration/wellknown`, `/api/provider` are answered by
  the TS `HttpRouter` in-process (`:48` `handler(new Request…)`).
- `config.content` (providers.custom, `mcp.servers.wiki`, the four
  `policies`): consumed in-memory by TS `Config.configured`; Rust reads
  `<directory>/opencode.json` via `config::load`, and nothing writes that
  file here (shim materialisation lives only in `makeWithContext`,
  `fetch.ts:702-705`).
- `password: "secret"`: enforced by TS `ServerAuth.Config` layer
  (`routes.ts:173`); never translated to `OPENCODE_RUST_PASSWORD`.
- `database.path: ":memory:"`: TS sqlite in-memory DB; no Rust DB file.
- `location[directory]=<tmp>`: resolved by TS location middleware against
  the TS graph.

The shared Rust server that `scripts/upstream-b.sh` starts on port 14311
(`upstream-b.sh:231-254`) is started for every file but receives **zero**
requests from this test — only the script's own `/api/info` readiness probe.
Deleting or breaking the Rust binary would not change this file's outcome
(its sole shim touchpoint, the stub below, does not reference the binary).

## 3. Why it fails at `:71` — the one reachable shim touchpoint

Latest B log (`/tmp/tmp.UqFmROcUmT/logs/integration-policy.log`, 2026-12-12
22:29 +04, B-run 0/1, 3 expects executed):

```
67-69  non-MCP integrations == ["opencode"]   PASS
70-71  mcp?.id toStartWith "mcp_"              FAIL — Received: undefined
```

`:63-69` passing is itself TS evidence: status 200 and the
`integration.connect` deny-`*`/allow-`opencode` filter (`handlers/
integration.ts:63-67`, MCP exempted) work against the TS registry. The
missing piece is the MCP-sourced integration: `mcp_<sha1(name\0url)[..16]>`
with `metadata.source = "mcp"`, registered by TS `Mcp.register`
(`packages/core/src/mcp/index.ts:589-637`, called from `reconcile` at
`:1242`) for the `wiki` remote server in config (`:30` of the test).

Registration is gated on Location/plugin activation settling, which is
exactly what the test's `:62` boot-wait provides upstream:

- Original `pluginsLoaded` (`git show HEAD:test/fixture/routes.ts`):
  `Plugin.awaitActivation.pipe(Effect.provide(
  Context.get(context, LocationServiceMap.Service).get(
  Location.Ref.make({directory}))))` — materialises the Location and waits
  for activation (`plugin/service.ts:37-42`: "A cold Location activates its
  plugins asynchronously, so without the wait an early request observes an
  empty registry").
- Shim stub (`test/fixture/routes.ts:13-18`): `Effect.succeed(undefined)`
  no-op ("plugins live in the Rust server process, not this one"). True for
  `make`/`serveRoutes` tests; false here — this test's context *is* a real
  TS context (`Layer.build(createRoutes…)`), so the stub removes the
  materialise-and-wait step while leaving the TS graph that needed it. The
  immediately following `GET /api/integration` (`:63`) races registration
  and deterministically observes no `mcp_*` entry.

So the failure is: TS server under test + shim-stubbed boot-wait = missing
MCP registration. No Rust change can affect it, and no shim change to
`make`/`serveRoutes`/`spawnDedicatedRust` can either — none of that code
executes. (Fixing the stub back to the original would make the test pass
against TS, proving nothing about Rust.)

## 4. Rust integration-policy behaviour — ported tests (`tests/official_mcp.rs`)

Rust-native black-box tests (spawn `CARGO_BIN_EXE_opencode-rust` with a
fixture `opencode.json` written into the server directory —
`spawn_with_dir`, `official_mcp.rs:84`; deny-all fixture
`PROVIDER_USE_DENY_ALL_CONFIG`, `:39`). Active (not `#[ignore]`d) slices:

| Rust test (`official_mcp.rs`) | Pins | Upstream slice |
|---|---|---|
| `integration_policy_provider_use_deny_blocks_openrouter_connect_key` (`:552`) | `provider.use` deny-`*` → `POST /api/integration/openrouter/connect/key` = 400 `{_tag:"InvalidRequestError", kind:"integration_policy"}` | `:77-79` shape (anthropic → openrouter; `integration.connect` → `provider.use` adaptation, see header `:522-543`) |
| `integration_policy_provider_use_deny_empties_provider_list` (`:566`) | same fixture → `GET /api/provider` = `data:[]`, neither `openrouter` nor `opencode-go` | `:90-91` (free tier + authored provider both denied → `[]`) |
| `integration_get_openrouter_located_info_shape` (`:607`) | known id → 200 located `{data:{id,name,methods,connections}}` | registry prerequisite for `:63-71` listing |
| `integration_get_unknown_is_404_integration_not_found` (`:633`) | unknown id → 404 `IntegrationNotFoundError{integrationID,message}` | — |
| `experimental_integration_wellknown_empty_body_is_400_invalid_request` (`:650`) | `{}` (missing `url`) → 400 `InvalidRequestError{message}` | validation half of `:87-88` only |
| `integration_connect_key_allowed_without_policy_stores_active_credential` (`:663`) | no policy → connect/key 204; `GET /api/credential` shows active `openrouter` entry | allowed-path control for `:77-86` |

Verified this session (before a concurrent Round-11 edit broke the tree —
see caveat): `cargo test --test official_mcp integration_policy` →
**2 passed**; `cargo test --test official_mcp integration_` → **6 passed**
(the 2 above + the 4 registry/wellknown/allowed tests). Caveat: at doc time
`cargo test` no longer compiles due to an unrelated parallel-work error
`E0015` at `src/mcp_runtime.rs:25` (`HashMap::new` in a static, untracked new
file) — re-run once that lands.

Rust enforcement points behind these tests (`src/routes_misc.rs`):
`integration_policy_denied` (`:486-513`) — MCP-sourced ids exempt
(`is_mcp_integration`, `:6032-6034`), else `integration.connect` last-match
deny **or** `provider_use_denied` (`:436-463`) → 400 `kind:
"integration_policy"`; called from `credential_create` (`:529`),
`integration_connect_key` (`:605`), `integration_wellknown` (`:6171`),
`integration_connect_external` (`:6183`), `integration_oauth_begin`
(`:6221`). `integration_list` (`:6117-6141`) filters the hard-coded
`[openrouter, opencode, openai]` by `integration.connect` and appends
`mcp_integrations_for` (`:5982-6030`: remote, non-disabled, `mcp.use`-allowed
servers from `opencode.json` → `mcp_<sha256(name\0url)[..16]>`). Provider
list empties via the startup gate in `src/main.rs:1818-1837`
(`provider.use` deny-`*` → `registry.infos.retain(|p| false)`, after
`merge_config` so authored providers are covered too). Policy actions
normalised in `src/config.rs:1892-1925` (`integration.connect`,
`integration.use`, `provider.use`, `mcp.use`, …; legacy prefixed
`integration.use` resources convert to `mcp.use`/`skill.use`/`plugin.use`).

### Coverage gaps vs the upstream test (honest list)

Active Rust tests do **not** pin, verbatim:

- `GET /api/integration` exact list under upstream's four policies
  (non-MCP == `["opencode"]`, plus an `mcp_*` entry) — `:63-71`. Source
  implements it (above); no active test asserts the list shape or the MCP
  exemption.
- `POST /api/credential` deny + empty list afterwards — `:80-86` (source
  enforces at `credential_create:529`).
- `POST /api/experimental/integration/wellknown {url}` deny kind — `:87-88`
  (source enforces at `:6171`; active test pins only missing-url 400).
- MCP OAuth sign-in exemption (`kind != "integration_policy"` for an
  `mcp_*` id) — `:72-75` (source: `is_mcp_integration` exemption inside
  `integration_policy_denied`, exercised via `integration_oauth_begin:6221`).
- `integration.use` deny-`*`/allow-`opencode#org_…` semantics for the
  provider list — `:90-91` under upstream policies. Rust's startup gate
  keys on `provider.use` deny-`*` only (`main.rs:1826-1828`); upstream
  policies would not trigger it.

The verbatim-intent port exists but is ignored:
`tests/official_providers.rs:442-484`
`integration_policy_denies_connect_and_credential`
(`#[ignore = "needs integration policy engine in routes…"]`) — written
before the engine landed; it asserts opencode listed, mcp source listed,
connect/key + credential denied with `kind:"integration_policy"`, credential
list empty, wellknown denied, provider list `[]`. Un-ignoring/refreshing it
is the cheapest way to close the gaps above (expect the `:90-91` provider
assertion to expose the `integration.use` gap).

## 5. What a test rewrite to `make` would need

Rewrite the harness (`:9-62`), keep assertions (`:63-91`) unchanged:

```ts
import { ServerFetch } from "../src/fetch"
// drop: Layer.build(createRoutes…), Context.get(HttpRouter), pluginsLoaded
const handler = yield* ServerFetch.make({ /* identical options object */ })
```

(`make` = `makeWithContext(...).handler`, `src/fetch.ts:795-797`.) This
works because `makeWithContext` already translates every option this test
sets — no shim change needed:

- `config.directory` set → `spawnDedicatedRust(directory, …)` dedicated
  Rust for the tmp dir (`fetch.ts:699-721`), stopped by Scope finalizer
  (`it.live` is scoped); readiness already polled (`:525-536`), so the
  `:62` boot-wait is deleted, not replaced.
- `config.content` + `config.directory` →
  `materializeContentIntoDirectory` (`fetch.ts:702-705`, impl `:582-617`)
  writes merged content to `<tmp>/opencode.json` — exactly the file Rust
  `config::load` reads, carrying `providers.custom`, `mcp.servers.wiki`
  and all four `policies`. (This is why `make`, not `serveRoutes`: the
  `serveRoutes` shim explicitly does not materialise content,
  `fixture/routes.ts:37-40`.)
- `password:"secret"` → `OPENCODE_RUST_PASSWORD` on the child
  (`fetch.ts:494`); the test's Basic header then authenticates against Rust.
- `database.path:":memory:"` → `dbPath=undefined` (`fetch.ts:706`) →
  dedicated spawn's fresh temp DB file (`:482-489`).
- Request helper unchanged: `rustForwardTo` rewrites the
  `http://opencode.local` origin to the dedicated base preserving path +
  `location[directory]` (`fetch.ts:30-39`), and tmp *is* the startup
  directory, so Rust's startup-dir config and per-request location agree.

Expected outcome of the rewrite: assertions `:63-88` should pass against
current Rust (list filter, `mcp_` registration from materialised
`wiki` config, MCP OAuth exemption, connect/key + credential + wellknown
denies — all implemented in `routes_misc.rs` per §4). `:90-91`
(`GET /api/provider == []`) is the predicted residual failure: upstream
policies deny via `integration.use`, but Rust's provider gate triggers
only on `provider.use` deny-`*` (`main.rs:1826-1828`). Closing that is a
Rust change (honour `integration.use`/`integration.connect` deny semantics
in the startup provider filter, or map them at config load), not a shim
change. The rewrite is a test-file patch (upstream checkout only); it
converts this file from class-C to class-B evidence.

## Recommendation

Keep wontfix-C for `upstream-b.sh` (0/1 is a TS-server result; counting it
against Rust misstates parity — cf. `docs/r10-cclass.md`,
`docs/PORTING.md:79`). Rust coverage lives in `official_mcp.rs` (active,
§4) plus the ignored verbatim port in `official_providers.rs` to refresh.
Optional follow-up, in order: (1) un-ignore/refresh the `official_providers`
test to pin credential/wellknown/list slices; (2) decide `integration.use`
provider-filter semantics in Rust; (3) only then land the `make` rewrite
above as a test-patch and re-run B.
