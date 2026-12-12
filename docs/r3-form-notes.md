# Round 3 — session forms + delete-interactions spec

Scope: upstream `session-form.test.ts` (1 test) + `session-delete-interactions.test.ts`
(1 test) via shim, against current Rust binary (prebuilt `target/debug/opencode-rust`, no cargo run).

Owns: this doc + `tests/official_session2.rs` un-ignore/addition only.
`src/routes_misc.rs` / `src/main.rs` / `src/session.rs` NOT edited here — snippets below are paste-ready for their owners.

Upstream sources (read fully):
`packages/server/test/session-form.test.ts`, `session-delete-interactions.test.ts`,
`session-{instances,move-interactions}.test.ts` + `fetch.test.ts:570-632` (form slices),
`fixture/interactions.ts`, `src/handlers/{session.ts,form.ts}`, `src/middleware/form-location.ts`,
`src/location.ts`, `packages/protocol/src/groups/{session.ts:98-103,853-933,form.ts}`,
`packages/protocol/src/errors.ts`, `packages/schema/src/form.ts`, `packages/core/src/form.ts`.

## Shim run (verbatim first failures)

Server: `OPENCODE_RUST_PORT=14506 OPENCODE_RUST_DB=/tmp/opencode/r3form.db ./target/debug/opencode-rust` (own port/DB).

```bash
cd /tmp/opencode/upstream/packages/server
RUST_TEST_URL=http://127.0.0.1:14506 nice -n 10 bun run ../core/script/test.ts \
  test/session-form.test.ts test/session-delete-interactions.test.ts
# 0 pass / 2 fail
```

### 1. `session-form.test.ts` — fails at `:36`, first expect

```ts
expect(yield* request(`/api/session/${orphan}/form`)).toEqual({ status: 200, body: { data: [] } })
// Received body has extra key — session list is location-wrapped in Rust:
{ "data": [],
  "location": { "directory": "/home/user/projects/opencode-rust" } }
```

Root cause (only blocker for this file): `session_forms` (`src/routes_misc.rs:871-874`) returns
`located(...)` = `{location,data}`. Upstream session-scoped success schema is plain
`{data: Form.Info[]}` (`protocol/groups/session.ts:853-856`) — no `location`.
Global `GET /api/form` DOES use `Location.response` (`groups/form.ts:14`), so `located` is
correct there and must stay. Create+list shapes otherwise match internally
(both carry same entry incl. Rust-only `time` — see §4).

### 2. `session-delete-interactions.test.ts` — fails before any form/permission/delete call

```
TimeoutError: Operation timed out after '5s'
(fail) leaves no pending form or permission after deleting a session [5003.15ms]
```

Fails at test `:19` `waitForAskPermission(request, headers)` (`fixture/interactions.ts:40-55`):
polls `GET /api/agent` until build agent has `{action:"shell", resource:"*", effect:"ask"}`
(from per-test `config.content` in `options`, interactions.ts:6). Shim discards per-test config
(shared server); Rust agent list returns
`build.permissions=[{action:"*",effect:"allow",resource:"*"}]` (probe-verified). So poll never
succeeds → 5s timeout. Classification: shim isolation (B), **not** a purge/form bug.
Manual black-box replay of the rest of the test (§5) passes today.

## Upstream contract (exact)

### Routes

| Method + path | Success | Errors (status `_tag`) |
|---|---|---|
| `GET /api/form` (global) | `200 {location:{directory,…}, data:Info[]}` pending only, all sessions in location | — (location mw) |
| `GET /api/session/:sessionID/form` | `200 {data:Info[]}` pending only, **no `location`** | `404 SessionNotFoundError` |
| `POST /api/session/:sessionID/form` | `200 {data:Info}` | `404 SessionNotFoundError`, `409 ConflictError`, `400 InvalidRequestError` |
| `GET /api/session/:sessionID/form/:formID` | `200 {data:Detail}` = Info + `state` | `404 SessionNotFoundError`, `404 FormNotFoundError` |
| `POST /api/session/:sessionID/form/:formID/reply` | `204` empty | `404 SessionNotFoundError`, `404 FormNotFoundError`, `409 FormAlreadySettledError`, `400 FormInvalidAnswerError` |
| `DELETE /api/session/:sessionID/form/:formID?message=<string>` (cancel) | `204` empty | `404 SessionNotFoundError`, `404 FormNotFoundError`, `409 FormAlreadySettledError` |

