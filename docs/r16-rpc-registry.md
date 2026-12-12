# Round 16-9 — Plugin RPC registry: config-declarable form?

Scope: design doc + `/tmp` prototype only. No repo code changes.
Question: is there a wire/config-declarable way plugins register RPC handlers
that Rust could honor without a JS runtime (config-declared handler commands,
HTTP webhook handlers, …)? If not, design the smallest honest registry, or
conclude structural and specify what a future JS-plugin runtime needs.

Sources (upstream checkout `/tmp/opencode/upstream`, paths below relative to
it): `packages/server/test/rpc-handler-errors.test.ts`,
`packages/core/src/plugin/sdk.ts`, `packages/core/src/rpc.ts`,
`packages/plugin/src/effect/{plugin,rpc}.ts`,
`packages/plugin/src/promise/{rpc,adapter}.ts`,
`packages/schema/src/{rpc,config}.ts`, `packages/schema/src/config/*.ts`,
`packages/protocol/src/{groups/rpc,errors}.ts`,
`packages/server/src/handlers/rpc.ts`,
`packages/core/src/{plugin/host,plugin/module,config/plugin/source}.ts`.
Rust side: `src/routes_misc.rs:8794-8806` (`rpc_call`, line numbers at HEAD),
`src/config.rs:1962-2017` (`normalize_experimental_section`),
`tests/official_mcp.rs:1594-1683` (ignored port).

## Verdict

**Structural. Registration is code-only; no config or wire form exists
upstream.** There is no `rpc`/`rpc_handlers` field in the config schema, no
registration HTTP endpoint, and no webhook-handler declaration. The only
config-declared extension points are (a) JS plugin *packages/paths* and
(b) unrelated command-shaped sections (MCP servers, formatters, LSP) whose
wire protocols are not `/api/rpc/:rpcID/:method`.

Rust's current empty-registry behaviour is correct for every id it can ever
see today: `POST /api/rpc/:id/:method` → 400 `rpc.unavailable`
(dynamic id). The two ignored
`rpc-handler-errors` ports and the unknown-method leg stay ignored — no
honest Rust-only rule can register `broken/handler`, because upstream
registers it by executing JS closures in the test process itself.

A Rust-only `experimental.rpc_handlers` command registry is *designable*
(§3) and prototyped (§5), grounded only in the argv-command shape precedent
and in core's dispatch/error mapping. It would be a new, divergent feature —
it cannot make the ignored tests pass and must not be sold as parity.

## 1. Evidence: registration is executing JS functions

### 1.1 The test registers in-process, before any HTTP

`rpc-handler-errors.test.ts:32-56`: builds `createEmbeddedRoutes(...)` as an
Effect layer, pulls `SdkPlugins.Service` from the built context, calls
`sdk.register(define({id:"broken-rpc", effect: (ctx) => ctx.rpc.register(Broken, {handler: () => Effect.die(...), schema: Effect.succeed}).pipe(...)}))`,
then invokes the router as a web handler (`:53-67`). The `Broken` definition
(`:12-26`) carries `Schema.String` input with a `makeFilter` that *throws*
(`:17-21`) — a JS closure whose throw is the defect under test. Nothing is
written to disk, no config is consulted for the registration (`config` at
`:36` is just `"{}"`).

### 1.2 `SdkPlugins.register` stores live `Plugin` objects

`core/src/plugin/sdk.ts:21-41`: `register(plugin: Plugin)` inserts
`{...plugin, revision, source:{type:"sdk"}}` into an in-memory `Map` and
publishes a bus update so locations reload their plugin generation. `Plugin`
is `{id: string, effect: (ctx) => Effect<void>}`
(`plugin/src/effect/plugin.ts:67-74`; `define` is identity). A function
value cannot cross a wire or a config file: the store holds the closure
itself, per host process/layer (`sdk.ts:12-19`).

### 1.3 `ctx.rpc.register` is a scoped Effect over function handlers

- Surface handed to plugins: `rpc: Object.assign(rpc.client, {register: rpc.register})`
  (`core/src/plugin/host.ts:161`), inside the full `Plugin.Context`
  (`plugin/src/effect/plugin.ts:28-65`).
