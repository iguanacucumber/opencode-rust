# Round 47 — RPC registry slice: flipping the ignored trio, engine-agnostic spec

Scope: **design only**. No `src/` or `tests/` changes in this round; no cargo
run. This doc is the implementer spec for a later round. It supersedes the
registry design in `docs/r16-rpc-registry.md` (§3 prototype, §4 runtime
requirements) where the two conflict; r16's evidence audit (§1–§2) was
re-verified against current upstream and still holds.

Repo HEAD at audit: `487a8c8`. Upstream checkout: `/tmp/opencode/upstream`
(`d98c6c1` + rust-shim modifications to `server/src/fetch.ts`,
`server/src/process.ts`, `server/src/routes.ts`,
`server/test/fixture/{routes,server}.ts` — shim files are **not** upstream
behaviour and are cited below only as precedent, never as contract).

## 0. Verdict (read first)

**Recommendation: Option E-min (embedded JS, Promise-style plugins, local
paths only), gated on the parallel engine evaluation (`docs/r47-js-engine.md`,
not yet present at drafting).** It is the only option under which the flipped
tests remain genuine ports: a JS plugin file registers `broken/handler` and
`broken/schema`, JS code throws the defects, and the wire body is produced by
the same dispatch order upstream uses. Option S (Rust-native command registry)
can flip the same wire assertions sooner and cheaper, but only by inventing a
config surface upstream ignores and by rewriting the tests into Rust-extension
tests that are no longer ports of `rpc-handler-errors.test.ts`. S is specified
in full (§5) as the fallback if the product explicitly wants a Rust-only
command-RPC feature on its own merits — it must then be labelled as such
wherever it surfaces, and the tests renamed accordingly. **Do not flip the
trio via S while keeping upstream-port names/comments.**

Either way, one fact bounds honest flipping and the implementer must not
work around it:

> The trio as currently written (`tests/official_mcp.rs:1859,1881,1911`)
> spawn a bare server (`start_server()`, no config, empty temp dir) and POST
> to `broken/...`. Under **both** options that exact body must keep failing:
> with no fixture registered, `broken` is an unknown id and
> `rpc.unavailable` (400) is the correct upstream answer. Flipping therefore
> means spawning a **fixture server** (config + plugin/command files in the
> temp location dir) and POSTing the same paths/bodies against it. The
> assertion bodies stay byte-identical; only the spawn and the comments
> change. Hardcoding id `broken`, method `handler`/`schema`, or the defect
> strings in `rpc_call` is cheating and is forbidden by this spec.

### Decision gate

| Gate | Pass condition | If it fails |
|---|---|---|
| Engine MUSTs (§6.6) | bare-specifier interception, ESM eval, promise-settle pumping, interrupt, structured outcome — all demonstrated in scratch | Keep trio ignored (r16 verdict stands); optionally ship S as labelled Rust-only feature (§5) with renamed tests |
| Binary/RSS budget (§7) | stripped release delta and idle-RSS delta inside the limits the engine doc sets against the current baseline | Same as above; do not ship E by default — feature-gate it off and keep trio `#[ignore]`d under no-feature builds |
| Shared dispatch (§3) | lookup-order refactor + browser `method_not_found` fix | — (independent of gate; do first regardless) |

## 1. Evidence (re-verified at HEAD)

### 1.1 The trio and the active guard (`tests/official_mcp.rs`)

| Test | Lines | State | Asserts |
|---|---|---|---|
| `rpc_unknown_id_error_shape` | 1819–1840 | **active** | `POST /api/rpc/nope/method` and `/anything/whatever` → 400 `{_tag:"RpcError", type:"rpc.unavailable", message:"RPC is unavailable: {id}"}` (dynamic id) |
| `rpc_handler_defect_is_500_without_leaking_detail` | 1858–1867 | ignored | `POST /api/rpc/broken/handler {"input":"hello"}` → 500 `{_tag:"RpcInternalError", type:"rpc.internal", message:"RPC call failed"}`, body must not contain `private handler detail` |
| `rpc_schema_defect_is_500_without_leaking_detail` | 1880–1889 | ignored | `POST /api/rpc/broken/schema {"input":"hello"}` → identical 500 body, must not contain `private schema detail` |
| `rpc_unknown_id_or_method_error_shape` | 1910–1931 | ignored | leg 1 = active unknown-id shape (`nope/method`); leg 2 `POST /api/rpc/broken/nope` → 400 `{_tag:"RpcError", type:"rpc.method_not_found", message:"Unknown RPC method: broken.nope"}` |

Harness facts the fixture design depends on: `start_server_with_config_pw_v`
(official_mcp.rs:111–151) creates a fresh temp dir, writes an optional
`opencode.json` there, sets `OPENCODE_RUST_DIRECTORY` to it, and the server's
`config::load(directory)` reads `<directory>/opencode.json`
(`src/config.rs:65–92`). The harness writes **only** that one file today; a
fixture helper must also write plugin/command files **before** spawn (§8.1).
`Server.directory` is public to the test module, so post-spawn writes are
possible, but pre-spawn is the deterministic choice this spec mandates.

### 1.2 Upstream dispatch — verified, `core/src/rpc.ts:108–142`

Confirmed line-for-line against the checkout:

- `:109–110` registry closed → failure `rpc.unavailable`,
  `"RPC is unavailable: {rpcID}"`.
- `:111–112` no entry for `rpcID` (`registrations.get(rpcID)?.at(-1)` —
  **last registration for an id wins, whole-definition**) → same
  `rpc.unavailable`.
- `:113–114` id known but `!hasOwn(definition.methods, name) ||
  !hasOwn(handlers, name)` → `rpc.method_not_found`,
  `"Unknown RPC method: {rpcID}.{name}"`.
- `:117–119` input parse (`parse(method.input, input)`, `:202–225`) fails as a
  **typed** error → `rpc.invalid_input` with the schema error message.
- `:120–138` handler runs under `Effect.catch(encodeError)` +
  `Effect.catchDefect` (`:127–131`): defect → log `"rpc handler failed"`
  (server-side) + failure `rpc.internal` / `"RPC call failed"`. Declared
  errors go through `encodeError` (`:231–240`): non-`DeclaredError` →
  `Effect.die` (→ defect path); undeclared type → die; encode failure → die.
- `:133–137` execution races registry `closed` → in-flight call fails
  `rpc.unavailable`.
- `:139–141` output encode fails (typed) → `rpc.invalid_output` with schema
  message.

Registration (`:69–106`): entry appended to a per-id stack via
`Effect.acquireRelease`; `dispose` removes exactly that entry (id deleted
when the stack empties). The returned registration also carries
`events.emit` (`:90–104`) publishing bus events `rpc.{id}.{name}`.

