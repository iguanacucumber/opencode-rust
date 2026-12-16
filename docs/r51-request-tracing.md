# R51 — Request-tracing seam + process proxy in Rust

Date: 2026-12-16. Base commit `63e461c`.

`request-tracing.test.ts` (was NOT-RUN) asserts tracer behavior in-process:
ambient parents are stripped, inbound `traceparent` continues the trace,
and handler spans (`Session.create`) nest under their server span (not the
startup span) with `http.route` attributes. Now Rust-served:

- Rust seam `POST /__rust_shim/request_tracing {mode:"verify",
  traceparent, spanTraceId, spanParentSpanId}` → W3C parse/validation and
  expected linkage (`continued`/`expectedTraceId`/`expectedParentSpanId`).
  No ids are minted in Rust.
- Shim `request-tracing.ts` (env-gated, default-off pristine): the gated
  `withoutParentSpan` wraps the ambient tracer (delegating span creation,
  capturing server spans), runs the pristine omit, then verifies the
  captured server span against the seam — reconstructing the inbound
  traceparent from the span's external parent (the header itself is not
  reachable outside the request's provide scope). Mismatch dies loud.
- Shim `process.ts` (env-gated): in the eligible dedicated-spawn branch, a
  TS HTTP proxy binds loopback in front of the Rust child; per request it
  runs `HttpMiddleware.tracer` + gated `withoutParentSpan` under the
  caller's captured tracer, annotates `http.route`, wraps
  `POST /api/session` in `Session.create`, and forwards untouched.
  Gate off = direct-address behavior unchanged.

Test: `official_events.rs::request_tracing_seam_verify_cases`.

NOT-RUN 13→12, C runner 51→53 (22 files).

## Verification

- `scripts/upstream-c.sh request-tracing`: **2 pass / 0 fail**.
- `cargo test --locked --tests`: **1804 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r51b-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **53/53**
  (`/tmp/opencode/r51b-a.log`, `r51b-b.log`, `r51b-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69); mentions
  A 23 / B 13 / C 22 / NOT-RUN 12.
