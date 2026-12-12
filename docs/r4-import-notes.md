# R4 session-import — the 1 failure in 6/7 (root cause: shared-DB id collision, not storage/HTTP)

Round 4 subagent 4/12. Owned: `src/storage.rs` only (+ this doc). Shim run own port
**14604**, own DB `/tmp/opencode/r4-4.db`, `nice -n 10`, **no cargo** (existing binary
`target/debug/opencode-rust`, built 20:42 — after the then-current `storage.rs` 20:33 /
`main.rs` 20:34, so it includes the R3 import/export implementation).

## Verdict

The single failure is **not a storage bug, not an export-shape bug, and not sanitize**.
It is a shim-isolation artifact: on the shared persistent DB, `message.test.ts` stores a
message with id **`msg_compaction`** before `session-import.test.ts` runs, and the legacy
test's import payload contains the same id. Correct upstream semantics (global message-id
conflict) then reject the import with 409. Upstream never sees this because every test
gets a fresh `:memory:` DB (`database: { path: ":memory:" }` in both files' setups).

No `storage.rs` or `main.rs` change fixes the sequential shared-DB run without breaking
upstream parity (see "Why no storage fix" below). The real fix is harness isolation:
fresh DB (server restart) per test file in `scripts/upstream-a.sh` / `r4-run.sh`.

## Evidence (all reproduced this session, port 14604)

| Run | DB state | Result |
|---|---|---|
| `session-import.test.ts` alone on fresh DB | clean | **7 pass / 0 fail**, 36 expect() (`/tmp/opencode/r4-4-fresh.log`) |
| `message.test.ts`, then `session-import.test.ts`, same server/DB | `msg_compaction` pre-stored by message.test | **6 pass / 1 fail**, 34 expect() (`/tmp/opencode/r4-4-after-message.log`) |
| `session-import.test.ts` again on same DB | all its fixed ids pre-stored | 5 pass / 2 fail (legacy + clone) (`/tmp/opencode/r4-4-session-import-2.log`) |

`message.test.ts` itself shows the same artifact intra-file on a shared DB: 1 pass / 1 fail,
because its second test's setup re-imports the same fixed message ids.

### Failing case and assertion

- Test: `upgrades native data in transcripts exported before v2.1`
  (`packages/server/test/session-import.test.ts:54-112`).
- Assertion: the shared `setup` helper at `:26`, `expect(response.status).toBe(status)`
  with expected **200**, received **409**, on
  `POST /api/experimental/session/import` carrying the pre-v2.1 payload
  (`msg_legacy`, **`msg_compaction`**, `msg_moved`). The test aborts there, before its
  `toMatchObject` read-back assertions (`:97-111`) — so the legacy-upgrade assertions
  themselves are not what fails; on a fresh DB they all pass.
- Direct HTTP probe on the polluted DB reproduced the exact wire shape, which already
  matches upstream (`server/src/handlers/session.ts:165-173` → `main.rs:session_import`):
  `409 {"_tag":"ConflictError","resource":"<destination id>","message":"Session messages already exist: <destination id>"}`
  and the destination session is correctly not created (`GET` → 404 `SessionNotFoundError`).

### Collision proof

- `message.test.ts:22` defines `{id: "msg_compaction", summary: "Conversation summary", time.created: 700}`
  and `:50-51` imports it under a session titled "Message filtering".
- `scripts/upstream-a.sh` order: `message` (FILES line 34) runs **before**
  `session-import` (line 41) against one server / one DB file.
- SQLite readback after the sequence: `messages.msg_compaction` owner
  `ses_d94d6eb2dffew1yr5IvA7w8XDg`, that session's title is `Message filtering`, stored
  summary `Conversation summary` — i.e. the message.test row, not the legacy-test row.

### Upstream semantics (why 409 is correct)

`packages/core/src/session/transfer.ts:83-95`: settled message ids repeated in the
payload **or present anywhere in `SessionMessageTable`** → `MessageConflictError`
(destination session never created). `src/storage.rs` `Db::import_session_at` implements
exactly this (payload-duplicate check, then global owner check under the messages PK).
The passing clone test (`session-import.test.ts:115-137`, expects 409 + `resource: clone`
when `msg_clone_source` exists under a *different* session) depends on the global scope.

## Why no storage fix

- Per-session conflict scoping → clone test breaks (would be 200, expected 409).
- "Allow if identical content" → upstream does no content comparison, and the two
  `msg_compaction` payloads differ anyway (`Conversation summary`/t700 vs
  `Summary` + `recent`/`providerState`/t3).
- Replace/delete existing → violates "destination not created" assertions in three tests.

Reordering files in `upstream-a.sh` only moves the failure: `session-import` before
`message` still leaves message.test's second test colliding with its own first import
(and with the legacy `msg_compaction`). Per-file fresh DB is the correct harness fix;
expected result then: session-import **7/7 within the full sequence**.

## HTTP-layer gap that does exist (separate from this failure): `?sanitize=true` ignored

`session-import.test.ts` never passes `sanitize` (its only export call, `:124`, is plain),
so this is **not** the 6/7 failure. But it is a real parity gap: probe
`GET /api/experimental/session/{id}/export?sanitize=true` → 200 with **unredacted** data,
because `src/main.rs` `session_export` (line 417 at time of writing) takes only
`Path(id)` and never reads the query.

Exact handler change needed (integrator, `src/main.rs` — not owned here):

```rust
async fn session_export(State(s): State<AppState>, Path(id): Path<String>, axum::extract::RawQuery(raw): axum::extract::RawQuery) -> impl IntoResponse {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let sanitize = matches!(query_one(&pairs, "sanitize").as_deref(), Some("true" | "1"));
    match s.engine.db.export_session_sanitized(&id, sanitize) {
        Ok(Some(data)) => Json(json!({"data": data})).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::err_body("UnknownError", &e.to_string(), vec![]))).into_response(),
    }
}
```

`parse_raw_query`/`query_one` already exist in `main.rs` (lines 102/115, same pattern as
`session_messages`). Upstream query is `sanitize: BooleanFromString` optional
(`protocol/src/groups/session.ts:251`), handler forwards it to `transfer.export`
(`server/src/handlers/session.ts:183`).

## Storage change made (`src/storage.rs`)

Added the sanitize implementation the handler above needs; existing signatures unchanged:

- `export_session(&self, id)` — now delegates to `export_session_sanitized(id, false)`;
  output identical to before.
- `pub fn export_session_sanitized(&self, id: &str, sanitize: bool)` (storage.rs:786) —
  same `{info, messages}` settled-ASC export; when `sanitize`, applies a port of upstream
  `sanitize`/`sanitizeMessage`/`redact`/`metadata` (`core/.../transfer.ts:233-392`) to the
  returned copy only (stored rows untouched): session title/metadata/location.directory
  (`/<redacted>`)/revert files; per-message metadata; user text + files (data cleared,
  source → inline, name/description/mention redacted) + agents + skills; synthetic/system/
  skill text; shell command/output; assistant text/reasoning/tool content text + `native`
  → `{redacted: …-native:<id>}` + tool state (streaming input text, running
  input/metadata objects, completed/other input/content/metadata); compaction summary +
  completed `native` (failed: metadata only). Whitespace-only strings pass through
  unchanged, per upstream `redact`. Schemaless-defensive: unexpected field types left as
  stored, missing fields stay missing.
- New unit test `export_sanitized_redacts_text_and_metadata` (storage.rs:1438) covering
  the above + `sanitize=false` ≡ `export_session` + missing session → `None`.

This change does **not** alter the 6/7 result (by design — see verdict).

## Verification status / integrator checklist

- Shim (pre-existing binary, port 14604, fresh DB each server start):
  session-import alone **7/7**; message→session-import same DB **6/7** with the exact
  failure above. Server killed after runs; port 14604 verified free.
- `rustfmt --edition 2024 --check src/storage.rs`: **clean**.
- **Not compiled or unit-tested here** (no-cargo session constraint): the new storage code
  is not in `target/debug/opencode-rust`. Integrator must:
  1. `cargo test storage` (expect `export_sanitized_redacts_text_and_metadata` + all R3 import tests pass),
  2. apply the `session_export` handler change above, `cargo build`,
  3. rerun shim: fresh-DB session-import alone → 7/7; `?sanitize=true` export → redacted;
     message→import sequence → still 6/7 until `upstream-a.sh`/`r4-run.sh` restart the
     server with a fresh DB per file, after which → 7/7.
