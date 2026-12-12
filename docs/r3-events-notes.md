# R3 events notes: `GET /api/event` filter, stream ID, lag handling

Round 3 subagent 7/12. Ownership: `src/events.rs` only (+ this doc).
`src/main.rs` wiring below is a spec for the main agent — not applied.

Sources read (upstream `/tmp/opencode/upstream`, v2.5.1 shim checkout):

- `packages/server/test/event-feed.test.ts` (class C: `EventFeed.make`
  with stub `Bus`; no HTTP) — HTTP-relevant slices below.
- `packages/server/test/sse-failure.test.ts` (class C: own Effect
  `HttpApi` app; session-log stream, not `/api/event`).
- `packages/server/src/handlers/event.ts` (43 lines, the real route),
  `packages/server/src/event-feed.ts` (`EventFeed.make`, `frame`,
  `SubscriberCapacity`), `packages/protocol/src/groups/event.ts`
  (query schema). OpenAPI snapshot: `docs/spec/openapi.json`
  `/api/event` (`event.subscribe`).

## Upstream API facts

### Query filter: `?types=` (plural), repeated params

- Param name is **`types`**, not `type`. Schema
  (`protocol/src/groups/event.ts:46-61`):
  `types?: ArrayEnsure<Union<Literals(102 ServerDefinitions types),
  rpcEvent type>>`, description: "Only send events of these types,
  plus the initial server.connected event. When omitted, all events
  are sent."
- Wire forms: `?types=session.created` (one) and
  `?types=a&types=b` (repeated; `ArrayEnsure` wraps a single value).
- `event.subscribe` enum (OpenAPI) = 102 literal types +
  `^rpc\.[\s\S]*?$` pattern alternative. Values outside the set fail
  Effect schema decode (400) upstream.
- `EventFeed.subscribe(types)` (`event-feed.ts:103`): empty/omitted
  filter = unfiltered (`types?.length ? new Set(types) : undefined`);
  a filtered subscriber receives only events whose `type` is in the
  set (`event-feed.ts:76`). Test: `event-feed.test.ts:72-95`
  (filtered gets only `credential.switched`; unfiltered gets both).
- `server.connected` is **not** in the query enum, so it cannot be
  requested via `?types=`, but it is always sent: the handler prepends
  it via `Stream.make(frame({...server.connected...})).pipe(
  Stream.concat(subscription.events))` (`handlers/event.ts:18-24`),
  ahead of any filtering. Shared client mirrors this:
  `packages/client/src/shared-events.ts:83` always passes
  `server.connected`.
- Upstream also frames every event `data: {json}\n\n`
  (`EventFeed.frame`, test :42-45) and merges a `: heartbeat` comment
  every 15 s (`handlers/event.ts:28`, `haltStrategy: "left"`).

### Stream ID: `data.stream` is a per-connection `crypto.randomUUID()`

- `const id = crypto.randomUUID()` (`event-feed.ts:109`), returned as
  `subscription.id`, framed as `data.stream` on the seed
  (`handlers/event.ts:22`). OpenAPI `V2Event.server.connected.data.
  stream`: "This stream's random ID, which addresses it, e.g. in
  experimental.space.subscribe."
- Format: lowercase hyphenated UUIDv4 (`8-4-4-4-12`, version nibble
  `4`, variant `[89ab]`), e.g. `3f8a1c2e-....-4...-a...-............`.
- Each `subscribe()` gets a fresh ID (test `it.live` :203-216:
  `first.id !== second.id`, extensions receive them in order).

### Lag / overflow: fail only the slow subscriber

- Default capacity `SubscriberCapacity = 4_096` (`event-feed.ts:8`).
- Queue full on offer → that subscriber alone is deleted and failed
  with `SubscriberOverflowError{capacity}` (`event-feed.ts:66-70`);
  other subscribers keep receiving (test :97-139, `capacity: 1`:
  slow consumer's stream exits with `SubscriberOverflowError`, fast
  consumer still receives all 3 events).
- Encoding failure → **all current** subscribers fail with
  `EncodingError`, later subscribers work again (test :176-200).
  Extension-sent events that fail to encode are dropped, never fail
  the stream (test :217-228).
- Non-public (internal/ephemeral) events are dropped before any
  queue accounting (`isOpenCodeEvent` gate, `event-feed.ts:73`;
  test :162-174). Rust's `EventBus` publishes only public V2
  envelopes, so no equivalent gate exists yet.
- Contract is volatile: "a slow consumer overflows and fails the
  stream, and events during disconnection are missed" (OpenAPI
  `event.subscribe` description).

### sse-failure slice (not `/api/event`)

- `sse-failure.test.ts` builds its own `HttpApi` layer for
  `session.log` (`GET /api/experimental/session/ses_test/log`): a
  mid-stream `Stream.die` is encoded by Effect's `StreamSse`
  machinery as the reserved `event: effect/http-api/stream/failure`
  frame, and the generated client fails with the server defect.
