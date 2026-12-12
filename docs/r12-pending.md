# R12 pending inventory — every ignored test, re-classified post-r11

Round 12, subagent 12/12 (docs only; owns only this file, no code edited,
no tests run). Method: anchored-grep every real `#[ignore]` attribute,
read each test body (placeholder vs real assertions), then statically
read the current handler the ignore reason names. "Verify-only" below
means: real body + handler at **HEAD** already satisfies every assertion
by static trace — unignore and run `--ignored` is predicted to pass.
No run was made this round, per brief.

**Snapshot caveat (load-bearing).** Baseline is HEAD `b853b46`
("round-11 B 40/42 A 43/44, pending 97->61"). During this audit sibling
r12 subagents were editing the same worktree (uncommitted: shell
no-execution-plane gate, client-MCP token/name guards, rpc message,
pairing remote-access helpers, artifacts config gate, `pty_ws`
client-MCP peer + export/import, new `src/machine_workspace.rs`).
Those edits are **not** counted as landed below; they are listed in
§5 because several top-12 items are already half-done in-tree.
Re-grep fn names (not just line numbers) and check `git status`
before implementing anything here. Line numbers are worktree-as-audited.

## 1. Count reconciliation (brief said "~61")

| measure | count |
|---|---:|
| Real `#[ignore…]` attributes (anchored `^\s*#\[ignore\b`) | **61** |
| Raw grep hits for `#[ignore` (incl. doc-comment mentions) | 83 |
| Placeholder bodies (`panic!`/`todo!` before any assert) | 36 |
| Real bodies, no trailing pending-panic | 21 |
| Real body then trailing `panic!("pending: …")` | 4 |
| Ignored tests in `src/**` (unit tests) | 0 |

Delta vs r10 inventory (`docs/r10-pending.md`, 97): **−36**, exactly
the r11 commit's "un-ignored 36". Per file `r10 -> now`: config 3->0,
events 17->14, experimental 17->12, mcp 16->13, providers 1->1,
pty 26->17, security 4->2, session2 13->2.

Cross-check script (reproduces 61 / 83; anchored form excludes the
22 comment/doc mentions):

```sh
grep -rn '#\[ignore' --include='*.rs' tests src | wc -l          # 83 raw
grep -rnE '^[[:space:]]*#\[ignore\b' --include='*.rs' tests src | wc -l  # 61 real
grep -rnE '^[[:space:]]*#\[ignore\b' --include='*.rs' tests src \
  | cut -d: -f1 | sort | uniq -c | sort -rn
#  17 tests/official_pty.rs      12 tests/official_experimental.rs
#  14 tests/official_events.rs    2 tests/official_security.rs
#  13 tests/official_mcp.rs       2 tests/official_session2.rs
#   1 tests/official_providers.rs
```

Body-kind script (36/21/4): for each anchored ignore, capture to the
next `#[test]`/`fn`, then classify by whether the first `panic!(`/`todo!(`
precedes the first `assert`, follows an assert, or is absent.
(`video_generate_lifecycle_and_blob_range` lands in the 4 by that
mechanical rule — its `panic!` is a `.expect()`-style failure path,
not a trailing pending stub; treated as real-body throughout.)

## 2. Classification (first blocker, as each test is written today)

- **V — newly-unignorable (verify-only).** Real body; HEAD handler
  satisfies it statically. Unignore + run is the whole fix.
- **R — real-Rust-gap-with-route.** Route/handler exists (landed) or is
  a small straightforward add; residual is handler wiring, a static
  handler, or a test-body/harness rewrite. No live provider, no TS
  internals. Ranked in §4.
- **S — truly structural.** Upstream case drives TS/Effect internals
  (Layer overrides, fake services, `TestClock`, direct imports,
  generated client, internal counters, native Iroh/workerd, plugin
  machinery, fake daemon/clock injection) or the wire behaviour has
  no black-box trigger in the Rust harness. No honest flip exists
  without new injection surface — and a handler hard-coded to the
  test's fixture values would be gaming, not parity.