- Signature: `register<D>(definition: D, handlers: RpcHandlers<NoInfer<D>>) => Effect<RpcRegistration<D>, unknown, Scope>`
  (`plugin/src/effect/rpc.ts:24-29`); each handler is
  `(input, ctx) => Effect<output, HandlerError>` (`:11-16`). Promise-style
  plugins bridge through an adapter that wraps JS promises into Effects
  (`plugin/src/promise/adapter.ts:121-149`, `promise/rpc.ts:25-31`) — still
  executed JS, just through `Effect.tryPromise`.
- Registration is scope-bound: `Effect.acquireRelease` appends the entry and
  disposal removes exactly that entry (`core/src/rpc.ts:69-106`). Reloading a
  plugin generation therefore unregisters/re-registers handlers live.
- Handlers close over the whole plugin context. Real upstream registrations
  prove the coupling: `opencode.goal` registers `get` reading plugin storage
  (`core/src/plugin/goal.ts:48-52`, definition in `schema/src/goal.ts:33-46`);
  browser plugin registers `attach` using `ctx.session.get` and
  `call.error("unavailable", …)` declared errors
  (`plugin-browser/src/connection.ts:266-284`). Neither is expressible as a
  stateless stdin/stdout command without re-implementing those ctx domains.

### 1.4 Definitions couple methods to JS schema codecs

`schema/src/rpc.ts:13-52`: a `Definition` is `{id, methods: {name: {input, output, errors?}}, events}`;
`input`/`output` are `Tool.ValueSchema` = Effect Schema **or** Standard
Schema **or** JSON Schema. Core dispatch decodes input, runs the handler,
encodes output, and encodes/decodes declared errors against those schemas
(`core/src/rpc.ts:117-141, 202-267`). Effect Schema encode ≠ identity
(transforms between encoded/output types are the point), Standard Schema
validation may be async (`:204-212`), and JSON Schema is converted via
draft 2020-12 (`:213-224`). `define` rejects error names starting `rpc.`
as reserved (`schema/src/rpc.ts:54-60`). A config form would have to carry
all of this per method; none exists.

### 1.5 Dispatch and error mapping (the part Rust already matches)

`core/src/rpc.ts:108-142` (`Rpc.call`), `server/src/handlers/rpc.ts:8-29`,
`protocol/src/groups/rpc.ts:7-30`, `protocol/src/errors.ts:21-39`:

| Condition (in order) | Failure `type` | HTTP |
|---|---|---|
| registry closed, or no entry for `rpcID` (`rpc.ts:109-112`) | `rpc.unavailable` `"RPC is unavailable: {id}"` | 400 `RpcError` |
| id known, method/handler absent (`:113-114`) | `rpc.method_not_found` `"Unknown RPC method: {id}.{name}"` | 400 `RpcError` |
| input parse fails (`:117-119`) | `rpc.invalid_input` with schema error message | 400 `RpcError` |
| handler returns declared `ctx.error(...)`, encoded vs `method.errors` (`:231-240`) | declared type/message/data | 400 `RpcError` (with `data`) |
| handler throws/dies/raw-fails/undeclared error (`:120-131`, also `handlers/rpc.ts:23-28`) | `rpc.internal` `"RPC call failed"` (defect logged, never echoed) | 500 `RpcInternalError` |
| output encode fails (`:139-141`) | `rpc.invalid_output` | 500 `RpcInternalError` |

Success: handler return wrapped as `{output}`; `undefined` output → `{}` with
no `output` key (`handlers/rpc.ts:11-12`). Last registration for an id wins
whole-definition (`registrations.get(id)?.at(-1)`, `core/rpc.ts:111`).
Invocation races registry close, so an in-flight call on a closing location
fails `rpc.unavailable` (`:133-137`). The schema-filter throw in the server
test never reaches the handler: it escapes *parsing* as a defect and lands in
the same 500 `rpc.internal` body (which is why both test legs assert
identically).

## 2. Evidence: no config/wire declaration form

### 2.1 Config schema has no rpc field (exhaustive)

`schema/src/config.ts:27-126` (`Config.Info` fields, complete list):
`$schema, shell, model, default_agent, update, share, enterprise, username,
timezone, automations, permissions, policies, agents, snapshots, watcher,
formatter, lsp, media, tool_output, mcp, compaction, skills, commands,
instructions, references, websearch, plugins, worktree, warming, providers,
identities, experimental`. No `rpc`, no `rpc_handlers`.