Source: `groups/session.ts:853-933` (identifiers `session.form.{list,create,get,reply,cancel}`;
cancel is DELETE with optional `message` **query** param `:915-923`, not a body),
`groups/form.ts:12-15`, handlers `handlers/session.ts:715-783`, global `handlers/form.ts:8-14`.

### Schemas (`schema/form.ts`, `groups/session.ts:98-103`)

```jsonc
Info   = { id: "frm_…",            // Form.ID: string starting "frm_" (:8-14)
           sessionID: string,      // plain string; sentinel "global" allowed (MCP elicitation, below)
           title: string,
           metadata?: { [k:string]: unknown },
           fields: Field[] }       // NonEmptyArray (:122); NO time field
Field  = { key: string, title?, description?, required?: bool, hidden?: bool,
           when?: [{key, op:"eq"|"neq", value:string|number|boolean}],
           type: "string"|"number"|"integer"|"boolean"|"multiselect"|"external", …per-type }
  string:      { format?:"email"|"uri"|"date"|"date-time", minLength?, maxLength?, pattern?,
                placeholder?, default?:string, options?:Option[], custom?:bool }
  number/integer: { minimum?, maximum?, default?:number }
  boolean:     {}
  multiselect: { options:Option[] (required), minItems?, maxItems?, custom?, default?:string[] }
  external:    { url:string (required), title?, description? }   // no when/required semantics
Option = { value:string, label:string, description? }
State  = {status:"pending"} | {status:"answered", answer:Answer} | {status:"cancelled", message?:string}
Answer = { [fieldKey:string]: string|number|boolean|string[] }
Reply payload (POST …/reply) = { answer: Answer }        // schema/form.ts:168-171
Create payload = { id?: "frm_…", title: string, metadata?, fields: Field[] }  // groups/session.ts:98-103
```

### Error bodies (flat TaggedError fields; `protocol/errors.ts`)

```jsonc
404 {"_tag":"SessionNotFoundError","sessionID":"…","message":"Session not found: …"}        // :156-163, handlers/session-error.ts:7-12
404 {"_tag":"FormNotFoundError","id":"frm_…","message":"Form not found: frm_…"}              // :244-251, handlers/session.ts:35-37
409 {"_tag":"FormAlreadySettledError","id":"…","message":"Form already settled: …"}          // :253-260, core/form.ts:47-53
400 {"_tag":"FormInvalidAnswerError","id":"…","message":"<validation msg>"}                  // :262-269, core/form.ts:63-66
409 {"_tag":"ConflictError","resource":"<id>","message":"Form already exists: <id>"}         // :47-54 via handlers/session.ts:736; core/form.ts:55-61
400 {"_tag":"InvalidRequestError","message":"<msg>","field":"fields"}                        // :11-19 via handlers/session.ts:738 (create-time field validation)
```

(Rust local convention also adds `"name":<_tag>` + nested `"data":{…}` duplicating flat fields —
see existing `permission_not_found` `routes_misc.rs:459-471`. Load-bearing fields for upstream
clients/tests: `_tag`, status, `id`/`sessionID`/`resource`/`field`, `message`.)

### Semantics / check order (`core/form.ts`, `handlers/session.ts`, `middleware/form-location.ts`)

1. **Session gate (middleware, all session-form routes):** `sessionInfo` lookup
   (`location.ts:50-55`). Missing session → `404 SessionNotFoundError` (before handler).
   Malformed (non-`ses_`) id → `400 InvalidRequestError{field:"sessionID"}` (stretch; tests use `ses_…`).
   **Exception:** `sessionID=="global"` skips lookup — MCP elicitation sentinel
   (`form-location.ts:27-33`; exercised `fetch.test.ts:610-632`: POST/GET `/api/session/global/form` → 200).
2. **Deleted-location LIST special case:** `GET …/form` only — if session exists but its
   Location is not live, return `200 {data:[]}` WITHOUT booting (`form-location.ts:38-39`).
   This is the `session-form.test.ts:36` orphan case. Other routes go through `instances.provide`
   (+ `DirectoryNotFound → LocationNotFoundError 404` mapping, `location.ts:19-33`).
