# R6 fetch.test.ts — LocationNotFoundError helper + main wiring spec

Subagent 10/24. Own file: `src/config.rs` only (+ this doc). No cargo run
(per round memory); bun shim run on own port **14810** with own DB.

## Helpers added (`src/config.rs`, before the tests module)

```rust
pub fn resolve_location_dir(state_dir: &str, pairs: &[(String, String)]) -> String
pub fn location_error(directory: &str) -> Option<Value>
```

- `resolve_location_dir`: query only. First `location[directory]` value
  wins if present and non-empty (empty → `state_dir`, mirroring
  `routes_misc::list_flags_out`); absolute values preserved verbatim,
  relative values absolutized lexically against the process cwd (no
  symlink resolution, via existing `absolutize_path`).
- `location_error`: `None` iff `Path::new(directory).is_dir()` (existing
  file → error). Else the exact spec body via `crate::types::err_body`:
  `{_tag:"LocationNotFoundError", location:{directory:<abs>},
  message:"Location not found: <abs>"}`. Re-stats every call — creating
  the dir afterwards recovers (fetch.test.ts:63-71). No caching.
- Private `absolute_location` backs both.
- Spec evidence: `LocationNotFoundErrorEncoded` in
  `docs/spec/openapi.json` — required `_tag`/`location`/`message`,
  `additionalProperties:false`; `location` is `Location.PublicRef`
  (`{directory}` only, required). Upstream message shape:
  `packages/server/src/location.ts:19-33`
  (`Location not found: ${error.directory}`) and fetch.test.ts:57-61
  exact-body `toEqual`.

Unit tests added in `config::tests` (not run — no cargo in this round):
`location_error_missing_dir_exact_body`,
`location_error_none_for_existing_dir_and_recovers_after_mkdir` (incl.
file-is-not-a-dir), `resolve_location_dir_query_first_nonempty_else_state`,
`resolve_location_dir_absolutizes_relative_query`.
Parse-checked with `rustfmt --edition 2021 --check src/config.rs`
(no diffs in the new code; pre-existing diffs elsewhere in file).

## Baseline shim run (before this change)

```
OPENCODE_RUST_PORT=14810 OPENCODE_RUST_DB=/tmp/opencode/r6-fetch10/db.db \
OPENCODE_RUST_DIRECTORY=/tmp/opencode/r6-fetch10 \
  nice -n 10 ./target/debug/opencode-rust   # existing binary, no build
cd /tmp/opencode/upstream/packages/server
RUST_TEST_URL=http://127.0.0.1:14810 nice -n 10 \
  bun run ../core/script/test.ts test/fetch.test.ts
# log: /tmp/opencode/r6-fetch10/fetch.log — 4 pass / 10 fail, 14 tests, 576 expects
```

Passing: activates credentials; removes credentials; unauthenticated +
CORS-no-password; stays serviceable when first request aborts.

### Failure → owner mapping

| # | Test (fetch.test.ts) | First failing assert | Maps to |
|---|---|---|---|
| 1 | returns LocationNotFoundError for a missing folder… (:23) | :56 `/api/model` 200≠404 | **This helper + wiring A.** Transport is the `x-opencode-directory` **header** (:52, `encodeURIComponent`), not query — main must merge the header (below) or this still fails. Loop also covers `/api/integration`, `/api/session/{id}/permission`, `/api/session/global/form` (unreached). Session **create** at missing dir correctly returns 200 (:38, placement only) — already passes, do not gate. |
| 2 | manages a session whose directory was deleted (:75) | :115 PATCH `title:""` 204≠404 `LocationNotFoundError` | **Partially this helper** (wiring B, title-gen branch only). Rename/archive/interrupt/instructions at :98-104 already pass with the dir deleted — a blanket session gate would break them. Missing-session interrupt → `SessionNotFoundError` (:122-124) precedes location. |
| 3 | serves the HttpApi and enforces Basic auth (:209) | :214 no-auth 200≠401 | Other: auth (`password:"secret"` option never reaches Rust). |
| 4 | applies custom CORS origins… (:275) | :299 preflight 405≠204 | Other: CORS/`cors` option + PTY ticket guard. |
| 5 | returns 404 when a previously readable file is deleted (:418) | :430 fs/read 404≠200 | Other: `fs_read` must honor `location[directory]=<tmp>` (dir exists → `location_error` is `None`; needs `resolve_location_dir` wiring in fs handlers, then deleted-file 404 `FileNotFoundError` at :436). |
| 6-8 | OpenAI OAuth callback ports 1455/1457 (:446,:459,:472) | 2s `TimeoutError` polling `GET /api/integration` for openai oauth (:179-197) | Other: integration connect/oauth + local callback server/cancel/fallback. Location gate on `/api/integration` is a no-op here (no location → state dir exists). |
| 9 | serves the session view operation… (:489) | :516 `POST …/view` 405≠204 | Other: missing `POST /api/session/{id}/view` route. |
| 10 | routes pending requests through the Session's instance (:536) | :566 `/api/debug/location` returned `{location,data:[]}` ≠ `[]` | Other: `debug_locations` stub shape + loaded-location tracking. Adjacent warning: session permission/form routes must use the **session's** location, ignoring the caller's header (comment :564) — see wiring B. |

