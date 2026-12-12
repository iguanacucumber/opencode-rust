# R3 session import/export — storage fixes + main.rs route spec

Round 3 subagent 2/12. Owned: `src/storage.rs` only (+ this doc).
Upstream test: `packages/server/test/session-import.test.ts` (7 tests) via the Rust shim
(`RUST_TEST_URL=http://127.0.0.1:14502`, binary `target/debug/opencode-rust`, own DB
`/tmp/opencode/r3-2.db`, own port 14502).

## Shim baseline (before fixes, and unchanged after — routes are main-owned)

0 pass / 7 fail. Every test dies at the first import call:

| Test | Expected | Received |
|---|---|---|
| preserves imported parentID… | 200 | **405** on `POST /api/experimental/session/import` |
| upgrades native data in transcripts exported before v2.1 | 200 | **405** (same) |
| rejects an exported session imported under a new ID whose messages already exist | 409 | **405** (same) |
| rejects an import whose message IDs repeat without creating the session | 409 | **405** (same) |
| rejects an invalid imported message without creating the session | 400 | **405** (same) |
| rejects a missing parent… | 404 | **405** (same) |
| rejects a self parent… | 404 | **405** (same) |

Direct probes confirmed: `POST …/import` → 405 (no route; axum GET-only fallback),
`GET /api/experimental/session/{id}/export` → 200 HTML fallback page. There are **no**
import/export routes in `src/main.rs` yet and `storage::{import,export}_session` had no
callers — storage semantics below were aligned to upstream so the integrator only has to wire routes.

## Upstream semantics (source of truth)

- `core/src/session/transfer.ts` — `SessionTransfer.import`: existing session id →
  `ImportConflictError`; settled message ids duplicated in payload or already in DB →
  `MessageConflictError`; then `parentID` must resolve via `sessions.get` (missing/self
  → `Session.NotFoundError`); writes happen only afterwards. `isSettled`: assistant
  without `time.completed`, running `shell`/`compaction` are dropped (import *and* export).
- `server/src/handlers/session.ts:146-190` — both conflicts map to one wire shape:
  `409 {"_tag":"ConflictError","resource":<destination sessionID>,
  "message":"Session already exists: …"|"Session messages already exist: …"}`.
  `SessionNotFoundError` → 404 `{"_tag","sessionID","message"}`.
- `protocol/src/groups/session.ts:230-264,87-96` — `POST /api/experimental/session/import`
  payload `{info, messages, location?}`, success `{data: Session.Info}`,
  errors `[ConflictError, SessionNotFoundError]` (+ framework 400 for payload decode).
  Messages pass `SessionLegacy.messages` upgrade **before** validation, so an invalid
  message is a 400 `InvalidRequestError{kind:"Payload"}` whose message contains the
  JSON pointer, e.g. `["messages"][0]`. `GET …/{sessionID}/export?sanitize=` returns
  `{data:{info,messages}}`, messages ASC settled-only.
- `schema/src/session-legacy.ts` — pre-v2.1 upgrade (ported in storage, see below).
- `schema/src/session.ts` `Session.Info` (wire `PublicSessionInfo`): required `id`,
  `projectID`, `cost`, `tokens`, `time{created,updated}`, `location{directory}`;
  optional `parentID`, `agent`, `model`, `title`, `metadata`, `permissions`, …

Answers to the brief's open questions: **session-id conflict → 409** (not idempotent-ok);
repeated payload ids *and* ids already stored elsewhere → **409** `resource` = destination
id, destination session **not** created; missing/self parent → **404** `sessionID` = parent
id, nothing created; invalid message → **400** with `["messages"][i]` in `message`, nothing created.

## Storage changes (`src/storage.rs`)

### New typed error + signatures

Kept signatures: `export_session(&self,&str) -> anyhow::Result<Option<Value>>`,
`import_session(&self,&Value) -> anyhow::Result<String>`, `upsert_session`, `insert_message`.
Added:

```rust
pub enum ImportError {
    Conflict { session_id: String },        // 409, resource = session_id
    MessageConflict { session_id: String }, // 409, resource = session_id (destination)
    ParentNotFound { parent_id: String },   // 404, sessionID = parent_id
    Invalid { message: String },            // 400, kind Payload; message has ["messages"][i] etc.
    Storage(String),                        // 500
}
impl ImportError { pub fn status_code(&self) -> u16 }
pub fn import_session_typed(&self, data: &Value) -> Result<String, ImportError>
pub fn import_session_at(&self, data: &Value, location: Option<&Value>) -> Result<String, ImportError>
```

`import_session` now wraps the typed error in `anyhow` (`downcast_ref::<ImportError>()`
works), so old callers keep compiling. **Behavior change (intended, upstream-aligned):**
re-importing an existing session id is `Conflict`, no longer idempotent-ok. The old
`import_is_idempotent_by_id` unit test was replaced by `import_rejects_existing_session_id`
(existing row provably unchanged).

