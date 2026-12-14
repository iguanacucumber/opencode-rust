# R47 embedded JS engine evaluation for the plugin RPC slice

Scope: measurement only, scratch only (`/tmp/opencode/r47-js/…`, built under
`flock /tmp/opencode/cargo-bench.lock` with `CARGO_BUILD_JOBS=2 nice -n 5`).
No dependency was added to this repo's `Cargo.toml`. Question: can an embedded
JS engine execute the upstream plugin-RPC registration pattern — JS registers a
(possibly async) handler closure plus an optional input-filter, Rust calls it
later with JSON input, a JS `throw` becomes a catchable Rust error carrying the
message — and at what MSRV/size/build cost?

Baseline: HEAD `487a8c8`, `rust-version = "1.91"` (`Cargo.toml:5`), release
profile `lto="fat" codegen-units=1 panic="unwind" strip=true`
(`Cargo.toml:64-69`), release binary 24,009,888 B (verified on disk).
All upstream refs are `/tmp/opencode/upstream/packages/...`; scratch crates
replicate that profile exactly. Toolchain on this host: default
rustc/cargo 1.100.0, rustup also has 1.91.0 installed; C compilers gcc 16.2.1
and clang 23.1.7 both present.

## 0. Verdict summary

| Question | Answer |
|---|---|
| Can any candidate run the trio pattern (register closure → Rust calls with JSON → async + host-Promise + throw-to-Rust-error)? | **Yes — both boa_engine and rquickjs pass every probe case** (§4, identical JS plugin script, Appendix A) |
| Viable-now pick for the Promise-flavour slice | **rquickjs 0.15.0**: scratch binary 1,632,232 B (delta +1,339,632 B over empty baseline, ≈ +5.6 % projected on the 24,009,888 B repo binary), MSRV 1.87 ≤ repo 1.91 (verified by `cargo check` on 1.91.0), MIT, clean build ~16–32 s. Cost is build-time-only `cc` (C compiler required to build, not at runtime) |
| Runner-up | boa_engine 0.22.0: pure Rust, all probe cases pass, but 8,276,992 B even with `default-features=false` (delta +7,984,392 B, ≈ +33.3 % projected; 9,345,184 B default features) and MSRV exactly 1.91.0 — zero headroom under the repo floor |
| deno_core / V8 | Measured, rejected on size: minimal `execute_script` binary 53,241,400 B (delta +52,948,800 B, ≈ +220 % projected), trivial startup 9.51 ms; trio probe not run — V8 scope/op glue plus this size class disqualify it for this slice regardless (§4.3) |
| Effect-flavour plugins (`@opencode/plugin/effect`) | **Not executable by engine choice alone**: handlers return Effect objects and schemas are Effect `Schema` codecs (§1.3). Needs the real `effect` runtime module hosted/injected — an XL shim (or bundling upstream's compiled effect JS + module redirection), independent of engine |

The engine is **not** the blocker for the Promise-flavour trio slice. The host
shim in §6 (register/call/error-redaction/schema handling) is the remaining
work; no engine feature beyond ES2020-ish script eval + Promises was needed
by the probe.

## 1. Upstream pattern, extracted

### 1.1 `packages/core/test/rpc-handler-errors.test.ts` (62 lines, full)

`Broken = Rpc.define({id:"broken", methods:{dies,throws,raw,undeclared,
invalidError}, events:{}})` where every method is
`{input: Schema.Undefined, output: Schema.String}` except `invalidError`,
which adds `errors:{known: Schema.Struct({count: Schema.Int})}` (:15-29).
Registration and handler shapes (:35-46):

```ts
yield* rpc.register(Broken, {
  dies: () => Effect.die(new Error("handler defect")),
  throws: () => { throw new Error("handler threw") },
  raw: () => Effect.fail(new Error("raw failure")),              // @ts-expect-error
  undeclared: (_input, context) => Effect.fail(context.error("unknown", "Unknown")),
  invalidError: (_input, context) => Effect.fail(context.error("known", "Invalid count", {count: 1.5})),
})
```

Every method's client call must recover as
`{type:"rpc.internal", message:"RPC call failed"}` with exactly one log entry
(:58-59): defects/throws/undeclared errors are **redacted** at the boundary,
detail goes to the log only. Note `throws` is a plain synchronous `throw`
inside an otherwise Effect-returning handler — host call semantics must catch
both sync throws and async failures.

### 1.2 `packages/server/test/rpc-handler-errors.test.ts` (76 lines, full)

Same redaction contract over HTTP (status 500, body
`{_tag:"RpcInternalError", type:"rpc.internal", message:"RPC call failed"}`),
with the plugin registered through the public Effect plugin API (:41-52):

```ts
yield* sdk.register(define({
  id: "broken-rpc",
  effect: (ctx) => ctx.rpc.register(Broken, {
    handler: () => Effect.die(new Error("private handler detail")),
    schema: Effect.succeed,
  }).pipe(Effect.asVoid, Effect.orDie),
}))
```

The **input-schema filter shape** is here (:16-23): the filter is not a
separate registration argument, it is inside the input schema —
`Schema.String.check(Schema.makeFilter(() => { throw new Error("private schema detail") }))`.
It throws during host-side decode, before the handler runs, and is still
redacted to `rpc.internal`. So "optional input filter fn" in-engine only maps
to upstream's *portable* schema forms (§1.5); an Effect `makeFilter` cannot be
executed without the Effect Schema runtime.

### 1.3 `Plugin.Context` rpc surface — two APIs, not one

Effect flavour (`packages/plugin/src/effect/rpc.ts:11-29`,
`effect/plugin.ts:56,67-74`):

```ts
export type RpcHandlers<D extends Rpc.Definition> = {
  readonly [Name in keyof D["methods"]]: (
    input: Rpc.Output<D["methods"][Name]["input"]>,
    context: RpcCallContext<D["methods"][Name]>,   // { error: Rpc.ErrorFactory<M> }
  ) => Effect.Effect<HandlerOutput<…>, HandlerError<…>>
}
export interface RpcDomain extends RpcApi<…> {
  readonly register: <const D extends Rpc.Definition>(
    definition: D, handlers: RpcHandlers<NoInfer<D>>,
  ) => Effect.Effect<RpcRegistration<D>, unknown, Scope.Scope>
}
export interface Plugin<R = Scope.Scope> {
  readonly id: string
  readonly effect: (context: Context) => Effect.Effect<void, never, R>
}
```

Host wiring: `packages/core/src/plugin/host.ts:161`
(`rpc: Object.assign(rpc.client, { register: rpc.register })` on the
`Plugin.Context` built at :157-161,:704-726); the registry itself is
`packages/core/src/rpc.ts` (`register` at :69-106 stores `{definition,
handlers}` per `definition.id`; `call` at :108-142).

Promise flavour (`packages/plugin/src/promise/rpc.ts:12-31`,
`promise/plugin.ts:56,69-76`): same `register(definition, handlers)` shape but
`handlers[m]: (input, {signal: AbortSignal, error}) => Promise<…>` and
`register(…) => Promise<RpcRegistration<D>>`; plugin entry is
`{id, setup: (ctx) => Promise<Cleanup|void> | Cleanup | void}`.
The adapter (`packages/plugin/src/promise/adapter.ts:79-164`, `rpcFromEffect`)
is the upstream-proven translation: it wraps each plain async handler in
`Effect.tryPromise({try: (signal) => handler(input, {signal, error:
(t,m,d)=>new ReturnedRpcError(t,m,d)}), catch: hostRpcError})` (:130-152) and
converts the host's Effect registration back to a Promise (:121-159).
`setup` is invoked via `Effect.promise(() => plugin.setup(context2))` (:752).

So the trio test files exercise the **Effect** flavour directly; the
**Promise flavour is plain JS** (async closures, `throw`, `Promise.reject`)
given a host that provides `ctx.rpc.register`. That is the flavour an
embedded engine can execute with a thin shim (§6).

### 1.4 Minimal real plugin files in upstream fixtures

No standalone `.ts` plugin fixtures exist as files; the minimal real shapes
live as template strings in tests:

- Promise flavour, helper-defined RPC (`packages/core/test/plugin/
  supervisor-reload.test.ts:133-146`), loaded from a real directory + reload:

```ts
import { Schema } from "effect"
export default {
  id: "greeter",
  async setup(ctx) {
    await ctx.rpc.register({ id: "greeter", methods: {
      status: { input: Schema.Unknown, output: Schema.Number },
    }, events: {} }, {
      status: async () => 1,
    })
    await ctx.command.transform(editor => editor.add({ name: "greet-v1", execute: async () => {} }))
  }
}
```

Note: even here the definition's schemas are Effect `Schema` objects imported
from `"effect"` — upstream's loader redirects that import to the host's
runtime instance (`packages/core/src/plugin/module.ts:105-106,196-201`
accepts `{id, effect}` or `{id, setup}` and routes `setup` plugins through
`PluginPromise.fromPromise`). An embedded-engine host must either supply an
`effect` module or restrict definitions to portable schemas (§1.5, §6).

- Effect flavour (`packages/core/test/plugin/module.test.ts:183-230`):
  `export default Plugin.define({id:"host-effect-fixture", effect: (ctx) =>
  Effect.gen(function* () { … yield* ctx.rpc.register(Contract, {check:
  ({count, tag}) => Effect.log(…).pipe(Effect.as({value: …}))}).pipe(Effect.orDie) })})`
  with `Contract` using `Schema.Struct({count: Schema.Int.pipe(Schema.
  withDecodingDefault(Effect.succeed(5))), tag: Schema.Trim.check(
  Schema.isPattern(/^v[0-9]+$/))})` (:187-190) — decode-defaults and trim/
  pattern checks all live in Effect Schema decode.

- Documented Promise example (`packages/plugin/src/README.md:17-27`):
  `export default Plugin.define({id:"example", setup: async (ctx) => { await
  ctx.provider.transform(…) }})`.

### 1.5 Schema plumbing on the host side (what Rust must reimplement)

`Rpc.define` (`packages/schema/src/rpc.ts:13-17,43-60`): a definition is
`{id, methods: Name → {input, output, errors?}, events}`; `define()` only
validates that error names don't start with `rpc.`. `Tool.ValueSchema`
(`packages/schema/src/tool.ts:97`) =
`Schema.Codec | StandardSchemaV1 | JsonSchema`. Host call path
(`packages/core/src/rpc.ts:108-142,202-267`): `parse(method.input, input)`
(Effect decode, or StandardSchema `~standard.validate(v)` possibly-Promise,
or JSON-Schema→codec) → handler under `Effect.catch`/`catchDefect` →
`encodeError` (only `DeclaredError` from `context.error(...)` with a declared
name survives; everything else dies as defect) → `encode(method.output, …)`.
Failure mapping (:250-258): invalid input/output keep the decode message
type-tagged (`rpc.invalid_input` etc.); defects become
`{type:"rpc.internal", message:"RPC call failed"}`.

Engine consequence: JSON-Schema defs → validate in Rust (no JS needed).
StandardSchema defs → the `validate` fn is plain JS the engine *can* call
(sync or Promise — our probe's filter is exactly this shape). Effect Schema
defs → inexecutable without the effect runtime.

## 2. Probe design (identical JS, per-engine Rust glue)

Scratch crates (`/tmp/opencode/r47-js/{empty,boa,boa-min,rquickjs,deno}`),
each `[profile.release] opt-level=3 lto="fat" codegen-units=1
panic="unwind" strip=true`. The shared JS plugin script (Appendix A) mirrors
the Promise flavour + trio cases: it captures `ctx.rpc.register(def,
handlers)` into globals, defines a class with an async method, registers
handlers `echo` (awaits a Rust host callback), `throws` (sync `throw`),
`diesAsync` (async throw), `rawFail` (`Promise.reject`), a plain-JS filter fn
(`__filter`, StandardSchema-shaped: trim + `/^v[0-9]+$/` or throw
`"private schema detail"`, cf. §1.2/§1.4), and a `__features` probe object.

Rust glue per engine: create context → register `__hostEcho` native callback
**returning a real JS Promise** resolving with its argument → eval plugin
script → call filter/handlers with JSON input (converted to a JS value
engine-side) → for Promise results pump the job queue to settlement → convert
result to `serde_json::Value`, or extract `Error.message` from the thrown/
rejected value into a Rust `Err(String)`. A `trivial` mode (context + `1+1`)
measures startup. Scope exclusions, stated plainly: ESM `import`/`export`
resolution, TS transpilation, and the `effect` module are **not** exercised
(the probe evaluates the transpiled plugin body with host-injected globals,
exactly the shape the upstream Promise adapter presents to plugin code);
§6 prices that remaining host work.

## 3. Candidates (index data, crates.io API + vendored `Cargo.toml`)

| Crate | Latest | MSRV (declared) | License | Default features | Build-time deps of note |
|---|---|---|---|---|---|
| boa_engine | 0.22.0 | **1.91.0** | Unlicense OR MIT | `float16, xsum, temporal` | none (pure Rust) |
| rquickjs | 0.15.0 (QuickJS-NG 0.18.0 vendored, `QJS_VERSION_*` in `quickjs.h`) | 1.87 | MIT | `std` only | `cc` (rquickjs-sys build-dependency) — C compiler required at build time only |
| deno_core | 0.414.0 (v8 158.1.0) | not declared (workspace-inherited; crates.io reports `rust_version: null`; 1.91.0 `cargo check` passes empirically) | MIT (deno_core and v8) | `v8, v8_use_custom_libcxx, reactor-tokio` | downloads prebuilt V8 in build script; 195 packages in scratch lockfile vs 136 (boa-min) / 23 (rquickjs) |

## 4. Measured results

### 4.1 Size, build time, startup (release, repo profile, `CARGO_BUILD_JOBS=2`)

| Binary | Size (B) | Δ vs empty (292,600 B) | Projected repo binary* | Clean build (wall, flock) | Startup `trivial` median† | Startup full `probe` median† |
|---|---|---|---|---|---|---|
| empty baseline | 292,600 | — | 24,009,888 | ~2 s | 0.18–0.30 ms | — |
| boa_engine 0.22.0 (default features) | 9,345,184 | +9,052,584 | 33,062,472 (+37.7 %) | 120.7 s (cargo 120 s) | 0.59 ms | 1.32 ms |
| boa_engine 0.22.0 (`default-features=false`) | 8,276,992 | +7,984,392 | 31,994,280 (+33.3 %) | 113.2 s wall (cargo 113 s) | 0.71 ms | 1.17 ms |
| rquickjs 0.15.0 | 1,632,232 | +1,339,632 | 25,349,520 (+5.6 %) | 31.7 s wall (cargo internal 15.6 s) | 0.38 ms | 0.58 ms |
| deno_core 0.414.0 | 53,241,400 | +52,948,800 | 76,958,688 (+220.5 %) | cargo-reported 62 s (first build after `cargo fetch`; V8 prebuilt lib downloaded by v8 build script) | 9.51 ms | n/a (no trio probe, §4.3) |

\* Scratch-delta projection (`repo + (scratch − empty)`), not an in-tree
measurement — adding deps to the repo was out of scope. Shared deps
(serde/serde_json already in-tree) mean the true in-tree delta will differ
somewhat; boa pulls no serde_json conversion feature beyond what the repo
already has (`JsValue::from_json/to_json` are built into boa_engine 0.22).
† Process-per-run wall time, n=30, Python `perf_counter` around exec
(median; trivial = context creation + `1+1` eval + exit). MSRV check: both
boa and rquickjs pass `rustup run 1.91.0 cargo check --release` in scratch
(separate `CARGO_TARGET_DIR`), in addition to building on the default
1.100.0 toolchain.

### 4.2 Probe pass matrix (identical JS for boa and rquickjs)

```
PASS plugin-eval registered broken handlers
PASS filter-ok => {"count":5,"tag":"v9"}
PASS filter-throw => Rust Err: private schema detail
PASS async-echo-host-promise => {"klass":"K","value":"v9#5"}
PASS sync-throw => Rust Err: handler threw
PASS async-throw => Rust Err: async defect
PASS promise-reject => Rust Err: raw failure
FEATURES {"json":true,"textEncoder":"undefined","textDecoder":"undefined",
  "abortSignal":"undefined","promise":"function","classOk":true,
  "bigintProbe":"9007199254740993","numberAbove2pow53":"9007199254740992",
  "mapSet":true,"regexpLookahead":true}
RESULT all-pass
```

boa-min (`default-features=false`, drops temporal/float16/xsum) produces
identical probe output at 8,276,992 B — feature trimming saves ~1.07 MB but
boa remains ~5.1× the rquickjs binary. Both engines below produce
byte-identical probe output (exit 0). Reading:

- **Registration pattern**: JS-side `ctx.rpc.register(def, handlers)` capturing
  closures into a registry, Rust fetching and calling them later with JSON —
  works on both. Handler second argument `{error(type,message,data)}` (the
  Promise adapter's `ReturnedRpcError` factory shape, adapter.ts:140-142) is
  supplied by the host as a plain JS object.
- **Async + host Promise**: `await __hostEcho(input)` where `__hostEcho` is a
  Rust native returning a genuine JS Promise works: boa via
  `JsPromise::new(resolvers.resolve)` + `Context::run_jobs()` /
  `PromiseState` settlement polling; rquickjs via `Promise::new(ctx)` +
  `resolve.call(...)` and `Promise::finish()` job pumping. (rquickjs needed
  the host callback as a named `fn(Value<'js>) -> Result<Promise<'js>>` to
  satisfy its lifetime invariance — a closure capturing the ambient lifetime
  fails to compile; boa needed `NativeFunction::from_fn_ptr`.)
- **Throw → Rust error with message**: sync throw surfaces as the engine's
  error type; async throw / `Promise.reject` surface as rejected-promise
  state. Both engines let Rust extract `Error.message` into a plain
  `Err(String)` — catchable, no panic, no JS wrapper shim required.
- **Input filter**: plain-JS filter fn called from Rust with JSON input,
  throwing `Error("private schema detail")` → Rust `Err` with that message
  (host then redacts per §1.1/§1.2 — redaction is host policy, §6).
- **Features**: classes, async/await, Promises, JSON, Map/Set, BigInt,
  regexp lookahead all present on both. Numbers are f64 (2^53+1 →
  …992) on both — expected JS semantics, noted for parity work.
  **Absent on both**: `TextEncoder`/`TextDecoder`, `AbortSignal` —
  both need small host shims (§6), neither is an engine blocker.

### 4.3 deno_core 0.414.0 (v8 158.1.0) — measured, rejected on size

A minimal scratch binary (`JsRuntime::new(RuntimeOptions::default())` +
`execute_script("<anon>", "1+1")`) built **successfully and quickly**
(cargo-reported 62 s at `CARGO_BUILD_JOBS=2` after a separate `cargo fetch`;
the v8 crate downloads a prebuilt V8 static library in its build script —
no local V8 compile). It executes a trivial script correctly
(`deno_core execute_script ok mode=trivial`, exit 0) and passes
`rustup run 1.91.0 cargo check --release` (33 s) despite declaring no
MSRV in crates.io metadata. But:

- **53,241,400 B** stripped release binary; delta **+52,948,800 B**
  (+50.5 MiB) over empty → projected repo binary 76,958,688 B (**+220.5 %**).
  This is a *minimal* runtime with no ops/extensions of our own; a real
  host (ops for registration, module loader, timers) only grows it.
- Trivial-mode startup median **9.51 ms** (n=30; min 8.96, p90 10.08) —
  ~25× rquickjs trivial, ~13× boa-min trivial, before any plugin code runs.
- 195 packages in the scratch lockfile (boa-min 136, boa default 150,
  rquickjs 23); default features include `v8_use_custom_libcxx` and
  `reactor-tokio`.
- The trio probe was **not** implemented: deno_core's host API is
  scope/op-based (`v8::PinScope`, `deno_core::op2` functions, async
  `JsRuntime::call` futures requiring separate event-loop polling per the
  vendored docs) — materially more glue than either other candidate, for a
  binary that is already disqualified on size for this slice. V8 would be
  the right answer only if full web-platform APIs (fetch, timers, workers,
  TS transpilation via deno_ast) were in scope; they are not here (§6.4
  prices those as host work for any engine).

## 5. Per-engine notes

**boa_engine 0.22.0** — Pure Rust (no C toolchain in CI/build), Unlicense OR
MIT. `JsValue::from_json(&serde_json::Value, ctx)` / `to_json(ctx)` give
first-class JSON conversion (note: integers outside i32 range convert via
f64 — fine for JSON numbers, but i64-exact values >2^31 become f64).
`JsPromise::{new,new_pending,from_object,state}`, `Context::run_jobs`.
MSRV declared **1.91.0 = repo floor exactly**: verified building on 1.91.0,
but any future boa bump requiring >1.91 forces a repo MSRV bump. Default
features drag in `temporal` (+float16/xsum); see §4.1 for the
`default-features=false` measurement. No `TextEncoder`/`AbortSignal` globals.

**rquickjs 0.15.0** — QuickJS-NG 0.18.0 C sources compiled via `cc`
(rquickjs-sys build-dependency `cc = "1"`; gcc 16.2.1 present on this host,
clang 23.1.7 also works presumably — only gcc path measured). MIT throughout.
No serde_json::Value conversion helpers in 0.15 core: the probe crosses the
boundary as JSON text (`JSON.parse(<literal>)` in, `JSON.stringify(result)`
out via a scratch global) — production code would either use the same
JSON-text boundary (simplest, matches "Rust calls it later with JSON input")
or hand-roll recursive Object/Array conversion. `Promise::finish()` drives
the job queue synchronously — ideal for a host that calls a handler and
blocks for its result. Lifetime friction is real (invariant `'js`: named-fn
host callbacks, explicit `Ctx<'js>` threading) but every friction point in
the probe was resolved in-compile without unsafe code in our glue.
C-compiler-at-build-time is the main adoption cost: CI/Docker images for this
repo already build `rusqlite/bundled` (C), so a C toolchain is already in the
build picture — but that must be confirmed for every release pipeline.

**deno_core 0.414.0 / v8 158.1.0** — Measured §4.3: builds fast (prebuilt V8
download), runs a trivial script, passes a 1.91.0 `cargo check`, but the
53,241,400 B minimal binary (+52,948,800 B delta, +220.5 % projected) and
9.51 ms trivial startup put it in a different size class entirely. MIT
(deno_core and v8 crates). No declared MSRV in crates.io metadata
(workspace-inherited; 1.91.0 check passes empirically, but nothing pins it).

## 6. Host-API shim the trio slice needs (engine-independent)

Target the **Promise flavour** (§1.3). The Rust host provides, per activated
plugin context:

1. `ctx.rpc.register(definition, handlers) -> Promise<Registration>`:
   JS-visible function (native or JS-injected) storing
   `{id: definition.id, handlers}` in a Rust-side registry; returns
   `{dispose(): Promise<void>, events:{emit(...): Promise<void>}}`.
   `definition` arrives as a plain JS object
   `{id, methods:{name:{input,output,errors?}}, events}` — the host extracts
   `id`/method names and retains the method schema objects for step 3.
2. Call dispatch (Rust): look up last registration for `id` + method
   (upstream `rpc.ts:111` `.at(-1)` semantics), then:
   a. **Input decode**: JSON-Schema defs → validate/convert in Rust;
      StandardSchema defs → call `def.input["~standard"].validate(input)`
      in-engine (sync value or Promise — pump jobs), map `{issues}` →
      `rpc.invalid_input`; Effect Schema defs → reject at registration
      (`unsupported schema kind`) unless an effect runtime is embedded.
      Optional plain-JS filter fns (probe shape) slot into this step.
   b. **Invoke**: `handler(decodedInput, {signal, error})` where `error` is
      the §2 factory returning a tagged plain object, and `signal` is a
      host AbortSignal shim (step 5). Sync (non-Promise) returns accepted.
   c. **Settle**: pump jobs until fulfilled/rejected (bounded); extract
      result `.message` on throw/reject into a Rust error value; log the
      detail (upstream logs exactly once per failed call, test :59).
   d. **Encode/redact**: declared-error objects (returned or thrown with a
      declared `type`) pass through output/error encode; **everything else
      → `{type:"rpc.internal", message:"RPC call failed"}`** to the caller —
      this redaction is what both trio tests assert, and it is host policy
      the engine cannot provide. Output encode = JSON Schema validation in
      Rust (or StandardSchema validate in-engine, result used as-is).
3. `events.emit(name, data)`: bus publish — out of trio scope; a no-op
   promise stub satisfies registration-shaped plugins, real wiring is
   follow-up work.
4. Plugin loading (the XL part, engine-independent): transpile `.ts`→JS,
   resolve ESM imports (relative helpers, bare specifiers), inject/stub
   `@opencode/plugin` (`define` = identity) and decide the `effect` module
   story (supply a minimal subset? upstream redirects to host effect —
   for the trio slice, refuse Effect-flavour plugins at load with a clear
   error rather than half-emulating Effect). Both engines expose module
   loader hooks (boa `SimpleModuleLoader`/`DynModuleLoader`; rquickjs
   `loader` feature, not in default features and not enabled in this probe)
   — enabling + wiring them is unmeasured host work, identical in kind for
   either engine.
5. Web-API polyfill globals (both engines lack them): `TextEncoder`/
   `TextDecoder` (pure-JS UTF-8 implementations suffice for plugin code, or
   thin Rust natives) and a minimal `AbortSignal`/`AbortController`
   (`aborted` flag + `addEventListener("abort")` no-op-ish shim; real
   cancellation semantics = follow-up).

Explicitly **not** in the shim: `Effect.fn`/`Effect.gen`/`Effect.die`/
`Effect.fail` emulation. The trio *test* handlers are Effect values
(§1.1), but the upstream Promise adapter proves the same handlers exist as
plain async functions in the Promise flavour; emulating Effect's fiber/
scope semantics host-side would be a second runtime, not a shim.

## 7. Verdict

- **Viable-now (Promise-flavour trio slice): rquickjs 0.15.0** — all probe
  cases pass; scratch cost +1,339,632 B over empty (≈ +5.6 % projected on
  the repo binary), MSRV 1.87 with 1.91.0-check verified, MIT, small lockfile
  (23 packages), fastest startup of the measured engines. Adoption
  preconditions: a C compiler in every build environment (build-time only;
  host already needs one for bundled rusqlite) and acceptance of the §6
  JSON-text boundary + lifetime-threading glue style.
- **Viable alternative: boa_engine 0.22.0** if pure-Rust/no-C is a hard
  requirement — all probe cases pass, best JSON interop API, but +7,984,392 B
  even with `default-features=false` (+9,052,584 B default features) and
  MSRV pinned exactly at the repo floor (1.91.0), so the next boa bump may
  force an MSRV bump.
- **deno_core/V8: infeasible-within-size for this slice** — measured minimal
  binary 53,241,400 B (+52,948,800 B delta, +220.5 % projected growth),
  9.51 ms trivial startup, trio probe not implemented (§4.3). Revisit only
  if the slice grows to need full V8 web-platform surface.
- **Effect-flavour plugin execution: infeasible-within-scope for any
  candidate** without embedding/hosting the real `effect` runtime (XL);
  refuse at load (§6.4) rather than shim `Effect.fn/gen` host-side.

## Appendix A: shared probe JS (verbatim from both scratch crates)

```js
globalThis.__handlers = {};
globalThis.__filter = null;
globalThis.__callCtx = { error: (type, message, data) => ({ type, message, data }) };
globalThis.__ctx = {
  rpc: {
    register(def, handlers) {
      globalThis.__handlers[def.id] = handlers;
      return { dispose() {}, events: { emit: async () => {} } };
    }
  }
};
class Echo {
  constructor(v) { this.v = v; }
  async run(input) {
    const echoed = await __hostEcho(input);
    return { value: `${input.tag.trim()}#${echoed.count}`, klass: this.v };
  }
}
const inst = new Echo("K");
globalThis.__ctx.rpc.register(
  { id: "broken", methods: { echo: {}, throws: {}, diesAsync: {}, rawFail: {} }, events: {} },
  {
    echo: (input, _c) => inst.run(input),
    throws: (input, _c) => { throw new Error("handler threw"); },
    diesAsync: async (input, _c) => { throw new Error("async defect"); },
    rawFail: (input, _c) => Promise.reject(new Error("raw failure")),
  });
globalThis.__filter = (v) => {
  const tag = typeof v.tag === "string" ? v.tag.trim() : "";
  if (!/^v[0-9]+$/.test(tag)) throw new Error("private schema detail");
  return { tag, count: v.count };
};
globalThis.__features = {
  json: JSON.parse('{"a":1}').a === 1 && JSON.stringify({ b: 2 }) === '{"b":2}',
  textEncoder: typeof TextEncoder,
  textDecoder: typeof TextDecoder,
  abortSignal: typeof AbortSignal,
  promise: typeof Promise,
  classOk: inst.v === "K",
  bigintProbe: (9007199254740993n).toString(),
  numberAbove2pow53: (9007199254740993).toString(),
  mapSet: (() => { const m = new Map(); m.set("k", 1); return m.get("k") === 1; })(),
  regexpLookahead: /v(?=9)/.test("v9"),
};
```

Host callback (both engines): Rust native `__hostEcho(v) -> Promise`
resolving with `v`. Boa glue: `JsPromise::new` + `run_jobs` + `PromiseState`;
rquickjs glue: named `fn host_echo<'js>(Value<'js>) -> Result<Promise<'js>>`
via `Promise::new`/`resolve.call`, settlement via `Promise::finish`.
Full sources: `/tmp/opencode/r47-js/boa/src/main.rs`,
`/tmp/opencode/r47-js/rquickjs/src/main.rs`.

## Appendix B: reproduction

```bash
# per-engine scratch crate under /tmp/opencode/r47-js/{empty,boa,boa-min,rquickjs,deno}
flock /tmp/opencode/cargo-bench.lock bash -c 'CARGO_BUILD_JOBS=2 nice -n 5 cargo build --release'
stat -c %s target/release/r47-<engine>
./target/release/r47-<engine> probe    # trio probe; trivial = startup mode
rustup run 1.91.0 cargo check --release  # MSRV verification (separate CARGO_TARGET_DIR)
```

Sizes are for x86_64-unknown-linux-gnu, this host, at measurement time.
