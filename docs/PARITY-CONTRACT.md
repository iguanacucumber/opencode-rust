# Parity contract

Target: a standalone Rust binary that replaces the OpenCode TypeScript server.

## What parity means

- Unit of parity: one HTTP request -> status, headers, JSON body, and (where applicable) SSE event sequence.
- Source of truth: upstream OpenCode **v2.7.0** (`docs/spec/openapi.json`: 175 paths, 216 operations).
- Required to match: status codes, JSON field names/presence/types, error `_tag` values, SSE event types and envelopes, tool names/schemas, and persisted session/message shapes.
- Acceptable differences: PIDs, ports, timestamps, generated IDs, log wording, and JSON object key order.
- Differential verification compares the Rust server against the official v2.7.0 server through the test suites in `tests/` and `cargo test --locked`.

## TypeScript translation notes

- Numbers are `f64` in TypeScript; token/cost counters use explicit Rust integer/float types.
- `null` vs. absent is encoded per field with `Option` and `skip_serializing_if` in `src/types.rs`.
- Named Rust error types map to OpenCode's tagged HTTP error shapes at route boundaries.

## Known bounded differences

- The bundled models.dev catalog is focused rather than the full upstream pipeline; provider/package normalization, variants, and cost objects are preserved.
- Realtime voice transports use the server's xAI/Go voice legs; WebRTC peer media is not implemented.
- Background compaction precompute is not ported; synchronous compaction still records subagent/background metadata.
- Protocol-only or harness-only upstream internals (shim-only service injection, worker process shims) are outside the HTTP parity contract.
