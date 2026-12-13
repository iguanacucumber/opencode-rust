# R23-9 — `fetch-option.test.ts`: embedder `fetch` is the SUT, Rust forwarding cannot pass through it

Round 23, subagent 9. **Docs only: this file is the only file owned or
changed.** No shim edits (a parallel agent owns upstream `routes.ts` /
`fetch.ts`), no builds. Line numbers are as read this round from the
upstream checkout at `/tmp/opencode/upstream` (dirty: both shim files
are modified by the parallel owner — re-grep the anchors before
implementing anything) and from this repo's `src/`.

## 0. Verdict

**Not real. Forced-green only. Keep `fetch-option` NOT-RUN.**

- Capturing `options.fetch` in `rustShimRoutes` is trivial
  (`rustShimRoutes(options)` already receives it, upstream
  `src/routes.ts:207`, via the shim branch `:461`). Doing anything real
  with it is not: the shim's Rust forwarding and the test's outbound
  requests are different traffic in opposite directions (below).
- Routing `rustForwardTo` *through* the captured fetch **breaks** the
  first leg (the test stub 404s everything that is not
  `console.invalid` / `mcp.invalid`). *Wrapping* it (embedder fetch for
  `.invalid`, global fetch otherwise) is a **no-op**: forwarded requests
  target the Rust base URL, never a `.invalid` host, so the embedder
  branch never fires.
- The only shim-only pass is the one `docs/r19-notrun.md` §4.4 already
  sketched: the shim fires the Console-config GET itself and implements
  a fake `Mcp.Service` speaking JSON-RPC over the captured fetch. That
  makes the shim the SUT for both asserted outbound legs. It proves
  wiring, not Rust. Do not count it as Rust evidence (same classification
  as `docs/r18-createroutes.md` rank 5 "vacuous", `:203`).
- A real pass needs Rust features that do not exist today (Console
  config client, remote-MCP StreamableHTTP client, a shim↔Rust fetch
  relay). Exact points are listed in §5; none is a `routes.ts`/`fetch.ts`
  tweak.

## 1. What the custom fetch does in the test

Upstream `packages/server/test/fetch-option.test.ts` (104 lines, one
`it.live` case). The stub (`:24-34`):

- Records `requested` as `` `${url.origin}${url.pathname}` `` (`:27`)
  and, for POSTs to the MCP host, the JSON-RPC `method` string into
  `methods` (`:30-32`).
- Answers `GET …/api/v2/config` with `{}` (`:28`), **404 for every other
  non-MCP URL** (`:29`), and delegates MCP traffic to `echoMcpHandler()`
  (`core/test/fixture/mcp-echo.ts:4-14` — one `echo` tool;
  `tools/call` replies `called <name>`).
- Hosts are `https://console.invalid` and `https://mcp.invalid/mcp`
  (`:14-15`); the comment at `:13` is the design: "`.invalid` never
  resolves, so only the embedder's fetch can answer these."

It intercepts **the server's own outbound fetch**, in exactly two legs:

| Leg | Trigger in test | Asserted on the stub | Upstream mechanism |
|---|---|---|---|
| Console config | `POST /api/credential` with `value.metadata.server = consoleServer` (`:80-84`), then `GET /api/provider` (`:85`) | `requested` contains `https://console.invalid/api/v2/config` (`:86`) | Provider plugin load: `HttpClient` (`plugin/provider/opencode.ts:196-199`) → `fetchConfig` (`:590-592`) `GET {ConsoleAccess.server(credential)}/api/v2/config` (`console-access.ts:10-14,30-52`); `load()`/`check()` run at snapshot/refresh (`opencode.ts:228-255,473,566,585`) |
| Remote MCP, direct | `Mcp.Service.use(service.tools())` / `callTool({server:"gateway",name:"echo"})` via `LocationServiceMap` (`:69-77,88-96`) | tool `gateway/echo` appears; result `[{type:"text",text:"called echo"}]`; `methods` ⊇ `server/discover`, `tools/list`, `tools/call` (`:90-97`) | `Mcp` layer deps include `httpFetch` (`mcp/index.ts:1635,451`) → pool fetch (`mcp/pool.ts:189`) → connection `provideService(FetchHttpClient.Fetch, …)` (`mcp/connection.ts:298`) → `StreamableHTTPClientTransport(fetch)` (`mcp/client.ts:601-608`, `loggedFetch` wraps `FetchHttpClient.Fetch`, `mcp/oauth.ts:56-62`); auto-probe `server/discover` (`client.ts:611-616`) |
| Remote MCP, reconnect | `POST /api/experimental/mcp/gateway/connect` → 204 (`:101-102`) | after `methods.length = 0`, `methods` contains `server/discover`, asserted **immediately** (comment `:99`: reconnect runs in the request fiber) | `handlers/mcp.ts:57-63` → `Mcp.connect` restart (`mcp/index.ts:1357-1365`) |

Explicitly **not** intercepted:

- **Handler/inbound fetch.** Test requests go straight to the web
  handler `handler(new Request(...))` (`:49-68`, `http://opencode.local`)
  — they never pass through `options.fetch`.
- **Code Mode fetch.** `options.ts:25-27`: the option "Replaces
  `globalThis.fetch` for OpenCode's own HTTP requests: OpenCode Console
  config, model requests, web fetch and search, well-known config, and
  remote MCP servers. Agent code in Code Mode keeps `globalThis.fetch`."
- Model fetching is disabled in the test (`models: { fetch: false }`,
  `:39`), so no `models.dev` leg exists to worry about.

The wiring being tested is one line upstream:
`httpFetch.replace(fetchLayer(options.fetch))` (`src/routes.ts:529`, in
the non-shim `makeRoutes`), resolved through
`util/effect/app-node-platform.ts:17-25`. Under the shim that line never
runs: `createRoutes` returns `rustShimRoutes(options)` (`routes.ts:461`)
and nothing in the shim reads `options.fetch` (only hit in
`packages/server/src` is the upstream `:529`).

## 2. Baseline (measured, this round)

Single bun run, shared Rust on port 14392 with a temp DB, existing
binary (no build):

```sh
# shared Rust: OPENCODE_RUST_PORT=14392 OPENCODE_RUST_DB=/tmp/opencode/r23-fetch-baseline/opencode-rust.db target/debug/opencode-rust
cd /tmp/opencode/upstream/packages/server
RUST_TEST_URL=http://127.0.0.1:14392 \
RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust \
RUST_SHIM_TRUST_PEER=1 \
bun run ../core/script/test.ts test/fetch-option.test.ts
```

Result: **0 pass / 1 fail, 2 `expect()` calls, 10.77s.**

First failure: `fetch-option.test.ts:86` — the
`waitUntil(requested.includes("https://console.invalid/api/v2/config"))`
times out (`Timed out waiting for value`,
`core/test/lib/eventually.ts:14`, after its 10s deadline; test duration
10079ms). The 2 recorded expects are `:84` (credential POST → 200) and
`:85` (provider GET → 200): both forwarded legs already pass. The
Console-config request is never made because the shim drops
`options.fetch` and Rust makes no such outbound call (§3). Note the
shim normally spawns a dedicated Rust per `config.directory`
(`routes.ts:247-274`); the shared 14392 server is the fallback base
(`routes.ts:274`, `fetch.ts:98`).

## 3. Why "route Rust forwarding through `options.fetch`" fails

The shim's forwarding path is inbound test→Rust:
`rustShimRoutes` `forward` (`routes.ts:297-338`) →
`forwardToRust` (`:276`) → `rustForwardTo(base, request)`
(`fetch.ts:481-500`), which does a **global `fetch(target)`** (`:490`)
to `base` = dedicated `http://127.0.0.1:146xx` (`fetch.ts:316`) or the
shared `RUST_TEST_URL`. Three independent problems:

1. **Wrong direction, breaks if literal.** Replacing that global fetch
   with the captured embedder fetch sends `/api/credential` etc. to the
   test stub, which 404s every non-`.invalid` URL (`test:29`). First
   failure becomes `:84` expected 200, received 404.
2. **Wrap is a no-op.** Conditional dispatch (embedder for `.invalid`,
   global otherwise) never takes the embedder branch for forwarding —
   no forwarded request targets a `.invalid` host. The `.invalid`
   requests are *created inside* the TS provider/MCP services that the
   shim replaced; they never enter `forward()` at all.
3. **The JS function cannot cross into Rust.** Rust owns its reqwest
   clients (e.g. `src/providers/mod.rs:3790` fetches with a
   `&reqwest::Client`). There is no fetch-proxy env/protocol anywhere
   in Rust `src/`, and `spawnDedicatedRust`'s env block
   (`fetch.ts:319-336`) has no relay variable to pass one through.

And Rust today has neither outbound client to relay through:

- **Console config:** no `/api/v2/config` fetch exists in Rust `src/`.
  `credential_create` (`src/routes_misc.rs:666-750`) stores the
  credential and publishes `credential.switched`; `list_providers`
  (`src/main.rs:359-389`) serves the in-memory registry snapshot. (Rust
  does have an analogous reqwest Console budgets fetch,
  `src/providers/mod.rs:3672-3838`, but a different endpoint and flow —
  it does not fire on credential/provider reads here.)
- **Remote MCP:** `src/mcp_runtime.rs:1-9,32-34` is local-only
  (spawn-on-load; `type:"remote"` skipped; "No request routing to
  servers yet (no tools/list, calls, or shutdown)"). `mcp_connect`
  (`src/routes_misc.rs:4558-4576`) only flips `_connected` — it returns
  the correct 204 for a configured server but performs no
  `server/discover`.
- **Direct-service leg has no HTTP to forward.** `tools()`/`callTool()`
  are driven in-process from the built context (`test:69-77,88-96`).
  The shim's per-location context (`routes.ts:370-378` `contextFor` /
  `locations.get`) provides only `Location.Service` +
  `Permission.Service`, and the top-level context (`:448-452`) adds
  `HttpRouter`, `CodeModeApi`, `LocationServiceMap`, `SdkPlugins` — no
  `Mcp.Service`. Static prediction (unmeasured, baseline never reaches
  it): with the Console leg shim-fired, the next failure is a
  service-not-found defect at `test:89`.

