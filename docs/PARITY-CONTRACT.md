# Parity contract (port-to-rust skill)

End state: **A. Replacement** — standalone Rust binary; TS server deleted from
the running system at cut-over, not kept as fallback. Strategy: strangler at
route boundary, leaf-first (providers → session → tools → remaining tags).

- Unit of parity: one HTTP request → status + JSON body (+ SSE event sequence).
- Measured by: differential harness (`scripts/conformance.sh`, `tests/conformance.rs`)
  comparing Rust server vs TS v2.5.1 server over recorded inputs, with denominator.
- Not acceptable differences: status codes, JSON field names/presence/types,
  error `_tag` values, SSE event `type` values, tool names/schemas, persisted
  session/message shapes.
- Acceptable differences: pid, port, timestamps, generated IDs, log wording,
  map key order in JSON objects.
- TypeScript traps (port-from-typescript): numbers are f64 (record per-field
  i64/f64 choice: tokens/costs i64), `null` vs missing (`Option` +
  `skip_serializing_if` decided per field in types.rs), JS sort order not
  reproduced where observed, exceptions → named Rust errors at boundaries.
- Source of truth: upstream `anomalyco/opencode` @ v2.6.7, `/openapi.json`
  (174 paths / 214 ops / 628 schemas locally).
- Deliberately not ported (yet): plugin JS runtime execution, voice WebRTC,
  machine/push/space experimental surfaces — routes exist with parity shapes,
  implementations follow in later phases (recorded here, not silently).