### `import_session_at` ordering (validate → settle → conflicts → parent → write)

1. **Validate info**: object, non-empty string `id`; `parentID` if present (non-null)
   must be a non-empty string; `info.location` / override `location`, if present, must
   carry a string `directory`. Pointers: `["info"]`, `["info"]["id"]`, `["info"]["parentID"]`,
   `["info"]["location"]`, `["location"]`.
2. **Upgrade + validate each message** (`messages` absent = `[]`, non-array → Invalid).
   Legacy upgrade first (below), then per-variant required fields (id must start `msg_`,
   known `type`, numeric `time.created`; user/synthetic/system `text`, assistant
   `agent`+`model{id,providerID}`+`content[]` parts (`text`/`reasoning` need `text`,
   `tool` needs `id`/`name`/`state.status`), compaction `status`/`reason`/`summary`,
   location-switched `location.directory`, idle `outcome`, shell `shellID`/`command`/`status`,
   skill `skill`/`name`/`text`, agent/model-switched payloads). Failure:
   `Invalid` with message `["messages"][<i>]: <reason>` — exactly what the 400 test greps for.
   This rejects the test's `{id:"msg_invalid",type:"assistant"}` (missing everything).
3. **Settled filter** (upstream `isSettled`): drop assistant without `time.completed` and
   running shell/compaction. Dropped messages neither store nor participate in conflicts.
4. **Under one DB lock** (checks + writes atomic; helpers `session_upsert_on`/`message_insert_on`
   extracted from `upsert_session`/`insert_message`, same SQL):
   existing destination id → `Conflict`; settled id repeated in payload or already stored
   under any session → `MessageConflict{session_id: <destination>}`; `parentID` not in
   `sessions` (self-parent included — destination not yet written) → `ParentNotFound`.
   Only then: upsert session + insert settled messages. Any rejection creates nothing.
5. **Effective location**: `location` argument if given, else `info.location`; stored as
   `location` and mirrored into legacy `directory`. `time.updated` restamped to import
   time (upstream `importedAt`); `time.created` and all other info fields verbatim.

Note: parent lookup is DB-only. That is sufficient in this server (session create and
import both upsert the DB row), but an engine-memory-only parent would 404 — handler
authors must not create parents DB-less.

### Legacy upgrade (port of `SessionLegacy.messages`, applied at import decode)

| Input (pre-v2.1) | Stored |
|---|---|
| assistant `providerState` | `native` (existing `native` wins) |
| text/reasoning part `state` | `native` (existing wins); tool part `state` untouched (lifecycle) |
| tool part `providerState` + `providerResultState` | merged `native = {...providerState/native, ...providerResultState}`, both legacy keys removed |
| compaction `providerState` | `native` |
| compaction `recent` (non-empty string) | removed → `metadata.recent` (existing `metadata.recent` wins) |
| compaction `providerContext{messages}` | removed → `native = {messages}` replacing any `native`; legacy media parts (`mediaType`+base64 `data`, no `media`) → `media.source{type:"base64",data,mediaType}` |

Other message types pass through unchanged. This makes the upstream legacy test's
read-back assertions (`native:{finish:"kept"}`, part signatures, tool
`native:{call:"kept",result:"kept"}`, compaction `metadata:{recent:"[User]: kept"}`,
location-switched `location:{directory:"/moved"}`) hold on stored data.

### Export / `session_from_row` shape

- `export_session`: `{info, messages}`; messages ASC and **settled-only** (new filter —
  directly-stored unsettled rows are excluded from export but still listed by
  `list_messages`, matching upstream export).
- `session_from_row`: synthesizes `location:{directory}` from the `directory` column when
  `location_json` is absent, and defaults null `projectID` to `"global"` — both required
  `Session.Info` fields that older rows may lack. All other fields already mapped
  (`parentID`, `location`, `metadata`, `permissions`, `time.archived` when present).
  The legacy `directory` field is still emitted (pre-existing behavior; upstream schema
  decoding tolerates it, as session-create tests already prove).

### Known storage-level divergences (documented, not hidden)

- Project resolution: upstream resolves `projectID` from the import location
  (`projects.resolve`); storage keeps `info.projectID` verbatim. No project table exists here.
- Info validation is intentionally lenient beyond id/parentID/location (full
  `PublicSessionInfo` required-field checks would break minimal internal payloads);
  template-shaped payloads from real exports satisfy it.
- Message validation is one level deep for tool states (any string `status` accepted,
  per-variant state fields not checked) — Rust-internal `pending` tool parts stay
  re-importable; upstream would 400 them. Extra unknown fields are preserved verbatim.