## 4. Forced-green recipe (exact points) — label it shim-served

The only shim-only pass, refining `docs/r19-notrun.md` §4.4:

1. **Capture:** in `rustShimRoutes` (`routes.ts:207`) read
   `const embedderFetch = options.fetch` (guard `undefined` → no-op for
   all other `createRoutes` callers).
2. **Console leg:** in `forward` (`routes.ts:297`), after a 200 from
   `POST /api/credential` whose body carries
   `value.metadata.server` + `value.key/provider`, fire
   `GET {server}/api/v2/config` through `embedderFetch` with
   `Authorization: Bearer <key>` (mirroring
   `console-access.ts:18-24`). Await or fire-and-forget both satisfy
   `:86` (it polls for 10s).
3. **MCP direct leg:** add a fake `Mcp.Service` in `contextFor`
   (`routes.ts:370-371`, so `LocationServiceMap.Service.get` carries
   it) whose `tools()`/`callTool()`/`awaitStartup()` speak JSON-RPC
   over `embedderFetch` to the configured remote URL from
   `options.config.content`: `initialize` → `server/discover` →
   `tools/list` → `tools/call`, mapping the reply to
   `{content:[{type:"text",text:"called echo"}]}`.
4. **Reconnect leg:** intercept
   `POST /api/experimental/mcp/gateway/connect` in `forward`
   (`routes.ts:297`): reset the fake client, **await** a fresh
   `server/discover` through `embedderFetch`, then return 204. Awaiting
   is mandatory — `:101-102` asserts with no `waitUntil`, unlike the
   `:86`/`:88` legs.

Evidence quality: Rust serves the credential store, provider list, and
the connect 204 flag-flip. The shim *is* the Console-fetch trigger and
the MCP client (startup grace, pooling, reconnect-in-request-fiber all
reimplemented or faked). Green, but vacuous — keep it out of Rust-parity
counts, and out of `scripts/upstream-c.sh` FILES
(`upstream-c.sh:95-106`) unless the ledger explicitly marks it
shim-served.

## 5. What "real" would require (exact future points, not shim-only)

1. **Rust Console-config client** — `GET {metadata.server}/api/v2/config`
   on credential activation/provider load, Bearer/`x-org-id` headers
   (`console-access.ts:18-24`), consuming the Remote config body/headers
   (`opencode.ts:595-614`). Touch points: `credential_create`
   (`src/routes_misc.rs:666`) / provider load path.
2. **Rust remote-MCP StreamableHTTP client** — initialize + auto
   `server/discover` probe, `tools/list`, `tools/call`, reconnect
   semantics (`mcp/client.ts:603-629`). Touch point: `src/mcp_runtime.rs`
   (today local-spawn only), plus tool catalog/call HTTP surface (none
   exists; `pty_ws` MCP reply state is the inbound *server* side).
3. **Fetch relay shim↔Rust** — the interception point would be the
   `spawnDedicatedRust` env block, `fetch.ts:319-336`: pass e.g.
   `OPENCODE_RUST_FETCH_RELAY=http://127.0.0.1:<shim-port>`. Rust's
   reqwest clients would POST `{method,url,headers,body}` to the relay;
   the shim executes them through the captured `options.fetch` and
   returns status/headers/body. Streaming responses (`Mcp-Session-Id`,
   possible SSE) make this a real protocol design, not a header pass.
4. **Thin `Mcp.Service` proxy in the shim** — `contextFor`
   (`routes.ts:370`) gains an `Mcp.Service` whose `tools()`/`callTool()`
   call the new Rust MCP endpoints from (2). The shim then only bridges
   the in-process service call; Rust executes protocol + transport via
   (3).

Even then, note the contract differs: upstream's SUT is the Effect
layer wiring (`fetchLayer(options.fetch)`, `routes.ts:529`). A relay
proves Rust honors a proxy env — arguably real Rust evidence for the
outbound behavior, but not the same seam. Effort L (per
`docs/r19-notrun.md:96`); needs Rust `src/` work, so it is outside both
this docs-only round and the parallel `routes.ts`/`fetch.ts` owner's
shim-only scope.

## 6. Recommendation

Keep `fetch-option.test.ts` NOT-RUN (`scripts/official-full.sh:74`,
`docs/UPSTREAM-TESTS.md:71`). If runner visibility is ever wanted more
than evidence, §4 is the recipe — but record it as shim-served
forced-green, like the other categorised intercepts, never as a Rust
pass. No discrepancy with prior rounds: r18/r19/r10 all classify this
file forced-green-only; the §2 baseline confirms their prediction
precisely (failure at the `:86` Console waitUntil, after both forwarded
legs pass).
