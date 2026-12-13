# R23 — final audit: 4 TS-internal ignored event tests (+ experimental/RPC re-check)

Scope: docs only (this file, new). No test edits. No builds/runs
(per brief). Method: upstream v2.5.1 sources read directly
(`packages/server/src/event-feed.ts`, `packages/server/test/event-feed.test.ts`,
`packages/server/test/sse-failure.test.ts`,
`packages/server/src/handlers/session.ts` — checkout `at-src/` is empty, so
fetched from the `anomalyco/opencode@v2.5.1` tag named in `docs/PORTING.md:3`);
Rust side read at HEAD `aeb1b5d`, diffed against the R20-audit baseline
`fcaf08a` (`docs/r20-pending.md` §0) for substrate changes. R20 =
`7aa369e` (SSE parity), R21 = `aeb1b5d` (event pre-queue filtering).

Baseline counts today: `#[ignore]` attributes —
`official_events.rs` 5 (the 4 below + live-only voice xAI at `:2943`),
`official_experimental.rs` 3, `official_mcp.rs` 3; total 11 pending,
matching R21's "11 pending" (`aeb1b5d`).

## Summary

| # | Test (`tests/official_events.rs`) | Upstream injection point | Wire-observable equivalent in Rust now? | Verdict |
|---|---|---|---|---|
| 1 | `event_encode_once_per_publish` `:1311` (body `:1312-1314`) | Counting `encode` closure passed to in-process `EventFeed.make(source.observe, {encode})` | **No.** Per-connection encoding is still the Rust design; no counter, header, or debug surface exposes it | **STRUCTURAL** |
| 2 | `event_encoding_failure_disconnects_then_recovers` `:1754` | Same `make({encode})` option, throwing only on `evt_bad` | **No.** No injectable encoder, no unencodable `Value`, errors swallowed to `{}` | **STRUCTURAL** |
| 3 | `session_log_failure_uses_reserved_failure_event` `:1837` | Fake app's own handler `Stream.die(...)`, driven in-process | **No.** `session_log` is 404-pre-stream / buffered-success-only; no failure injection route | **STRUCTURAL** |
| 4 | `session_log_failure_propagates_to_client` `:1867` | Generated Effect client over mock `HttpClient` wrapping the same fake handler | **No.** Neither half exists: no server failure frame, no Effect `Cause` client | **STRUCTURAL** |

None of the four flips. R20 SSE parity and R21 pre-queue filtering changed
everything *around* these semantics (event IDs, `?types=` schema 400,
non-public gate, headers/heartbeat, pre-offer filtering) and none of the
four injection points: `encode_event`/`json_data` sites, `session_log`,
and the reserved-failure frame are byte-identical in behavior to `fcaf08a`
(see per-test notes). All four stay `#[ignore]`d as honest TS-internal
specs; the wire-observable slices each test *could* claim are already
covered by active neighbors (byte-identical frames to multiple
subscribers, lagged-stream termination, stored-frames + `log.synced`).

## 1. `event_encode_once_per_publish` — STRUCTURAL

Upstream injection (precise): `event-feed.test.ts:47-69` —
`EventFeed.make(source.observe, { encode })` where `encode` is a counting
closure (`encodes += 1; return event.type`), two `feed.subscribe()`
streams forked, one `source.publish`, then `expect(encodes).toBe(1)`.
Mechanism: `event-feed.ts:72-91` `publish` loop — `encoded ??=` lazily
encodes on the first *matching* subscriber and offers the same string to
each subsequent one. The counter is a closure variable in the test
process; nothing about the count is in the frame (the custom encoder
even returns bare `event.type`, not SSE at all).