Helper alone fixes **0** tests (no wiring in `main.rs`/`routes_misc.rs`
in this round's scope). With wiring A + B(title-gen): #1 and #2 expected
to pass; #5 needs the fs `resolve_location_dir` wiring (not the error).

## Main wiring spec (integrator)

Upstream precedence (`location.ts:57-65`): non-empty
`location[directory]` query > `x-opencode-directory` header
(`decodeURIComponent`, malformed → raw, :67-73) > server default
(upstream cwd; here `AppState.directory`). Recommended main-local glue:

```rust
fn request_dir(s: &AppState, pairs: &[(String, String)], headers: &HeaderMap) -> String {
    if crate::query_one(pairs, "location[directory]").is_some_and(|v| !v.is_empty()) {
        return crate::config::resolve_location_dir(&s.directory, pairs);
    }
    if let Some(h) = headers.get("x-opencode-directory").and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()) {
        let decoded = percent_decode_or_raw(h); // `%XX` only; `+` stays literal — NOT main::qdecode
        return crate::config::resolve_location_dir(&s.directory, &[("location[directory]".into(), decoded)]);
    }
    s.directory.clone()
}
// at handler entry, before any service work:
if let Some(body) = crate::config::location_error(&dir) {
    return (StatusCode::NOT_FOUND, Json(body)).into_response();
}
```

Handlers typed `Json<Value>` must switch to `impl IntoResponse`.
`stub_get!`/`accept_*` handlers need `RawQuery`+`HeaderMap` params and
`located(&dir, …)` instead of `located(&s.directory, …)`.

### Wiring A — request-location handlers (spec `location` param + 404)

Gate on `request_dir(...)` at entry:

- `main.rs`: `location` (GET /api/location — currently ignores
  query/header entirely), `list_models`, `default_model`,
  `list_providers`, `get_provider`, `get_config`, `list_agents`,
  `get_agent`, `list_commands`, `list_skills`, `skill_file_route`.
  `list_models`/`get_config`/`list_skills` already resolve the query —
  add header merge + guard (check **before** the `models_json` cache
  fast-path in `list_models`).
- `routes_misc.rs`: `list_plugins`, plugin gui/check/update stubs,
  `mcp_list`, `mcp_add`, `mcp_remove`, `mcp_connect`, `mcp_disconnect`,
  `mcp_app_call`, `mcp_app_resource`, `rpc_call`, `mcp_resource_catalog`,
  client-mcp token/list, `list_forms` (GET /api/form),
  `permission_request_list`, `fs_read`, `fs_list`, `fs_find`, `fs_write`,
  `fs_watch_create`, `fs_watch_delete`, `list_pty`, `pty_create`,
  `pty_get`, `pty_update`, `pty_delete`, `pty_connect_token`,
  `shell_list`, `shell_create`, `shell_get`, `shell_delete`,
  `shell_output`, `list_references`, vcs init/info/base/status/branch/
  diff, `search_providers`, websearch POST, `usage_limits`,
  `list_flags_out` (already query-resolving — add header + guard),
  `config_shell`, integration list + connect routes, `voice_models`,
  voice session, `generate_*` handlers, artifacts routes.
- `GET/POST /api/session/global/form` (fetch #1 asserts 404 there):
  treat `sessionID == "global"` form routes as wiring A (request dir),
  not B — there is no session to load.

### Wiring B — session-location handlers (spec 404, no location param)

Gate on the **session's** directory, after session load
(missing session → `SessionNotFoundError` first):

`location_error(&session.location.directory)` at entry of: session
prompt, command, shell, revert stage, revert delete, diff, generate,
form (get/post/get-one/delete/reply), permission (post/get/get-one/
reply), experimental session skill — and PATCH session **only** in the
`title == ""` generation branch (fetch #2). For permission/form the
session location governs even when the caller sends an unrelated
header (fetch #10 comment :564).

### Do NOT gate

`POST /api/session` create (placement only; missing dir → 200, fetch
#1 :38), PATCH session rename-to-nonempty / archive, session interrupt,
`GET …/instructions/entries` (all succeed with deleted dir, fetch #2),
session get/list/messages/context and other ops with no
`LocationNotFoundError` 404 in `docs/spec/openapi.json`, and
`/api/info`, `/api/location/reload`, credential routes.
