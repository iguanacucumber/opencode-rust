# R53 — EventFeed encode/failure + session-log failure seams

Date: 2026-12-16. Base commit `abf78dc`.

Upstream `event-feed.test.ts` / `sse-failure.test.ts` stay NOT-RUN
(permanent waiver for the upstream files: they assert in-process Effect
error instances and test-local fake apps with no server SUT in path).
This slice flips three pending ported tests in `tests/official_events.rs`
by giving Rust the missing wire triggers (env-gated seams only):

- **Encode-once**: `fanout_filtered` already encodes lazily once per
  publish (`Arc<str>` shared). Added `encode_count`/`reset_stats`
  observability + seam `POST /__rust_shim/event_feed`.
  `event_encode_once_per_publish` un-ignored: two subscribers receive
  byte-identical frames with seam count == 1.
- **Encoding failure**: one-shot arm in the filtered registry — the next
  matching public publish fails all current subscribers (streams end),
  drops the event, later subscribers recover (upstream `fail()`
  semantics). `event_encoding_failure_disconnects_then_recovers`
  un-ignored.
- **Session-log failure**: seam-armed one-shot mid-stream failure on the
  real route emits stored frames then
  `event: effect/http-api/stream/failure` with the exact Cause-JSON
  payload captured from the upstream fake app
  (`[{"_tag":"Die","defect":{"name":"Error","message":…}}]`), instead of
  `log.synced`. `session_log_failure_uses_reserved_failure_event`
  rewritten + un-ignored (armed session must exist — divergence from the
  fake app's 404-skipping construction, documented in-test).
  `session_log_failure_propagates_to_client` stays ignored: it asserts
  generated Effect-client Cause propagation (TS library behavior), not
  server behavior.

Pending ported official tests: 7→4 (voice live-xAI entitlement,
sse client propagation, Iroh fixture, workerd WebSocketPair).
Active official attrs: 399 total − 4 ignored = 395.

## Verification

- `cargo test --locked --test official_events -- event_encode_once_per_publish event_encoding_failure_disconnects_then_recovers session_log_failure_uses_reserved_failure_event session_log_streams_stored`: **4 passed**.
- `cargo test --locked --tests`: **1809 passed / 0 failed / 6 ignored**
  (`/tmp/opencode/r53a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **65/65**
  (`/tmp/opencode/r53a-a.log`, `r53a-b.log`, `r53a-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69).