Rust today: the bus still broadcasts `Value`. R21 added per-subscriber
pre-queue filtering (`src/events.rs:744-752` `subscribe_filtered`,
`:759-790` `fanout_filtered`), which *clones* the `Value` per matching
filtered subscriber (`tx.try_send(event.clone())`, `:776`) in addition to
the unchanged global broadcast (`:715-721`). Encoding still happens per
SSE connection: `src/main.rs:1502` (main branch), `:1510`/`:1516` (space
branch) call `Event::json_data(v)` on each recipient's copy, and the
central `encode_event` helper (`src/events.rs:79-81`) is `#[allow(dead_code)]`
and explicitly documents the gap (`:65-76`: "does **not** implement
upstream's encode-once-per-publish counting… this bus still broadcasts
`Value`… Each SSE connection therefore encodes its own copy"). So a
counter wired up today would read N (one per receiving connection), not 1.

Hypothesis "expose the counter via a debug header": no such surface
exists — `event_stream` sets exactly three headers (`src/main.rs:1534-1540`:
`Cache-Control`, `X-Accel-Buffering`, `X-Content-Type-Options`) and the
only `/api/debug/*` routes are `location` (+evict) and `heap-dump`
(`src/routes_misc.rs:13637-13639`). Two independent problems with the
recipe anyway: (a) SSE response headers are sent at connect time, before
any publish exists to count — a header cannot report a later count, so
it would need a second invented polling endpoint; (b) both surfaces
would be Rust-only inventions with no upstream counterpart, and (c) the
count would still read N≠1 until the payload-type change the docstring
flags (`Value` → pre-encoded `String` broadcast, `src/events.rs:72-76`)
lands. A frame-equality rewrite (two subscribers get identical bytes)
already passes today and proves nothing about encode-once — the test's
own doc comment (`official_events.rs:1308-1309`) calls that a fake-pass.

Verdict: **STRUCTURAL** for any HTTP flip. The honest Rust-native
conversion is an in-crate unit test over a future encode-once bus
(payload change first), which is new mirror coverage (R20 ranking #5,
`docs/r20-pending.md:284`), not a flip of this black-box body.

## 2. `event_encoding_failure_disconnects_then_recovers` — STRUCTURAL

Upstream injection (precise): `event-feed.test.ts:176-200` — injected
`encode` throws `Error("invalid event")` only when
`event.id === evt_bad`. `event-feed.ts:77-90`: the throw is caught by
`Effect.try`, mapped to `EncodingError{eventID, eventType, cause: Defect}`
(`:15-19`), logged, then `fail(error)` (`:59-64`) clears the subscriber
map and `Queue.failCauseUnsafe`s **all current** subscribers; `publish`
returns (`encoded === undefined`). A subscriber created after the failure
receives `evt_good` normally (`:187-198`). Note the contrast case in the
same file: the extension path (`event-feed.ts:112-121`, test `:217-221`)
*drops* an unencodable (cyclic) payload for that one stream instead of
failing it — two different failure policies, both in-process.

Rust today: there is no encoder option anywhere (no env/config/route
selects one; `grep` for an encode hook across `src/` finds only the
dead-code `encode_event`), no `EncodingError` type (the string occurs
only in doc comments), and no error channel to fail a stream with: the
SSE stream item type is `Ok<Event, Infallible>` (`src/main.rs:1502,1510,1516`)
and every encode site swallows failure into a `{}` frame
(`src/main.rs:1488,1502,1510,1516`;
`encode_event` fallback `"{}"` at `src/events.rs:80`). R20/R21 did not
touch these sites (diff `fcaf08a..HEAD` over `encode_event`/the
`json_data` calls: only the surrounding types-validation and
pre-queue changes in `main.rs`).

Hypothesis "throwing encoder via invalid-UTF-8 title": does not reach
any encoder. `create_session` (`src/main.rs:552`) takes
`Option<Json<Value>>`; raw invalid-UTF-8 bytes (and lone-surrogate
`\ud800` escapes recorded in the probe at `official_events.rs:1737-1742`)
are rejected by the axum JSON extractor before the handler, publish
nothing, and leave pre-connected subscribers attached — no disconnect,
no recovery leg. Deeper: a `serde_json::Value` is an acyclic tree of
valid-UTF-8 `String`s by construction, so *no* wire payload can be
unencodable the way upstream's cyclic JS object is; and even a
hypothetical encoder failure today degrades to `{}` rather than failing
streams. A flip would require inventing all of: an injectable throwing
encoder, an unencodable-payload carrier, `EncodingError` fail-all
semantics, and later-subscriber recovery — i.e. a Rust-only fault
surface upstream does not have (upstream injects via `make()` options).

Verdict: **STRUCTURAL**. In-crate mirror (counting/throwing encoder over
a Rust `EventFeed` analogue) is the only honest conversion, gated on the
same payload-type change as #1.

## 3. `session_log_failure_uses_reserved_failure_event` — STRUCTURAL

Upstream injection (precise): `sse-failure.test.ts:15-38` builds its
**own** `HttpApi` app (`LogApi`) reusing only the protocol *endpoint
declaration* for `session.log`, with a fake handler
`Stream.make(synced).pipe(Stream.concat(Stream.die(new Error("log reader failed"))))`
(`:24-25`), served via `HttpRouter.toWebHandler` and invoked in-process
as `handler(request)` (`fetchLog`, `:38`) — no socket, and never the real
server handler. The real handler (`handlers/session.ts`, `session.log`):
`session.get` first, mapping `Session.NotFoundError` to a pre-stream 404
(`missingSession`), then `session.log({sessionID, after, follow}).pipe(Stream.orDie)`
— i.e. upstream *would* emit the reserved failure event if the real log
stream died, but the test never exercises that path; it injects the death
itself. Assertions: `content-type` contains `text/event-stream` and body
contains `event: effect/http-api/stream/failure` (`:42-49`).

Rust today: `session_log` (`src/routes_misc.rs:13087-13132`, unchanged
since `fcaf08a` — empty diff for this handler) has neither leg:
unknown session → `session_not_found_resp` JSON, pre-stream
(`:13092-13094`); known session → a fully buffered `String` of stored
frames terminated by `log.synced`, returned as one complete response
(`:13110-13131`). There is no live/mid-stream point at all (`follow=true`
is explicitly not held open, `:13102-13103`), and the reader swallows
errors: `Engine::session_log` breaks quietly on `Err(_)`
(`src/session.rs:4313-4316`), so even a corrupt DB yields a truncated
success body ending in `log.synced`, not a defect frame. The reserved
event name `effect/http-api/stream/failure` occurs nowhere in `src/`
(only in this test file). First failure if un-ignored today (as recorded
in the test doc, `official_events.rs:1828-1831`): the content-type assert
at `:1842` — `ses_test` answers 404 `application/json`.

Hypothesis "Stream.die via an admin endpoint": no admin/fault route
exists — `grep` for `/api/admin` finds none; the full debug surface is
`/api/debug/location`, `/evict`, `/heap-dump` (`src/routes_misc.rs:13637-13639`),
none of which touches the log reader. Pointing `OPENCODE_RUST_DB` at a
corrupt file is not a mid-stream trigger either: the handler builds the
whole body before responding and the reader's error path is `break`.
Making this flippable means inventing a Rust-only fault-injection route
plus refactoring `session_log` into a streaming body plus teaching it
the reserved-failure encoding — a divergent surface sold as a parity
test for a fake app. The real-server happy path this handler does own
is already active (`session_log_streams_stored_session_created_then_log_synced`,
`official_events.rs:1788`, including the no-failure-event assertion at
`:1812-1816`).

Verdict: **STRUCTURAL** (fake-app injection; no wire trigger).

## 4. `session_log_failure_propagates_to_client` — STRUCTURAL

Upstream injection (precise): `sse-failure.test.ts:51-71` — a mock
`HttpClient` (`:53-57`) whose request handler is the same in-process
`fetchLog` web handler from #3 (still no socket), the generated Effect
client `OpenCode.make({baseUrl})` (`@opencode/client/effect`, `:60-63`),
then `client.experimental.session.log(...).pipe(Stream.runForEach(...))`
run under `Effect.exit`. Assertions: received items equal `[synced]`
(`:66`), `Exit.isFailure && Cause.hasDies` (`:67`), and
`Cause.squash(...).message === "log reader failed"` (`:69`) — i.e. the
server's mid-stream *defect* (not a typed error) propagates through the
generated client's SSE decoding as an Effect `Cause` die.

Rust today: both halves are absent, and R20/R21 added neither. Server
half: #3 — Rust never emits the reserved failure event, so there is no
defect on the wire to propagate. Client half: the harness client is std
`TcpStream` (`SseConn`, `tests/official_events.rs:468`) with no
`Cause`/`Exit`/`squash` semantics; the bundled R20 CLI client
(`src/cli_client.rs`) is a reqwest-based native client with no
Effect-runtime concepts and no `session.log` consumption at all (grep:
no `/log` handling, no `Cause` references). Rewriting this Rust test as
raw-TCP assertions on a failure frame would just duplicate #3's missing
server surface; the `hasDies`/squash assertions have no Rust analogue
short of porting the generated Effect client (and its Cause algebra)
into the test harness.

Verdict: **STRUCTURAL**, doubly — needs both a server-side mid-stream
defect Rust cannot produce over HTTP and a generated-Effect-client
runtime Rust does not have. Depends on #3; neither is a flip candidate.

## 5. Re-check since R20: experimental trio + RPC trio

Baseline `fcaf08a` → HEAD `aeb1b5d` (`7aa369e` R20 + `aeb1b5d` R21-22).
`src/machine.rs` and `src/space.rs`: **zero diff**. `Cargo.toml`: one
change (serde `rc` feature) — no `iroh` dependency. `rpc_call` body:
unchanged (the only nearby diff hunk in `routes_misc.rs` is the adjacent
`purge_session_interactions` permission-waiter settlement).

- **Iroh** (`machine_iroh_ignored`, `tests/official_experimental.rs:1371`,
  still a `panic!` placeholder): unchanged. `grep iroh src/` finds only
  reach-item string literals (`src/machine.rs:502,508`; `src/types.rs:1017`
  leaves `{type:"iroh"}` items to the caller) — no binding, carrier, or
  `loadBinding` analogue. **Still STRUCTURAL (XL).**
- **SpaceStore LayerNode** (`space_store_ignored`,
  `tests/official_experimental.rs:2257`, still `panic!`): unchanged.
  No `LayerNode`/`recordedSql`/`Deferred` strings in `src/`; R21's
  filtered-registry work is in `EventBus` (`src/events.rs`), not the
  `Database/Bus/SpaceStore` layer graph, and `src/space.rs` is untouched.
  HTTP sync/subscribe remains covered by active tests. **Still
  STRUCTURAL; honest conversion remains in-crate pagination/gate unit
  tests in `src/space.rs` (R20 ranking #4), not a flip.**
- **workerd** — two different tests; do not conflate:
  `workerd_profile_ignored` (`tests/official_experimental.rs:2285`) is
  **active** (no `#[ignore]`) and covers only the 401/200 password-gate
  slice via the shared Basic-auth middleware; that substrate also did
  not change since R20. `workerd_machine_link_ignored` (`:2311`, still
  `panic!`): unchanged verdict — no workerd runtime or `WebSocketPair`
  in `src/` (grep nil), and the in-memory pair's `binaryType` assertion
  has no HTTP surface. (Footnote: the test doc's "machine link is
  `accept_empty` stub (`routes_misc.rs:9271`)" is stale — the route
  (`src/routes_misc.rs:13556`) delegates to `machine_link_upgrade`
  (`:11117-11119`, present since R12) → `tunnel_ws::machine_link_ws`;
  but a standalone WS upgrade does not create workerd `WebSocketPair`
  semantics, so the ignore stands. Doc fix is out of scope here.)
  **Still STRUCTURAL (XL).**
- **RPC trio** (`rpc_handler_defect_is_500_without_leaking_detail`
  `tests/official_mcp.rs:1610`, `rpc_schema_defect_is_500_without_leaking_detail`
  `:1632`, `rpc_unknown_id_or_method_error_shape` `:1662`): unchanged.
  `rpc_call` (`src/routes_misc.rs:9300-9312`) still answers every id with
  400 `rpc.unavailable`; first failures remain status 400≠500 (×2) and
  `rpc.unavailable`≠`rpc.method_not_found` on the `broken/nope` leg.
  **Dependency note (no outcome assumed):** an RPC-shim agent is running
  in parallel this round. These verdicts stand unless/if that work lands
  a registry able to register upstream's `Broken` definition with
  upstream dispatch semantics — missing-entry check before method check
  (`core/rpc.ts:112-114`), defect → 500 `rpc.internal` without leaking
  detail — executed as the in-process plugin registration upstream does
  (`rpc-handler-errors.test.ts:41-50`). A shim that merely hardcodes
  `broken/*` responses in Rust would be a divergent surface, not parity
  (per `docs/r16-rpc-registry.md`, cited in `docs/r20-pending.md:238-243`).
  Re-audit the trio only when the shim's final shape is known; do not
  pre-credit it here. **Still STRUCTURAL (XL), pending that dependency.**

## Bottom line

All four event tests remain STRUCTURAL — `#[ignore]` is the correct
state, and none should be flipped by rewriting the body to assert a
weaker wire property (frame equality, 400 pre-handler rejection, happy
`log.synced`) that active tests already pin. The only honest
conversions are in-crate mirrors (#1/#2, gated on the `Value`→`String`
broadcast payload change already flagged at `src/events.rs:72-76`) and
nothing at all for #3/#4 short of inventing fault-injection surfaces
upstream does not expose. Experimental trio and RPC trio substrates are
unchanged since R20; the RPC trio additionally awaits the parallel
shim's outcome, which this audit deliberately does not assume.
