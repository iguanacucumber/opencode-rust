# R49 — Session-instances embedded seam in Rust

Date: 2026-12-16. Base commit `9dc7338`.

## Change

`session-instances.test.ts` (previously NOT-RUN) builds
`createEmbeddedRoutes` with core replacements plus `aiClient`(TestAI),
a fake `SessionRunnerModel`, and a custom `Instance` selector
(`LayerMap<Session.ID>` building per-session instances whose plugins add
prompt/context/generate/permission hooks, a tool, and a command). It then
mixes direct service calls (`Session.create/list/get/messages/prompt/
resume/generate/command/inbox`, `Form`, `Permission`) with HTTP checks
that per-session permission/form lists resolve to the right instance.
It now runs Rust-served in upstream-c (NOT-RUN 18→17, C runner 38→39):

- Gate (`routes.ts`): translatable when AI + SessionRunnerModel + Instance
  are all present (in addition to the SessionExecution path); exact-shape
  `sessionInstancesReplacements` predicate threads replacements through.
  The deprecated `instances` arg stays excluded.
- Shim transport: ONE compile of the `Session.node` subtree with the
  test's replacements (+ fake LocationServiceMap) — globals build once and
  instance children borrow them host-style, exactly like upstream. The
  resulting real TS `Session.Service` executes prompt/resume/generate/
  command (plugin hooks, TestLLM queue, tool execution) in-process; the
  shim reports each outcome to Rust before returning:
  - `prompt`: TS-admitted (hook-mutated) text forwarded to Rust
    `POST /prompt {resume:false}` (id aligned when present).
  - `resume`: TS messages snapshot → `execution` seam (turn recorded in
    Rust; forwarded prompt inbox item consumed).
  - `generate`/`command`: TS result/inbox delta → `generate`/`command`
    seams (turn recorded / inbox item enqueued in Rust).
  - `create`: mirrored into TS Session service after Rust create.
- Instance-scoped proxies: inside `Instance.provide`, `Form`/`Permission`
  are Rust proxies merged over the captured instance context. Form create
  POSTs to Rust tagged with the creator instance (`__instance`);
  Permission ask runs the TS ask (evaluate hook sets effect/message) then
  reports the exact stored entry to the seam. `state`/`get` resolve via
  owner-tracked `form_lookup`/`permission_lookup` seams.
- Rust: `POST /__rust_shim/session_instance_override` modes
  `permission` (exact-shape insert, dedup 409, unknown session 404),
  `execution`/`generate` (`Engine::record_instance_turn`), `command`
  (inbox enqueue), lookups. Per-instance partitioning: list/get/reply
  require `__instance` (absent ⇒ sessionID-owned) AND sessionID to match,
  mirroring upstream per-instance stores; `__instance` is stripped from
  all wire projections. `create_session` now honors explicit `body.id`.

Accepted limit (rpc-seam precedent): plugin/TestLLM execution itself runs
in the shim process (closures are not serializable); Rust owns all
HTTP-visible state and shapes.

Test: `official_events.rs::session_instance_override_seam_permission_execution_command`.

## Verification

- `scripts/upstream-c.sh session-instances`: **1 pass / 0 fail**
  (52 expects); `RUST_SHIM_DEBUG=1` confirms
  `createEmbeddedRoutes forwarded to Rust`.
- `cargo test --locked --tests`: **1799 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r49b-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **39/39**
  (`/tmp/opencode/r49b-a.log`, `r49b-b.log`, `r49b-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69).
