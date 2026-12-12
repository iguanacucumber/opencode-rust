# Round 6 subagent 23/24 — session revert (engine slice, `src/session.rs`)

Scope owned: `src/session.rs` only. No cargo run (brief). All HTTP wiring
is main's — spec below. Storage dependency landed during this slice:
`Db::set_revert(&self, session_id, revert: Option<&Value>)`
(`src/storage.rs:982`, subagent 4) — called, see below.

## What landed

New `SessionError` variants (top of `src/session.rs`, with `Display`):

- `MessageNotFound(String)` — payload is the **message id only**; session
  id must come from the request path when rendering (see wiring).
- `NoRevertStaged` — `commit_revert` with nothing staged.

New appended `impl Engine` block just before `#[cfg(test)]` (isolated from
the inbox slice's edits):

- `pub fn stage_revert(&self, id: &str, message_id: &str) -> Result<Value, SessionError>`
  - Session check first (`find_info` → `NotFound(id)`), then
    `ensure_loaded`, then boundary must exist in `durable_messages(id)`
    (rowid/insertion order, memory-only messages appended) else
    `MessageNotFound(message_id)`. A failed stage leaves any previously
    staged boundary untouched.
  - Stores `info["revert"] = {"messageID": message_id}` via the existing
    `update_info` (memory + `upsert_session`, `session.updated` event)
    **and** `db.set_revert(id, Some(&revert)).ok()`. Re-staging replaces
    (moves) the boundary. No messages removed, no files touched.
  - Emits bus + DB-recorded `session.revert.staged` with data
    `{"sessionID": id, "revert": {...}}` (spec event `data` shape).
  - Returns the revert value itself.
- `pub fn clear_revert(&self, id: &str) -> Result<Value, SessionError>`
  - `NotFound(id)` for unknown sessions. Removes `revert` key via
    `update_info` + `db.set_revert(id, None).ok()` (the explicit call is
    required: upsert coalesces null `revert_json`, so upsert alone never
    clears). Messages untouched. **Idempotent** — nothing staged is `Ok`,
    no event. Otherwise emits `session.revert.cleared` `{"sessionID": id}`.
  - Returns updated session info (no `revert` key) — HTTP layer discards.
- `pub fn commit_revert(&self, id: &str) -> Result<Value, SessionError>`
  - `NotFound(id)` unknown session; `NoRevertStaged` when
    `info.revert.messageID` absent; `MessageNotFound(message_id)` when the
    staged boundary no longer exists in durable messages (state left
    untouched so caller can clear/re-stage).
  - **Inclusive boundary**: keeps durable messages `..=boundary`, deletes
    all later ones. To end *before* a message, stage its predecessor.
  - DB truncation in `truncate_messages_after` (storage has no truncate
    fn): via pub `Db::conn` — `DELETE FROM messages WHERE session_id=?1
    AND rowid>?2` using the boundary row's rowid (also drops id-less
    later rows); fallback, boundary only in memory: delete each dropped
    id. Memory: `state.messages` replaced with the kept durable slice.
  - Then clears revert state (as `clear_revert`), emits
    `session.revert.committed` `{"sessionID": id, "to": message_id}`.
  - Returns updated session info — HTTP layer discards (204).

Tests (appended at end of `mod tests`, fixture `engine_with_fixture`):
`revert_stage_and_clear_round_trip`, `revert_commit_truncates_after_boundary`,
`revert_commit_errors_leave_state_untouched`. Cover: exact shape,
memory+DB persistence/clearing, re-stage moves boundary, error precedence,
inclusive truncation in memory **and** DB (`list_messages_durable`),
last-message commit keeps all, vanished-boundary commit leaves state.

## Wire shape notes (verified against `docs/spec/openapi.json`)

- `Session.Revert`: `{messageID}` required; optional `partID`, `snapshot`,
  `files: FileDiff.Info[]`; `additionalProperties: false`. **No `type`
  field** (not `"staged"`). Engine stores/returns exactly `{"messageID"}` —
  matches existing `types::revert_wire(_, msg)` (`src/types.rs:701`, which
  deliberately drops its `state` arg). Main may pass the engine return
  through `revert_wire("staged", id)` or emit verbatim; identical output.
- `Session.Info.revert` uses the same schema; `types::session_info_wire`
  already allows the `revert` key (`src/types.rs:312`), so staged state
  surfaces on session GET/list with no extra work.