- **L — live-provider.** Asserted output requires a credentialed
  model/provider endpoint (or a real transport broker) the harness
  does not and should not fake.

| file | V | R | S | L | ignored |
|---|---:|---:|---:|---:|---:|
| official_events.rs | 1 | 4 | 6 | 3 | 14 |
| official_experimental.rs | 0 | 3 | 9 | 0 | 12 |
| official_mcp.rs | 0 | 3 | 10 | 0 | 13 |
| official_providers.rs | 0 | 1 | 0 | 0 | 1 |
| official_pty.rs | 0 | 0 | 17 | 0 | 17 |
| official_security.rs | 0 | 1 | 1 | 0 | 2 |
| official_session2.rs | 0 | 2 | 0 | 0 | 2 |
| official_config.rs / official_r10*.rs / official_session.rs | 0 | 0 | 0 | 0 | 0 |
| **total** | **1** | **14** | **43** | **3** | **61** |

Headline: post-r11 there is exactly **one** pure verify-only flip.
R11's landed fixes mostly converted structural-looking ignores into
"handler landed, now needs body/harness rewrite" (R), not into
pass-as-is tests — see §3.

## 3. Post-r11 landed fixes — what they actually unblock (static audit)

### 3.1 Credential publish — lands `event_global_credential_event_delivered` (V)

At HEAD both legs now publish on `AppState.bus`:
`credential_create` (`src/routes_misc.rs`, `POST /api/credential`) has
`State` and, when `activate:true`, publishes
`credential.switched {integrationID, credentialID}` via
`bus.envelope`/`bus.publish`; `credential_activate`
(`POST /api/credential/{credentialID}/activate`) gained `State` and
publishes the same envelope for the activated entry. The ignored
test's body is real: subscribe `GET /api/event` unfiltered, POST a
credential with `activate:true`, assert 200 + non-empty id, then loop
≤3s for a `credential.switched` frame carrying that integrationID
and credentialID. Static trace: seed frame exempt, main bus arm in
`event_stream` (`src/main.rs`) passes unfiltered subscribers, publish
happens before the 200 response returns. **Predicted pass as-is.**
This is the only V in the inventory. (The sibling
`event_types_filter` is *not* flipped by this — §4 #8.)

### 3.2 MCP spawn — lands upstream fs spawn-on-load, flips **none** of the 13 `official_mcp` ignores

`src/mcp_runtime.rs::ensure_mcp_for_location` (hooked from
`fs_list` in `src/routes_misc.rs`) spawns each `type:"local"` MCP
server once per `(directory,name)`, writes `initialize` +
`notifications/initialized`, keeps stdin open. Its own header is
explicit: *"No request routing to servers yet (no tools/list, calls,
or shutdown)"* (`mcp_runtime.rs:1-9`). At HEAD `client_mcp_attach`
still consumes the ticket then delegates the socket to the PTY bash
handler (`pty_ws::ws_handler`), and `client_mcp_token` mints
unconditionally. All 6 client-MCP ignores therefore stay S/R exactly
as reasoned in r10; codemode/rpc/service-status are untouched by the
spawn runtime. The fix's evidence lives in upstream-B `fs` test 1
and `mcp_runtime` unit tests, not in this file.

### 3.3 Automation persistence — complete; zero ignored automation tests remain

`Db::{put,get,list,delete}_automation` (`src/storage.rs`, verbatim
`data_json` row, rowid order preserved), `load_automations`
(`src/routes_misc.rs`, called from `main()` after `Db::open` at
HEAD), write-through at `automation_create`, and
`persist_automation_by_id` behind `automation_store_update`. The
r10 placeholder `automation_create_run_ignored` was flipped active
in r11 (`automation_create_run`, `official_experimental.rs:615`).
Grep confirms: no `#[ignore]`d automation test remains. Nothing to
rank; do not re-open. (Two-servers-one-DB leader election remains
upstream-shim territory per `docs/r11-structural.md` §3, not a Rust
test in this inventory.)