3. **Owned-form gate (get/reply/cancel):** `requireOwnedForm` (`handlers/session.ts:65-70`):
   missing **or foreign** (exists under another session) → identical `404 FormNotFoundError`.
   Foreign reply/cancel must NOT settle the entry (`session-instances.test.ts:297-318` asserts still pending).
4. **Create:** duplicate id (any entry in location cache, incl. settled-retained) → `409 ConflictError`
   checked BEFORE field validation (`core/form.ts:129-133`). Invalid fields → `400 InvalidRequestError{field:"fields"}`.
   Missing/absent-templated payload fields fail HttpApi payload decode → `400 InvalidRequestError` at framework level.
5. **Lifecycle/state:** entry starts `{status:"pending"}`. `reply` → `{status:"answered",answer}`
   then resolves asker; `cancel` → `{status:"cancelled",message?}`. Settled entries are **retained**
   (10-min TTL; pending = ∞, `core/form.ts:111-118,182-215`): `GET` still returns Detail with terminal
   state; second reply/cancel → `409 FormAlreadySettledError`. Lists (session + global) filter pending only
   (`core/form.ts:170-176`). Reply check order: settled (409) **before** answer validation (400).
6. **Answer validation** (`core/form.ts:244-365`, messages verbatim, mapped to `FormInvalidAnswerError`):
   unknown key → `Unknown form field: {k}`; external must be `true` → `External form field must be acknowledged: {k}`;
   missing required+active (`when` eq/neq vs answer, unanswered ref ⇒ inactive for both ops) →
   `Missing required form field: {k}`; answering inactive → `Form field is not active: {k}`;
   string: `Expected string…`, too short/long (`Form field is too short/long: {k}`), pattern
   (`…does not match pattern` / `…has invalid pattern`), email/uri/date/date-time
   (`Expected email/URI…`), closed options → `Invalid option for form field: {k}`;
   number/integer: `Expected number/integer…`, `…too small/large…`; boolean: `Expected boolean…`;
   multiselect: `Expected string array…`, `Too few/many selections…`, closed options → `Invalid option…`.
7. **Create-time field validation** (`core/form.ts:285-301`): empty → `Form must have at least one field`;
   dup key → `Duplicate form field key: {k}`; `when` must reference an **earlier** non-external field
   with type-matching value (closed options enforced) → `Form field condition must reference an earlier field: {k} -> {wk}` etc.
8. **Session delete settlement:** `SessionEvent.Deleted` → pending forms cancelled
   (`core/form.ts:230-236`). Observable HTTP result: lists no longer show them.

## Current Rust behavior (probe-verified, port 14506, prebuilt binary)

Routes today (`src/routes_misc.rs:910-912,867-895`, store `FORM_REQUESTS:56`):

| Call | Rust today | Upstream |
|---|---|---|
| `POST …/form {title,fields}` | `200 {data:{id:"form_…",sessionID,title,fields,"time":{created}}}` — id ignores client `id`, drops `metadata`, adds `time`, prefix **`form_` not `frm_`** | `200 {data:Info}` |
| `GET …/form` | `200 {location:{directory},data:[…]}` (all entries) | `200 {data:[…pending]}`, no location |
| `GET /api/form` | `200 {location,data:[…all]}` | `{location,data:[…pending]}` ✓ envelope |
| `GET …/form/:formID` | **`405` empty** (route is DELETE-only) | `200 {data:Detail}` / 404s |
| `POST …/form/:formID/reply` | **`405` empty** (no route) | `204` / 404/409/400 |
| `DELETE …/form/:formID?message=` | `204` **always** (missing/foreign/settled indistinguishable; row deleted; `message` ignored; no state kept) | `204` / 404 foreign, 409 settled |
| create/list for missing session | `200` (list returns any orphan rows; create succeeds) | `404 SessionNotFoundError` (`global` exempt) |
| validation | none: `fields:[]`, dup keys, `type:"bogus"`, missing `fields` all → `200` | `400 InvalidRequestError{field:"fields"}` |
| duplicate client id | ignored (fresh id generated) | `409 ConflictError{resource:id}` |

