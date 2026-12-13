# R24-8 — client-MCP WS bridge spike: frame proxy through `createRoutes` is bridgeable; raw splice is not (supported API), Rust direction still inverted

Round 24, subagent 8. **Docs only: this file is the only file owned or
changed.** No shim edits (parallel agent owns upstream `routes.ts` /
`fetch.ts` this round), no Rust edits, no test run. Line numbers as read
this round: upstream checkout `/tmp/opencode/upstream` (shim `routes.ts`
dirty under parallel owner — re-grep anchors), Effect 4.1.0 /
`@effect/platform-node` 4.1.0 under
`packages/server/node_modules/{effect,@effect/platform-node}/dist/`, and
this repo's `src/` (also dirty; function names are the stable anchors).
Behaviour baseline: `docs/r23-client-mcp.md` §4.2/§5 (close `1006`).

## 0. Verdict

**Bridgeable — as a frame-level proxy, not as a raw socket splice.**
`rustShimRouter.asHttpEffect` can detect the WS upgrade *before*
`HttpServerRequest.toWeb`, take the downstream socket from the supported
`request.upgrade` API (Effect 4.1: `HttpServerRequest.upgrade`,
`effect/dist/http/HttpServerRequest.d.ts:89`), dial the dedicated Rust
server **once** with the original query + auth headers verbatim, and pump
frames both ways, propagating close codes (`1011`/`1012` included). This
is exactly the shape upstream's own handler uses
(`handlers/mcp.ts:161-202`: `ctx.request.upgrade` → `Queue` outbox →
`runPtySocket`), with a second Effect `Socket` (client side) in place of
`McpSocketClient`.

**Not bridgeable through the supported API as a byte splice:**
for `Upgrade: websocket`, Effect's Node adapter terminates WS framing
locally (`ws` server `handleUpgrade`) and only exposes frame-wise
`Socket`s; the raw-duplex path exists solely for *non*-websocket upgrade
protocols. A true `net.connect` splice (fixture `forwardUpgrade` style)
would require stealing `IncomingMessage.socket` — unsupported, loses the
upgrade `head`, and fights the adapter's lazy `ServerResponse` (§3).

**Bridge alone does not make `client-mcp.test.ts` green.** Two further
blockers remain, unchanged from r23:

1. Rust speaks MCP-*server*, test's fake host expects MCP-*client*
   direction (§7): with the bridge, sockets open and then hang silent —
   failure mode changes from `1006` to `pending`, which is also the
   transport-level proof the bridge works.
2. Shim context still lacks `Mcp.Service` / `Tool.Service` /
   `McpTool.Service` / stateful `LocationLifecycle` (`routes.ts`
   `rustShimRoutes` provides only `HttpRouter`, `CodeModeApi`,
   `LocationServiceMap`, `SdkPlugins`): tests 1/3 still die
   `Service not found: @opencode/MCP` (r23 §6.1 fakes still required).

Ticket handling needs **no shim mint**: Rust `client_mcp_attach` now has
the Basic fallback (fixed r23, verified §7.1), so the bridge forwards
the client's own credentials/query verbatim and Rust consumes the ticket
exactly once per dial.

## 1. Effect upgrade API evidence (Effect 4.1.0, as installed)

### 1.1 `HttpServerRequest.upgrade` — the supported entry point

`effect/dist/http/HttpServerRequest.d.ts:76-92` (`HttpServerRequest`
interface): `readonly upgrade: Effect.Effect<Socket.Socket,
HttpServerError>` and `upgradeWith({headers})`. The doc comment
(`:64-70`) is precise: "`upgrade` completes a WebSocket handshake for
`Upgrade: websocket`… `upgradeWith` does the same and adds custom
headers to the `101` response; `upgrade` is `upgradeWith({})`.
**WebSocket upgrades fail when custom headers are given.**" The bridge
needs no custom downstream `101` headers, so plain `request.upgrade`
suffices (and `upgradeWith` must *not* be used for WS).

Base implementations in `effect/dist/http/HttpServerRequest.js` fail
closed: web/client requests return `HttpServerError` "Not an
upgradeable ServerRequest" (`:439-449`, `:602-607`) — the bridge must
therefore only call `upgrade` on requests that actually arrived as
upgrades (detection, §4).