### 3.4 Compat views — enable upstream-B media; the 2 Rust-port media ignores still need body rewrites (R, not V)

`compat_views` (`src/storage.rs:807`) creates `blob` /
`session_message` views + INSTEAD OF INSERT triggers over the Rust
`blobs`/`messages` tables, and `blob_refs` exists as a real table —
that is what makes upstream `media.test.ts` seeding land (B-run
2/0, `docs/r11-structural.md` §4.1). The two ignored Rust ports are
`todo!()` bodies, so compat views cannot flip them as-is. The
handlers they need are landed at HEAD: `media_get`
(`src/routes_misc.rs`, referenced-only 404, flag-agnostic),
`media_transform_message` + `wants_media_refs`
(`X-OpenCode-Capabilities: experimental-media-uri`),
`config::experimental_media_blob`, and the prompt-externalization
writer that records refs (`Db::add_ref` call in `src/session.rs`
prompt file handling). The active seed recipe already exists in
`media_stored_blob_headers_and_304` (`official_events.rs:1644`:
`blob_create` → prompt with `files[{mime,data}]` → referenced
`media:<hash>`). Both media ignores are therefore R (rewrite body
reusing that recipe), ranked #9–#10.

## 4. Ranked next batch — top 12

Easiest first. "Predicted" is a static-trace claim (no runs this
round); each row names the exact test fn and the exact route/handler.