- Rust has no session-log route and no generated client; nothing in
  `event_stream` should emit `effect/http-api/stream/failure`.
  Leave the two ignored tests (`tests/official_events.rs:623,640`)
  pending until a session-log route exists.

## Implemented in `src/events.rs` (this round)

- `pub fn parse_event_types(query: &[(String, String)]) -> Option<Vec<String>>`
  — pure parser for the pairs `main` already produces
  (`parse_raw_query`/`query_vals`). Collects `types` (plural only;
  `type=` ignored), repeated params in order, comma-split per value,
  trim + drop empties + dedupe-first-seen, **case preserved** (event
  literals are case-sensitive; unlike `normalize_model_types`).
  `None` = unfiltered (absent or all-empty), matching upstream
  omitted/empty semantics. No literal validation: `rpc.*` and unknown
  values pass through (upstream 400s them at schema layer; optional
  main-side follow-up, see spec step 5).
- `pub fn stream_id() -> String` — fresh lowercase UUIDv4 per call
  (upstream `crypto.randomUUID()` format). Entropy: `/dev/urandom`
  16 bytes when readable; splitmix64(time, pid, counter) fallback.
  Version/variant nibble forced. No new crate dependency.
- `pub const SUBSCRIBER_CAPACITY: usize = 4096` (upstream
  `SubscriberCapacity`) and `EventBus::new` now uses it instead of
  `1024`, so the broadcast `Lagged` bound matches upstream capacity.
- Unit tests in `events.rs`: parse absent/empty/singular-`type`,
  single/repeated/comma/mixed, trim/dedupe/case, `rpc.*`+unknown
  pass-through; `stream_id` format (len/hyphens/version/variant/
  lowercase hex) and 100-call uniqueness; `connected_envelope`
  carries a generated ID; capacity constant.

## Main wiring spec (`src/main.rs`, for main agent — do not apply here)

Current `event_stream` (`main.rs:343-357`): no query param, seed ID
hardcoded `"default"`, no filter, `Lagged(_) =>` emits bare `{}`
data frame and continues. Change to:

1. **Parse filter.** Add `axum::extract::RawQuery(raw)` extractor;
   reuse existing plumbing:
   `let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));`
   `let filter: Option<std::collections::HashSet<String>> =
   events::parse_event_types(&pairs).map(|ts| ts.into_iter().collect());`
2. **Per-connection stream ID.** Replace
   `s.bus.connected_envelope("default")` with
   `s.bus.connected_envelope(&events::stream_id())`. Seed frame is
   sent unfiltered (always first item) — do not drop it for filtered
   subscribers.
3. **Apply filter inside the recv loop.** `stream::unfold` must loop
   internally to skip non-matching events without emitting frames:
   on `Ok(v)`, if `filter` is `Some(set)` and
   `v["type"].as_str()` (default `""`) is not in the set, `continue`
   receiving; otherwise yield the frame. `server.connected` never
   arrives via the bus (seed only), so filtering bus events cannot
   suppress it.
4. **Lagged = terminate this subscriber only.** Replace
   `Err(Lagged(_)) => Some((Ok(Event::default().data("{}")), rx))`
   with `Err(Lagged(n)) => None` (optionally `tracing::warn!` the
   skipped count). No `{}` frame; other subscribers unaffected
   (separate broadcast receivers) — upstream
   `SubscriberOverflowError` isolation. Same treatment for encode
   failure: `json_data` error → `None` instead of `{}` (currently
   unreachable for `serde_json::Value` bus payloads; mirrors
   upstream fail-current-subscribers, at single-stream granularity).
   `Closed => None` stays. Keep-alive unchanged.
5. **Optional validation parity.** Upstream 400s `?types=` values
   outside the 102-literal + `rpc.*` set. If wanted, validate in
   `event_stream` against the OpenAPI enum before subscribing;
   `parse_event_types` deliberately does not embed the list.

### Resulting black-box test impact (`tests/official_events.rs`)

- `event_stream_ids_are_unique_per_connection` (:605) and
  `event_initial_server_connected_frame` (:536): unblocked by
  step 2 (initial-frame test already passes against `"default"`;
  keep it passing with real UUIDs).
- `event_types_filter` (:557): unblocked by steps 1+3, **but** its
  assertion needs a seed drain first — it asserts no frame within
  600 ms, while upstream (and step 2) always sends `server.connected`
  immediately. When un-ignoring, read/discard the seed frame before
  asserting (mirroring snippets at :482-486), and drop the `#[ignore]`.
- `event_lag_overflow_fails_only_slow_subscriber` (:569): step 4 is
  the prerequisite; a black-box trigger still needs >4096 unread
  publishes — stays `todo!`/ignored until a trigger exists.
- `sse-failure` tests (:623, :640): untouched (no session-log route).

## Verification status

- `events.rs` unit tests written; **not run** — round memory forbids
  cargo in this environment (bun only). Main agent: run
  `cargo test events::` (or the full suite) plus
  `tests/official_events.rs` after wiring. `rustfmt --check` used as
  parse-only sanity check (see report).