`Socket` surface the bridge gets (`effect/dist/socket/Socket.d.ts`):
`Socket` = `{reader, writer}` (`:95-99`); `Reader.pull:
Effect<NonEmptyReadonlyArray<Uint8Array|string>, SocketError>`
(`:116-119`); `Writer.write(chunk: Uint8Array|string|CloseEvent)`
(`:133-136`); `CloseEvent(code, reason)` (`:229-247`);
`SocketCloseError{code, closeReason}` is how a peer close surfaces on
reads (`:369-385` — "any close, whatever the code, fails the reader").
Client construction: `Socket.makeWebSocket(url, {protocols?,
headers?, openTimeout?})` (`:633-638`) returning
`Effect<Socket, never, WebSocketConstructor>` — handshake headers are
supported (`WebSocketClientOptions.headers`, `:565-579`), but the
`WebSocketConstructor` service must be provided by the caller (it is
**not** in `NodeHttpServer.layerHttpServices`: that layer is
`NodeHttpPlatform + Etag + NodeServices`,
`@effect/platform-node/dist/NodeHttpServer.js:577`).

### 1.2 Node adapter: where the handshake actually happens

`@effect/platform-node/dist/NodeHttpServer.js`:

- `make()` registers **both** handlers on the test-owned server:
  `server.on("request", handler)` and `server.on("upgrade",
  upgradeHandler)` (`:194-196`; upgrade handler built at `:181-184`).
  The shim cannot add its own `upgrade` listener — the test owns
  `NodeHttpServer.make(...).serve(...)` (`client-mcp.test.ts:41-45`) and
  `createRoutes` never sees the `http.Server` handle.
- `makeUpgradeHandler` (`:259-351`): `isWebSocket = protocol ===
  undefined || protocol.toLowerCase() === "websocket"` (`:264-265`),
  where `protocol = nodeRequest.headers.upgrade`. **For WS**, the
  upgrade effect is
  `Socket.fromWebSocket(acquireRelease(wss.handleUpgrade(...)))`
  (`:293-308`): `ws`'s `handleUpgrade` writes the `101` when the
  reader is *acquired*, and release closes with
  `closeCode(exit)` (success→`1000`, interrupt→`1001`, else→`1011`,
  `:617`). Kicker (`:312-315`): for WS, `upgradeWith` with non-empty
  headers fails "WebSocket upgrades do not support custom response
  headers" — mirrors the `.d.ts`.
- **For any other protocol**, `upgradeWith` returns
  `Upgrade.toSocket(socket, …)` (`:318-337`): writes a literal
  `HTTP/1.1 101 Switching Protocols` head itself and exposes the **raw
  duplex** (`internal/upgrade.js:13-21`, `NodeSocket.fromDuplex`), head
  bytes `unshift`ed back (`:331`). This raw path is unreachable for
  `websocket` — the fork is on the client-supplied protocol string.
