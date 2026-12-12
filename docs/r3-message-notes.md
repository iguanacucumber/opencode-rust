# R3 message list: type filter + order/limit/cursor pagination

Round 3 subagent 3/12. Own file: `src/session.rs` only (+ this doc).
Upstream: `/tmp/opencode/upstream` `packages/server/test/message.test.ts` (2 tests).

## Baseline (shim run first, before any edit)

```bash
# server: OPENCODE_RUST_PORT=14503 OPENCODE_RUST_DB=/tmp/opencode/r3s3-msg.db (prebuilt binary, no cargo per brief)
cd /tmp/opencode/upstream/packages/server
RUST_TEST_URL=http://127.0.0.1:14503 nice -n 10 bun run ../core/script/test.ts test/message.test.ts
```

Result: **0 pass / 2 fail**, log `/tmp/opencode/test-message-r3s3-baseline.log`.
Both tests die in `setup` (`message.test.ts:50-52`): `POST /api/experimental/session/import`
returns **405** from the Rust server (route absent — confirmed by curl). No assertion in
either test is reached. Import is a prerequisite owned by the session-import work; see
"Blocker" below.

Current handler (`src/main.rs` `session_messages`, pre-change) ignores the query entirely
and always returns `{"cursor":{"previous":null,"next":null}}` with `Engine::messages()`.
Live demo on the prebuilt binary (3 user messages seeded directly in the DB in insertion
order `msg_z(t=300), msg_b(t=100), msg_a(t=500)`): `GET .../message?type=tool` and
`?type=user&limit=2&order=asc` both returned all 3 in **time order** `msg_b,msg_z,msg_a`
(`Db::list_messages` orders by `time_created,id`, `src/storage.rs:247`), unfiltered,
unlimited, no cursors. Upstream order is durable insertion sequence (`seq`), not
time/id — the fixture deliberately scrambles both (`message.test.ts:8-33,61-66`).

## Upstream contract (read in full)

- Handler `packages/server/src/handlers/message.ts`: default limit **50**; default order
  **`desc`**; `cursor`+`order` together → `InvalidCursorError("Cursor cannot be combined
  with order")`; bad cursor → `InvalidCursorError("Invalid cursor")`. Response cursors
  are built from the page's first/last message: `previous: encode(first, order,
  "previous")`, `next: encode(last, order, "next")`, omitted on an empty page (generated
  client surfaces them as `null`).
- Cursor token: `base64url(JSON.stringify({id, order, direction}))`, no padding
  (`Buffer.toString("base64url")`). `id` is schema-validated as `SessionMessage.ID`
  (must start `msg_`).
- Query schema `packages/protocol/src/groups/message.ts` `SessionMessagesQuery`:
  `limit` integer 1..=200 (string-encoded), `order` ∈ `asc|desc`, `type` ∈ the 11
  message types (below). Framework decode failure → 400 `InvalidRequestError`.
- Store `packages/core/src/session/store.ts:117-150` (`messageRows`): type filter applied
  in SQL **before** `LIMIT`; anchor `seq` looked up by id **without** the type condition
  (unknown anchor → `[]`); `previous` direction flips the query order, fetches the
  nearest page beyond the anchor, then reverses rows for presentation.
- Valid types (also `SessionMessage.Type`, `packages/schema/src/session-message.ts`):
  `agent-switched, model-switched, location-switched, user, synthetic, system, skill,
  shell, assistant, compaction, idle`. Rejected by test 2: `unknown`, `tool`, `User`, `""`
  → 400 `{"_tag":"InvalidRequestError"}`. (`tool` is an assistant *content* part type,
  not a message type.) Test 1 also shows `shell` is valid and returns `[]`.

## Implemented in `src/session.rs` (additive only; `messages()`/`run_prompt` untouched)

```rust
pub const VALID_MESSAGE_TYPES: &[&str] = &[ /* the 11 above */ ];