`schema/src/config/experimental.ts:10-79` (`ConfigExperimental.Info`):
feature-flag booleans, `video_generate`, `part_rows`, `image_generate`,
`subagent_depth`, `location_idle_timeout`, `machine_relays`, deprecated
`policies`. No rpc entries.

Greps over `packages/{schema,core,server,protocol}/src` (`.ts` only):
`rpc_handlers|rpcHandlers` → 0 hits; `"rpc"`/`rpc:` under
`schema/src/config*.ts` and `core/src/v1/config/*.ts` → 0 hits.
`webhook` → exactly one hit, an MCP client elicitation-mode comment
(`core/src/mcp/client.ts:127`), unrelated to RPC registration. The only
`/api/rpc` route in the protocol is the call endpoint itself
(`protocol/src/groups/rpc.ts:14`); there is no register endpoint in
`sdk`/`client` either — registration exists only as the in-process
`SdkPlugins.register` + `ctx.rpc.register` calls above.

### 2.2 The config-declared plugin form points at JS code

`schema/src/config/plugin.ts:6-14`: `plugins: (string | {package, options?})[]`.
String semantics include `"-target"` removal (`core/src/config/plugin/source.ts:117-151`);
relative/`file://` targets resolve against the config file's directory and
become directory entrypoints via `Host.resolve` (server/gui/tui parts).
Loading imports the module and demands a default export
`{id, effect|setup: Function}` (`core/src/plugin/module.ts:97-110, 184-202`),
after npm install for package specs and a `plugin.use` policy check
(`module.ts:47-63`). Auto-discovery scans `{plugin,plugins}` directories the
same way (`source.ts:126-194`). So config *can* declare where plugin code
lives — honoring it requires importing and executing that JS (Bun/Node
runtime, Effect runtime, `Plugin.Context` host). That is precisely the
"JS-plugin runtime", not a declarative handler registry.

### 2.3 Analogous command forms exist — for other protocols

Config-declared argv commands are an established upstream shape, but each
binds to its own long-lived protocol, never to `rpc.call`:

- MCP local servers: `mcp.servers.<name> = {type:"local", command: string[], cwd?, environment?, disabled?, timeout?{startup,catalog,execution}, protocol?}`
  (`schema/src/mcp.ts:26-43, 78-79`; exposed at `schema/src/config/mcp.ts:19-22`).
  A spawned MCP server speaks initialize + tools/list + JSON-RPC over stdio;
  its tools surface through MCP, not `/api/rpc`.
- Formatter/LSP entries: `command: string[]` (+ env/extensions/initialization)
  (`schema/src/config/{formatter,lsp}.ts`) — file formatting / LSP sessions.

These ground the *argv array shape* for §3. They do not ground per-call
spawn, a stdin/stdout JSON contract, schema-free methods, or the
`experimental.rpc_handlers` location. An HTTP-webhook form
(`{id, method, url}`) has no precedent at all in the config schema (remote
MCP `url` is an MCP endpoint, `schema/src/mcp.ts:57-76`, not an arbitrary
webhook) and is rejected in §3.4.

### 2.4 Rust today

`src/routes_misc.rs` `rpc_call` (lines 8794-8806 at HEAD): takes only the path params (it
does not read the JSON body or location query), always returns 400
`rpc.unavailable` with dynamic id — exactly the §1.5 first row for an empty
registry. `rpc.method_not_found`/`rpc.internal` are unreachable honestly.
`src/config.rs:1962-2017` whitelist-normalizes `experimental.*`, so an
unknown `rpc_handlers` key would be silently dropped from config echo today.
The active unknown-id test passes; the three registry-dependent legs in
`tests/official_mcp.rs:1611-1683` are ignored with first-failure notes
(status 400 ≠ 500, `rpc.unavailable` ≠ `rpc.method_not_found`).

## 3. Design: smallest honest registry (Rust-only extension, NOT upstream)

