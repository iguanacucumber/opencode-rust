# Official session tests — wiring notes

Tests: `tests/official_session.rs` (port 14211), translating upstream
`packages/server/test/session-{create,update,delete-interactions,unarchive}.test.ts`.
Assertions follow upstream expectations, not current Rust behaviour.
This round changed only `src/session.rs`, the test file, and this doc.
`src/main.rs` / `src/storage.rs` were not edited; the changes below are
requested from whoever owns them. None of the tests below pass fully
until items 1–3 land (itemised per test at the end).

Upstream semantics relied on (verified in
`packages/server/src/handlers/session.ts` and `packages/core/src/session.ts`):

- Create with `parentID`: parent must exist, else
  `404 {"_tag":"SessionNotFoundError","sessionID":<parentID>}`. The child
  takes the parent's `location` (a supplied `location` is dropped by the
  handler), and inherits `metadata`/`permissions` when not supplied.
  Upstream does not inherit `agent`/`model`; `session.rs` now inherits
  them only as a fallback when the caller omits them (explicit wins),
  per this round's brief.
- List: `?parentID=<id>` children only, `?parentID=null` roots only,
  absent = all. `?archived=true|false` filters; absent = both
  (protocol doc: "Omit to include both").
- PATCH `/api/session/{id}` -> `204`: `title`, `metadata` (replace),
  `permissions` (replace, `Permission.Ruleset`), `archived`
  (`true` stamps `time.archived`, `false` removes it; repeating the
  current state is a no-op). Empty `title:""` generates a title
  upstream; the engine currently stores `""` — generation is future work.
- Prompt / shell / synthetic never unarchive.
- Remove: parent row deleted first, then children recursively.

## Done in `src/session.rs`

- `SessionError::NotFound(String)` — maps to the 404 body above.
- `CreateSessionInput { parent_id, location, agent, model, title,
  metadata, permissions }` + `Engine::create_session_with(...) ->
  Result<Value, SessionError>`. Parent lookup via memory then
  `Db::get_session`. Child inherits parent `location`/`directory`,
  `agent`, `model`, `metadata`, `permissions`, `projectID` as fallbacks;
  stores `parentID` in info. Legacy `create_session(agent, model, title)`
  kept, delegating with no parent.
- `ParentFilter::{Any, Root, ChildrenOf(id)}` +
  `Engine::list_filtered(parent, archived: Option<bool>)`;
  `list()` = `list_filtered(Any, None)`. Archived = `time.archived`
  present and non-null.
- `Engine::patch_session(id, &Value)` handling `title`, `metadata`
  (replace), `permissions` (replace), `agent`, `model`, `archived`
  (stamps/removes `time.archived`, idempotent stamp), then
  `db.set_archived(id, want)` so the DB archive flag follows.
  `archive()` / `unarchive()` / `set_archived()` wrappers added.
  `run_prompt` and `add_synthetic` never touch archived state.
- `Engine::delete` now cascades to children recursively (parent first)
  and returns `true` for DB-only sessions too.

## Requested `src/main.rs` changes

### 1. `create_session` — parse `parentID`/`location`/`metadata`/`permissions`, map 404

Replace the handler body (keep `Option<Json<Value>>`):

```rust
async fn create_session(State(s): State<AppState>, body: Option<Json<Value>>) -> impl IntoResponse {
    let b = body.map(|j| j.0).unwrap_or(json!({}));
    let input = session::CreateSessionInput {
        parent_id: b.get("parentID").and_then(|v| v.as_str()).map(|x| x.to_string()),
        location: b.get("location").cloned(),
        agent: b.get("agent").and_then(|v| v.as_str()).map(|x| x.to_string()),
        model: b.get("model").cloned(),
        title: b.get("title").and_then(|v| v.as_str()).map(|x| x.to_string()),
        metadata: b.get("metadata").cloned(),
        permissions: b.get("permissions").cloned(),
    };
    match s.engine.create_session_with(input) {
        Ok(info) => Json(json!({"data": info})).into_response(),
        Err(session::SessionError::NotFound(id)) => (
            StatusCode::NOT_FOUND,
            Json(json!({"_tag": "SessionNotFoundError", "sessionID": id})),
        )
            .into_response(),
    }
}
```

### 2. `list_sessions` — honour `?parentID=` / `?archived=`

Add `Query` to the `axum::extract` import, then:

```rust
async fn list_sessions(
    State(s): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    let parent = match q.get("parentID").map(|v| v.as_str()) {
        None => session::ParentFilter::Any,
        Some("null") => session::ParentFilter::Root,
        Some(id) => session::ParentFilter::ChildrenOf(id),
    };
    let archived = match q.get("archived").map(|v| v.as_str()) {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    Json(json!({"data": s.engine.list_filtered(parent, archived), "cursor": {"previous": null, "next": null}}))
}
```

### 3. `patch_session` — delegate to `Engine::patch_session`

Replace the direct `sessions` map mutation (which also misses DB-only
sessions and ignores `metadata`/`permissions`/`archived`):

```rust
async fn patch_session(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    match s.engine.patch_session(&id, &body) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(session::SessionError::NotFound(id)) => (
            StatusCode::NOT_FOUND,
            Json(json!({"_tag": "SessionNotFoundError", "sessionID": id})),
        )
            .into_response(),
    }
}
```

Also add `"sessionID": id` to the existing `get_session` 404 body for
the same shape.

### 4. Session shell/synthetic routes (for the unarchive tests)

No `POST /api/session/{sessionID}/shell|synthetic` routes exist yet.
Minimal wiring (real shell execution is separate work; neither may
clear `archived`):

```rust
async fn session_shell(State(s): State<AppState>, Path(id): Path<String>, _body: Json<Value>) -> impl IntoResponse {
    if s.engine.get(&id).is_none() {
        return (StatusCode::NOT_FOUND, Json(json!({"_tag": "SessionNotFoundError", "sessionID": id}))).into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn session_synthetic(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Value>) -> impl IntoResponse {
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
    match s.engine.add_synthetic(&id, text) {
        Ok(msg) => Json(json!({"data": msg})).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, Json(json!({"_tag": "SessionNotFoundError", "sessionID": id}))).into_response(),
    }
}
```

Register `.route("/api/session/{sessionID}/shell", post(session_shell))`
and `.route("/api/session/{sessionID}/synthetic", post(session_synthetic))`.
`POST .../prompt` already exists and does not unarchive.

### 5. Delete must clear pending form/permission interactions (`src/routes_misc.rs`)

Requested from the `routes_misc.rs` owner (not applied here):

- Add a forms store next to `PERMISSION_REQUESTS`:
  `POST /api/session/{sessionID}/form {title, fields}` ->
  `200 {"data": {"id": ..., "sessionID": ..., "title": ..., "fields": [...]}}`,
  `GET /api/session/{sessionID}/form`, and make `GET /api/form` return
  the pending forms (currently a `stub_get!(list_forms, json!([]))`).
- Add `pub fn purge_session_interactions(session_id: &str)` retaining
  only entries whose `sessionID != session_id` in both stores.
- In `main.rs::delete_session`, after `engine.delete(&id)` succeeds,
  call `routes_misc::purge_session_interactions(&id)` before returning
  `204`. Upstream allows async settlement, hence the test polls ≤1s.

## Known `src/storage.rs` limitation (not edited here)

The `sessions` table has no `parent_id` / `location` / `metadata` /
`permissions` columns, and `session_from_row` cannot reconstruct them,
so those fields survive only in memory until restart. Also
`list_sessions` hardcodes `archived = 0`, so `?archived=true` cannot
see DB-only archived sessions. Durable parity needs columns
(`parent_id`, `location_json`, `metadata_json`, `permissions_json`,
`time_archived`) and a parameterised list — filed here, not done.

## Expected test status before items 1–5 land

- `create_child_at_parent_location_and_lists_under_parent` — FAIL
  (main ignores `parentID`/`location`).
- `create_child_of_missing_parent_returns_session_not_found` — FAIL (200 today).
- `create_child_inherits_agent_and_model_unless_supplied` — FAIL on the
  inheritance half (explicit half already passes).
- `list_parent_filter_root_and_children` — FAIL (no query parsing).
- `patch_updates_title_metadata_and_permissions` — FAIL on
  metadata/permissions (title already passes via today's handler).
- `patch_archives_and_unarchives` — FAIL (`archived` ignored today).
- `patch_missing_session_returns_session_not_found` — passes today.
- `prompt_shell_synthetic_leave_archived_session_archived` — FAIL at
  the archived precondition (PATCH), and shell/synthetic have no routes.
- `delete_session_leaves_no_pending_form_or_permission` — FAIL at form
  creation (no route; permission half already works).
- `delete_parent_deletes_children` — FAIL (children never linked today;
  engine cascade is ready).