Exact probe bodies (abridged): create →
`{"data":{"fields":[{"key":"answer","type":"string"}],"id":"form_a7ml…","sessionID":"ses_…","time":{"created":…},"title":"Pick one"}}`;
get-one/reply → `405` with empty body; cancel-missing → `204`.

**Purge on session delete already works:** `purge_session_interactions` (`routes_misc.rs:862-865`,
retain-out both stores by `sessionID`) called from `delete_session` (`src/main.rs:249-256`, only on
successful delete → `204`; unknown id → `404 {_tag:"SessionNotFoundError",sessionID}`).
Probe: create form+permission → both in global lists → `DELETE /api/session/:id` → `204` →
global lists no longer contain ids (`/api/permission/request` = `{"data":[],"location":{…}}`),
session form list `data:[]`. Divergence vs upstream settlement-as-cancel: Rust rows are gone, so a
post-delete form GET is `404/405` rather than `…/cancelled` Detail — indistinguishable in practice
(session itself is gone → upstream middleware 404s first). **Keep purge as-is.**

## Delete-interactions test, line by line

| Upstream line | Expectation | Rust today |
|---|---|---|
| `:19` `waitForAskPermission` | poll `/api/agent` (x-opencode-dir header) ≤5s | **shim-blocked** (config discarded; build perm is `*/* allow`) — §shim #2 |
| `:21-22` create session `{location:{directory}}` + header | `data.id` | 200; header ignored (single-server), `location.directory` stored in session info ✓ |
| `:23-27` POST form | `200`, `data.id` | 200 ✓ (id `form_…`) |
| `:28-32` POST permission | `data.effect=="ask"`, `data.id` | 200 ✓ (routes_misc perms already parity here) |
| `:33-36` global lists (header) | `data:[{id}]` prefix matchObject | ✓ located envelope tolerated by `toMatchObject`; ids present |
| `:38` DELETE session | `204` | 204 ✓ + purge |
| `:40-41` `untilEmpty` global lists | `data:[]` (poll 20ms/1s) | ✓ immediately |

## Session-form test, line by line

| Upstream line | Expectation | Rust today |
|---|---|---|
| `:34-36` orphan (deleted dir) list | exactly `{status:200, body:{data:[]}}` | status ✓, **`location` extra ✗ (the shim failure)** |
| `:40-44` live create | `200` | ✓ |
| `:45-48` live list | exactly `{data:[created.data]}` | ✗ only due `location` wrapper (entry shapes currently identical create↔list) |

Minimal fix for this file alone: drop `located` in `session_forms`. Full parity additionally needs
`frm_` prefix, no `time`, state/get/reply/cancel, validation, session gate (§snippet) — required by
`session-instances` exact-equality (`{data:[entry.form]}`, `:291`) and generated-client `Form.ID` decode.

## Test-file changes made this round (`tests/official_session2.rs`)

- **Un-ignored** `session_form_deleted_and_live_location_pending` → `..._active`
  (create/list routes exist; assertions are contains-style so they pass Rust-current envelopes;
  upstream exact-equality still pending the `located` fix above).
- **Added** `session_delete_purges_pending_interactions_active` — black-box core of
  `session-delete-interactions.test.ts` minus `waitForAskPermission` seeding:
  create form+permission → global lists contain ids → `DELETE` session `204` → both global lists `data:[]`.
  Fresh server per test (existing `start_server` harness), so global-list emptiness is exact.
- Left ignored: `session_move_clears_source_interactions_pending` (no move route / per-location stores),
  `session_instances_http_isolation_skeleton` (form GET/reply still 405).
- No cargo run (per brief memory); file parse-checked with `rustfmt --emit stdout` exit 0 only.
  Equivalent requests replayed against prebuilt binary on :14506 (probe scripts in `/tmp/opencode/`, ephemeral).

## Paste-ready Rust (for `src/routes_misc.rs` owner; `main.rs` untouched)

Assumes existing items in file: `lock_forms`, `located`, `payload_error`, `string_array`,
`crate::types::{gen_id,now_ms}` (no regex crate in `Cargo.toml` — pattern check noted as stretch).