| # | test (file:line) | exact route / fn | action |
|---|---|---|---|
| 1 | `event_global_credential_event_delivered` (`official_events.rs:1216`) **[V]** | `POST /api/credential` → `credential_create` (`routes_misc.rs`; publish on `activate:true`); `GET /api/event` → `event_stream` (`main.rs`) | **Verify-only.** Remove `#[ignore]`, run `cargo test --test official_events event_global_credential -- --ignored`. Zero product change predicted (§3.1). |
| 2 | `session_shell_unavailable_host_503_pending` (`official_session2.rs:1359`) | `POST /api/session/{sessionID}/shell` → `session_shell` (`main.rs:635`) | Gate exists in-tree (env `OPENCODE_RUST_NO_EXECUTION_PLANE=1` → 503 `ServiceUnavailableError{service:"shell"}` before spawn, §5). Test harness `start_server_with_config` (`official_session2.rs:90`) sets no such env — add an env/spawn variant and spawn with it. XS once gate lands. |
| 3 | `global_shell_pty_unavailable_host_503_pending` (`official_session2.rs:1373`) | `POST /api/shell` → `shell_create`; `POST /api/pty` → `pty_create` (both `routes_misc.rs`) | Same env patch as #2 (both handlers gate identically in-tree, §5). Bundled with #2: one harness change flips two tests. XS. |
| 4 | `machine_routes_ignored` (`official_experimental.rs:1215`) | `GET /api/experimental/machine` → `machine_list` (`routes_misc.rs:7511`), behind `machines_gate` (`:7430`); global auth middleware in `main.rs` (password gate over `/api/*`) | Body's only assertion is unauth → 401. Harness `start_server()` sets no password, so the middleware is inert and the flag gate answers first. Spawn variant with `OPENCODE_RUST_PASSWORD` (pattern: `official_mcp.rs` password spawn / `official_security.rs::start_server_with_env`) → middleware 401s before the handler. Test-only. **Caveat:** only the first assertion; the rest of `machine-routes.test.ts` (Iroh `ws:` dial, paired/unpaired) stays class-C — see §6. |
| 5 | `voice_models_exact_catalog_shape` (`official_events.rs:1725`) | `GET /api/experimental/voice/models` → `voice_models` (`stub_get!(voice_models, json!([]))`, `routes_misc.rs:65`) | Replace the stub with a static catalog handler: located `{"default":"gpt-live-1","models":[{"model":"gpt-live-1","name":"GPT-Live 1",…},{"model":"gpt-realtime-2.1",…},{"model":"grok-voice-3.0",…},{"model":"gemini-3.8-live",…}]}`. Body asserts only those needles + 200. No provider call. XS–S. Do **not** invent name fields beyond the asserted ones without checking the upstream catalog. |
| 6 | `job_list_ignored` (`official_experimental.rs:1143`) | `GET /api/experimental/job?sessionID=…` → currently `accept_list` (`routes_misc.rs` router) | New `job_list` handler: if `sessionID` present and `!session_exists` (`routes_misc.rs:156`) → 404 `SessionNotFoundError{sessionID,message}` (mirror the active blob unknown-session shape); else located `[]` (preserve stub shape). Body's single assertion then passes. Populated-job cases remain C (fake `Job.Service`), §6 note. S. |
| 7 | `artifact_plugin_backed_ignored` (`official_experimental.rs:591`) | `GET /api/experimental/artifacts` → currently `accept_list` (`routes_misc.rs` router) | Wire an enabled-check into that one route: `!config::artifacts_enabled(dir)` → 403 `ForbiddenError`; else located `[]` as today. The pure gate exists in-tree (§5); at HEAD add it mirroring `automations_enabled`/`experimental_media_blob` in `src/config.rs`. Item/view routes (404) and `/providers` unchanged. S. **Caveat:** body asserts only the disabled leg; plugin-provider upstream cases stay C. |
| 8 | `event_types_filter` (`official_events.rs:1162`) | `GET /api/event?types=credential.switched` → `event_stream` (`main.rs`); space catchup arm `store_rx Some(v)` | Main bus arm now filters (`event_matches_filter`); the catchup arm still returns space frames unfiltered — by documented design (`src/events.rs` on `event_matches_filter`: extension frames reach their stream "whatever its `types`"). **Decision required before code:** (a) filter the catchup arm too (3 lines, contradicts the documented upstream `Extension.send` bypass — update the `events.rs` doc + unit tests), or (b) amend the test to upstream extension semantics and drop the leak assertion. Do not flip blindly. S + decision. |
| 9 | `media_project_flag_serves_only_referenced_blobs` (`official_events.rs:1687`) | `GET /api/experimental/media/{hash}` → `media_get` (`routes_misc.rs:5375`) | Rewrite `todo!()` body reusing the active seed recipe (`media_stored_blob_headers_and_304`, `official_events.rs:1644`): blob-only seed → 404 (unreferenced, `media_get` referenced check); prompt-file seed (records ref) → 200 with/without `experimental.media_blob` (route is flag-agnostic by design). Handler landed; predicted zero product change. S–M (test rewrite). |
| 10 | `media_capability_gated_refs` (`official_events.rs:1681`) | `GET /api/session/{id}` (+messages) → `media_transform_message` (`routes_misc.rs:5267`) gated by `wants_media_refs` (`:5250`) + `config::experimental_media_blob` | Rewrite `todo!()` body: spawn variant writing `{"experimental":{"media_blob":true}}` config, seed referenced blob via prompt (as #9), then read the message with `X-OpenCode-Capabilities: experimental-media-uri` (assert `uri:"media:<hash>"` + `bytes`) vs without (assert inline `data:`). Handler landed at HEAD; residual risk is only the `keep_refs` wiring in the message-read routes — verify while rewriting. M (test+harness). |
| 11 | `remote_access_pair_policy_deny_403` (`official_security.rs:979`) | `POST /api/pair` → `pair_create` (`main.rs:67`, unconditional at HEAD); `GET /api/info` behind password middleware | Pure policy helpers exist in-tree (`pairing.rs`: deciding-effect + `pair_allowed_by_policy` + exact 403 body `Blocked by configuration policy: remote access is turned off`, §5); at HEAD implement them in `src/pairing.rs` + unit tests, then wire into `pair_create`: deny → 403 that body. Rewrite fixture: `start_server_with_env` only sets the password — also write the deny policy (`experimental.server.pair` deny `"*"`) into the server dir's config pre-spawn. Second leg (Basic → `/api/info` 200) already works via the `main.rs` password gate. Body is real; only fixture+wiring missing. M. |
| 12 | `integration_policy_denies_connect_and_credential` (`official_providers.rs:443`) | `GET /api/integration` → `integration_list`; `POST /api/integration/{id}/connect/key` → `integration_connect_key`; `POST /api/credential` → `credential_create`; `POST /api/experimental/integration/wellknown` → `integration_wellknown`; `GET /api/provider` (startup gate in `main.rs`) | Engine is landed at HEAD (`integration_policy_denied`, `routes_misc.rs:486`, called from all three deny legs; `integration_list` connect filter + `mcp_<sha>` registration), but the fixture is stale: `start_server(true)` writes `CUSTOM_CONFIG` — no policies, no MCP server — so statically the mcp-source, both denies, credential-empty and provider-empty legs all fail today. Rewrite the fixture to the deny-all shape already proven by active `official_mcp` tests (`PROVIDER_USE_DENY_ALL_CONFIG` pattern) + a remote `wiki` MCP server for the source leg. **Decision:** provider-empty leg keys on Rust's `provider.use` deny in the startup gate, not upstream's `integration.use` — fixture with `provider.use` (Rust-native) or change the gate; do not silently adapt. M, one decision. |

Runner-ups (the remaining 2 R tests, just outside the top 12):
`rpc_unknown_id_or_method_error_shape` (`official_mcp.rs:1215`) —
unknown-id leg is a one-line dynamic message in `rpc_call`
(`POST /api/rpc/{rpcID}/{method}`, `routes_misc.rs:6855`; in-tree
already, §5), but the `broken/nope → rpc.method_not_found` leg needs
a registry that knows id `broken` — tied to the two structural rpc
defect tests, so rank it with them, not as a standalone. And the two
client-MCP first-slice tests (`client_mcp_single_use_ticket_flow`
`:1069`, `client_mcp_rejects_invalid_name` `:1088`) — bodies panic
*after* their first assertion, so neither flips on a handler fix
alone; both need the body split + WS transport (§5/§6).

## 5. In-tree (uncommitted) r12 edits observed — recheck before implementing

The following were present in the working tree during this audit and
are **not** in HEAD `b853b46`. If they land, several classifications
above narrow (first assertions pass; full tests still need their
residue). Integrator: `git status` + re-grep before starting §4.

- Shell/pty no-execution-plane gate: env `OPENCODE_RUST_NO_EXECUTION_PLANE=1`
  checks in `session_shell` (`main.rs`), `shell_create`, `pty_create`
  (`routes_misc.rs`) → 503 `service:"shell"|"pty"`. → §4 #2/#3 become
  harness-only.
- Client-MCP: `client_mcp_token` gained header/origin guard +
  name validation before ticket in `client_mcp_attach`
  (`routes_misc.rs`); `official_mcp.rs` ignore reasons updated to
  "first slice passes, panic after". `pty_ws.rs` gained an unwired
  `mcp_rpc_reply` / `client_mcp_ws_handler` minimal JSON-RPC peer
  (initialize/ping/tools/list-empty; no 1011 close, no tool registry)
  and `export_state`/`import_state` for persistent PTYs — no caller
  in `routes_misc.rs`/`main.rs` at audit time.
- `rpc_call` unknown-id message made dynamic (`RPC is unavailable: {rpcID}`).
- Codemode test respawned with password (`spawn_with_password` in
  `official_mcp.rs`): unauth-401 slice passes via the `main.rs` gate;
  the `opencode://` runtime remains absent (still S).
- `pairing.rs`: `pair_allowed_by_policy` + deny-body helpers, unit
  tests only — no caller in `pair_create` yet. → §4 #11 wiring half-done.
- `config.rs`: `artifacts_enabled` / `artifact_providers` pure readers
  + unit tests — no route caller yet. → §4 #7 wiring half-done.
- New untracked `src/machine_workspace.rs`: in-memory disk-workspace
  registry (create/list/get/read), explicitly *not* the upstream
  memory/broken `WorkspaceDriver` injection — no route caller at
  audit time. `machine_workspace_routes_ignored` stays S; wiring
  this module would change its wiring half, not its driver-injection half.

## 6. Full inventory (61)

Class key: **V** verify-only · **R** real-gap-with-route (§4 rank where
applicable) · **S** truly structural · **L** live-provider.
Line = `#[ignore]` line at audit snapshot.

| file:line | test | class | first blocker / next step |
|---|---|---|---|
| official_events.rs:1147 | event_encode_once_per_publish | S | `todo!()`; encode-once counter is `EventFeed`-internal (`encodes==1`), no wire observable |
| official_events.rs:1162 | event_types_filter | R #8 | Space catchup arm leaks filtered frames; decision in §4 #8 |
| official_events.rs:1203 | event_lag_overflow_fails_only_slow_subscriber | S | `todo!()`; no deterministic black-box overflow trigger (unit-level `Lagged` coverage exists in `events.rs`) |
| official_events.rs:1216 | event_global_credential_event_delivered | **V #1** | Credential publish landed both legs (§3.1); verify-only |
| official_events.rs:1262 | event_internal_events_do_not_consume_capacity | S | `todo!()`; internal capacity filtering unreachable over HTTP |
| official_events.rs:1268 | event_encoding_failure_disconnects_then_recovers | S | `todo!()`; no HTTP trigger injects an unencodable event |
| official_events.rs:1297 | session_log_failure_uses_reserved_failure_event | S | Real body vs `session_log` (`routes_misc.rs`): unknown session → 404 JSON, no reserved `effect/http-api/stream/failure` frame; needs failing-stream injection |
| official_events.rs:1314 | session_log_failure_propagates_to_client | S | `todo!()`; generated Effect client defect propagation is client-internal |
| official_events.rs:1322 | generate_text_returns_data_text_envelope | L | `generate_text_handler`→`run_text_generation` (`routes_misc.rs:4444`) calls a real provider; harness has no credential/model → 503 path |
| official_events.rs:1487 | video_generate_lifecycle_and_blob_range | L | `generate_video_create` resolves a video model + credential gate before creating a job; job never completes / writes no blob |
| official_events.rs:1681 | media_capability_gated_refs | R #10 | `todo!()` body; handler landed (§3.4) |
| official_events.rs:1687 | media_project_flag_serves_only_referenced_blobs | R #9 | `todo!()` body; handler landed (§3.4) |
| official_events.rs:1725 | voice_models_exact_catalog_shape | R #5 | `voice_models` stub `[]`; static catalog suffices |
| official_events.rs:1745 | voice_session_transports_and_errors | L | `POST /voice/session` is `accept_empty`; real SDP/WS broker answers needles that mirror upstream's stubbed service — a deterministic echo handler would be gaming |
| official_experimental.rs:591 | artifact_plugin_backed_ignored | R #7 | Body = disabled-list 403 only; gate wiring (§4 #7). Full upstream plugin-provider cases remain C |
| official_experimental.rs:875 | browser_tunnel_ignored | S | `browser_tunnel` returns `false`; needs plugin RPC + ticket WS + `StreamWire` frames |
| official_experimental.rs:1143 | job_list_ignored | R #6 | Unknown-session 404 leg is a small handler; populated cases need fake `Job.Service` (C residue) |
| official_experimental.rs:1172 | machine_iroh_ignored | S | `panic!`; native Iroh binding/carrier absent, no HTTP surface |
| official_experimental.rs:1191 | machine_link_ignored | S | Link upgrade is `accept_empty`; bare 101 upgrade without Link handshake/TestClock would be gaming |
| official_experimental.rs:1215 | machine_routes_ignored | R #4 | Password-harness rewrite; middleware landed (§4 #4). Iroh/`ws:` residue stays C |
| official_experimental.rs:1241 | machine_workspace_routes_ignored | S | `WorkspaceDriver.node.replace` memory/broken injection; `wrk_` resolves 404 (see §5 module note) |
| official_experimental.rs:1270 | options_schema_ignored | S | `panic!`; direct `ServerOptions` schema-decode unit tests, no HTTP |
| official_experimental.rs:1495 | request_tracing_ignored | S | `panic!`; Effect `Tracer`/`NativeSpan` internals |
| official_experimental.rs:1725 | space_store_ignored | S | `panic!`; `LayerNode` graph + recorded SQL (HTTP space surface covered by active tests) |
| official_experimental.rs:1745 | workerd_profile_ignored | S | No workerd profile/version injection; password-spawning to pass the lone 401 assert would mislabel the test |
| official_experimental.rs:1767 | workerd_machine_link_ignored | S | `panic!`; `WebSocketPair` + fake worker absent |
| official_mcp.rs:1031 | client_mcp_attaches_for_socket_lifetime | S | `panic!`; socket is PTY bash at HEAD, no MCP JSON-RPC/tool registry (§3.2, §5) |
| official_mcp.rs:1048 | client_mcp_reload_closes_1012_and_reattaches | S | `panic!`; `location_reload` is bare 204, no socket registry to close 1012 |
| official_mcp.rs:1069 | client_mcp_single_use_ticket_flow | R (runner-up) | Mint guard is the small/backend half (in-tree, §5); name/directory-bound consumption + WS legs remain, body panics after first assert |
| official_mcp.rs:1088 | client_mcp_rejects_invalid_name | R (runner-up) | HTTP 400 leg small (in-tree validation, §5); WS pre-open close remains, body panics after first assert |
| official_mcp.rs:1105 | client_mcp_initialize_rejected_closes_1011 | S | `panic!`; no initialize handshake / 1011 attach-failure close (in-tree peer has neither, §5) |
| official_mcp.rs:1118 | client_mcp_server_shutdown_while_attached | S | `panic!`; no scoped WS teardown on shutdown |
| official_mcp.rs:1147 | codemode_opencode_scheme_self_router_with_credential | S | No `opencode://` self-router runtime; 401 slice is password-harness only (§5), body panics after |
| official_mcp.rs:1168 | rpc_handler_defect_is_500_without_leaking_detail | S | Needs a registered plugin handler that defects; `rpc_call` stub 400s everything at HEAD |
| official_mcp.rs:1188 | rpc_schema_defect_is_500_without_leaking_detail | S | Needs input-schema evaluation that defects; same stub |
| official_mcp.rs:1215 | rpc_unknown_id_or_method_error_shape | R (runner-up) | Unknown-id message is one line (in-tree); `method_not_found` leg needs a registry knowing `broken` |
| official_mcp.rs:1247 | service_status_starting_to_ready | S | `panic!`; pure in-process state machine, no Rust type/gating |
| official_mcp.rs:1259 | service_status_failure_is_sticky | S | `panic!`; same missing module |
| official_mcp.rs:1272 | service_status_stopping_is_sticky | S | `panic!`; same module + `/api/info` 503 stopping gate absent |
| official_providers.rs:443 | integration_policy_denies_connect_and_credential | R #12 | Engine landed, fixture stale (§4 #12) |
| official_pty.rs:1514 | pty_socket_detaches_when_socket_fails_while_outbox_drain_blocked | S | `panic!`; blocked-outbox fault injection not exposed by `ws_handler` |
| official_pty.rs:1525 | pty_socket_detaches_when_interrupted | S | `panic!`; no public interrupt/abort surface for a live connection |
| official_pty.rs:1539 | pty_socket_property_ordering_detach_once_and_termination | S | `panic!`; fast-check over the internal socket harness |
| official_pty.rs:1645 | pty_transport_closes_1012_when_location_reloads | S | `panic!`; `pty_ws` closes `Close(None)` only, reload is bare 204 |
| official_pty.rs:2008 | persistent_pty_isolates_servers_and_preserves_only_via_explicit_handoff | S | `panic!`; in-process `PERSISTENT_PTYS` + null handoff (§5 export/import is unwired and spawn-free by design) |
| official_pty.rs:2019 | persistent_pty_boots_fresh_when_handed_off_registration_gone | S | `panic!`; no handed-off registration store to lose |
| official_pty.rs:2031 | handoff_marks_in_flight_and_runs_hook_when_no_daemon_answers | S | `panic!`; `persistent_handoff` is a static null stub (`routes_misc.rs:6011`) |
| official_pty.rs:2040 | handoff_clears_signal_and_allows_retry_on_daemon_failure | S | `panic!`; no daemon call/failure/retry cycle |
| official_pty.rs:2050 | handoff_clears_signal_before_discarding_failed_scripts | S | `panic!`; no signal/saved-script store |
| official_pty.rs:2059 | handoff_keeps_scripts_saved_by_successful_handoff | S | `panic!`; handoff never succeeds or saves |
| official_pty.rs:2068 | handoff_caps_slow_daemon_and_clears_signal_on_timeout | S | `panic!`; no daemon to hang, no timeout applied |
| official_pty.rs:2078 | handoff_leaves_slow_daemon_uncapped_without_code_mode_budget | S | `panic!`; no CodeMode budget/prepare step |
| official_pty.rs:2087 | handoff_leaves_slow_daemon_uncapped_when_no_scripts_prepared | S | `panic!`; no prepared-script notion |
| official_pty.rs:2096 | handoff_caps_by_default_when_code_mode_prepared_scripts | S | `panic!`; no CodeMode prepare/default budget |
| official_pty.rs:2106 | handoff_single_flights_concurrent_requests | S | `panic!`; stub calls no daemon to single-flight |
| official_pty.rs:2116 | handoff_shutdown_clears_signal_before_cancelling_saved_scripts | S | `panic!`; shutdown only drains the in-process registry |
| official_pty.rs:2126 | handoff_shutdown_clears_signal_and_later_request_prepares_new | S | `panic!`; no signal/prepare step behind the stub |
| official_security.rs:979 | remote_access_pair_policy_deny_403 | R #11 | `pair_create` unconditional at HEAD; helpers in-tree (§4 #11, §5) |
| official_security.rs:1012 | defect_500_unknown_error_shape | S | Needs disk-full/shadow-table defect injection; normal GET correctly 200s. (`UnknownError`+`err_` shape exists in handlers, but no trigger) |
| official_session2.rs:1359 | session_shell_unavailable_host_503_pending | R #2 | Gate in-tree, harness env missing (§4 #2) |
| official_session2.rs:1373 | global_shell_pty_unavailable_host_503_pending | R #3 | Gate in-tree, harness env missing (§4 #3) |

## 7. Verification

- Counts recomputed by the §1 script at audit time: raw 83,
  anchored 61, per-file 17/14/13/12/2/2/1 (sums to 61); body kinds
  36 placeholder / 21 real / 4 real-then-panic (sums to 61);
  classes V1+R14+S43+L3 = 61; r10→now delta −36 by file sums to 36.
- Every handler claim above was read in source at audit time
  (fn-level grep + body reads cited inline); no test was run and no
  binary was spawned this round, per brief — all "predicted pass"
  statements are static traces and must be confirmed with
  `--ignored` runs by the implementing subagent.
- Only this file was written. Sibling r12 worktree edits (§5) are
  others' in-flight work, observed read-only; if they land before
  integration, re-run §1 and re-check §4 rows #2–#4, #7, #11 and the
  two runner-up client-MCP rows first.
