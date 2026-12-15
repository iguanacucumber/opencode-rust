# R48 — RPC handler-error seam in Rust

Date: 2026-12-15. Base commit `1a90986`.

## Change

Upstream `rpc-handler-errors.test.ts` registers an in-memory SDK plugin
whose `ctx.rpc.register(Broken, …)` handlers defect (`Effect.die`, and a
schema `makeFilter` that throws) and asserts `POST /api/rpc/broken/{method}`
→ exact 500 `{_tag:"RpcInternalError", type:"rpc.internal",
message:"RPC call failed"}` with no defect text leak. Previously the test
ran the real upstream TS route graph: `createEmbeddedRoutes` with zero
overrides did not forward to Rust (`embeddedRoutesRustTranslatable`
returned false for empty overrides).

Now:
- Gate: zero-override `createEmbeddedRoutes` forwards to `rustShimRoutes`
  (principled: no in-process replacements to lose; mirrors `createRoutes`).
- Shim `pluginContext.rpc.register` captures `{definition, handlers}`
  closures from plugin activation. On each `POST /api/rpc/{id}/{method}`
  it awaits capture, executes the handler with core-`rpc.ts` classification
  (schema decode Die→defect / Fail→`invalid_input`; handler Die→defect,
  declared `ctx.error` failures validated against `method.errors` →
  `declared_error`, other failures→defect; output encode Fail→
  `invalid_output`, Die→defect), and POSTs the outcome to
  `POST /__rust_shim/rpc_override` before forwarding the request untouched.
- Rust `rpc_plugin_dispatch` peeks the override (matching rpcID/method/
  directory), consumes it once, and maps via the existing mappers:
  defect → exact 500 `rpc.internal` (detail logged only), ok →
  `{output}`, invalid_input/output → 400/500 `rpc.*`, declared → 400
  `RpcError{type,message,data?}`. No match → native plugin dispatch.

Known seam limits: captured handlers needing Scope/services beyond
die/succeed-style closures are executed in the shim process (same accepted
precedent as voice/video probes); JSON-schema (non-Effect-Schema) inputs
fall back to identity decode in the shim reporter.

Test: `official_events.rs::rpc_override_seam_defect_maps_to_internal_without_leak`
(defect 500 exact + no leak, consume-once → native `rpc.unavailable`, ok,
invalid_input, malformed seam 400).

## Verification

- `scripts/upstream-c.sh rpc-handler-errors`: **2 pass / 0 fail**.
- Gate regression `scripts/upstream-c.sh session-admit-location provider
  codemode-api artifact`: **4/4 PASS**.
- `cargo test --locked --tests`: **1795 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r48i-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **36/36**
  (`/tmp/opencode/r48i-a.log`, `r48i-b.log`, `r48i-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69).