- Crucial semantics (`:241-246`, `.d.ts:113-114`): "**Either response
  is sent when the socket's reader is acquired. A handler that never
  asks for `upgrade` answers with its response as usual.**" So:
  acquiring `downstream.reader` is what sends downstream `101`; *not*
  acquiring it lets the handler return a plain HTTP response (e.g. the
  Rust dial's failure status) on the upgraded socket. And once
  upgraded, `handleResponse` discards the handler's return value
  (`upgradedResponse !== undefined → succeed(upgraded)`, `:619-626`) —
  the bridge should return `HttpServerResponse.empty()` after pumping,
  exactly like upstream (`handlers/mcp.ts:203`).
- Socket close interrupts the fiber (`:344-348`), so an abandoned
  downstream dial cancels bridge acquisition cleanly.
- Header names in `request.headers` are Node's already-lowercased
  record (`requestHeaders`, `:379-390`: `source.headers` passthrough
  for HTTP/1.1); access as `request.headers.upgrade`, `["host"]`, etc.

### 1.3 Frame/close semantics of the terminated socket

`effect/dist/socket/Socket.js` `fromWebSocket` (`:515-736`):

- `onClose` → `fail(closeError(event.code ?? 1006, event.reason))`
  (`:615-617`): peer close codes survive to the reader as
  `SocketCloseError.code` — this is how `1012` from Rust reaches the
  bridge.
- `writer.write(CloseEvent)` → `ws.close(chunk.code, chunk.reason)`
  (`:694-711`), suspending on a latch until the reader is acquired
  (`:696`): writes before open queue instead of throwing. `ws` accepts
  codes 1000–1014 except 1004/1005/1006 (`ws/lib/validation.js:37-46`),
  so `1011`/`1012` propagate both directions — consistent with
  upstream itself sending `CloseEvent(1011)` (`handlers/mcp.ts:186`)
  and `CloseEvent(1012)` (`handlers/pty-socket.ts:44`) through this
  same writer to real clients.
- Message data is pushed as-is (`:591-604`): stream text frames from
  `ws` arrive as `Uint8Array`, binary as `Uint8Array` — frame *type*
  (text vs binary) is not preserved by the terminated socket. For this
  protocol that is acceptable (§5): upstream decodes binary frames as
  UTF-8 (`handlers/mcp.ts:195-197`) and Rust's handler parses
  `Text`/`Binary` identically (`client_mcp_ws_handler`).
- Reader acquisition waits for `open` with a 10s default timeout
  (`:648-677`) — acquiring the *upstream* reader is the handshake
  probe (§4 ordering).

Upstream dial side: `makeWebSocket` needs a `WebSocketConstructor`.
`@effect/platform-node/dist/NodeWS.d.ts:20`:
`NodeWS.layerWebSocketConstructor` is **ws-backed** ("Supports
handshake headers alongside subprotocols, and pauses reads once
buffered frames reach the 64 KiB `highWaterMark`"). Prefer it over
`NodeSocket.layerWebSocketConstructor` (global `WebSocket`; its
`.d.ts:35` warns "A custom `Host` header is ignored" — we don't set
`Host` manually anyway, §5). `NodeWS` is exported from
`@effect/platform-node` (`dist/index.d.ts:144`).

## 2. What `toWeb` + `fetch` does to an upgrade today (the `1006`)

Current shim (`routes.ts:181-205`, `rustShimRouter`): yield
`HttpServerRequest`, `HttpServerRequest.toWeb(request)`, optionally add
trust-peer headers, `forward(web)` → `rustForwardTo(base, request)`
(`fetch.ts:482-503`), return `HttpServerResponse.fromWeb(response)`.

1. `toWebResult` (`effect/dist/http/HttpServerRequest.js:824-853`):
   source is a Node `IncomingMessage`, not a web `Request`, so it
   synthesizes `new Request(url, {method, headers, body?})` — body only
   when `hasBody(method)` (GET upgrade: none). The `upgrade`/
   `sec-websocket-*` headers ride along in the `Request` object, but
   there is no socket anywhere in this representation.
2. `rustForwardTo` calls global `fetch(target, {method, headers,
   body})`. `fetch` cannot perform a WS upgrade or return a `101`
   socket (Effect's own fetch client says so verbatim:
   `FetchHttpClient.js:98-102` "fetch cannot send an HTTP upgrade
   request"; `HttpClientResponse.js:320-325` "fetch cannot hand over
   the connection of an HTTP upgrade"). In r23's baseline the Rust leg
   additionally 403'd (ticket-only attach, tests 1/2/5/6 Basic) — with
   Basic now fixed in Rust the fetch would reach axum's
   `WebSocketUpgrade`, but the `101` still has nowhere to go.
3. `HttpServerResponse.fromWeb` (`HttpServerResponse.js:977-995`)
   wraps status/headers/body-stream only; responses built this way
   have no connection to hand over (`:881-889`).
4. Back in the Node adapter, `upgradeState.response` was never set
   (nobody acquired the reader), so `handleResponse` writes that
   ordinary HTTP response onto the upgraded socket via the lazy
   `ServerResponse.assignSocket(socket)` (`NodeHttpServer.js:278-292`,
   `:622-655`). The WS client expecting `101` + `Sec-WebSocket-Accept`
   gets a non-101/aborted handshake → **close `1006`, `open` never
   fires** (r23 §5: test 5 `Expected: 1011, Received: 1006`; test 2
   never emits `attached`).

Conclusion: the upgrade branch must run **before** `toWeb` and must
never call it for upgrade requests.

## 3. Why not a raw `net.connect` splice inside `asHttpEffect`

The fixture proxy proves the byte-splice works when you own the raw
server: `test/fixture/server.ts:124-145` `forwardUpgrade` —
`connect()` to Rust, replay request line + `rawHeaders`, write `head`,
`pipe` both ways, registered via `server.on("upgrade", …)` (`:155-157`)
in `startProxy`. That ownership is unavailable here: the test creates
the server and calls
`http.serve(Context.get(context, HttpRouter).asHttpEffect())`
(`client-mcp.test.ts:40-45`); the shim controls only the `HttpRouter`
effect. Inside that effect, for `Upgrade: websocket`:

- The raw-duplex `Upgrade.toSocket` path is gated on
  `!isWebSocket` (§1.2) — not reachable without lying about the
  protocol the client sent.
- Stealing the socket via
  `NodeHttpServerRequest.toIncomingMessage(request).socket`
  (`@effect/platform-node/dist/NodeHttpServerRequest.d.ts:24`, returns
  `self.source`) bypasses `upgradeState` entirely: the upgrade
  event's `head` buffer (bytes after the headers) is **not** exposed
  through `HttpServerRequest` (the adapter only `unshift`s it in the
  non-WS path, `NodeHttpServer.js:331`); the lazy `ServerResponse`
  (`assignSocket` + `socket.end()` on finish, `:285-288`) and the
  adapter's `socket.on("close")` fiber interrupt (`:344-348`) still
  consider themselves owners; and Bun's `node:http` compat socket
  `pipe` semantics are unverified on this path. It would also have to
  hand-compute/relay the `101` head itself.
- No benefit for this protocol: framing is one JSON-RPC message per
  text frame (`socket-client.ts:24-26`), binary is decoded as UTF-8
  upstream, and Rust parses both frame types. The frame proxy loses
  only `permessage-deflate`/subprotocol negotiation trivia (§5) and
  ping/pong transparency (both `ws` ends auto-pong).

**Verdict: frame proxy via `request.upgrade` is the concrete
mechanism. Raw splice = blocked on unsupported socket theft; do not
build it.**

## 4. Prototype sketch (for the `routes.ts` owner; not applied)

Exact placement: inside `rustShimRouter` (`routes.ts:181-205` today),
branch **before** `toWeb`; `prefixed` must forward the new argument.
The bridge helper needs the dedicated-Rust `base`, which `rustShimRouter`
currently does not receive — it only gets `forward`. Minimal change:
second optional parameter, bound in `rustShimRoutes` next to `base`
(line 274). Gate to the exact client-MCP path first (blast radius);
generalizing to every upgrade path is a later, separate decision.

```ts
// routes.ts shim section. New imports (match upstream style):
//   import { Queue } from "effect"                      (add to :61 import)
//   import { Socket } from "effect/socket"              (handlers/mcp.ts:11 style)
// NodeWS is imported dynamically inside the bridge, NOT statically:
// routes.ts is also bundled for workerd embedders (createEmbeddedRoutes
// path), and the shim already keeps node-only code behind dynamic
// imports (fetch.ts:277-280 imports node:fs lazily).

type WsBridge = (
  request: HttpServerRequest.HttpServerRequest,
) => Effect.Effect<HttpServerResponse.HttpServerResponse, never, never>

const headerText = (request: HttpServerRequest.HttpServerRequest, name: string) => {
  const value = request.headers[name]
  return Array.isArray(value) ? value[0] : value
}

// Exact-path, GET + websocket-upgrade only. Plain GETs to the same path
// (test 3's http: fetch, test 4's name check) fall through to the
// existing fetch forward untouched.
const isClientMcpUpgrade = (request: HttpServerRequest.HttpServerRequest) =>
  request.method === "GET" &&
  headerText(request, "upgrade")?.toLowerCase() === "websocket" &&
  new URL(request.url, "http://127.0.0.1").pathname === "/api/experimental/client-mcp"

const rustShimRouter = (
  forward: (request: Request) => Promise<Response>,
  bridge?: WsBridge,
): HttpRouter.HttpRouter =>
  ({
    prefixed: () => rustShimRouter(forward, bridge),
    add: () => Effect.void,
    addAll: () => Effect.void,
    addGlobalMiddleware: () => Effect.void,
    asHttpEffect: () =>
      Effect.gen(function* () {
        const request = yield* HttpServerRequest.HttpServerRequest
        // NEW: upgrade branch BEFORE toWeb (toWeb drops the socket, §2).
        if (bridge && isClientMcpUpgrade(request)) return yield* bridge(request)
        const web = yield* HttpServerRequest.toWeb(request)
        // …unchanged trust-peer + forward code (:191-203)…
      }),
  }) as never
```

Bridge body (defined in `rustShimRoutes` closure where `base` lives,
or top-level taking `base`):

```ts
const bridgeClientMcpWs = (request, base) =>
  Effect.gen(function* () {
    const downstream = yield* Effect.orDie(request.upgrade) // constructs Socket; NO handshake yet

    // Target: query VERBATIM (ticket single-use, §5), only scheme/host/path set.
    const incoming = new URL(request.url, "http://127.0.0.1")
    const target = new URL(base)
    target.protocol = target.protocol === "https:" ? "wss:" : "ws:"
    target.pathname = "/api/experimental/client-mcp"
    target.search = incoming.search

    // Header allowlist (see §5): never forward host/sec-websocket-*/connection.
    const headers: Record<string, string> = {}
    for (const name of ["authorization", "cookie", "origin"]) {
      const value = headerText(request, name)
      if (value) headers[name] = value
    }
    if (process.env.RUST_SHIM_TRUST_PEER === "1") {
      // Mirror the existing web-forward branch (routes.ts:191-201):
      // dedicated Rust only trusts these when spawn set
      // OPENCODE_RUST_TRUST_PEER_HEADER=1 (fetch.ts:337).
      const peer = Option.getOrUndefined(request.remoteAddress)
      if (peer) headers["x-opencode-test-peer"] = peer
      const host = headerText(request, "host")
      if (host) headers["x-opencode-test-host"] = host
    }

    const { NodeWS } = yield* Effect.promise(() => import("@effect/platform-node"))
    const proto = headerText(request, "sec-websocket-protocol")
    const upstream = yield* Socket.makeWebSocket(target.href, {
      headers,
      ...(proto ? { protocols: proto.split(",").map((s) => s.trim()) } : {}),
    }).pipe(Effect.provide(NodeWS.layerWebSocketConstructor))

    const pump = Effect.scoped(
      Effect.gen(function* () {
        // ORDER IS LOAD-BEARING (single-use ticket, §5):
        // 1. upstream.reader FIRST and ONLY ONCE — this dials Rust and
        //    waits for open. If it fails (401/403/400), downstream was
        //    never upgraded and the catch below answers plain HTTP.
        // 2. downstream.reader SECOND — acquiring it makes the Node
        //    adapter send the downstream 101 (§1.2).
        const upReader = yield* upstream.reader
        const downReader = yield* downstream.reader
        const upWriter = yield* upstream.writer
        const downWriter = yield* downstream.writer
        const loop = (reader, writer) =>
          Effect.gen(function* () {
            while (true)
              yield* Effect.forEach(yield* reader.pull, (f) => writer.write(f), { discard: true })
          }).pipe(
            Effect.catchReason("SocketError", "SocketCloseError", (e) =>
              // Propagate the peer's close code (1000/1011/1012/…) once,
              // e.g. Rust reload 1012 -> downstream CloseEvent(1012).
              Effect.ignore(writer.write(new Socket.CloseEvent(e.code, e.closeReason))),
            ),
          )
        yield* Effect.raceFirst(loop(downReader, upWriter), loop(upReader, downWriter))
      }),
    )

    return yield* pump.pipe(
      // Dial failed before downstream upgrade: nobody acquired
      // downstream.reader, so the adapter writes this as a normal
      // response on the socket (§1.2). Test-visible behaviour:
      // WS client sees non-101 -> close 1006, never open. Status parse
      // from the ws cause ("Unexpected server response: 403") is an
      // optional fidelity refinement; 502 fallback is test-equivalent
      // for the closed/!open assertions. HTTP legs are unaffected —
      // they never enter this branch.
      Effect.catchReason("SocketError", "SocketOpenError", () =>
        Effect.succeed(HttpServerResponse.empty({ status: 502 })),
      ),
      Effect.catchReason("SocketError", "SocketCloseError", () =>
        Effect.succeed(HttpServerResponse.empty()),
      ),
      Effect.orDie,
    )
  })
```

Notes for the owner: frames pass through as `string|Uint8Array`
opaque (`writer.write(f)`); downstream text frames arrive as
`Uint8Array` and go upstream as binary — Rust's current handler parses
both identically, and any future Rust client-direction handler must
too (upstream does, `handlers/mcp.ts:195-197`). The `Effect.scoped`
mirrors upstream's handler wrapper (`handlers/mcp.ts:204`
`Effect.scoped`); scope close releases both readers, whose finalizers
close the underlying `ws` ends (no-op if the propagated `CloseEvent`
already started the close handshake, §1.3).

## 5. Ticket / header / query preservation

| Item | Bridge rule | Why |
|---|---|---|
| Query string (`ticket`, `name`, `location[directory]`, `auth_token`, …) | Copied **verbatim** (`incoming.search`), never rebuilt via `searchParams.set` | Rust binds ticket to `name@location[directory]` and consumes single-use (`routes_misc.rs:client_mcp_attach`); re-encoding or dropping an unknown param (e.g. `workspaceID`) changes the credential Rust sees. |
| Upstream dials per downstream upgrade | **Exactly one**, including reconnects (each reconnect is a new downstream attempt) | A second dial with the same ticket would find it already consumed. Never pre-dial, never retry on failure. `upstream.reader` acquired once (§4). Caveat: if the client abandons mid-dial after Rust consumed the ticket, that ticket is burned — identical to upstream consuming before upgrade (`handlers/mcp.ts:145-161`). |
| Ticket minting | **None in the shim** | Basic fallback exists in Rust (§7.1); minting shim-side would need `x-opencode-ticket: 1` + origin-vs-host surgery against the dedicated port and adds a failure mode for zero benefit. Tests 1/2/5/6 attach Basic-only. |
| `authorization`, `cookie` | Forward verbatim | Rust attach fallback accepts Basic, `auth_token` query (wins over Basic), pairing session cookie (§7.1). |
| `origin` | Forward verbatim if present | Rust attach currently ignores Origin (parity gap, §7.1); upstream checks it *before* ticket consume. Test clients present no Origin or a loopback one (either passes upstream's `isAllowedRequestOrigin`, `cors.ts:22-26`). Caveat if Rust later adds strict same-host origin check: downstream `Host` is the shim port, upstream `Host` becomes the dedicated port — loopback origins still pass `isAllowedCorsOrigin` (127.0.0.1/localhost prefix), non-loopback same-host origins would need the bridge to rewrite Origin's host or Rust to check against the forwarded `x-opencode-test-host`. |
| `host` | **Not set manually** | The `ws` client derives it from the target URL (dedicated port). Setting it is ignored by the global-WebSocket constructor anyway (`NodeSocket.d.ts:35`). Rust's session-cookie check uses host+origin — loopback in tests. |
| `sec-websocket-key/version/extensions`, `connection`, `upgrade` | **Never forward** | The upstream client generates a fresh handshake; forwarding the downstream key would corrupt it. `sec-websocket-protocol` is forwarded as the client *option* `protocols`, not a raw header. |
| `x-opencode-test-peer` / `x-opencode-test-host` | Only when `RUST_SHIM_TRUST_PEER=1`, mirroring `routes.ts:191-201` | Keeps parity with every non-WS forward; dedicated Rust spawned with `OPENCODE_RUST_TRUST_PEER_HEADER=1` only under the same env (`fetch.ts:337`). |

Downstream `101` gets no custom headers (§1.2: WS `upgradeWith`
rejects them) — nothing in the test suite needs any (no subprotocol is
offered by `connectClient`/`connectClientMcp`).

## 6. Validation (owner-run; not run by this spike)

After landing §4 in `routes.ts` only (no Rust change), run the r23
baseline command:

```sh
cd /tmp/opencode/upstream/packages/server
RUST_TEST_URL=http://127.0.0.1:14394 \
RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust \
RUST_SHIM_TRUST_PEER=1 RUST_SHIM_ROUTES=1 \
nice -n 10 bun run ../core/script/test.ts test/client-mcp.test.ts
```

Expected transitions (bridge-only, Rust still inverted):

| Test | Before (r23) | After bridge only | Proves |
|---|---|---|---|
| 5 `1011` (`:286`) | FAIL 121ms, got `1006` | FAIL by `pending` timeout (~5s `until(closed)`) — socket **opens**, fake host waits for a server `initialize` Rust never sends | Upgrade traversed shim→Rust→shim |
| 4 invalid name (`:269`) | PASS (WS leg vacuous) | PASS, now real: Rust 400 on name check → upstream dial fails → non-101 downstream → closed/!open | Dial-failure path (§4 catch) |
| 1/3 | FAIL `Service not found` 89ms/143ms | Unchanged (fake services still missing) — bridge invisible to these asserts | §7.2 still blocks |
| 2 reload (`:157`) | FAIL `pending` attached | Still `pending` attached (no `notifications/initialized` from inverted Rust); reload `1012` propagation unreachable past that assert | §7.1 still blocks |

Direct transport probe (owner drops a scratch test next to
`client-mcp.test.ts` reusing its `serve()` at `:28-64`, runs it, deletes
it): dial Basic → expect `open`; send `{"jsonrpc":"2.0","id":1,
"method":"ping"}` → expect `{"id":1,"result":{}}` round-trip (Rust
compat reply proves both directions); send valid client `initialize`
→ expect Rust's server-direction reply through the bridge; no-creds →
never opens; mint ticket over HTTP (existing forward) → dial with
ticket → opens, redial same ticket → never opens; `POST
/api/location/reload` → bridged socket closes `1012`.

## 7. Rust-side prerequisites

### 7.1 Already fixed / parity notes (`client_mcp_attach`, `routes_misc.rs`)

Verified in current tree (`fn client_mcp_attach`, ~`:13332`; re-grep —
file is shifting under parallel work):

- **Basic fallback ✓ (r23 fix landed).** Ticket present → single-use
  `consume` bound to `name@location[directory]`, credentials do not
  rescue a bad ticket; no ticket → credential check mirrors upstream
  `authorizedRequest`: `auth_token` query wins over Basic header,
  pairing-session cookie fallback, fixed `opencode` user + server
  password (`:~13349-13406`). Outer middleware exempts the route from
  Basic only when a non-empty `ticket=` query is present
  (`src/main.rs:1924-1932` `ticket_exempt_route`), so Basic-only
  attaches pass middleware and then the handler fallback.
- Two non-test-blocking parity gaps: (a) **no password configured +
  no ticket → 403**, where upstream attaches (`ServerAuth.required`
  false skips the 401 check, `handlers/mcp.ts:155-156`; Rust's
  `credential_authorized` closure requires non-empty expected
  password) — tests always set `secret`, so not blocking; (b) **no
  Origin check in attach** (upstream: empty 403 before ticket consume,
  `handlers/mcp.ts:140-141`; Rust checks Origin only on token mint).
  If added later, it must run *before* ticket consume so a forged
  origin cannot burn a ticket.

### 7.2 The direction mismatch, precisely (the remaining blocker)

Upstream: the connecting app is the MCP **server**; opencode is the
MCP **client** and speaks first (`socket-client.ts:20-22`, "only the
connection direction is inverted"; `Mcp.attach` at
`core/src/mcp/index.ts:1170-1229` runs `McpClient.connect` then
`tools()` over the incoming socket). The test's fake host is a pure
responder to server-initiated requests (`client-mcp.test.ts:79-97`):

| Frame (upstream order) | Fake host does | Rust today (`client_mcp_ws_handler` / `mcp_rpc_reply_state`, `src/pty_ws.rs`) |
|---|---|---|
| server → `initialize` req | replies `result` echoing `params.protocolVersion`, `capabilities:{tools:{}}`, `serverInfo:{name:"test-client"}` | **Sends nothing.** Waits for the *host* to send `initialize`; would reply as server: `serverInfo{name:"opencode-rust"}` |
| server → `notifications/initialized` | sets `state.initialized=true` (test 1 attach marker; test 2 `RecordingWebSocket` records `"attached"`, `:168`; test 6 waits on it, `:341`) | Never sent (its internal `initialized` flag is set only by a host-sent `initialize`, which never comes) |
| server → `tools/list` req | replies `[{name:"open_terminal",…}]` | Client-sent `tools/list` → `{"tools":[]}` stub |
| `Mcp.callTool` → server → `tools/call` req with `params._meta["ai.opencode/sessionID"]` | records meta into `sessions[]`, replies `{content:[{type:"text",text:"opened"}]}` | Client-sent `tools/call` → `-32601`; no meta recording, no registry |
| host rejects `initialize` with JSON-RPC error `-32603` | upstream closes socket **`1011`** (`handlers/mcp.ts:181-190`) | `mcp_rpc_reply_state` *has* the error-before-initialize → `1011` branch — unreachable, because nothing sends the `initialize` being rejected |
| socket end | upstream `transport.ended()` → attach scope closes → tools de-register (test 1 asserts listings empty after close) | Unregisters socket from close-registry only; there is no tool registry to drain |

Required Rust work (r23 §6.3, unchanged):

1. **Client direction in `client_mcp_ws_handler`:** on connect, send
   `initialize` (one request id; `protocolVersion` e.g. `"2025-11-25"`
   per `client/src/mcp.ts:55` — the fake host and real client both
   just echo it), await the correlated reply (error/mismatch → close
   `1011` via the existing registry/code), send
   `notifications/initialized`, send `tools/list`, store tools in an
   attached-host registry keyed `(directory, name)`, drop on socket
   end. The handler currently takes only `ws`
   (`routes_misc.rs:13417` `.on_upgrade(move |socket|
   client_mcp_ws_handler(socket))`) — `client_mcp_attach` must pass
   `bound_name`/`bound_loc` (it already computes both for ticket
   binding). Keep registration in the close-registry from connect
   time so reload `1012` (`close_all_client_mcp`, already wired to
   `location_reload`) still lands mid-handshake.
2. **`tools/call` server-initiated only:** correlate replies by id,
   inject `params._meta["ai.opencode/sessionID"]`, surface host
   errors. Nothing client-sent should reach `tools/*` handling.
3. **A query/call surface for the shim's fake `Mcp.Service`**
   (r23 §6.3.3): e.g. extend `GET /api/mcp` or add
   `GET/POST /api/experimental/client-mcp/{tools,call}` over the
   attached-host registry, so shim `tools()`/`callTool()` proxy to
   Rust instead of terminating JSON-RPC locally. Without it (or
   r23 §6.1's capture fakes), test 1's tool/call asserts stay
   shim-provenance even with a perfect bridge.

### 7.3 Shim-side (not Rust, still required for green)

Fake `Mcp.Service` + `McpTool.Service` + `Tool.Service.list()` +
stateful `LocationLifecycle` in the shim context/registries, fed by
bridge attach/detach events (r23 §6.1). The bridge gives this a clean
signal source: bridge teardown (either direction's close) = detach;
upstream `tools/list` reply (once Rust is client-directional and
§7.2.3 exists) = registration. Do not add `client-mcp` to
`scripts/upstream-c.sh` FILES until the fakes land (r23 sequencing
note still applies).

## 8. Per-test state after each layer

| Test | Bridge only (§4) | + Rust client-direction + tools surface (§7.2) | + shim fake services (§7.3) |
|---|---|---|---|
| 1 attaches | FAIL `Service not found` (unchanged) | same | PASS path: open → host `initialized` → tools registered → `callTool` meta recorded → close empties listings |
| 2 reload 1012 | FAIL `pending` attached | `attached` fires; reload closes bridged socket `1012`, client reconnects+rebridges; lifecycle asserts still need fakes | PASS path |
| 3 ticket | FAIL `Service not found` at `:252` (earlier legs pass; fresh ticket now truly opens) | same first failure | PASS path: single-use enforced by Rust over the bridge (§5) |
| 4 invalid name | PASS (real WS leg) | PASS | PASS |
| 5 init rejected 1011 | FAIL `pending` (was `1006`) | PASS: Rust `initialize` → host error `-32603` → Rust closes `1011` → bridge propagates | PASS |
| 6 shutdown | unchanged (TS boot unless `RUST_SHIM_PROCESS=1`; then direct-to-Rust) | PASS under `RUST_SHIM_PROCESS=1` once Rust attaches Basic-only clients | (not `createRoutes` evidence either way) |

**Bottom line:** the WS leg through `createRoutes` is bridgeable today
with supported APIs — detect-before-`toWeb`, `request.upgrade` +
one-shot `Socket.makeWebSocket` to the dedicated Rust with verbatim
query/headers, upstream-reader-first ordering, close-code propagation.
Raw byte splice is blocked on unsupported socket access and buys
nothing. Green additionally requires the Rust client-direction rewrite
(§7.2) and the shim fake services (§7.3); until then the bridge's
observable effect is test 5's `1006 → pending` and test 4's WS leg
becoming real.
