# R6 inbox notes — engine inbox model + main-route wiring spec

Round 6, subagent 3/24. Scope owned: `src/session.rs` only (+ this note).
No routes were wired in `src/main.rs` by this round; §3 is the exact wiring
spec for the main agent. Tests were **not run** (no-cargo round); run
`cargo test session` when cargo is available.

Sources: `docs/r5-session-notes.md` §3 rows 21–23 (inbox routes deferred for
want of a queue model), `docs/spec/openapi.json` (`Session.Inbox.*` schemas,
extracted with python3).

## 1. Engine inbox model added (`src/session.rs`, existing signatures kept)

```rust
pub struct InboxItem {           // src/session.rs:29
    pub id: String,              // gen_id("msg") — msg_ prefix (Session.Message.ID)
    pub session_id: String,
    pub kind: String,            // user|synthetic|compaction|move (INBOX_KINDS)
    pub payload: Value,          // stored verbatim
    pub delivery: String,        // steer|queue (INBOX_DELIVERIES)
    pub time_created: i64,       // now_ms()
}
impl InboxItem { pub fn to_wire(&self) -> Value }   // Session.Inbox.Item shape
```

Engine store (`src/session.rs:235`): `pub inbox: Mutex<HashMap<String,
Vec<InboxItem>>>` keyed by session id, insertion order = oldest first.
In-memory only — no trait, no persistence yet; the storage subagent's durable
store can replace the map internals behind the same method signatures
(pending items are lost on restart until then). `Engine::delete` drops the
session's queue; `fork_session` deliberately does not copy pending items
(the fork starts with an empty inbox).

| Method | Signature | Behavior |
|---|---|---|
| `enqueue` | `pub fn enqueue(&self, id: &str, kind: &str, payload: Value, delivery: &str) -> InboxItem` | Mints `msg_` id, normalizes kind (unknown → `user`) and delivery (anything but `queue` → `steer`, the spec default), appends, emits `session.inbox.enqueued` `{inboxID, item}`. No existence check (handler 404s first). A client-supplied id is **not** honored — `enqueue` always mints (spec retry-idempotency/409 semantics are a follow-up). |
| `list_inbox` | `pub fn list_inbox(&self, id: &str) -> Vec<Value>` | Pending items oldest-first, wire-shaped via `to_wire()`: `{id, sessionID, time:{created}, type, payload, delivery}` — exactly the `Session.Inbox.Item` variant fields. `[]` for unknown/empty. |
| `get_inbox` | `pub fn get_inbox(&self, id: &str, inbox_id: &str) -> Option<InboxItem>` | Clone of the still-pending item, else `None` (delivered/cancelled items are gone). |
| `cancel_inbox` | `pub fn cancel_inbox(&self, id: &str, inbox_id: &str) -> bool` | Removes the pending item; `true` iff removed. Emits `session.inbox.cancelled` `{inboxID}` on success. |
| `patch_inbox` | `pub fn patch_inbox(&self, id: &str, inbox_id: &str, delivery: &str) -> bool` | Minimal patch: sets `delivery` (normalized as in `enqueue`); `true` iff the item was still pending. Emits `session.inbox.delivery.changed` `{inboxID, delivery}`. Does **not** wake execution (see §3). |

### `run_prompt` delivery refactor (signature unchanged)

`run_prompt(session_id, text)` now resolves its user message through
`next_user_message` (`src/session.rs:1341`, called at `:1469`) immediately
before storing the user message — i.e. after model/provider resolution
succeeds, so a not-found error never consumes a queued item:

- If a `user` item is pending it is popped (`take_next_user_inbox`; other
  kinds stay queued, in order), its **id becomes the user message id**, and
  its payload text (bare string payload, or object's `text`) becomes the
  message text when non-empty; the direct `text` argument is the fallback.
- Otherwise a fresh `msg_` id is minted and the direct `text` is used
  verbatim — the pre-inbox direct-prompt path is unchanged.
- `session.inbox.delivered` now carries `{inboxID: <user message id>}`
  (the bus envelope adds `sessionID`), matching
  `docs/spec-matrix.md`'s field list; previously it was `{}`.

Only `user` items are drained today. `synthetic` / `compaction` / `move`
items can be enqueued, listed, patched and cancelled, but nothing delivers
them yet — `add_synthetic`, `compact` and `move_session` remain the
immediate paths. Do not route `POST /compact` through `enqueue` until a
compaction-drain step exists in `run_prompt`, or those items would sit
pending forever.

### Tests added (in `src/session.rs` `mod tests`; not run — no cargo this round)

- `inbox_enqueue_list_get_patch_cancel` — minting/normalization,
  exact wire field set + oldest-first order, get/patch/cancel happy and
  missing paths, delete-clears-queue.
- `prompt_delivery_uses_queued_item_id_and_text` — the exact
  helper `run_prompt` starts with: queued user id+text win, a queued
  synthetic item is skipped and stays pending, no-user-item mints fresh,
  textless payload falls back to direct text. (Tested via the extracted
  helper because `run_prompt` itself needs a live provider/model.)

## 2. Limitations (explicit)

- In-memory only; no durability, no cross-process visibility.
- No client-supplied id / idempotent-retry / 409-on-reuse semantics
  (`enqueue` always mints).
- `steer` vs `queue` is recorded but not yet honored by a runner: both are
  popped the same way at the next `run_prompt`. Faithful steer-mid-work and
  queue-one-at-a-time delivery needs the running/idle tracking from
  `docs/r5-routes-plan.md` dependency 2.
- No drain for `synthetic`/`compaction`/`move` kinds (above).

## 3. Route wiring spec — main agent (`src/main.rs`)

Conventions are those in `docs/r5-session-notes.md` §2: success envelope
`{"data": …}`, 404 `(StatusCode::NOT_FOUND, Json(not_found("SessionNotFoundError", "sessionID", &id)))`,
400 `crate::types::invalid_request(&msg)`, handler `session_<snake>`,
patterns verbatim with `{sessionID}` / `{inboxID}`.

| # | Method & path | operationId | Handler | Engine / disposition |
|---|---|---|---|---|
| 1 | GET `/api/session/{sessionID}/inbox` | `session.inbox.list` | `session_inbox_list` → `.route("/api/session/{sessionID}/inbox", get(session_inbox_list))` | **READY** `list_inbox()`. `!exists(id)` → 404. Else `{"data": engine.list_inbox(&id)}` (already wire-shaped). Unknown session is the only 404; empty queue is `{"data":[]}`. |
| 2 | DELETE `/api/session/{sessionID}/inbox/{inboxID}` | `session.inbox.cancel` | `session_inbox_cancel` → `.route("/api/session/{sessionID}/inbox/{inboxID}", delete(session_inbox_cancel))` | **READY** `cancel_inbox()`. `!exists(id)` → 404. Else call `cancel_inbox(&id, &inbox_id)` and always answer **204** (bool ignored — spec: unavailable items are a no-op; there is no 409 on this op). |
| 3 | PATCH `/api/session/{sessionID}/inbox/{inboxID}` | `session.inbox.update` | `session_inbox_patch` → `.route("/api/session/{sessionID}/inbox/{inboxID}", patch(session_inbox_patch))` | **READY** `patch_inbox()`. Body `{delivery*}` required, must be `steer`\|`queue` else 400 — validate before calling (engine normalizes instead of erroring, so validation must live in the handler). `!exists(id)` → 404. `patch_inbox` true → **204**; false (item not pending) → **409** `ConflictError` (minimal mapping; spec's only conflict case on this op). Do **not** spawn `run_prompt` on a steer switch in this minimal wiring — a second concurrent run races the tool loop; the item is popped by the next `run_prompt`. Faithful wake needs running-set tracking. |

Registration block (insert next to the existing session routes in the
router builder, e.g. after the `compact`/`context`/`diff` routes from
`docs/r5-session-notes.md` §3):

```rust
.route("/api/session/{sessionID}/inbox", get(session_inbox_list))
.route("/api/session/{sessionID}/inbox/{inboxID}", delete(session_inbox_cancel).patch(session_inbox_patch))
```

### Also fix `session_prompt` (existing handler, `src/main.rs:422`)

Today it mints its own throwaway `gen_id("msg")` for the response envelope
while `run_prompt` mints a different id for the stored message. With the
inbox model the id now agrees end-to-end — change the handler to enqueue
first and return the item, e.g. (sketch):

```rust
let text = prompt_text(&body).await;
let delivery = body.get("delivery").and_then(|v| v.as_str()).unwrap_or("steer");
let item = engine.enqueue(&id, "user", json!({"text": text}), delivery);
let wire = item.to_wire();                 // id == future user message id
tokio::spawn(async move { engine.run_prompt(&sid, run_text).await }); // pops the queued item
Json(json!({"data": wire}))
```

Notes for that change: build the payload from the full prompt body
(`text`, plus `files`/`agents`/`skills`/`metadata` when present) rather
than only `{"text": …}` if those fields are to survive delivery; the
`id` field clients may send is not honored by `enqueue` (see §1) — ignore
it for now. After wiring, `session.prompt`'s returned `data.id` will equal
the stored user message's id, and the item will appear in
`GET …/inbox` only until `run_prompt` pops it.