- Events: `session.revert.staged {sessionID, revert}`,
  `session.revert.cleared {sessionID}`, `session.revert.committed
  {sessionID, to}` — engine already emits/records these; main must not
  re-emit. (Engine also emits `session.updated` via `update_info` on every
  stage/clear/commit — same as `patch_session`/`move_session` today.)

## Main wiring spec (`src/main.rs` — routes do not exist yet)

Routes (all currently absent; spec `docs/spec/openapi.json`):

| Route | Success | Body |
|---|---|---|
| `POST /api/session/{sessionID}/revert/stage` | `200 {"data": <Session.Revert>}` | req `{messageID, files?}` — `files` boolean accepted, **ignored** by engine (no file apply/snapshot in this slice; do not fabricate `files[]` in the stored revert) |
| `DELETE /api/session/{sessionID}/revert` | `204` | — |
| `POST /api/session/{sessionID}/revert/commit` | `204` | — |

Error mapping, following existing `main.rs` patterns (`patch_session` /
`session_move` at ~:317–346):

- `SessionError::NotFound(id)` → `404` `not_found("SessionNotFoundError",
  "sessionID", &id)` (all three routes).
- `SessionError::MessageNotFound(message_id)` (stage + commit) → `404`
  `MessageNotFoundErrorEncoded` =
  `{"_tag":"MessageNotFoundError","sessionID":<path id>,"messageID":<payload>,"message":...}`.
  `types::not_found` is single-id only — build the JSON inline (message
  text free-form, e.g. `format!("message not found: {message_id}")`), or
  extend `types.rs` with a two-id helper if preferred.
- `SessionError::NoRevertStaged` (commit only) → spec lists only
  `SessionNotFoundError` 404 + `SessionBusyError` 409 for commit; map to
  `400` `invalid_request(&e.to_string())` (falls out of the existing
  `Err(e)` arm if main keeps the catch-all).
- Missing/invalid `messageID` in stage body → `400`
  `invalid_request("missing messageID")` before calling the engine
  (mirror `session_move`'s missing-directory guard).
- `409 SessionBusyError`: spec advertises it on all three routes, but
  engine has no busy check in this slice (busy tracking is HTTP-side/
  execution state). If main already has a busy gate used by prompt, apply
  it before these calls; otherwise leave unimplemented — do not block
  wiring on it.
- Exhaustive matches on `SessionError` elsewhere need the two new variants
  (current `main.rs` matches are non-exhaustive with catch-alls — checked,
  no compile break expected beyond intended new arms).

Sketch (stage handler; clear/commit analogous, return `NO_CONTENT`):

```rust
async fn session_revert_stage(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let Some(message_id) = body.get("messageID").and_then(|v| v.as_str()).map(|x| x.to_string()) else {
        return (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request("missing messageID"))).into_response();
    };
    match s.engine.stage_revert(&id, &message_id) {
        Ok(revert) => Json(json!({"data": revert})).into_response(),
        Err(session::SessionError::NotFound(mid)) => (
            StatusCode::NOT_FOUND,
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", &mid)),
        ).into_response(),
        Err(session::SessionError::MessageNotFound(mid)) => (
            StatusCode::NOT_FOUND,
            Json(json!({"_tag": "MessageNotFoundError", "sessionID": id, "messageID": mid, "message": format!("message not found: {mid}")})),
        ).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}
```

Register routes next to the other `/api/session/{id}/...` routes in
`main.rs` (check current router construction; `session_move` is the model).

## Known limitations (deliberate, this slice)

- `files: true` on stage is not applied: no snapshot/file-diff capture in
  engine; stored revert has no `files`/`snapshot`/`partID`. Stage/commit
  only truncate the transcript.
- Boundary is inclusive (boundary message kept). If upstream tests expect
  exclusive (revert *to before* the named message), that is a one-line
  change in `commit_revert` (`durable[..boundary]`) plus test updates —
  flag it rather than silently assuming; upstream `session.revert.committed`
  event field is named `to`, consistent with inclusive here.
- DB truncation/write failures are swallowed (`.ok()`), matching
  `push_message` precedent; a failed delete would resurrect truncated
  messages from DB on restart while memory stays truncated.
- No busy/cancelled check in engine (see 409 note for main).