Decision gate: only build this if the product wants a Rust-native command-RPC
feature knowing upstream ignores the key. It must be documented as divergent
wherever it surfaces (config echo, docs). It does **not** un-ignore any test:
the upstream test's registration never leaves its JS process, so even with
this section configured, a standalone Rust binary answering
`POST /api/rpc/broken/handler` without the config entry still — correctly —
returns 400.

### 3.1 Config shape

```json
{
  "experimental": {
    "rpc_handlers": [
      { "id": "broken", "method": "handler", "command": ["/abs/path/handler", "handler"] }
    ]
  }
}
```

Validation (at config-normalize time, entry-wise drop like other sections):
entry is an object; `id`/`method` non-empty strings; `command` a non-empty
array of strings with non-empty `argv[0]`. Duplicate `(id, method)` → last
wins (deviation: upstream's last-wins is whole-definition per id,
`core/rpc.ts:111`; per-method last-wins is the config-list analogue).
Registry is static per location, rebuilt when the merged config reloads.

### 3.2 Invocation contract (per call)

- Spawn `command` directly (argv, **no shell**), cwd = request location
  directory.
- stdin: one JSON object — `{"input": <payload.input>}` when the request
  carries `input`, `{}` when absent (`protocol/groups/rpc.ts:7` input is
  optional). Close stdin after writing.
- Read stdout to EOF under a timeout and size cap (values TBD; precedent for
  an execution timeout knob is MCP `timeout.execution`,
  `schema/src/mcp.ts:14-16`). Stderr is logged server-side (truncated),
  never forwarded to the client.
- Trust bound: whoever can write this config section can execute argv —
  identical trust to `mcp.servers.*.command` in the same file. No expansion
  of variables or shell words.

### 3.3 Result mapping (mirrors §1.5 exactly)

| Outcome | Response |
|---|---|
| registry closed / unknown id | 400 `RpcError rpc.unavailable` `"RPC is unavailable: {id}"` (existing behaviour) |
| known id, unknown method | 400 `RpcError rpc.method_not_found` `"Unknown RPC method: {id}.{method}"` |
| exit 0, stdout empty/whitespace | 200 `{}` (no `output` key) |
| exit 0, stdout is a JSON value | 200 `{"output": <value>}` |
| exit 0, stdout not JSON | 500 `RpcInternalError rpc.invalid_output` `"Invalid RPC output"` (fixed message; upstream message is the schema error text — command has no schema, so no detail exists to leak) |
| spawn failure / non-zero exit / timeout / oversize / non-UTF-8 stdout | 500 `RpcInternalError rpc.internal` `"RPC call failed"` (defect-equivalent; mirrors `catchDefect` non-leakage) |

### 3.4 Explicitly not represented in v1 (upstream features with no analogue)

Input/output schema validation & transforms (including throwing-filter
defects, §1.1), declared `ctx.error` errors with schema-encoded `data`,
`events.emit` → bus `rpc.<id>.<event>` publication (`core/rpc.ts:90-104`),
scoped register/dispose and generation reload, handler closures over
`ctx.storage/session/generate/...`, typed in-process `rpc.client(definition)`
calls from other plugins, cancellation racing location close. Adding any of
these needs extra config surface (JSON-Schema fields per method are the only
portable-schema option, cf. `schema/src/rpc.ts:19`) — out of scope for
"smallest".

Rejected alternatives: HTTP webhook `{url}` per method (no config-schema
precedent; §2.3); shim capture of `SdkPlugins` descriptors (the existing
fetch-shim VCS intercept, `server/src/fetch.ts:745-772`, runs descriptor
`effect(ctx)` inside the *JS shim process* with a fake ctx — proof a capture
is possible only where a JS runtime already executes the test; the standalone
Rust binary has no such process, and `rpc-handler-errors.test.ts` bypasses
`fetch.ts` entirely via `createEmbeddedRoutes`, so even the shim cannot see
this registration without patching upstream test-harness code).

### 3.5 Wiring touchpoints if built (future round, not this one)

1. `src/config.rs` `normalize_experimental_section`: validate + echo
   `rpc_handlers` (else `GET /api/config` strips it); pure per-location
   reader over merged `info` following the `experimental_media_blob_in`
   pattern (`src/config.rs` `experimental_media_blob_in`).