```rust
// --- form errors (mirror permission_not_found pattern, routes_misc.rs:459) ---

fn form_not_found(id: &str) -> (StatusCode, Json<Value>) {
    let m = format!("Form not found: {id}");
    (StatusCode::NOT_FOUND, Json(json!({
        "_tag": "FormNotFoundError", "name": "FormNotFoundError", "id": id,
        "message": m.clone(), "data": {"message": m, "id": id}})))
}
fn form_settled(id: &str) -> (StatusCode, Json<Value>) {
    let m = format!("Form already settled: {id}");
    (StatusCode::CONFLICT, Json(json!({
        "_tag": "FormAlreadySettledError", "name": "FormAlreadySettledError", "id": id,
        "message": m.clone(), "data": {"message": m, "id": id}})))
}
fn form_invalid_answer(id: &str, m: &str) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({
        "_tag": "FormInvalidAnswerError", "name": "FormInvalidAnswerError", "id": id,
        "message": m, "data": {"message": m, "id": id}})))
}
fn form_session_missing(s: &crate::AppState, session_id: &str) -> Option<(StatusCode, Json<Value>)> {
    if session_id == "global" || s.engine.get(session_id).is_some() { return None; }
    let m = format!("Session not found: {session_id}");
    Some((StatusCode::NOT_FOUND, Json(json!({
        "_tag": "SessionNotFoundError", "name": "SessionNotFoundError", "sessionID": session_id,
        "message": m.clone(), "data": {"message": m, "sessionID": session_id}}))))
}
// Entry = Info fields + internal "state". Strip state for Info responses.
fn form_info(e: &Value) -> Value {
    let mut c = e.clone();
    if let Some(o) = c.as_object_mut() { o.remove("state"); }
    c
}
fn form_detail(e: &Value) -> Value {
    let mut c = form_info(e);
    if let (Some(o), Some(st)) = (c.as_object_mut(), e.get("state")) { o.insert("state".into(), st.clone()); }
    c
}
fn form_is_pending(e: &Value) -> bool {
    e.pointer("/state/status").and_then(|v| v.as_str()) == Some("pending")
}
fn find_owned_form(session_id: &str, form_id: &str) -> Option<Value> {
    lock_forms().iter().find(|e| e.get("id").and_then(|v| v.as_str()) == Some(form_id)
        && e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id)).cloned()
}
```

