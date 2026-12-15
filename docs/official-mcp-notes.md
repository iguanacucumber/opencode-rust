# Official MCP / CodeMode / RPC / service-status — upstream port notes

Scope: black-box port in `tests/official_mcp.rs` (std-only, port **14217**)
of five upstream suites in `/tmp/opencode/upstream/packages/server/test/`:

| Upstream file | Upstream tests | Rust active | Rust ignored |
|---|---|---:|---:|
| `mcp-route.test.ts` | 2 | 0 | 2 |
| `client-mcp.test.ts` | 6 | 0 | 6 |
| `codemode-api.test.ts` | 1 | partial (see below) | 1 (whole case) |
| `rpc-handler-errors.test.ts` | 2 (loop: handler, schema) | 0 | 2 |
| `service-status.test.ts` | 3 | 0 | 3 |
| **Subtotal, five files** | **14** | **3 stub-shape tests (1 partial-overlap)** | **14** |
| Extra, derived in audit (below) | — | 0 | 2 |

`tests/official_mcp.rs` totals: **3 active + 16 ignored = 19 tests**.
No `src/` edits were made for this port (per assignment,
`src/routes_misc.rs` is owned by another agent this round).

## Current Rust registrations (audit of src/routes_misc.rs, src/main.rs)

Read before asserting, per assignment. Stub helpers:
`located(dir, data)` → `{location:{directory:dir}, data}` and
`stub_get!` (routes_misc.rs:15-32, generated at lines 34-50).

| Route | Rust today | Upstream contract | Verdict |
|---|---|---|---|
| `GET /api/info` | Bare `{version,pid,hostname,urls:[http://127.0.0.1:{OPENCODE_RUST_PORT}],paths:{tmp:"/tmp/opencode"},capabilities:{persistentPty:true}}` (main.rs:51-61, route :321) | Bare `ServerInfo` with exactly those fields (protocol/src/groups/server.ts:5-21,45-47) | ✅ shape matches — **active** |
| `GET /api/mcp` | `located(dir, [])` — `list_mcp` stub (routes_misc.rs:35,642) | `Location.response(Array(Mcp.Server))`, `mcp.list` (protocol/src/groups/mcp.ts:29-32; element `{name,status,title?,integrationID?}`, schema/src/mcp.ts:120-128) | ✅ empty case matches — **active** (empty only) |
| `GET /api/plugin` | `located(dir, Plugin.Info[])` — builtin `opencode.browser` first, then active local Promise plugins loaded in `plugin_rpc` sorted by id (lazy: never-loaded locations list only builtin) | `Location.response(Array(Plugin.Info))`, `plugin.list` (protocol/src/groups/plugin.ts:10-13) | ✅ builtin + loaded local inventory — **active** |
| `GET /api/mcp/resource` | `located(dir, [])` — `accept_list` (routes_misc.rs:629-631,643) | `data:{resources:[],templates:[]}` (`ResourceCatalog`, schema/src/mcp.ts:148-152; route protocol/src/groups/mcp.ts:109-112) | ❌ data is `[]`, not the catalog object — ignored, P0 |
| `GET /api/plugin/gui`, `POST /api/plugin/check`, `POST /api/plugin/update` | Real handlers: gui resolves prebuilt CommonJS `./gui-experimental` bundle (`Plugin.GuiBundle`, 400 missing id, 404 `PluginNotFoundError`); check validates optional `target` and returns inventory array; update validates `targets`, empty → **204** (protocol/src/groups/plugin.ts:23-74) | gui → `Plugin.GuiBundle` or `PluginNotFoundError`; check → `Array(Plugin.Info)` or 400; update → **204** or 400/503 | ✅ implemented (package manager absent: non-empty valid update targets → 503) — **active** |
| `PUT/DELETE /api/experimental/mcp/:server`, `.../connect`, `.../disconnect` | **Not registered** → HTML fallback (main.rs:271-273,344; GET-only fallback) | 204 on success, `McpServerNotFoundError` on remove/connect/disconnect (protocol/src/groups/mcp.ts:43-107; handlers/mcp.ts:40-71) | ❌ missing — ignored, P1 |
| `POST /api/experimental/mcp/:server/app/call`, `.../app/resource` | **Not registered** | `Location.response(...)`; errors `ForbiddenError`/`SessionNotFoundError`(/`McpServerNotFoundError` for resource) (protocol/src/groups/mcp.ts:123-164; handlers/mcp.ts:79-117) | ❌ missing — ignored, P1 |
| `GET /api/experimental/client-mcp` (WS), `POST .../client-mcp/token` | **Not registered** | WS upgrade, one JSON-RPC message per text frame; token mint behind preflight header + origin check (protocol/src/groups/mcp.ts:166-210; handlers/mcp.ts:118-206) | ❌ missing — ignored, P3 |
| `POST /api/rpc/:rpcID/:method` | **Not registered** anywhere in `src/` | `{output?}` success; `RpcError` 400 / `RpcInternalError` 500 (protocol/src/groups/rpc.ts:12-30; protocol/src/errors.ts:21-39) | ❌ missing — ignored, P1 |
| `POST /api/location/reload` | 200 `located(dir, cfg.raw)` (main.rs:76-79,323) | 204, and invalidates the old location (client-mcp.test.ts:193-205) | ❌ status/body/lifecycle all diverge — ignored, P2 |
| Auth (401/403 gating) | **None anywhere** — no password check in main.rs/routes_misc.rs | Unauthenticated `/api/info` (when not ready) and most routes → 401; ticket-less client-MCP → 401/403 (process.ts:226-253; handlers/mcp.ts:140-156) | ❌ missing globally — blocks codemode + client-mcp, P2 |
| Service status | No status type/state machine in `src/` (no `starting`/`ready`/`failed`/`stopping`); `/api/info` always 200 | In-process `Status` (service-status.ts:5-29) gating dispatch: not-ready `/api/info` → 503 (`Retry-After: 1`) or 500 if failed; other routes 503 `service_starting`/`service_failed`/`service_stopping` (process.ts:226-253,267-297) | ❌ missing — ignored, P1 (unit-test home) |