- Export `sanitize=true` redaction is **not** in storage; it belongs to the handler
  (upstream `sanitize`/`sanitizeMessage` in transfer.ts). Unused by session-import.test.ts.

## main.rs route spec (integrator — exact wiring)

Register next to the existing session routes (`src/main.rs` session block):

### `POST /api/experimental/session/import`

- Body: `Json<Value>` = `{info, messages?, location?}` (forward verbatim; storage validates).
- Effective location: `body.location` if present else `{"directory": engine.directory}` —
  pass `Some(&effective_location)` to `engine.db.import_session_at(&body, Some(&loc))`.
  (Upstream default is server cwd, which is what `engine.directory` already is.)
- On `Ok(id)`: fetch `info = db.get_session(&id)` (must exist), respond
  `200 {"data": info}` — the test schema-decodes this as upstream `Session.Info`.
- **Hydration (required)**: `Engine::get` is memory-only, so without this the imported
  session 404s on `GET /api/session/{id}` (parent-filter list and messages already fall
  back to DB). Insert after success only:
  `engine.sessions.lock().insert(id.clone(), SessionState{ info: info.clone(), messages: db.list_messages(&id)? })`
  (`SessionState` fields and `Engine.sessions` are pub). Optionally also
  `bus.session_event("session.created", &id, info)` + `db.insert_event(...)` like
  `fork_session` does; not asserted by this test file. Cleanest: an
  `Engine::import_session` wrapper in session.rs doing db-call + hydration together.
- On `Err(e: ImportError)` map exactly:

| Variant | Status | Body |
|---|---|---|
| `Conflict{session_id}` | 409 | `{"_tag":"ConflictError","resource":session_id,"message":format!("Session already exists: {session_id}")}` |
| `MessageConflict{session_id}` | 409 | `{"_tag":"ConflictError","resource":session_id,"message":format!("Session messages already exist: {session_id}")}` |
| `ParentNotFound{parent_id}` | 404 | `{"_tag":"SessionNotFoundError","sessionID":parent_id,"message":format!("session not found: {parent_id}")}` |
| `Invalid{message}` | 400 | `{"_tag":"InvalidRequestError","kind":"Payload","message":message}` |
| `Storage(msg)` | 500 | `{"_tag":"UnknownError","message":msg}` |

  `e.status_code()` supplies the numeric status for the first four. Do **not** upsert or
  hydrate on `Err` — storage guarantees nothing was created, tests assert the 404s.
  A non-object/invalid JSON body from axum's `Json` extractor yields axum's default
  400/422 before storage — acceptable; test payloads are always JSON objects.

### `GET /api/experimental/session/{sessionID}/export`

- `db.export_session(&id)`: `Some(v)` → `200 {"data": v}` (`v = {info, messages}`,
  upstream `SessionTransfer.Data`); `None` → `404 {"_tag":"SessionNotFoundError","sessionID":id, …}`
  mirroring `get_session`. Use the DB directly (import/create/fork all persist there);
  engine memory is not needed.
- `?sanitize=true`: not implemented in storage (see divergence note). This test file
  never passes it; either ignore the query for now (documented gap) or redact in-handler.

Existing `GET /api/session/{sessionID}/message?order=asc` already returns DB ASC
`(time_created, id)` via `engine.messages` fallback, which satisfies the legacy test
once import stores upgraded rows — no main.rs change needed there.

## Tests

New/updated storage unit tests (in `src/storage.rs`): `import_rejects_existing_session_id`
(+ anyhow downcast), `import_rejects_repeated_message_ids`, `import_rejects_message_id_owned_by_another_session`
(now asserts `MessageConflict`/409), `import_rejects_invalid_message_without_creating_session`
(asserts `["messages"][0]` pointer), `import_rejects_missing_and_self_parent`,
`import_preserves_existing_parent`, `import_upgrades_legacy_messages` (verbatim upstream
payload), `import_drops_unsettled_and_conflicts_only_on_settled` (+ export filter),
`import_location_override`, roundtrip updated for restamped `time.updated`.

## Verification status

- Shim rerun after storage changes: still **0/7, all 405** — expected: the prebuilt
  binary has no import/export routes and no cargo build was run in this session
  (per session constraints), so the new storage code is not yet in any binary.
- `rustfmt --edition 2024 --check src/storage.rs`: clean (parses + formatted).
  Storage code was **not compiled or unit-tested here** (no-cargo constraint; no dep
  rlibs present for a standalone rustc check). Integrator must run:
  `cargo test storage` (or the repo's usual build), wire the routes above, rebuild,
  restart on 14502 with a fresh DB, rerun the shim (expect 7/7), and un-ignore the
  `import_*_pending` skeletons in `tests/official_session2.rs`.