```rust
// --- validation (core/form.ts:244-365, compact port; pattern regex = stretch, no regex dep) ---

fn form_validate_fields(fields: &Value) -> Option<String> {
    let Some(arr) = fields.as_array() else { return Some("fields must be an array".into()) };
    if arr.is_empty() { return Some("Form must have at least one field".into()); }
    let mut keys = std::collections::HashSet::new();
    let mut earlier: std::collections::HashMap<String, Value> = Default::default();
    for f in arr {
        let Some(key) = f.get("key").and_then(|v| v.as_str()) else {
            return Some("form field key is required and must be a string".into());
        };
        if !keys.insert(key.to_owned()) { return Some(format!("Duplicate form field key: {key}")); }
        let ty = f.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if !matches!(ty, "string"|"number"|"integer"|"boolean"|"multiselect"|"external") {
            return Some(format!("Unknown form field type: {ty}"));
        }
        if ty == "multiselect" && !f.get("options").is_some_and(|v| v.is_array()) {
            return Some(format!("Multiselect form field requires options: {key}"));
        }
        if ty == "external" { continue; }
        if let Some(whens) = f.get("when").and_then(|v| v.as_array()) {
            for w in whens {
                let wk = w.get("key").and_then(|v| v.as_str()).unwrap_or("");
                if !earlier.contains_key(wk) {
                    return Some(format!("Form field condition must reference an earlier field: {key} -> {wk}"));
                }
            }
        }
        earlier.insert(key.to_owned(), f.clone());
    }
    None
}

fn form_when_active(f: &Value, answer: &Value) -> bool {
    let Some(whens) = f.get("when").and_then(|v| v.as_array()) else { return true };
    whens.iter().all(|w| {
        let (Some(k), Some(wv)) = (w.get("key").and_then(|v| v.as_str()), w.get("value")) else { return false };
        let Some(v) = answer.get(k) else { return false }; // unanswered ref ⇒ false, both ops
        let hit = if let Some(items) = v.as_array() { items.iter().any(|i| i == wv) } else { v == wv };
        w.get("op").and_then(|v| v.as_str()) == Some("neq") != hit
    })
}

fn form_validate_answer(fields: &[Value], answer: &Value) -> Option<String> {
    let Some(answer_obj) = answer.as_object() else { return Some("answer must be an object".into()) };
    let known: std::collections::HashSet<&str> = fields.iter().filter_map(|f| f.get("key").and_then(|v| v.as_str())).collect();
    for k in answer_obj.keys() { if !known.contains(k.as_str()) { return Some(format!("Unknown form field: {k}")); } }
    for f in fields {
        let Some(key) = f.get("key").and_then(|v| v.as_str()) else { continue };
        let ty = f.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let value = answer.get(key);
        if ty == "external" {
            if value != Some(&Value::Bool(true)) { return Some(format!("External form field must be acknowledged: {key}")); }
            continue;
        }
        let active = form_when_active(f, answer);
        let Some(value) = value else {
            if f.get("required").and_then(|v| v.as_bool()) == Some(true) && active {
                return Some(format!("Missing required form field: {key}"));
            } continue;
        };
        if !active { return Some(format!("Form field is not active: {key}")); }
        let bad = |m: String| Some(m);
        match ty {
            "string" => {
                let Some(v) = value.as_str() else { return bad(format!("Expected string for form field: {key}")) };
                if f.get("required").and_then(|v| v.as_bool()) == Some(true) && v.is_empty() { return bad(format!("Missing required form field: {key}")); }
                if let Some(n) = f.get("minLength").and_then(|v| v.as_u64()) { if (v.len() as u64) < n { return bad(format!("Form field is too short: {key}")); } }
                if let Some(n) = f.get("maxLength").and_then(|v| v.as_u64()) { if (v.len() as u64) > n { return bad(format!("Form field is too long: {key}")); } }
                // pattern: no regex dep — stretch (upstream: "Form field does not match pattern: {key}")
                if f.get("format").and_then(|v| v.as_str()) == Some("email")
                    && !(v.contains('@') && v.rsplit('@').next().is_some_and(|d| d.contains('.'))) {
                    return bad(format!("Expected email for form field: {key}"));
                }
                if f.get("custom").and_then(|v| v.as_bool()) != Some(true) {
                    if let Some(opts) = f.get("options").and_then(|v| v.as_array()) {
                        if !opts.iter().any(|o| o.get("value").and_then(|x| x.as_str()) == Some(v)) { return bad(format!("Invalid option for form field: {key}")); }
                    }
                }
            }
            "number" | "integer" => {
                let Some(v) = value.as_f64().filter(|v| v.is_finite()) else { return bad(format!("Expected {ty} for form field: {key}")) };
                if ty == "integer" && v.fract() != 0.0 { return bad(format!("Expected integer for form field: {key}")); }
                if let Some(n) = f.get("minimum").and_then(|v| v.as_f64()) { if v < n { return bad(format!("Form field is too small: {key}")); } }
                if let Some(n) = f.get("maximum").and_then(|v| v.as_f64()) { if v > n { return bad(format!("Form field is too large: {key}")); } }
            }
            "boolean" => if !value.is_boolean() { return bad(format!("Expected boolean for form field: {key}")); },
            "multiselect" => {
                let Some(items) = string_array(Some(value)) else { return bad(format!("Expected string array for form field: {key}")) };
                if f.get("required").and_then(|v| v.as_bool()) == Some(true) && items.is_empty() { return bad(format!("Missing required form field: {key}")); }
                if let Some(n) = f.get("minItems").and_then(|v| v.as_u64()) { if (items.len() as u64) < n { return bad(format!("Too few selections for form field: {key}")); } }
                if let Some(n) = f.get("maxItems").and_then(|v| v.as_u64()) { if (items.len() as u64) > n { return bad(format!("Too many selections for form field: {key}")); } }
                if f.get("custom").and_then(|v| v.as_bool()) != Some(true) {
                    let opts = f.get("options").and_then(|v| v.as_array());
                    if let Some(opts) = opts { if items.iter().any(|i| !opts.iter().any(|o| o.get("value").and_then(|x| x.as_str()) == Some(i.as_str()))) { return bad(format!("Invalid option for form field: {key}")); } }
                }
            }
            _ => {}
        }
    }
    None
}
```