## Test mapping (upstream assertion → Rust test)

### Active (3) — only shapes current stubs can meet

1. `info_shape_upstream_fields` — bare `ServerInfo` fields incl.
   non-empty `version`, `pid`, `hostname`, bound URL, `paths.tmp`,
   `capabilities.persistentPty`, and **no** `location`/`data` wrapper.
   Partial overlap with codemode-api.test.ts:67-74,88 (reads top-level
   `info.version`); the codemode case as a whole stays ignored.
2. `mcp_list_empty_located_shape` — `GET /api/mcp` → 200,
   `data:[]`, `location.directory` = server directory (empty case of
   `mcp.list`; no assertion in the five files covers the list itself,
   this is the stub-meetable subset named in the assignment).
3. `plugin_list_empty_located_shape` — `GET /api/plugin` → 200,
   `data:[]`, located (empty case of `plugin.list`; prerequisite
   surface for the plugin/RPC work in rpc-handler-errors.test.ts).

### Ignored (16) — precise upstream citation per test

| Rust test | Upstream | Required behaviour |
|---|---|---|
| `mcp_long_name_delete_routes_to_handler_404` | mcp-route.test.ts:7-20 | DELETE `/api/experimental/mcp/t3-code-<150 a>` (#53401) routes to handler despite >100 chars → 404, body contains the name |
| `mcp_app_call_not_offered_tool_is_forbidden_403` | mcp-route.test.ts:22-40 | POST `.../mcp/charts/app/call` `{sessionID:"ses_app",name:"refresh"}` not offered to the app → 403 `{_tag:"ForbiddenError"}` |
| `client_mcp_attaches_for_socket_lifetime` | client-mcp.test.ts:122-155 | WS attach: `tools()` = `[["tui","open_terminal"]]`, registry contains `tui_open_terminal`, call forwards `_meta["ai.opencode/sessionID"]="ses_client_mcp"` and returns `[{type:"text",text:"opened"}]`; close detaches both |
| `client_mcp_reload_closes_1012_and_reattaches` | client-mcp.test.ts:157-212 | reload → 204, socket close **1012**, events `["attached","close 1012","attached"]`, old location closed/not-retained, fresh location retained and re-attaches |
| `client_mcp_single_use_ticket_flow` | client-mcp.test.ts:214-267 | mint without `x-opencode-ticket: 1` → 403; unauth WS never opens; ticket bound to name+directory (mismatch/other-directory → 403/closed); fresh ticket opens; reused ticket closed |
| `client_mcp_rejects_invalid_name` | client-mcp.test.ts:269-284 | `name="bad name!"` HTTP → 400; `name="bad.name"` WS → closed, never open (pattern `^[a-zA-Z0-9_-]+$`, protocol/src/groups/mcp.ts:17-22) |
| `client_mcp_initialize_rejected_closes_1011` | client-mcp.test.ts:286-314 | initialize answered with JSON-RPC error `-32603 "not today"` → server closes WS **1011** |
| `client_mcp_server_shutdown_while_attached` | client-mcp.test.ts:316-348 | scope close finishes (`Some` within 5s) with a client attached; client socket then closes |
| `codemode_opencode_scheme_self_router_with_credential` | codemode-api.test.ts:21-90 | unauth `GET /api/info` → 401 (L37); in-tool `opencode://` fetch of `/api/info`, `/api/location`, POST `/api/session`, GET `/api/session/current` yields `["test-version", directory, "child", parentID]` (L67-88) |
| `rpc_handler_defect_is_500_without_leaking_detail` | rpc-handler-errors.test.ts:28-76 | plugin `broken/handler` dies `Error("private handler detail")` → 500 `{_tag:"RpcInternalError",type:"rpc.internal",message:"RPC call failed"}`, no "private handler detail" in body |
| `rpc_schema_defect_is_500_without_leaking_detail` | rpc-handler-errors.test.ts:28-76 | plugin `broken/schema` input filter throws `Error("private schema detail")` → same exact 500 body, no leak |
| `rpc_unknown_id_or_method_error_shape` | *(not in five files)* core/src/rpc.ts:111-114 + handlers/rpc.ts:14-21 | unknown rpcID → 400 `{_tag:"RpcError",type:"rpc.unavailable",message:"RPC is unavailable: {rpcID}"}`; known id/unknown method → 400 `type:"rpc.method_not_found"`, `message:"Unknown RPC method: {rpcID}.{name}"`. **Answer to the assignment's "?"**: this shape is derivable upstream but **not** active-assertable today — Rust has no `/api/rpc/*` route, so the request hits the GET-only HTML fallback (405), neither the 400 nor the 500 shape |
| `service_status_starting_to_ready` | service-status.test.ts:6-13 | `starting` → `ready` (service-status.ts:26: ready only fires from `starting`) |
| `service_status_failure_is_sticky` | service-status.test.ts:15-23 | `fail` → `failed`; subsequent `ready` and `fail` are no-ops (service-status.ts:26-27) |
| `service_status_stopping_is_sticky` | service-status.test.ts:25-34 | `beginStopping` → `stopping`, idempotent (service-status.ts:20-22) |
| `mcp_resource_catalog_shape` | *(adjacent)* protocol/src/groups/mcp.ts:109-112 | `GET /api/mcp/resource` data must be `{resources:[],templates:[]}`, not `[]` |

Ignored bodies `panic!("pending: …")` so running with `--ignored`
fails loudly instead of passing vacuously; replace each body with
real assertions when the corresponding priority lands.

## What Rust must implement (prioritized)

### P0 — stub-shape fixes, no transport needed (routes_misc owner)

1. `GET /api/mcp/resource`: change `accept_list` data `[]` →
   `{resources:[],templates:[]}` (located). Unblocks
   `mcp_resource_catalog_shape`.
2. Adjacent same-file fixes (done, gap audit #5): `POST /api/plugin/check`
   returns inventory; `POST /api/plugin/update` → 204 No Content for empty
   targets; `GET /api/plugin/gui` serves bundle or `PluginNotFoundError`
   (protocol/src/groups/plugin.ts:23-74); covered in `tests/official_mcp.rs`.

### P1 — MCP routes, plugin RPC, service status (no WS)

3. **Experimental MCP CRUD**: `PUT/DELETE /api/experimental/mcp/:server`,
   `POST .../connect|disconnect` → 204, missing server →
   `McpServerNotFoundError` (protocol/src/groups/mcp.ts:43-107,
   handlers/mcp.ts:40-71). Path params must accept names >100 chars
   and route to the handler (mcp-route.test.ts:11-18) — do not add a
   length cap in the router.
4. **MCP list/resource truth**: replace empty stubs with a real
   per-location server registry: config-driven local/remote servers,
   `servers()` → `Mcp.Server[] {name,status,title?,integrationID?}`,
   resource catalog from connected servers
   (handlers/mcp.ts:33-78; schema/src/mcp.ts:78-152).
5. **MCP App routes**: `POST .../app/call` and `.../app/resource`
   with session lookup + offered-tool allowlist; refusal →
   403 `ForbiddenError`, missing session → session-not-found mapping
   (handlers/mcp.ts:79-117; mcp-route.test.ts:22-40).
6. **Plugin RPC dispatch**: `POST /api/rpc/:rpcID/:method`
   `{input}` → `{output?}`; per-location registry of plugin
   definitions/handlers with input/output schema validation;
   error mapping exactly as handlers/rpc.ts:13-28 +
   protocol/src/errors.ts:21-39: handler defects **and**
   schema-throw defects → 500 `RpcInternalError`
   `type:"rpc.internal" message:"RPC call failed"` with the defect
   logged, never echoed (rpc-handler-errors.test.ts:68-73);
   `rpc.invalid_output` → 500 `RpcInternalError` with its message;
   other typed failures → 400 `RpcError {type,message,data?}`;
   unknown id → `rpc.unavailable`, unknown method →
   `rpc.method_not_found` (core/src/rpc.ts:108-142). Prerequisite:
   plugin loading/registration (`SdkPlugins.register` equivalent).
7. **Service status machine**: internal `starting|ready|failed|stopping`
   with transitions — `ready`/`fail` only from `starting`,
   `beginStopping` unconditional+idempotent
   (service-status.ts:18-29). Add **unit** tests next to the type
   (the HTTP harness here is the wrong home for pure transitions);
   then, if managed-service parity is wanted, dispatch gating:
   not-ready `/api/info` 503/500 with `Retry-After: 1`, other routes
   503 `service_starting`/`service_failed`/`service_stopping`
   (process.ts:226-253,267-297).

### P2 — auth, CodeMode, location lifecycle

8. **Server auth**: password/basic-auth gate so unauthenticated
   requests → 401 (codemode-api.test.ts:37) and authorized ones pass;
   currently no auth exists anywhere in the Rust binary.
9. **CodeMode `opencode://`**: rewrite in-sandbox fetch to the
   server's own router carrying the server credential; support the
   calls the test makes — `GET /api/info`, `GET /api/location`,
   `POST /api/session` honouring `location` + `permissions`
   (allow-all without prompt), `GET /api/session/current`
   (codemode-api.test.ts:39-88). Today `create_session` ignores
   `location`/`permissions` and `/api/session/current` collides with
   `/api/session/{sessionID}`.
10. **Location lifecycle**: per-directory locations with retention,
    `POST /api/location/reload` → **204** invalidating the old
    location (client-mcp.test.ts:186-205). Rust's single global
    `AppState.directory` cannot express attach/retain/reload yet.

### P3 — client-MCP WebSocket transport (largest; needs P2)

11. **WS endpoint** `GET /api/experimental/client-mcp?name&location[directory]`
    (+ optional `ticket`): origin check → 403, bad ticket → 403,
    missing credentials → 401, name `^[a-zA-Z0-9_-]+$` else 400/
    pre-open close (handlers/mcp.ts:137-156;
    protocol/src/groups/mcp.ts:17-22,189-210).
12. **Ticket minting** `POST .../client-mcp/token`: require the
    preflight-forcing header (`x-opencode-ticket: 1` in the test)
    and allowed origin, else 403 `ForbiddenError`; issue
    single-use, name+directory-bound tickets
    (handlers/mcp.ts:118-135; client-mcp.test.ts:219-255).
13. **JSON-RPC attach**: one message per text frame —
    `initialize` → `notifications/initialized` → `tools/list` →
    `tools/call` with `_meta["ai.opencode/sessionID"]`; tools live
    in the MCP + tool registries exactly while the socket is open
    (client-mcp.test.ts:66-155; handlers/mcp.ts:158-204).
14. **Close semantics**: initialize rejection → close **1011**
    "attach failed"; location reload → close **1012** then the
    client re-attaches to the fresh location; server shutdown tears
    down scoped sockets without hanging
    (client-mcp.test.ts:157-212,286-348; handlers/mcp.ts:181-191).
    Test-side, this needs a std-only raw WS client (handshake +
    framing) in the harness or a dev-dependency — the current
    harness deliberately speaks only HTTP/1.1.

## Verification status

Written against the audited stubs above; **not compiled/run**
(`cargo` prohibited by assignment memory for this round). Active
tests assert only the three audited stub shapes; if P0 changes the
`/api/mcp/resource` stub, flip `mcp_resource_catalog_shape` to
active with the `{resources:[],templates:[]}` assertion.