pub enum MessageOrder { Asc, #[default] Desc }   // from_query(): exact "asc"/"desc" only

pub enum MessageListError {                       // derives Debug, PartialEq, Eq; Display+Error
    InvalidType(String),                          // -> 400 InvalidRequestError
    InvalidOrder(String),                         // -> 400 InvalidRequestError
    InvalidCursor(String),                        // -> 400 InvalidCursorError
}

impl Engine {
    // Brief-specified signature (desc default; cursor carries its own order/direction):
    pub fn list_messages_page(&self, session_id: &str, type_filter: Option<String>,
        limit: usize, cursor: Option<String>)
        -> Result<(Vec<Value>, Option<String>, Option<String>), MessageListError>
    // Same with an explicit first-page order (what the HTTP layer should call):
    pub fn list_messages_page_ordered(&self, session_id: &str, type_filter: Option<String>,
        limit: usize, order: Option<MessageOrder>, cursor: Option<String>) -> Result<...>
    pub fn exists(&self, id: &str) -> bool       // memory or DB (wraps find_info)
}
```

Tuple is `(data, previous_cursor, next_cursor)`. Semantics, mirroring `messageRows`:

- Durable sequence = insertion order. New private `durable_messages()` reads DB rows
  `ORDER BY rowid` (the rowid table's `rowid` increases with insertion; there is no `seq`
  column, and `Db::list_messages`' time/id order is unusable for imported transcripts),
  then appends any memory-only messages (whose DB inserts are `.ok()`-swallowed in
  `push_message`). Falls back to `messages()` when the DB has no rows. This makes the
  function correct whether the import owner writes DB-only or also populates memory.
  *Future storage owner:* replace the `pub Db.conn` reach-in with a real `seq` column /
  `ORDER BY rowid` in `Db::list_messages` once that file is in scope.
- Type match is on the message's `type` field only. Internal tool-result messages carry
  `role:"tool"` and no `type`, so they appear only in unfiltered pages (upstream has no
  such standalone messages).
- Anchor located in the full unfiltered sequence; unknown anchor → empty page,
  `(None, None)` cursors. `previous` flips query order and reverses the page.
  Cursors emitted from first/last page items with the *requested* order.
- Cursor tokens are byte-identical to upstream (e.g. `msg_a/asc/next` →
  `eyJpZCI6Im1zZ19hIiwib3JkZXIiOiJhc2MiLCJkaXJlY3Rpb24iOiJuZXh0In0`); decoding accepts
  optional padding, requires `msg_` prefix and exact `asc|desc`/`previous|next`.
- No session-existence check inside the engine (returns empty page for unknown sessions);
  no `limit` range check (`0` → empty page). Both are HTTP-layer jobs (below).

Unit tests added (`mod tests` in `src/session.rs`, 6 tests): both-direction pagination
with previous/next round-trips and end-page `(None,None)`, single-type filters
(compaction/idle/synthetic/system/shell/assistant), invalid types
`unknown/tool/User/""`, six bad-cursor shapes + cursor-with-order rejection + unknown
anchor, upstream byte vector, exact order parsing, `exists` on a DB-only session.

## main.rs wiring spec (for the main.rs owner — replace `session_messages`)

Reuse existing helpers `parse_raw_query`/`query_one` (as `list_sessions` does) so
`type=` (empty) is preserved as `Some("")` and reaches the engine:

```rust
async fn session_messages(State(s): State<AppState>, Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let invalid_request = |message: String| (StatusCode::BAD_REQUEST, Json(json!({
        "_tag": "InvalidRequestError", "name": "InvalidRequestError", "kind": "Payload",
        "message": message.clone(), "data": {"message": message} }))); // shape cf. routes_misc::payload_error
    // limit: omit -> 50; parse usize, require 1..=200, else 400 InvalidRequestError
    let limit = match query_one(&pairs, "limit") {
        None => 50,
        Some(v) => match v.parse::<usize>() { Ok(n) if (1..=200).contains(&n) => n,
            _ => return invalid_request(format!("invalid limit: {v:?}")).into_response() },
    };
    let order = match query_one(&pairs, "order") {
        None => None,
        Some(v) => match session::MessageOrder::from_query(&v) {
            Ok(o) => Some(o),
            Err(session::MessageListError::InvalidOrder(_)) =>
                return invalid_request(format!("invalid order: {v:?}")).into_response(),
            Err(_) => unreachable!(),
        },
    };
    let type_filter = query_one(&pairs, "type");       // Some("") passes through -> InvalidType
    let cursor = query_one(&pairs, "cursor");
    match s.engine.list_messages_page_ordered(&id, type_filter, limit, order, cursor) {
        Err(session::MessageListError::InvalidCursor(m)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"_tag": "InvalidCursorError", "message": m}))).into_response(),
        Err(session::MessageListError::InvalidType(t)) =>
            invalid_request(format!("unknown message type: {t:?}")).into_response(),
        Err(session::MessageListError::InvalidOrder(o)) =>
            invalid_request(format!("unknown message order: {o:?}")).into_response(),
        Ok((data, previous, next)) if !s.engine.exists(&id) => (
            // After validation, mirroring upstream error precedence (query/cursor
            // errors outrank SessionNotFoundError). Do NOT use engine.get(): DB-only
            // sessions are not in memory.
            StatusCode::NOT_FOUND,
            Json(json!({"_tag": "SessionNotFoundError", "sessionID": id}))).into_response(),
        Ok((data, previous, next)) =>
            Json(json!({"data": data, "cursor": {"previous": previous, "next": next}})).into_response(), // None -> null
    }
}
```

Notes: (1) `query_one` first-value-wins for repeated params — acceptable.
(2) Error precedence limit/order(400 InvalidRequest) → engine type/cursor errors →
404 matches upstream (framework decode, then handler cursor checks, then store lookup).
(3) `session_messages` signature changes from `Json<Value>` to `impl IntoResponse`
(like `get_session`); route registration unchanged.
(4) Out of scope: `wantsMediaRefs`/`messagesWithRefs` variant (experimental media blob).

## Blocker + pending-test conflicts (for orchestrator)

1. **Import route absent** (`POST /api/experimental/session/import` → 405). The import
   owner must insert messages in payload array order (rowids then equal durable seq;
   `Db::import_session` already iterates in order). Until it lands, both bun tests fail
   in setup regardless of this change.
2. **`tests/official_session2.rs:482-593`** (ignored-pending Rust mirrors): the follow-up
   URLs (`:542,550,556`) append `&cursor=` to a base that still contains `&order=...`.
   Upstream-correct behavior (implemented) rejects cursor+order with 400
   `InvalidCursorError`, so those follow-ups would fail as written. Fix the *test* when
   un-ignoring: drop `order` when following cursors (the generated client does exactly
   this, `message.test.ts:70`). Also `:559` asserts the end page as an exact string with
   `previous` before `next`; serde_json here has no preserve_order (live responses are
   alphabetical: `{"cursor":{"next":..,"previous":..},"data":..}`), so parse JSON and
   compare objects instead. Do not loosen the engine for either.

## Verification (no cargo, per brief memory)

- Shim baseline run (above): 0/2, both blocked at import 405.
- `rustfmt --edition 2024 --check src/session.rs` → clean (parses + formatted).
- Algorithm validated by a faithful Python transcription (`/tmp/opencode/r3s3-replica.py`,
  scratch, not committed): base64url helpers round-trip len 1..39 and match Python
  urlsafe-no-pad; paging replica passes every `message.test.ts` expectation (default
  reversed-durable order, asc+desc first/next/previous/end, compaction/assistant/idle/shell).
  This is a logic replica, **not** compiled Rust — the 6 unit tests in `session.rs`
  still need a `cargo test` run by whoever builds next.
- `git diff src/session.rs` is purely additive for this task; `messages()` and
  `run_prompt` unchanged.
- Re-run after wiring + import land:
  `RUST_TEST_URL=http://127.0.0.1:14503 bun run ../core/script/test.ts test/message.test.ts`
  from `packages/server` (expect 2 pass), plus `cargo test` for the session unit tests.