```rust
// --- handlers (replace routes_misc.rs:867-895 block) ---

async fn list_forms(State(s): State<crate::AppState>) -> Json<Value> {
    let data: Vec<Value> = lock_forms().iter().filter(|e| form_is_pending(e)).map(form_info).collect();
    Json(located(&s.directory, json!(data)))   // global: located envelope CORRECT (groups/form.ts:14)
}

async fn session_forms(State(s): State<crate::AppState>, Path(sid): Path<String>) -> impl IntoResponse {
    if let Some(e) = form_session_missing(&s, &sid) { return e.into_response(); }
    // Optional deleted-location fidelity (upstream form-location.ts:38): if the session's
    // location.directory no longer exists on disk, list [] without booting. List-only.
    // if let Some(d) = s.engine.get(&sid).and_then(|v| v.pointer("/location/directory").and_then(|x| x.as_str()).map(str::to_owned)) {
    //     if !std::path::Path::new(&d).exists() { return Json(json!({"data": []})).into_response(); }
    // }
    let data: Vec<Value> = lock_forms().iter()
        .filter(|e| form_is_pending(e) && e.get("sessionID").and_then(|v| v.as_str()) == Some(sid.as_str()))
        .map(form_info).collect();
    Json(json!({"data": data})).into_response()   // NO located() — this is shim failure #1
}

async fn create_form(State(s): State<crate::AppState>, Path(sid): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(e) = form_session_missing(&s, &sid) { return e.into_response(); }
    let parsed: Value = match serde_json::from_slice(&body) { Ok(v @ Value::Object(_)) => v,
        _ => return payload_error("request body must be a JSON object").into_response() };
    let Some(title) = parsed.get("title").and_then(|v| v.as_str()).map(str::to_owned) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"_tag":"InvalidRequestError","name":"InvalidRequestError",
            "message":"title is required and must be a string","field":"title",
            "data":{"message":"title is required and must be a string","field":"title"}}))).into_response();
    };
    let Some(fields) = parsed.get("fields").cloned() else {
        return (StatusCode::BAD_REQUEST, Json(json!({"_tag":"InvalidRequestError","name":"InvalidRequestError",
            "message":"fields is required","field":"fields","data":{"message":"fields is required","field":"fields"}}))).into_response();
    };
    if matches!(parsed.get("metadata"), Some(v) if !v.is_object()) {
        return payload_error("metadata must be an object").into_response();
    }
    let id = match parsed.get("id") {
        None | Some(Value::Null) => crate::types::gen_id("frm"),   // NOT "form" — Form.ID requires frm_
        Some(Value::String(x)) if x.starts_with("frm_") => x.clone(),
        Some(_) => return payload_error("id must be a frm_ string").into_response(),
    };
    let mut guard = lock_forms();   // held across dup-check + push (mirrors permission_create)
    if guard.iter().any(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str())) {
        let m = format!("Form already exists: {id}");
        return (StatusCode::CONFLICT, Json(json!({"_tag":"ConflictError","name":"ConflictError",
            "resource": id.clone(), "message": m.clone(), "data": {"message": m, "resource": id}}))).into_response();
    }
    if let Some(msg) = form_validate_fields(&fields) {
        return (StatusCode::BAD_REQUEST, Json(json!({"_tag":"InvalidRequestError","name":"InvalidRequestError",
            "message": msg.clone(), "field":"fields", "data": {"message": msg, "field":"fields"}}))).into_response();
    }
    let mut entry = json!({"id": id, "sessionID": sid, "title": title, "fields": fields,
        "state": {"status": "pending"}});
    if let Some(md) = parsed.get("metadata") {
        if let Some(o) = entry.as_object_mut() { o.insert("metadata".into(), md.clone()); }
    }
    let out = form_info(&entry);
    guard.push(entry);
    Json(json!({"data": out})).into_response()
}

async fn form_get(State(s): State<crate::AppState>, Path((sid, fid)): Path<(String, String)>) -> impl IntoResponse {
    if let Some(e) = form_session_missing(&s, &sid) { return e.into_response(); }
    match find_owned_form(&sid, &fid) {
        Some(entry) => Json(json!({"data": form_detail(&entry)})).into_response(),
        None => form_not_found(&fid).into_response(),
    }
}

async fn form_reply(State(s): State<crate::AppState>, Path((sid, fid)): Path<(String, String)>, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(e) = form_session_missing(&s, &sid) { return e.into_response(); }
    let parsed: Value = match serde_json::from_slice(&body) { Ok(v @ Value::Object(_)) => v,
        _ => return payload_error("request body must be a JSON object with answer").into_response() };
    let Some(answer) = parsed.get("answer").cloned().filter(|v| v.is_object()) else {
        return payload_error("answer is required and must be an object").into_response();
    };
    let mut guard = lock_forms();
    let Some(entry) = guard.iter_mut().find(|e| e.get("id").and_then(|v| v.as_str()) == Some(fid.as_str())
        && e.get("sessionID").and_then(|v| v.as_str()) == Some(sid.as_str())) else {
        return form_not_found(&fid).into_response();
    };
    if !form_is_pending(entry) { return form_settled(&fid).into_response(); }
    let fields = entry.get("fields").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if let Some(msg) = form_validate_answer(&fields, &answer) { return form_invalid_answer(&fid, &msg).into_response(); }
    if let Some(o) = entry.as_object_mut() {
        o.insert("state".into(), json!({"status": "answered", "answer": answer}));
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn form_cancel(State(s): State<crate::AppState>, Path((sid, fid)): Path<(String, String)>,
                     Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    if let Some(e) = form_session_missing(&s, &sid) { return e.into_response(); }
    let mut guard = lock_forms();
    let Some(entry) = guard.iter_mut().find(|e| e.get("id").and_then(|v| v.as_str()) == Some(fid.as_str())
        && e.get("sessionID").and_then(|v| v.as_str()) == Some(sid.as_str())) else {
        return form_not_found(&fid).into_response();
    };
    if !form_is_pending(entry) { return form_settled(&fid).into_response(); }
    let mut st = json!({"status": "cancelled"});
    if let Some(m) = q.get("message") { if let Some(o) = st.as_object_mut() { o.insert("message".into(), json!(m)); } }
    if let Some(o) = entry.as_object_mut() { o.insert("state".into(), st); }
    StatusCode::NO_CONTENT.into_response()
}
```