2. `src/routes_misc.rs` `rpc_call`: needs `State` (currently Path-only), Json body `{input?}` (currently unread), location query
   handling like sibling handlers, registry lookup, `tokio::process` spawn
   with timeout/caps, stderr logging.
3. Route stays `POST /api/rpc/{rpcID}/{method}` (route table in `src/routes_misc.rs`).
4. Tests: dispatch mapping (prototype §5), config echo/drop cases, spawn
   success/failure/timeout; divergence documented at the config surface.

Effort: S once the product decision exists (prototype covers the mapping);
the risk is product divergence, not code size.

## 4. If parity is ever wanted: JS-plugin runtime requirements

Derived from §1–§2.2, a Rust server honoring upstream plugin RPC registration
needs, at minimum:

1. **JS execution**: load modules from config `plugins` specs and discovered
   directories (entrypoint resolution, npm install, `file://`/relative
   targets — `source.ts`, `module.ts:123-141`), in Bun/Node or an embedded
   engine, including Promise-style `setup()` plugins via the adapter
   (`module.ts:201`).
2. **Full `Plugin.Context` host**: every domain in
   `plugin/src/effect/plugin.ts:28-65` as wired in `core/src/plugin/host.ts`
   (storage KV namespacing `:767-794`, session, agent, command, event, …) —
   real handlers (goal, browser) use several.
3. **Registration lifecycle**: scoped `ctx.rpc.register` with dispose,
   generation reload on config/file changes and on `SdkPlugins` bus updates
   (`sdk.ts:35-38`), last-definition-wins per id, events → bus.
4. **Schema codecs**: Effect Schema decode/encode, Standard Schema
   (possibly async) validation, JSON Schema draft 2020-12 conversion,
   declared-error encode/decode — `core/src/rpc.ts:202-267`.
5. **IPC boundary**: Rust HTTP handler ↔ JS sidecar carrying
   `{rpcID, method, input}` and returning output / declared error / defect,
   with cancellation when the location closes mid-call (`core/rpc.ts:133-137`)
   and defect text logged server-side only (`handlers/rpc.ts:23-28`).

That is the JS-plugin-runtime project, not an RPC-registry tweak. The
existing upstream-checkout shims (`fetch.ts` v9 VCS / v11a artifacts) show
narrower per-domain captures are possible inside a JS process already running
the tests; they do not give the standalone Rust binary a registration surface.

## 5. Prototype (`/tmp/opencode/rpc-proto`, not in repo)

Pure command-dispatch for §3, grounded in the §3.3 mapping and
`core/rpc.ts` order; the process runner is injected (`FnOnce(&Invoke) ->
RunOutcome`), plus a std-only real runner (`run_command`: piped
stdin/stdout/stderr, writer thread, no timeout in proto).

- `parse_defs(info)` — §3.1 validation over `experimental.rpc_handlers`.
- `Registry::from_defs` — known-id set + `(id, method) → def`, last wins.
- `dispatch(registry, closed, id, method, input, run)` — unavailable →
  method_not_found → invoke → `{}`/`{output}`/500 mapping, no detail leakage.
- Tests (16 passed, `cargo test --offline` in `/tmp/opencode/rpc-proto`):
  unit — unknown id & closed (runner uncalled), known-id/unknown-method,
  stdin payload with/without input, empty-stdout → `{}`, failure → 500
  `rpc.internal` without leak, bad-JSON stdout → 500 `rpc.invalid_output`
  without leak, duplicate last-wins, `parse_defs` filtering, absent section,
  `HandlerDef` validation; integration (`tests/real_runner.rs`) — `cat`
  round-trip, `false` → 500 internal, missing program → 500 internal,
  `printf` plaintext → 500 invalid_output.

The prototype proves the dispatch mapping only. It is not evidence upstream
has this form (§2), and merging it requires the §3 product decision plus the
§3.5 wiring.

## Recommendation

Accept structural for `rpc-handler-errors.test.ts`: keep the ignored ports
and the unknown-method leg ignored; the active unknown-id shape is already
correct. Do not add `experimental.rpc_handlers` claiming parity. If a
Rust-native command-RPC feature is wanted on its own merits, build §3 as a
documented divergence in a separate round, reusing the prototype's dispatch.