`handlers/rpc.ts:7–31` (verified): `rpc.call(params.rpcID, params.method,
payload.input)`; success `undefined` → `{}` else `{output}` (`:12`); typed
failures mapped by `:14–22` — `rpc.invalid_output`/`rpc.internal` →
`RpcInternalError` (500, `protocol/src/errors.ts:31–39`, type preserved),
everything else → `RpcError` (400, `errors.ts:21–29`) with `data` included
only when defined; **plus** an outer `catchDefect` (`:24–28`) mapping any
defect escaping `call` itself (e.g. a schema filter that throws as a defect
during parse, before the handler-stage `catchDefect` is even reached) to the
same fixed 500 `rpc.internal` body, logged never echoed. Both trio defect
legs land on the identical body via these two different defect catches —
the spec's outcome model (§6.5) must preserve that convergence.

Protocol shape (`protocol/src/groups/rpc.ts:7–30`): `POST
/api/rpc/:rpcID/:method`, payload `{input?}`, success `{output?}`, errors
`[RpcError, RpcInternalError]`, `LocationQuery` (`location[directory]`).

Definition shape (`schema/src/rpc.ts:13–60`): `Definition {id, methods:
{name: {input, output, errors?}}, events}`; schemas are
`Tool.ValueSchema` = Effect Schema **or** Standard Schema **or** JSON Schema
(`PortableValueSchema`, `:19`); `define` rejects error names starting `rpc.`
as reserved (`:54–60`). Handler signature (`plugin/src/effect/rpc.ts:11–29`):
`(input, ctx) => Effect<output, handlerError>`; Promise variant
(`plugin/src/promise/rpc.ts:12–31`): `(input, {signal, error}) => Promise<...>`,
`register` returns `Promise<RpcRegistration>`. Host wiring:
`rpc: Object.assign(rpc.client, {register: rpc.register})`
(`core/src/plugin/host.ts:161`) inside the full `Plugin.Context`
(`plugin/src/effect/plugin.ts:28–65`, Promise twin at
`plugin/src/promise/plugin.ts:28–76`).

**Subtlety the schema leg turns on.** Upstream `parse` (`core/rpc.ts:202–225`)
treats the three schema kinds differently when user code throws:

- Effect Schema (`Schema.isSchema`): `decodeUnknownEffect` — a throwing
  `makeFilter` (the trio's `Schema.String.check(Schema.makeFilter(() => {
  throw … }))`, `rpc-handler-errors.test.ts:17–21`) escapes as a **defect**,
  bypasses the typed `mapError` at `:117–119`, and is caught by
  `handlers/rpc.ts` `catchDefect` → 500 fixed body. This is the behaviour
  the test asserts.
- Standard Schema: `validate` is wrapped in `Effect.try({catch: cause})`
  (`:206`) — a throw becomes a **typed** failure → `rpc.invalid_input` (400)
  with the thrown message. Upstream does **not** give 500 here.
- JSON Schema: conversion throw likewise → typed `rpc.invalid_input`.

So "schema throw = defect 500" is specifically the Effect-Schema-filter
outcome. Any shim that accepts Standard-Schema fixtures must choose its
mapping deliberately (§6.4): this spec maps validate-throw → defect to match
the trio wire outcome, and records the divergence from upstream's
Standard-Schema subcase explicitly.

### 1.3 The upstream test registers in-process (`rpc-handler-errors.test.ts:12–76`)

Verified: `Broken = Rpc.define({id:"broken", methods:{handler:{input:
Schema.String, output: Schema.String}, schema:{input: Schema.String.check(
makeFilter(throw "private schema detail")), …}}, events:{}})` (`:12–26`);
inside each test, `sdk.register(define({id:"broken-rpc", effect: (ctx) =>
ctx.rpc.register(Broken, {handler: () => Effect.die(new Error("private
handler detail")), schema: Effect.succeed}).pipe(Effect.asVoid,
Effect.orDie)}))` (`:41–52`) against an embedded route layer whose config
content is `"{}"` (`:36`); then `pluginsLoaded(context, directory.path)`
(`:56`, awaits location plugin activation) and the HTTP call with
`location[directory]` set (`:57–67`). Assertions: status 500 and body
**exactly** `{_tag:"RpcInternalError", type:"rpc.internal", message:"RPC
call failed"}` (`:68–73`). Nothing touches disk; registration is executing
JS closures in the host process. `SdkPlugins.register` stores live `Plugin`
objects `{id, effect(ctx)}` in a per-host `Map` and publishes a bus update so
locations reload (`core/src/plugin/sdk.ts:28–44`).

### 1.4 Plugin loading from config (what E must mirror, local-only subset)

- Config shape: `plugins: (string | {package, options?})[]`
  (`schema/src/config/plugin.ts:6–14`, field at `config.ts:111–113`).
  **There is no non-JS plugin definition.** Exhaustive re-check at this
  HEAD: `Config.Info` fields (`config.ts:27–126`) contain no `rpc*` field;
  `rpc_handlers|rpcHandlers` over `packages/{schema,core,server,protocol}`
  hits only the rust-shim's own `fetch.ts` capture map (not upstream, §1.5);
  `experimental` (`schema/src/config/experimental.ts`) has no rpc entries.
  The only config-declared way to get an RPC handler upstream is to point
  `plugins` (or a `{plugin,plugins}` directory) at JS code. This is the
  factual basis for Option S's divergence label (§5.4).
- Source scan (`core/src/config/plugin/source.ts:117–195`): string
  `"-target"` → remove op (`:121–124`); `{package,options}` → add (`:118–120`);
  `./`/`../` targets resolve against the owning document's directory,
  `file://` → path (`:143–149`); auto-discovery over directory entries'
  `{plugin,plugins}` children (`:131–137`, `source-directory.ts:9–33`:
  `.ts`/`.js` files and directories, sorted by target); **configured absolute
  file targets are dropped with a warning** — configured local plugins must
  be directories (`:152–161`); directory entrypoints resolved via
  `Host.resolve`, containment inside the target dir enforced (`:167–178`);
  discovered ops apply first, configured ops last so explicit entries can
  remove auto-discovered ones (`:162–163`).
- Entrypoints (`plugin/src/host.ts:25–65`): `server` subpath tried before
  `""` (index), plus `tui`/`rpc`/`gui-experimental`; package.json
  `name`+`exports` switches resolution to package specifiers.
- Load (`core/src/plugin/module.ts:47–63,117–202`): `plugin.use` managed-
  policy deny → `{blocked:true}` skip (`:51–62`); non-local targets go
  through `Npm.add` install (`:125–129`); legacy standalone-file targets get
  `{server: fileURL}` (`:132–135`); module default export must decode as
  `{id, effect: Function}` **or** `{id, setup: Function}` (`:97–110`);
  `setup` plugins are bridged via `PluginPromise.fromPromise` (`:201`,
  `plugin/src/promise/adapter.ts`); options injected as `ctx.options`
  (`:180`).
- Lifecycle (`core/src/plugin.ts:62–180`): per-location `Plugin.Service`;
  `activate(generations)` prefix-diffs by id+revision, closes scopes of
  changed suffix (disposal unregisters RPC entries), runs
  `plugin.effect(host)` per plugin in a forked scope, failures are logged
  and slotted as errors without aborting siblings (`:96–101,165–180`);
  duplicate plugin id in one generation → die (`:110–113`). The server never
  waits for activation except tests' `pluginsLoaded` (§1.3).
- Promise adapter (`promise/adapter.ts:121–164`): `register` wraps each
  handler in `Effect.tryPromise` with `{signal, error}` ctx; a returned
  `ReturnedRpcError` (from `ctx.error`) is converted to a host declared
  error; any other throw/rejection becomes a typed Effect failure carrying
  the original error, which core `encodeError` then dies on (§1.2) → defect
  500. `dispose`/`events.emit` are re-exposed as promises (`:156–159`).

### 1.5 Precedent that is not contract: the rust-shim RPC capture

The modified upstream `packages/server/src/fetch.ts:566–582,676–682,
2453–2486` captures `ctx.rpc.register` into a shim-side map (fake ctx whose
`register` returns `Effect.void`) and answers `/api/rpc/*` itself — mapping
**everything** to the 500 body and returning `{data}` instead of `{output}`.
This proves capture works only inside a process already running the JS
runtime and the real Effect interpreter; it diverges from
`handlers/rpc.ts` on success shape and unknown-method handling and must not
be copied as the embedded design. It is cited in §6.7 only for the
mini-Effect scope conclusion.

### 1.6 Rust today (`src/routes_misc.rs`, HEAD `487a8c8`)

`rpc_call` (`:10871–10933` onward, route registered `:17094`) is a
**browser-only carve-out**, not an empty registry in the r16 sense anymore:

- `BROWSER_RPC_ID = "experimental.browser"` (`:10665–10667`); ten hardcoded
  methods (`attach/state/command/result/tunnel.*`, `:10915–10926`) dispatched
  to Rust implementations mirroring upstream `Browser.Definition`
  (`plugin-browser/src/rpc.ts:750–778`).
- **Current divergence to fix in §3:** the guard
  `rpc_id != BROWSER_RPC_ID || !METHODS.contains(method)` (`:10927–10933`)
  returns `rpc.unavailable` for *unknown methods on the known browser id*.
  Upstream order (`core/rpc.ts:111–114`) requires `rpc.method_not_found`
  there. No existing test asserts the unavailable shape for
  `experimental.browser/<unknown>` (grep over `tests/` finds only valid
  browser methods in `official_pty.rs`), so the fix is safe.
- Body is already read as `Bytes` and JSON-parsed **after** the guard
  (`:10934–10942`); malformed JSON → `rpc_invalid_input` (`:10684–10690`);
  declared browser errors → `rpc_declared_unavailable` (`:10673–10679`,
  `type:"unavailable"` — note: not `rpc.*`-prefixed; that is the declared
  error name from the browser definition and must stay untouched).
- Location handling exists only inside `attach` (query
  `location[directory]` → `resolve_location_dir`, `:10959–10967`); the
  generic guard ignores location. §3 generalises this.

Config plumbing available to both options: `config::config_documents(dir)`
(`src/config.rs:555`) emits ordered `{type:"document",path,info}` /
`{type:"directory",path}` entries with per-file normalization (incl.
`plugins` echo at `:2527–2570`); `normalize_experimental_section`
(`:2191–2246`) whitelists experimental keys (booleans + named exceptions —
an `rpc_handlers` key would be dropped today); `policy_match_effect(dir,
action, resource)` (`routes_misc.rs:572–604`, earliest-document / last-rule
semantics) already implements upstream `ManagedPolicy.match` shape and is
reused for `plugin.use` in §6.3. `AppState` (`src/main.rs:55–70`) is a
single struct cloned per request — the natural home for the §6.2 location
registry handle.

## 2. Shared contract: dispatch order both options must implement

Refactor `rpc_call` once; options plug in as the registry backend (§4).
Order is normative (mirrors `core/rpc.ts:109–141` + `handlers/rpc.ts:14–28`):

1. Resolve location dir: `location[directory]` query →
   `crate::config::resolve_location_dir(&s.directory, pairs)` → fallback
   `s.directory` (exactly the pattern at `routes_misc.rs:10959–10962`; the
   `x-opencode-directory` header fallback used by `request_dir`,
   `main.rs:196–211`, is **not** added here in v1 — noted divergence, TODO).
2. If `rpcID == BROWSER_RPC_ID`: known id. Method ∈ browser set → existing
   browser dispatch unchanged. Else → §2.1 `method_not_found` (new).
   (Browser calls never trigger plugin loading — §6.2.)
3. Else consult the backend registry **for that location** (E: ensure-loaded
   meta, §6.2; S: fresh config parse, §5.2):
   - id absent → 400 `rpc.unavailable` `"RPC is unavailable: {rpcID}"`.
   - id present, method absent from the **current top** definition →
     400 `rpc.method_not_found` `"Unknown RPC method: {rpcID}.{method}"`.
   - both present → execute (§5.3 / §6.5), mapping the outcome per §2.1.
4. Body JSON parse happens **after** step 3's lookup (preserves today's
   unknown-id-with-malformed-body → `rpc.unavailable` behaviour; upstream
   HTTP-layer payload decode ordering is not rpc-shaped either way).
   Malformed JSON on a known method → existing `rpc_invalid_input`.

### 2.1 Response mappers (exact bodies; new helpers next to `:10673–10690`)

| Outcome | Status | Body |
|---|---|---|
| unknown/closed id | 400 | `{"_tag":"RpcError","type":"rpc.unavailable","message":"RPC is unavailable: {id}"}` (exists, `:10930`) |
| known id, unknown method | 400 | `{"_tag":"RpcError","type":"rpc.method_not_found","message":"Unknown RPC method: {id}.{method}"}` (**new**) |
| input invalid (typed) | 400 | `rpc_invalid_input(msg)` (exists) — no `data` key |
| declared handler error | 400 | `{"_tag":"RpcError","type":<declared>,"message":<declared>,"data":<encoded>}` — `data` omitted iff undefined; browser path keeps its own helper |
| output encode invalid (typed) | 500 | `{"_tag":"RpcInternalError","type":"rpc.invalid_output","message":<msg>}` |
| defect (handler throw/die, schema-validate throw, undeclared error, spawn/setup failure) | 500 | `{"_tag":"RpcInternalError","type":"rpc.internal","message":"RPC call failed"}` — **fixed string; the defect text goes to `tracing::error` server-side only, never into the body** (mirrors `core/rpc.ts:128`, `handlers/rpc.ts:25`) |
| success, output `undefined` | 200 | `{}` (no `output` key) |
| success, other output | 200 | `{"output":<value>}` |

Defect logging: log at error level with `{rpcID, method}` fields plus the
defect's display text **server-side** (upstream logs the defect object
itself). Test servers run with stdout/stderr nulled, so this cannot leak
into assertions; do not log request bodies.

## 3. Wire contract: every trio assertion → satisfying mechanism

| # | Assertion (test) | Mechanism |
|---|---|---|
| 1 | `nope/method` → 400 `RpcError`/`rpc.unavailable`/`"RPC is unavailable: nope"` (trio-3 leg 1; active test) | §2 step 3 id-miss. Holds on bare **and** fixture servers (fixture registers only `broken`) |
| 2 | `anything/whatever` → 400 unavailable, dynamic message (active) | same, id interpolated (`:10930` today) |
| 3 | `broken/nope` → 400 `RpcError`/`rpc.method_not_found`/`"Unknown RPC method: broken.nope"` (trio-3 leg 2) | fixture registers id `broken` with methods `{handler, schema}`; §2 step 3 method-miss, checked **after** id, **before** body parse/schema/handler (`core/rpc.ts:111–114`) |
| 4 | `broken/handler` → 500 `RpcInternalError`/`rpc.internal`/`"RPC call failed"` (trio-1) | S: handler command exits ≠0 → defect mapper (§5.3). E: JS handler throws/rejects → shim `defect` outcome (§6.5) → fixed body; thrown text discarded before crossing to Rust |
| 5 | trio-1 body ∌ `private handler detail` | S: command stderr logged server-side truncated, never forwarded. E: error object never serialised into the outcome (kind tag only) |
| 6 | `broken/schema` → 500 identical body (trio-2) | S: `validate_command` exits ≠0 **before** the handler command runs → defect mapper; handler command must not run (fixture side-effect assertion, §8.3). E: Standard-Schema `validate` throws/rejects during input parse → shim `defect` outcome (§6.4 divergence note) |
| 7 | trio-2 body ∌ `private schema detail` | as #5; additionally the validate error is not used as the `invalid_input` message (that path is reserved for returned `issues`) |
| 8 | Regression: `rpc_unknown_id_error_shape` stays green unchanged | both tests use `start_server()` (no fixture): S → no `rpc_handlers` key → empty registry; E → discovery finds no plugins → empty registry. §2 step 3 first branch |
| 9 | Regression: browser methods (`official_pty.rs` attach/tunnel suite) unchanged | §2 step 2 browser-first; E registration of `experimental.browser` is shadowed/logged (§6.2); **new** assertion: `experimental.browser/nope` → `method_not_found` (fix at `:10927`, §2) |

## 4. Backend abstraction (so §2 is implemented once)

```rust
// sketch — names illustrative, behaviour normative
enum RpcLookup { UnknownId, UnknownMethod, Known(Box<dyn RpcExecutor>) }
trait RpcBackend {  // one impl per option; selected at compile time (§7 feature decision)
    async fn lookup(&self, s: &AppState, location: &str, id: &str, method: &str) -> RpcLookup;
}
// executor returns the §2.1 outcome enum (Output / DeclaredError / InvalidInput / InvalidOutput / Defect)
```

`rpc_call` owns steps 1–2 and 4 and the §2.1 mapping; backends own only
"is this id/method known here" and "run it". This keeps the lookup-order
fix and browser fix landable before either backend exists (phase 0, §9).

## 5. Option S — Rust-native command registry (no JS engine)

### 5.1 Config surface (invented — label it)

```jsonc
{ "experimental": { "rpc_handlers": [
  { "id": "broken", "methods": {
      "handler": { "command": ["/bin/sh", "/abs/dir/handler.sh"] },
      "schema":  { "validate_command": ["/bin/sh", "/abs/dir/validate.sh"],
                   "command": ["/bin/sh", "/abs/dir/handler-ok.sh"] } } } ] } }
```

Grouped by id (mirrors `Rpc.Definition {id, methods}`) rather than r16's
flat `{id, method}` list, because known-id semantics need the grouping:
id is known iff ≥1 method entry exists for it. `command` required per
method; `validate_command` optional (§5.3). No `input_schema`/`output_schema`
fields in v1 (typed schema validation is deferred — see §5.4; malformed-JSON
→ `rpc.invalid_input` already exists at the HTTP layer).

Plumbing (implementer checklist):

1. `normalize_experimental_section` (`config.rs:2191`): validate + echo
   `rpc_handlers` (entry-wise drop of malformed entries, mirroring sibling
   sections) — otherwise `GET /api/config` strips it and the §5.2 reader
   (which reads normalized documents, like `browser_stream_tunnel_enabled`
   at `routes_misc.rs:10820–10869`) never sees it.
2. Reader: fold `config_documents(location)` document entries in order;
   concatenate `info.experimental.rpc_handlers` low→high precedence;
   per `(id, method)` **last wins**; methods union per id. (Append-fold,
   not `config::load` merge-replace — stated divergence from Rust's array
   merge, chosen to mirror upstream plugin-op folding `source.ts:163`.)
   Rebuilt **per `rpc_call`** (fs reads of a handful of small files; same
   pattern as `browser_stream_tunnel_enabled`). No caching, no watcher,
   no closed state.
3. Validation at normalize time: entry object; `id` non-empty string;
   `methods` non-empty object; each method object with `command` a
   non-empty `string[]` with non-empty `argv[0]`; `validate_command` same
   shape when present. Anything else dropped silently (normalizer idiom).

### 5.2 Lookup

Id/method known per §5.1 fold. `experimental.browser` entries in config are
ignored (browser-first, §2 step 2) with a `tracing::warn`.

### 5.3 Invocation contract (per call, known method only)

1. Optional `validate_command` first: spawn argv **directly, no shell**,
   cwd = location dir, stdin = one JSON object `{"input":<payload.input>}`
   when the request carries `input`, else `{}`; close stdin. Outcome:
   exit 0 → continue; **any other outcome (≠0, spawn failure, timeout,
   oversize stdout) → defect mapper** (§2.1). This phase is the labelled
   analogue of upstream's input-schema filter code: arbitrary code running
   at parse time whose crash is a defect, distinct from typed validation
   (which S v1 does not have — §5.4). The handler command must not run when
   validation defects.
2. `command`: same spawn/stdin contract.
   - exit 0, stdout empty/whitespace → success `{}`.
   - exit 0, stdout parses as JSON value → success `{"output":v}`.
   - exit 0, stdout not JSON → 500 `rpc.invalid_output`, fixed message
     `"Invalid RPC output"` (upstream message is schema-error text; S has
     no schema, so no detail exists — fixed string is the honest analogue).
   - spawn failure / ≠0 / timeout / oversize / non-UTF-8 → defect mapper.
3. Bounds (S-only necessities; upstream has none because in-process):
   timeout **10 s** wall per phase, stdout cap **1 MiB**, stderr captured
   ≤8 KiB, logged server-side truncated, never forwarded. Env: server's
   environment **minus** `OPENCODE_RUST_PASSWORD`; no variable expansion.
4. Trust bound identical to `mcp.servers.*.command`: whoever writes this
   config section executes argv. Document at the config surface.

### 5.4 Divergences (state in code comments + docs wherever the key surfaces)

1. **Invented key.** Upstream's config schema has no such field (§1.4);
   an upstream server ignores/drops it, Rust echoes it in `GET /api/config`
   and honours it. This is a Rust-only feature, not parity.
2. **No closures or state.** Fresh process per call; upstream handlers
   close over `ctx.storage/session/…` (real registrations:
   `opencode.goal` reads plugin storage, `core/src/plugin/goal.ts:48–52`;
   browser `attach` calls `ctx.session.get`,
   `plugin-browser/src/connection.ts:266–284`). Neither is expressible.
3. **No JS plugins at all** — no local files, no npm packages, no
   `{id, effect|setup}` modules.
4. **No schema system.** No Effect/Standard codecs, no transforms
   (upstream decode/encode ≠ identity), no typed `rpc.invalid_input` from
   schema mismatch (only malformed JSON), no output validation.
   `validate_command` covers *throwing filter code* only, as a subprocess
   analogue — phase-distinct but mechanism-divergent.
5. **No declared errors, events, or client.** No `ctx.error` typed errors
   with encoded `data`, no `events.emit` → bus `rpc.{id}.{event}`
   (`core/rpc.ts:90–104`), no in-process `rpc.client(definition)` calls
   (`core/rpc.ts:144–171`), no scoped dispose/generation reload. A command
   cannot return a declared error in v1 (exit-code/stderr encodings were
   considered and rejected as further invention).
6. **Last-wins granularity.** Per-`(id,method)` (config-list analogue) vs
   upstream whole-definition per id (`core/rpc.ts:111`).
7. **Single-command schema leg conflation rejected:** mapping a lone
   command's failure to the schema test's 500 would pass the wire bytes
   while lying about phase (upstream `schema` handler is `Effect.succeed`;
   the defect is in parse). Hence `validate_command` is **required** to
   flip trio-2 under S; without it trio-2 stays ignored under S.

### 5.5 Effort (S)

~1.5–3 focused days: normalizer+reader ~0.5d (r16 §5 prototype's
`parse_defs`/`dispatch` logic was validated in `/tmp` in r16 but the
prototype dir no longer exists — reimplement from r16 §3.3 table, do not
cite it as present), spawn runner+timeout/caps ~0.5d, `rpc_call`
restructure share ~0.5d, tests §8 ~0.5d. Binary delta: ~0 (tokio process
already linked). Runtime cost: one process spawn (or two) per call.

## 6. Option E — embedded JS runtime (Promise-style plugins, local paths)

### 6.1 Host API shim surface — the whole v1 contract

Fixture plugins are upstream-**shaped** Promise plugins. The host provides
exactly this, nothing more:

| Surface | V1 behaviour | Upstream ref |
|---|---|---|
| Module default export | `{id: string, setup: Function}` accepted; `{id, effect}` → detected, logged `effect plugins unsupported in rpc slice`, skipped (no registration, other plugins unaffected) | `module.ts:97–110,201` shape check |
| `import {Plugin} from "@opencode/plugin"` (and `…/promise/plugin`) | `Plugin.define` = identity (plugin object returned as-is) | `promise/plugin.ts:74–76`, `promise/index.ts:3` |
| `import {Rpc} from "@opencode/schema/rpc"` | `Rpc.define` = identity + reserved-`rpc.`-error-name check (throw at define time) | `schema/rpc.ts:54–60` |
| any other bare specifier | load error for that plugin (log, skip) — incl. `"effect"`, `@opencode/schema/*` beyond `rpc` | — (documented gap) |
| relative imports | allowed **only** resolving inside the plugin target directory tree | containment `source.ts:174–178` analogue |
| `ctx.rpc.register(definition, handlers)` | returns `Promise<{dispose(): Promise<void>, events:{emit}}>`; appends `{definition, handlers}` to per-id stack; mirrors meta to Rust (§6.5); reserved error names → throw (setup rejects → plugin skipped+logged) | `promise/adapter.ts:121–159`, `core/rpc.ts:69–106` |
| `ctx.rpc.client(definition)` | **stub**: returns callable methods that reject with `Error("rpc.client unsupported in rpc slice")` (register-only v1; add real client only when a real plugin needs it) | `core/rpc.ts:144–171` deferred |
| `registration.events.emit(name, data)` | logs warn, resolves void (no bus publication in v1) | `core/rpc.ts:90–104` deferred |
| `registration.dispose()` | removes exactly that entry; meta mirror updated; id vanishes when stack empties | `core/rpc.ts:74–85` |
| handler ctx `{signal, error(type, message, data?)}` | `error(...)` returns the marker object (instance of shim `ReturnedRpcError`); throwing it **or** returning it both mean declared error (adapter parity) | `promise/adapter.ts:140–151` |
| `ctx.location` `{directory, workspaceID?}`, `ctx.options`, `ctx.app` `{version}` | plain data (`options` from config entry, `module.ts:180`) | — |
| all other ctx domains (`session`, `storage`, `agent`, …) | present-but-hostile fakes: any method returns a **rejected promise** `Error("plugin domain not available in rpc slice: <name>")`. Fail-loud, never silent no-op (contrast shim `deepFakePluginDomain`, `fetch.ts:587–600`, which silently voids — do not copy that) | full Context `promise/plugin.ts:28–65` deferred |
| globals | `console.*` → `tracing` (info/warn/error, plugin-id tagged); **no** `process`, `require`, `fetch`, `Bun`, fs/net imports | Bun surface deferred |

**Effect emulation scope: explicitly out.** Real Effect-style plugins need
`Effect.gen` driving, `Scope`, fibers/stream, `Schema` codecs — a mini-Effect
prelude covering only `.pipe(Effect.asVoid, Effect.orDie)` +
`Effect.die/succeed` would satisfy the trio's *shape* while diverging on
semantics (error channel, interruption, scope disposal) and still fail every
real Effect plugin (`goal.ts` uses `FiberMap`, `Stream.runForEach`, `Clock`,
… ). The fetch-shim precedent (§1.5) only "works" because a real Effect
runtime interprets the real Effects. V1 therefore accepts Promise-style only,
labels Effect-style unsupported at load, and leaves a future Effect slice as
separate work (estimate §6.8). The trio fixture is written Promise-style
(§8.2) — a labelled transcription, not upstream code.

### 6.2 Lifecycle & threading (engine-agnostic requirements)

- **One engine instance per location directory, lazily created** on the
  first non-browser `rpc_call` for that location (after §2 step 2 skip),
  loaded to settlement before that call's lookup proceeds. Rationale:
  mirrors upstream per-location `Rpc`/`Plugin` services
  (`makeLocationNode`, `core/rpc.ts:177`); makes black-box tests
  deterministic (no poll loop — contrast shim's 50×10 ms poll,
  `fetch.ts:2456–2460`); avoids startup cost when no RPC is ever called.
  Location key = §2-resolved directory string (canonicalized when the path
  exists, else as-resolved).
- **Dedicated JS thread per location; engine never leaves it.** Most
  embeddable engines are `!Sync` and several are `!Send` per context;
  rather than gamble per-engine, the spec mandates the pattern that works
  for all of them: a `std::thread` owns the engine, all JS values and
  handler functions; Rust traits handed to JS are plain `serde_json::Value`
  in/out. Cross-thread surface is only: load request (plugin list +
  options), register-metadata callback (id → method names, Rust-stored
  mirror for §2 step 3 without entering JS), call request
  `{id, method, input}`, outcome reply (§6.5). `AppState` gains
  `Arc<RpcLocations>` (`Mutex<HashMap<String, Arc<LocationHandle>>>` +
  per-location init lock so concurrent first calls join one load).
  This code must compile under the repo's `unsafe_code = "forbid"` lint
  (`Cargo.toml:57–58`) — engine crates' internal unsafe is their affair;
  our glue uses none.
- **Serialised calls per location** (one call at a time on the location's
  thread). Documented divergence from upstream fiber concurrency; the
  browser surface is unaffected (Rust-native, §2 step 2 concurrent as
  today). A long-lived handler blocks its location's other RPC calls in
  v1 — no trio handler is long-lived; revisit only with a concrete plugin.
- **No reload/watch in v1.** Registration is for process lifetime;
  config/file changes need restart. Upstream prefix-diff generations +
  watchers (`plugin.ts:104–180`, `module.ts:29–41`) are deferred whole.
  Location handles are never evicted in v1 (bounded by distinct RPC
  location dirs; document).
- **Duplicate plugin id** in one load: skip the later plugin, log warn
  (upstream dies the activation, `plugin.ts:110–113` — divergence chosen
  so one bad plugin cannot kill a location's other registrations).
- **Plugin load failure** (parse error, missing entrypoint, setup reject):
  log `error` with plugin target + message, continue with remaining
  plugins, registry reflects successes only (upstream slot-error behaviour,
  `plugin.ts:96–101,173`). A plugin that registers *some* handlers then
  rejects keeps the registrations made before the rejection? Upstream
  scope-close on failed activation removes them (`plugin.ts:91–93`) —
  v1 mirrors: dispose that plugin's registrations on setup failure.
- Shutdown: dropping `AppState`/closing senders ends JS threads; if the
  engine supports execution interrupt (§6.6), call it on location-thread
  teardown so a hung handler cannot wedge process exit. v1 has **no**
  per-call wall-clock timeout and no location-close race (upstream
  `core/rpc.ts:133–137` deferred; only shutdown interrupts).

### 6.3 Plugin discovery (local paths only; runs inside first-load, §6.2)

From `config_documents(location)` entries, in entry order:

1. **Auto-discovery:** for each `{type:"directory", path:D}` entry, scan
   `D/plugin/*` and `D/plugins/*` sorted by target path
   (`source-directory.ts:9–33`): `.js`/`.mjs` files → file targets;
   directories → dir targets; symlinks to file/dir. `.ts` children are
   **skipped with a warn** (v1 engines parse JS only; upstream Bun strips
   types — divergence).
2. **Configured:** for each `{type:"document", path, info}` entry, fold
   `info.plugins[]` in order (`source.ts:138–151`): object →
   `{add, package, options}`; string not starting `-` → add; `"-x"`
   (len>1) → remove target `x`; resolve `./`,`../` against
   `dirname(document.path)`, `file://` → path (Rust: strip prefix,
   percent-decode minimally) — all before the fold.
3. **Fold:** start with discovered adds (in scan order), apply configured
   ops in order (remove deletes matching target string — remove wins by
   position, mirroring "explicit config applied last", `source.ts:162`).
4. **Filter:** absolute **file** targets from configured ops → drop+warn
   (`source.ts:155–161` — fixture must use directory form, §8.2);
   non-absolute/bare targets (npm names, scopes, `git:`/`https:` URLs) →
   skip+warn `"npm/remote plugins unsupported in rpc slice"` — **no
   install, no network in v1** (`module.ts:125–129` deferred whole).
   `plugin.use` deny via
   `policy_match_effect(location, "plugin.use", target) == Some("deny")`
   (also match the as-written spec string when it differs — upstream
   `module.ts:70–75` double-match; approximation to `ManagedPolicy`
   noted) → skip+warn.
5. **Entrypoint per directory target** (simplified `Host.resolve`,
   `host.ts:25–65`; file targets use themselves — legacy auto-discovery
   only): (a) `package.json` `exports["."]` string if present, resolved
   inside the dir; else (b) first existing of `server.js`, `server.mjs`,
   `index.js`, `index.mjs`. None → skip ("no server entrypoint").
   Resolved entrypoint outside the target dir → drop (`source.ts:174–178`).
6. Read each entrypoint file (UTF-8; read failure → skip+log), evaluate as
   an ES module under file-URL-ish specifier = absolute path, with the
   §6.1 loader rules (bare specifiers → shim table only; relative →
   inside target dir only; else load error). Drain microtasks/jobs until
   the default export's `setup(ctx)` promise settles (engine pump,
   §6.6 criterion 3) before moving on. Registrations made during setup are
   live; duplicates per §6.2.

### 6.4 Schema handling in the shim (Promise/Portable subset)

Definitions reaching `register` may carry per-method `input`/`output`/
`errors` schemas in three forms (`schema/rpc.ts:19,49–52`). V1 supports:

- **JSON Schema** (plain object, no `~standard` key): validated by a small
  prelude validator — supported keywords: `type` (string/number/integer/
  boolean/object/array/null), `required`, `properties` (recursive), `items`,
  `enum`, `const`, `minLength`/`maxLength`, `minimum`/`maximum`.
  Unknown keywords ignored (pass). No transforms (JSON Schema has none
  upstream either — `parse` converts via draft 2020-12, `core/rpc.ts:213–224`,
  identity apart from validation).
- **Standard Schema** (`{"~standard": {version, vendor, validate}}`):
  call `validate(value)` (await if thenable):
  - returns `{value}` → parsed value; `{issues:[{message}]}` → typed
    failure, messages joined `"\n"` (upstream `core/rpc.ts:209`);
  - **throws/rejects → defect** (kill the call with the §2.1 fixed 500).
    ⚠ Deliberate divergence: upstream maps Standard-Schema throw to typed
    `rpc.invalid_input` leaking the message (`core/rpc.ts:204–211`); v1
    maps it to defect to match the trio's Effect-filter wire outcome
    (§1.2). This is the single sharpest E-vs-upstream semantic choice —
    flagged here so reviewers see it, and unit-tested (§8.4).
- **Anything else** (opaque objects a plugin built from unsupported imports,
  `undefined` schema): pass-through identity — no validation, no encode
  check. Documented: validation silently absent for such methods.

Output side mirrors upstream `encode` (`core/rpc.ts:227–229`): Effect-schema
absent in v1, so encode = same parse rules; failures → typed
`rpc.invalid_output` (§2.1). Declared-error data encoded with the same rules;
encode failure → defect (upstream dies, `core/rpc.ts:236–239`).

### 6.5 Call execution & outcome crossing the thread boundary

Prelude `call(id, method, input)` (runs on JS thread, after Rust §2 lookup
has already confirmed id+method from the mirror):

```
entry = top of stack for id; handler = entry.handlers[method]; def = entry.definition.methods[method]
parsed = await parseInput(def.input, input)        // §6.4; throw→{kind:"defect"}; issues→{kind:"invalid_input",message}
try { result = await handler(parsed, {signal, error: (t,m,d)=>new ReturnedRpcError(t,m,d)}) }
catch (e) { result = (e instanceof ReturnedRpcError) ? e : THROW }
if result instanceof ReturnedRpcError:
    if !def.errors?.hasOwn(result.type) → {kind:"defect"}
    else { data = await encodeSchema(def.errors[result.type], result.data)  // failure→defect
           → {kind:"declared_error", type, message, data?} }
else:
    encoded = await encodeSchema(def.output, result)   // failure→{kind:"invalid_output",message}
    → encoded===undefined ? {kind:"ok"} : {kind:"ok", output: encoded}
any other throw (incl. handler throw) → {kind:"defect"}   // message dropped here, optionally logged JS-side
```

The outcome is `JSON.stringify`-able plain data by construction (the shim
must also survive non-JSON handler outputs — functions/symbols/bigint:
`JSON.stringify` failure or `undefined` result both map: result `undefined`
→ `{kind:"ok"}`; stringify failure at encode → `invalid_output` analogue —
implementer detail, unit-test it). Rust maps kinds per §2.1 verbatim
(`invalid_input`/`invalid_output` messages pass through — they are
schema-generated, not handler defects; `defect` carries **no** message
across the boundary at all).

Meta mirror: prelude calls host fn `__opencode_rpc_meta(id, methodNames[])`
on every register/dispose completion (top-of-stack methods). Rust stores
`HashMap<String, HashSet<String>>` per location; §2 step 3 reads only this.

### 6.6 Engine MUST criteria (gate for `docs/r47-js-engine.md`)

The engine evaluation must demonstrate, in the `/tmp/opencode/r47-js`
scratch, each of: (1) evaluate an ES module from a file path with
bare-specifier interception for exactly the §6.1 table; (2) relative-import
resolution confined to a directory; (3) deterministic pumping of promise
jobs/microtasks until a `setup()` promise settles, with no external event
loop; (4) interrupt/terminate of a running (sync-infinite) handler from
another thread, or an execution-limit callback; (5) `serde_json::Value`
⇄ JS value conversion both ways incl. `undefined`; (6) context creation
cost + heap limits if offered. Fail any of 1–5 → E gate fails (§0).
Traits are deliberately not named in Rust here: implementer wraps the
chosen engine wholly inside the §6.2 thread; no engine types may appear in
`AppState`, route signatures, or the mirror.

### 6.7 What E-min cannot match (state in code/docs)

Effect-style plugins (incl. upstream `goal`/browser plugins — browser is
already Rust-native here) §6.1; npm/remote plugins and installs §6.3 step 4;
TypeScript sources; full `Plugin.Context` domains (handlers touching them
reject loudly per §6.1); `rpc.client` inter-plugin calls; `events.emit`
bus publication + subscriptions; hot reload/generations; declared-error
*decoding* on the client side; concurrent calls per location; Effect/Standard
schema transforms (`Schema` decode≠identity upstream); Standard-Schema
throw→`invalid_input` subcase (§6.4, deliberately inverted);
`location[directory]` header parity (§2 note).

### 6.8 Effort (E)

- Shared dispatch phase 0 (§9 step 1): 0.5–1d (shared with S accounting).
- Engine glue + location thread + channels + host fns: 2–3d (unknowns are
  §6.6 items 1/3 per engine).
- JS prelude (ctx, register/dispose/stack, Rpc/Plugin define stubs, schema
  parse/encode subset, outcome protocol): ~300–450 lines JS, 1–2d incl. tests.
- Discovery (§6.3) + policy + entrypoint resolution: 1–2d.
- Fixture/test work (§8): 1d.
**Total ≈ 5–9 focused days**, excluding engine-eval follow-ups. A future
Effect-style slice (mini-Effect runtime subset) is estimated +2–4 weeks and
still incomplete — out of scope, do not start it to chase the trio.

## 7. Sizing & coordination with the engine evaluation

Status at drafting, re-checked at finish: `docs/r47-js-engine.md` still
**absent**. `/tmp/opencode/r47-js/` contains `empty/` (built:
`target/release/r47-empty`, 292,600 bytes stripped — the delta baseline)
and `boa/` (`boa_engine = "=0.22.0"`); by finish-check the Boa scratch had
built a trio-pattern probe binary at 9,345,184 bytes stripped →
**preliminary delta ≈ +9,052,584 B (+8.6 MiB)** vs empty (default features,
probe code included, engine agent still running — treat as an upper-bound
signal, not the minimal-feature number; `rquickjs/` and `deno/` had no
builds yet). Note the Boa probe currently drives handlers via injected
globals (`__ctx.rpc.register`) rather than ESM bare-specifier interception —
whether §6.6 MUST 1 is met for Boa is the engine doc's call, not this spec's.
All other deltas below remain planning allowances to be replaced by the
engine doc's measurements, not findings.

Measurement protocol (engine doc / implementer, before merging E):
for the chosen engine crate at minimal features, in a scratch binary with
this repo's release profile (`Cargo.toml:64–69`: opt3/fat-LTO/strip):
stripped size − 292,600 B baseline; idle RSS of a hello-context process;
cold context-creation time; `cargo build --release` wall time on a clean
target. Current server baseline for comparison: `target/release/opencode-rust`
24,009,888 bytes at audit time (rebuild before quoting in the PR).

Planning allowances (UNVERIFIED except the Boa probe delta above —
reject/confirm via protocol above):
pure-Rust Boa-class engine: ~+8.6 MiB stripped at default features per the
preliminary probe (minimal-feature delta TBD), heap per location context
in the low-MiB range, long compile times; QuickJS-class (C core):
~1 MiB-class delta, small heap, short compiles, but tighter thread/promise
constraints; V8/`deno_core`-class: >10 MiB binary and tens of MiB RSS —
presumptively over budget for this repo's stated "fast low-memory" goal
(`Cargo.toml:6`) unless the engine doc proves otherwise. Proposed gate
(proposal, product/engine-doc to ratify): **E ships by default only if
stripped delta ≤ +8 MiB and idle RSS delta ≤ +32 MiB**; above that it must be
an opt-in cargo feature (default off), the trio stays `#[ignore]`d in
default builds with the ignore reason naming the feature, and phase-0 (§9)
still lands alone.

## 8. Test plan

### 8.1 Harness extension (both options)

Add `start_server_with_files(config_json: String, files: &[(&str,&str)])
-> Server` (or a closure form) generalising
`start_server_with_config_pw_v` (official_mcp.rs:111–151): create temp dir,
write each fixture file (creating parent dirs), write `opencode.json`,
spawn as today. `Server.directory` exposed for path interpolation —
**compute fixture contents after the dir is known** (S command argv needs
absolute script paths; E config needs only relative `./broken-plugin`).
Port 14217 + `SERIAL` lock unchanged; files live under the temp location
dir and die with `Server::drop` cleanup (`:61–71`, `remove_dir_all`).

### 8.2 Fixtures

**E fixture** — `broken-plugin/index.js` (Promise-style transcription of
`rpc-handler-errors.test.ts:12–26,41–50`; comments in the test must say so
and list the §6.1/§6.4 divergences):

```js
export default {
  id: "broken-rpc",
  setup: async (ctx) => {
    await ctx.rpc.register({
      id: "broken",
      methods: {
        handler: { input: { type: "string" }, output: { type: "string" } },
        schema: {
          input: { "~standard": { version: 1, vendor: "broken-test",
            validate: () => { throw new Error("private schema detail") } } },
          output: { type: "string" },
        },
      },
      events: {},
    }, {
      handler: async () => { throw new Error("private handler detail") },
      schema: async (input) => input,
    });
  },
};
```

Config: `{"plugins":["./broken-plugin"]}` — **directory form** (configured
files are dropped upstream, §6.3 step 4; a `./broken.js` config would load
nothing and fail confusingly at 400).

**S fixture** — scripts under the temp dir, config built with absolute
paths: `handler.sh` = `cat >/dev/null; echo 'private handler detail' >&2;
exit 3`; `validate.sh` = `cat >/dev/null; echo 'private schema detail' >&2;
exit 3`; `handler-ok.sh` = `cat >/dev/null; touch schema-handler-ran;
printf '"ok"'`. Config per §5.1 shape. Test asserts
`<dir>/schema-handler-ran` does **not** exist after the schema call
(§5.3 phase proof), then removes/ignores it for other legs.

### 8.3 Flip procedure (per option, in the implementing PR)

1. Trio tests: replace `start_server()` with the §8.1 fixture spawn; keep
   every `assert_*` line byte-identical; delete `#[ignore]`; rewrite the
   doc comments to cite upstream lines **and** name the option's
   divergences (S: §5.4 list; E: §6.1/§6.4 list) — the comments at
   `:1844–1856,1869–1878,1891–1908` are the text to replace, not append to.
2. Un-ignore condition = the option's gate (§0) passed **and** §8.4–8.5
   green. Under S the three tests are **renamed** (e.g.
   `rpc_command_handler_defect_…`) or carry a loud `Rust-extension, not an
   upstream port` doc line — product decision, but one of the two must
   happen; silently flipping under upstream-port names is the failure mode
   this spec exists to prevent.
3. `rpc_unknown_id_error_shape` (active) untouched.

### 8.4 New tests required with the flip

Unit (in-crate): §2.1 outcome→HTTP mapping table (all kinds);
lookup-order table (id-miss before method-miss before body parse);
S: config fold last-wins + malformed-entry drops, validate-phase
short-circuit, stdout `""`/JSON/non-JSON/exit≠0 mapping.
E: discovery fold (discovered→configured remove), configured-file drop,
entrypoint resolution order + containment, `plugin.use` deny skip,
dispose-stack semantics via meta mirror, Standard-Schema
throw→defect **and** `{issues}`→`invalid_input` (the §6.4 pair),
non-JSON output handling.

Black-box (additions in `tests/official_mcp.rs`): E-only success path —
second fixture plugin importing `{Plugin}` from `"@opencode/plugin"` and
`{Rpc}` from `"@opencode/schema/rpc"`, `Plugin.define({id, setup})`
registering `echo` (JSON-schema string in/out) → `200 {"output":"hello"}`;
and a declared-error probe — method with `errors:{oops:{type:"string"}}`
whose handler `return ctx.error("oops","nope","detail")` (data `"detail"`)
→ 400 `RpcError type:"oops" data:"detail"`. S equivalents: success command
echoing input (exit 0 JSON) → `{"output":…}`; empty-stdout command → `{}`.
Regression: §3 rows 8–9 (active unknown-id unchanged; browser suite in
`official_pty.rs` green; `experimental.browser/nope` → `method_not_found`).

### 8.5 Verification (implementing PR)

`cargo test --offline` for the touched suites (repo no-cargo rule applies
to *this* design round only, not the implementation), plus the trio run
explicitly (`-- --ignored` must show **0 ignored** for the three names after
flip), plus a manual probe against a fixture server diffing bodies against
§3. Update `docs/official-mcp-notes.md` P1 RPC row and the
`tests/official_mcp.rs` header comment (`:13–14` registry mentions).

## 9. Implementation sequence (implementer checklist)

1. **Phase 0 (either option, land first):** §2/§4 `rpc_call` restructure —
   location resolution, browser split (`method_not_found` for unknown
   browser methods), §2.1 mappers, backend trait with an **empty**
   registry impl. Trio stays ignored; defect/unknown-method legs still
   fail at their documented first assertions (400 unavailable) — expected.
2. **Gate check:** read `docs/r47-js-engine.md`; apply §0/§7 gates.
3. **Option S track** (if chosen): §5.1 normalizer+reader → §5.3 runner →
   §8.2 S fixture → §8.3 flip-with-rename. Labeled Rust-only feature.
4. **Option E track** (recommended if gate passes): engine glue behind
   §6.6 MUSTs → prelude (§6.1/§6.4/§6.5) → discovery (§6.3) → §8.2 E
   fixture → §8.3 flip as ports-with-divergence-comments.
5. Docs: this file's status line updated with the chosen track + engine
   numbers; `official-mcp-notes.md` per §8.5.

## 10. Open questions for the implementing round

- Engine doc's verdict per §6.6 MUST (esp. 1: bare-specifier interception,
  3: settle pumping) — may collapse E effort either way.
- `version` field for `ctx.app` (harness sets `OPENCODE_RUST_VERSION` on
  some spawns; `main.rs:149–167` info handler pattern) — cosmetic in v1.
- Feature-gating decision if §7 budget fails (§7 proposal).
- Header-based location (`x-opencode-directory`) parity for `/api/rpc/*`
  (§2 note) — pre-existing gap shared with the browser path; fix separately
  if touched.
- Whether S's key, if ever shipped, belongs under `experimental`
  (normalizer whitelist pain, §5.1) vs a top-level field upstream would
  strip — either is invented; `experimental` chosen here for least
  collision with upstream `Config.Info` evolution.

## 11. Post-slice implementation note: RPC events

`registration.events.emit` in `src/plugin_rpc.rs` validates declared events
and schemas, publishes to same-location `ctx.rpc.client(...).events`
subscribers (`subscribe`/`on`, bounded local JS subscriber queues, oldest
dropped on overflow, `on` unsubscribes on handler throw), and queues a
bounded host-side `PluginEvent` list (max 1024, oldest dropped with a
warning). `routes_misc::rpc_plugin_dispatch` drains the queue after every
plugin dispatch outcome (including setup-time events during first load,
unknown id/method, invalid input, defects, and join errors) and publishes
onto the host `EventBus` as ephemeral `rpc.{id}.{name}` V2 events matching
upstream `core/src/rpc.ts:90-104,188-200,286` and `core/src/bus.ts:520-541`:
top-level `{id, created, type, location: {directory}, data}`, no
`sessionID` or metadata. SSE `GET /api/event?types=rpc.{id}.{name}` and
unfiltered streams deliver these via the existing `rpc.*` public event gate
and exact-type filter. No poll thread or `main.rs` wiring is needed;
cross-location event subscriptions and durable event logs remain out of
scope.