Router (replaces `routes_misc.rs:911-912`; delete old `delete_form`):

```rust
.route("/api/session/{sessionID}/form", get(session_forms).post(create_form))
.route("/api/session/{sessionID}/form/{formID}", get(form_get).delete(form_cancel))
.route("/api/session/{sessionID}/form/{formID}/reply", post(form_reply))
```

Notes for owner:
- Settled entries stay in `FORM_REQUESTS` (lists filter pending; GET returns terminal state;
  re-reply/cancel → 409). No TTL (upstream 10 min) — acceptable minimal divergence.
  `purge_session_interactions` unchanged (still correct for delete).
- Check order implemented: session 404 → payload-shape 400 → owned 404 → settled 409 → answer 400.
  Upstream framework payload-decode precedes handler; combined-error precedence cases are untested upstream.
- `create_form` currently takes `Json<Value>` (axum 400 plain-text on malformed JSON) — switch to
  `Bytes` + `payload_error` like `permission_create` (`routes_misc.rs:485`) for consistent `_tag`.
- Not implemented (stretch): `pattern` regex (no dep), `format:"uri"|"date"|"date-time"` validators,
  full `when` value-type/closed-option validation at create, malformed-session-id 400, per-location stores.
- After this lands, upstream `session-form.test.ts` should pass fully via shim (both expects),
  and `session-instances` form slices become reachable (its remaining blockers are per-session
  Effect seeding, not HTTP shape). `session-delete-interactions` via shim still blocked by
  `waitForAskPermission` config issue — unrelated to form handlers.

## Verification performed

- Shim: `session-form` 1 fail (exact diff §1), `session-delete-interactions` 1 fail (5s TimeoutError §2). 0/2 pass.
- Black-box probes vs prebuilt binary :14506 (own DB `/tmp/opencode/r3form.db`): create/list/get-405/reply-405/
  cancel-always-204/missing-session-200/no-validation/orphan-list-`[]`/global-sentinel/delete-purge —
  bodies quoted in §Current. All consistent with source reading.
- `tests/official_session2.rs`: `rustfmt --emit stdout` exit 0 (parse only; no cargo per brief).
- `src/routes_misc.rs`, `src/main.rs`, `src/session.rs`: read-only this round, untouched.
