# R10 pending inventory — every ignored test in `tests/official_*.rs`

Round 10, subagent 23/24 (docs only). Method: grep `#[ignore` over
`tests/official_*.rs`, keep only lines whose stripped text starts with
`#[ignore` (real attributes), record file/line/test-name/reason string,
then read each test body (real assertions vs `panic!`/`todo!` placeholder)
and the current Rust route/handler it names. No code edited. Line numbers
are as of this inventory; routes in `src/main.rs` / `src/routes_misc.rs`
move often — re-grep the fn name before implementing.

## Count reconciliation (brief said "97 pending / 115 #[ignore]")

| measure | count |
|---|---:|
| Real `#[ignore = ...]` attributes | **97** |
| Attributes whose reason starts `pending:` | 79 |
| `panic!("pending: …")` placeholder bodies | 59 |
| `todo!("pending: …")` placeholder bodies | 7 |
| Real-body ignored tests (assertions already written) | 31 |
| Raw grep hits for `#[ignore` (incl. comment mentions) | 117 |
| Raw grep hits excluding untracked `tests/official_r10.rs` (2 comment mentions) | **115** |

So the brief's "115" is the raw grep count before `official_r10.rs`
existed; "97" is exact — it is the real attribute count, and it still
holds. `official_r10.rs` and `official_session.rs` contribute 0 ignored
tests. Per-file attribute counts: `official_pty.rs` 26, `official_events.rs`
17, `official_experimental.rs` 17, `official_mcp.rs` 16,
`official_session2.rs` 13, `official_security.rs` 4, `official_config.rs` 3,
`official_providers.rs` 1.

Main finding: many ignores are **stale** — the named Rust route/handler
has since landed (rounds 3–9), but the test is still a `panic!`
placeholder or was never re-run with `--ignored`. The cheapest next round
is mostly verify/unignore + small residual fixes, not new subsystems.

## Classification labels (first blocker, as each test is written today)

- `real-Rust-gap-with-route` — black-box Rust HTTP route/handler exists
  or is a straightforward add; no live provider, no TS internals needed.
  Includes stale ignores where only verification/test-rewrite remains.
- `TS-internal C` — upstream case drives TS/Effect internals (Layer
  overrides, fake services, `TestClock`, direct imports, generated
  client, internal counters, raw-SQL seeding, native bindings, workerd,
  plugin machinery). No wire-equivalent assertion exists to port.
- `shim-structural` — wire behaviour is port-able in principle, but the
  Rust test shim cannot drive it: no WS client, no fake/slow daemon or
  clock injection, no defect injection, no no-execution-plane host,
  single-server spawn (no restart/two-servers-one-DB), or the product
  handler behind the route is a structural stub (e.g. PTY socket reused
  as MCP transport).
- `needs-live-provider` — asserted output requires a real credentialed
  model/provider endpoint (generated text/video, voice-session broker).

## Summary counts (97 total)

| file | real-Rust-gap-with-route | TS-internal C | shim-structural | needs-live-provider | ignored |
|---|---:|---:|---:|---:|---:|
| official_config.rs | 3 | 0 | 0 | 0 | 3 |
| official_events.rs | 6 | 6 | 2 | 3 | 17 |
| official_experimental.rs | 5 | 12 | 0 | 0 | 17 |
| official_mcp.rs | 6 | 6 | 4 | 0 | 16 |
| official_providers.rs | 1 | 0 | 0 | 0 | 1 |
| official_pty.rs | 5 | 5 | 16 | 0 | 26 |
| official_security.rs | 3 | 0 | 1 | 0 | 4 |
| official_session2.rs | 10 | 1 | 2 | 0 | 13 |
| official_r10.rs / official_session.rs | 0 | 0 | 0 | 0 | 0 |
| **total** | **39** | **30** | **25** | **3** | **97** |

## Recommended next-round targets — top 15, easiest first

Verify-only items (1, 3–7, 10–12) need `cargo test -- --ignored <name>`
first; several may pass as-is once the `panic!` body is replaced.

| # | test(s) | exact route / fn | action |
|---|---|---|---|
| 1 | `official_mcp.rs:1161 mcp_resource_catalog_shape` | `GET /api/mcp/resource` → `mcp_resource_catalog` (`src/routes_misc.rs:6238`) already returns `{"resources":[],"templates":[]}` | Replace `panic!` body with shape assertion, unignore. Expect zero product change. |
| 2 | `official_security.rs:970 unknown_api_route_404` | `.fallback(get(fallback_html))` (`src/main.rs:1314`, fn `fallback_html:1031`) | Gate fallback: path starts `/api/` → 404, else SPA HTML. ~5 lines, test body already real. |
| 3 | `official_config.rs:595 fs_read_range_and_conditionals` | `GET/HEAD /api/fs/read/{*path}` → `fs_read`→`serve_file` (`src/routes_misc.rs:942/961`, Range/ETag/conditional/416 implemented) | Run `--ignored`; fix residuals only (check gzip §9 slice). |
| 4 | `official_config.rs:836 fs_read_head_and_download_headers` | same `serve_file` (HEAD metadata-only `:1054`, `download_headers`) | Run `--ignored`; fix residuals only. |
| 5 | `official_config.rs:972 fs_watch_confinement_and_disabled` | `POST /api/experimental/fs/watch` → `fs_watch_create` (`src/routes_misc.rs:1064`, confined→503 disabled, escape→404) | Run `--ignored`; fix residuals only. |
| 6 | `official_events.rs:1205 event_stream_ids_are_unique_per_connection` | `GET /api/event` → `event_stream` (`src/main.rs:972`; `stream_id()` + `connected_envelope` seed `:984-989`) | Run `--ignored`; fix residuals only. |
| 7 | `official_session2.rs:1163 admit_synthetic_compact_deleted_location_pending` | `POST /api/session/{id}/synthetic` → `session_synthetic` (`src/main.rs:593`); `/compact` → `session_compact` (`:824`) | Run `--ignored`; ensure neither handler boots/resolves location (deleted-dir case). |
| 8 | `official_session2.rs:854 session_diff_range_validation_pending` | `GET /api/session/{id}/diff` → `session_diff` (`src/main.rs:849`) | Small fix: unknown `from` currently 400 at `:868` → 404 `MessageNotFoundError{messageID}`; non-user `from` 400 add `field:"from"`. |
| 9 | `official_events.rs:1155 event_types_filter` | `GET /api/event?types=` → `event_stream` (`src/main.rs:978` `parse_event_types` + `matches_types:1000`) | Apply `matches_types` in space-catchup branch (`:1008`, currently unfiltered), then unignore. |
| 10 | `official_events.rs:1628 voice_models_exact_catalog_shape` | `GET /api/experimental/voice/models` → replace `stub_get!(voice_models, json!([]))` (`src/routes_misc.rs:65`, route `:8648`) | Static catalog handler: entries `gpt-live-1` (default), `gpt-realtime-2.1`, `grok-voice-3.0`, `gemini-3.8-live` per test needles/upstream catalog. No provider call. |
| 11 | `official_mcp.rs:953 mcp_long_name_delete_routes_to_handler_404` | `DELETE /api/experimental/mcp/{server}` → `mcp_remove` (`src/routes_misc.rs:4051`, route `:8573`) + `mcp_not_found` | Rewrite `panic!` body: ≥100-char name → 404 with name in body. Verify only. |
| 12 | `official_mcp.rs:966 mcp_app_call_not_offered_tool_is_forbidden_403` | `POST /api/experimental/mcp/{server}/app/call` → `mcp_app_call` (`src/routes_misc.rs:4102`; disabled/not-connected/not-offered → `mcp_app_forbidden`) | Rewrite `panic!` body: assert 403 `{_tag:"ForbiddenError"}`. Verify only. |
| 13 | import rejects ×5: `official_session2.rs:952,991,1013,1036,1058` (`import_rejects_clone_with_existing_messages_pending`, `…_duplicate_message_ids_…`, `…_invalid_message_…`, `…_missing_parent_…`, `…_self_parent_…`) | `POST /api/experimental/session/import` → `session_import` (`src/main.rs:690`) → `Db::import_session_at` (`src/storage.rs:982`); `ImportError`→409/400/404 mapping already at `main.rs:718-749` | Run each `--ignored`; add missing validations in `import_session_at` (duplicate ids, self-parent, message-conflict) until bodies pass. One target, five tests. |
| 14 | `official_providers.rs:443 integration_policy_denies_connect_and_credential` | `integration_connect_key` (`src/routes_misc.rs:545`) via `integration_policy_denied` (`:445`); `POST /api/credential` → `credential_create` (`:460`); `POST /api/experimental/integration/wellknown` → `integration_wellknown` (`:5619`) | Run `--ignored`; wire `integration_policy_denied` into whichever of credential/wellknown legs still store/accept. |
| 15 | `official_events.rs:1175 event_global_credential_event_delivered` | `POST /api/credential/{id}/activate` → `credential_activate` (`src/routes_misc.rs:534`, currently no `State`, publishes nothing) | Add `State<AppState>`, publish `credential.switched` via `EventBus::publish`/`envelope` (`src/events.rs:296/303`) on activate. |

Honourable mentions (next easiest, just outside top 15): `blob_upload_label_and_metadata_edit`
(`blob_create`/`blob_list`/`blob_patch`, `src/routes_misc.rs:4553+` — verify);
`basic_auth_session_token_accepted` (rewrite via existing
`start_server_with_env`, `tests/official_security.rs:73`, + pair flow
`pair_create`/`pair_connect` `src/main.rs:67/71` + `validate_token`
`src/pairing.rs:243`); `import_preserves_parent_id_pending` /
`import_upgrades_legacy_native_pending` (same `import_session_at` target
as #13); `session_move_clears_source_interactions_pending`
(`session_move`+`purge_session_interactions`, `src/main.rs:526/532`);
Panic-placeholder rewrites against landed routes: `env_secret_gating_crud_ignored`
(`secret_list/set/remove` `src/routes_misc.rs:3483+`, gate
`env_secrets_enabled:2097`), `heap_dump_snapshot_ignored` (`heap_dump:3844`),
`push_device_crud_ignored` (`push_device_*:7419+`), `automation_create_run_ignored`
(CRUD + lazy `tick_automations:2130`), `space_sse_ignored` (space routes
`:8704+`).

## Full inventory (97)

| file:line | test | class | reason / next step |
|---|---|---|---|
| official_config.rs:595 | fs_read_range_and_conditionals | real-Rust-gap-with-route | `serve_file` Range/conditional/416 landed (`routes_misc.rs:961`); verify residuals |
| official_config.rs:836 | fs_read_head_and_download_headers | real-Rust-gap-with-route | HEAD + `download_headers` landed in `serve_file`; verify |
| official_config.rs:972 | fs_watch_confinement_and_disabled | real-Rust-gap-with-route | `fs_watch_create` (`routes_misc.rs:1064`) 503-disabled/404 landed; verify |
| official_events.rs:1147 | event_encode_once_per_publish | TS-internal C | EventFeed encode counter internal (`events.rs:64`); no wire observable |
| official_events.rs:1155 | event_types_filter | real-Rust-gap-with-route | `event_stream` filter landed (`main.rs:978`); space branch `:1008` bypasses filter |
| official_events.rs:1167 | event_lag_overflow_fails_only_slow_subscriber | shim-structural | No deterministic overflow trigger; Lagged→`{}`/disconnect (`main.rs:1001-1003`) |
| official_events.rs:1175 | event_global_credential_event_delivered | real-Rust-gap-with-route | `credential_activate` (`routes_misc.rs:534`) publishes nothing; add bus publish |
| official_events.rs:1190 | event_internal_events_do_not_consume_capacity | TS-internal C | EventFeed-internal capacity filtering; no HTTP trigger |
| official_events.rs:1196 | event_encoding_failure_disconnects_then_recovers | shim-structural | No trigger injects an unencodable event |
| official_events.rs:1205 | event_stream_ids_are_unique_per_connection | real-Rust-gap-with-route | Per-connection `stream_id` seed landed (`main.rs:984`); verify |
| official_events.rs:1222 | session_log_failure_uses_reserved_failure_event | TS-internal C | Upstream failing-stream injection; `session_log` (`routes_misc.rs:8414`) is stored-only SSE |
| official_events.rs:1239 | session_log_failure_propagates_to_client | TS-internal C | Generated Effect client defect propagation is client-internal |
| official_events.rs:1247 | generate_text_returns_data_text_envelope | needs-live-provider | `generate_text_handler`→`run_text_generation` (`routes_misc.rs:4272`) needs credentialed model; shim has none |
| official_events.rs:1412 | video_generate_lifecycle_and_blob_range | needs-live-provider | `generate_video_create` (`routes_misc.rs:4426`) needs video model+credential; job never completes |
| official_events.rs:1491 | blob_upload_label_and_metadata_edit | real-Rust-gap-with-route | `blob_create/list/patch/content` landed (`routes_misc.rs:4553+`); verify |
| official_events.rs:1562 | media_stored_blob_headers_and_304 | real-Rust-gap-with-route | `media_get` (`routes_misc.rs:4907`) landed, but test seeds nothing (upstream raw-SQL seed); seed via `blob_create` |
| official_events.rs:1584 | media_capability_gated_refs | TS-internal C | Upstream raw-SQL `blob_refs` seeding; `Db::add_ref` unwired |
| official_events.rs:1590 | media_project_flag_serves_only_referenced_blobs | TS-internal C | Same SQL seeding; referenced-only serving deviation noted at `routes_misc.rs:4912` |
| official_events.rs:1628 | voice_models_exact_catalog_shape | real-Rust-gap-with-route | `voice_models` is a `stub_get!` returning `[]` (`routes_misc.rs:65`); static catalog suffices |
| official_events.rs:1648 | voice_session_transports_and_errors | needs-live-provider | `POST /voice/session` is `accept_empty` (`routes_misc.rs:8649`); real SDP/WS broker needs provider |
| official_experimental.rs:346 | artifact_plugin_backed_ignored | TS-internal C | Custom artifact plugin + `pluginsLoaded` machinery |
| official_experimental.rs:355 | automation_create_run_ignored | real-Rust-gap-with-route | CRUD + lazy tick landed (`routes_misc.rs:2917/2130`); rewrite placeholder (two-server-shared-DB leg is shim) |
| official_experimental.rs:364 | browser_tunnel_ignored | TS-internal C | Browser plugin RPC + ticket WS + `StreamWire` frames |
| official_experimental.rs:373 | env_secret_gating_crud_ignored | real-Rust-gap-with-route | `secret_list/set/remove` + gate landed (`routes_misc.rs:3483/2097`); rewrite placeholder |
| official_experimental.rs:382 | heap_dump_snapshot_ignored | real-Rust-gap-with-route | `heap_dump` auth/400/file/semaphore landed (`routes_misc.rs:3844`); rewrite placeholder |
| official_experimental.rs:391 | job_list_ignored | TS-internal C | Fake `Job.Service` Layer override populates jobs upstream |
| official_experimental.rs:400 | machine_iroh_ignored | TS-internal C | Native Iroh binding + core machine services |
| official_experimental.rs:409 | machine_link_ignored | TS-internal C | Direct `handlers/machine` import + `TestClock` + fake worker |
| official_experimental.rs:418 | machine_routes_ignored | TS-internal C | `Iroh.Testing` service injection |
| official_experimental.rs:427 | machine_workspace_routes_ignored | TS-internal C | `WorkspaceDriver.node.replace` memory/broken drivers |
| official_experimental.rs:435 | options_schema_ignored | TS-internal C | Direct `Schema.decodeUnknownOption(ServerOptions)` unit tests, no HTTP |
| official_experimental.rs:444 | push_device_crud_ignored | real-Rust-gap-with-route | `push_device_*` handlers landed (`routes_misc.rs:7419+`); rewrite placeholder |
| official_experimental.rs:453 | request_tracing_ignored | TS-internal C | Effect `Tracer.make`/`NativeSpan` internals |
| official_experimental.rs:462 | space_sse_ignored | real-Rust-gap-with-route | Space routes + `/api/event` store stream landed (`routes_misc.rs:8704+`, `main.rs:1006`); rewrite placeholder (restart leg is shim) |
| official_experimental.rs:471 | space_store_ignored | TS-internal C | `LayerNode` graph + recorded SQL + `Deferred` gates |
| official_experimental.rs:480 | workerd_profile_ignored | TS-internal C | `ServerWorkerd` Durable Object profile |
| official_experimental.rs:489 | workerd_machine_link_ignored | TS-internal C | In-memory `WebSocketPair` + fake worker |
| official_mcp.rs:953 | mcp_long_name_delete_routes_to_handler_404 | real-Rust-gap-with-route | `mcp_remove` route landed (`routes_misc.rs:4051/8573`); rewrite body |
| official_mcp.rs:966 | mcp_app_call_not_offered_tool_is_forbidden_403 | real-Rust-gap-with-route | `mcp_app_call` forbidden paths landed (`routes_misc.rs:4102`); rewrite body |
| official_mcp.rs:981 | client_mcp_attaches_for_socket_lifetime | shim-structural | `client_mcp_attach` (`routes_misc.rs:8538`) reuses PTY bash handler, not MCP JSON-RPC; shim has no WS-MCP client |
| official_mcp.rs:995 | client_mcp_reload_closes_1012_and_reattaches | shim-structural | Needs WS client + reload lifecycle over attached sockets (no socket registry) |
| official_mcp.rs:1010 | client_mcp_single_use_ticket_flow | real-Rust-gap-with-route | `client_mcp_token` (`routes_misc.rs:8533`) mints unconditionally; add `x-opencode-ticket: 1`/origin gate (consume already in attach) |
| official_mcp.rs:1022 | client_mcp_rejects_invalid_name | real-Rust-gap-with-route | Add `^[a-zA-Z0-9_-]+$` validation in client-MCP handlers (HTTP 400 leg first; WS-reject leg needs WS shim) |
| official_mcp.rs:1033 | client_mcp_initialize_rejected_closes_1011 | shim-structural | WS JSON-RPC `initialize` semantics absent (PTY handler behind route) |
| official_mcp.rs:1043 | client_mcp_server_shutdown_while_attached | shim-structural | Scoped WS teardown on server shutdown absent in product+shim |
| official_mcp.rs:1063 | codemode_opencode_scheme_self_router_with_credential | TS-internal C | `CodeModeApi` services over Layer-built routes upstream |
| official_mcp.rs:1079 | rpc_handler_defect_is_500_without_leaking_detail | TS-internal C | Plugin handler defect injection; `rpc_call` is a stub (`routes_misc.rs:6242`) |
| official_mcp.rs:1093 | rpc_schema_defect_is_500_without_leaking_detail | TS-internal C | Input-schema filter defect injection |
| official_mcp.rs:1109 | rpc_unknown_id_or_method_error_shape | real-Rust-gap-with-route | Split `rpc_call` (`routes_misc.rs:6242`) errors: unknown id→`rpc.unavailable`, known id/unknown method→`rpc.method_not_found` (upstream `core/rpc.ts:111-114`) |
| official_mcp.rs:1125 | service_status_starting_to_ready | TS-internal C | Pure in-process Effect `Ref` state machine; upstream test has no HTTP |
| official_mcp.rs:1135 | service_status_failure_is_sticky | TS-internal C | Same state machine, fail-sticky leg |
| official_mcp.rs:1146 | service_status_stopping_is_sticky | TS-internal C | Same state machine, stopping leg (+ `/api/info` shutdown is product) |
| official_mcp.rs:1161 | mcp_resource_catalog_shape | real-Rust-gap-with-route | `mcp_resource_catalog` already correct (`routes_misc.rs:6238`); rewrite body only |
| official_providers.rs:443 | integration_policy_denies_connect_and_credential | real-Rust-gap-with-route | `integration_policy_denied` (`routes_misc.rs:445`) wired in connect; check credential/wellknown legs |
| official_pty.rs:1348 | pty_socket_delivers_input_in_order_and_detaches_on_client_close | TS-internal C | Upstream drives internal `PtySocket` with a fake socket |
| official_pty.rs:1356 | pty_socket_writes_queued_output_through_close_frame_and_detaches | TS-internal C | Same internal-socket harness |
| official_pty.rs:1364 | pty_socket_detaches_when_socket_fails_while_outbox_drain_blocked | TS-internal C | Same internal-socket harness |
| official_pty.rs:1371 | pty_socket_detaches_when_interrupted | TS-internal C | Same internal-socket harness |
| official_pty.rs:1381 | pty_socket_property_ordering_detach_once_and_termination | TS-internal C | fast-check property over internal socket abstraction |
| official_pty.rs:1391 | pty_transport_preserves_replay_text_binary_resize_reconnect_and_exit | shim-structural | `pty_connect`+`pty_ws` exist (`routes_misc.rs:5026`); shim lacks WS client, replay/cursor/4404 unverified |
| official_pty.rs:1399 | pty_transport_closes_1012_when_location_reloads | shim-structural | Needs WS client + reload socket lifecycle |
| official_pty.rs:1407 | fetch_pty_ticket_checks_and_consumption | real-Rust-gap-with-route | Ticket mint/consume-before-upgrade landed (`routes_misc.rs:5018/5035`); HTTP legs verify |
| official_pty.rs:1417 | persistent_pty_reads_latest_controlled_terminal_with_line_counts | real-Rust-gap-with-route | `persistent_read` `lines` validation landed (`routes_misc.rs:5372`); screen text empty (hub note `:5065`) |
| official_pty.rs:1425 | persistent_pty_renames_and_resizes_independently | real-Rust-gap-with-route | `persistent_update` landed (`routes_misc.rs:5302`); rewrite placeholder |
| official_pty.rs:1433 | persistent_pty_renames_without_feature_check_and_hides_unknown | shim-structural | Upstream uses a fake daemon; no daemon injection in shim |
| official_pty.rs:1441 | persistent_pty_rejects_missing_or_non_directory_cwd | real-Rust-gap-with-route | `persistent_create_impl` (`routes_misc.rs:5142`) cwd validation; rewrite placeholder |
| official_pty.rs:1449 | persistent_pty_creates_two_terminals_for_one_session | real-Rust-gap-with-route | `persistent_create_session` (`routes_misc.rs:5268`) + `PERSISTENT_CURRENT`; rewrite placeholder |
| official_pty.rs:1457 | persistent_pty_isolates_servers_and_preserves_only_via_explicit_handoff | shim-structural | Two-servers-one-DB + restart handoff not expressible in shim |
| official_pty.rs:1465 | persistent_pty_boots_fresh_when_handed_off_registration_gone | shim-structural | Restart + handoff-daemon lifecycle absent in shim |
| official_pty.rs:1474 | handoff_marks_in_flight_and_runs_hook_when_no_daemon_answers | shim-structural | `persistent_handoff` null stub (`routes_misc.rs:5479`); CodeMode hook + fake daemon injection needed |
| official_pty.rs:1482 | handoff_clears_signal_and_allows_retry_on_daemon_failure | shim-structural | Fake-daemon failure injection needed |
| official_pty.rs:1490 | handoff_clears_signal_before_discarding_failed_scripts | shim-structural | Fake-daemon failure injection needed |
| official_pty.rs:1498 | handoff_keeps_scripts_saved_by_successful_handoff | shim-structural | Fake-daemon success injection needed |
| official_pty.rs:1506 | handoff_caps_slow_daemon_and_clears_signal_on_timeout | shim-structural | Slow-daemon/clock injection needed |
| official_pty.rs:1514 | handoff_leaves_slow_daemon_uncapped_without_code_mode_budget | shim-structural | Slow-daemon/clock injection needed |
| official_pty.rs:1522 | handoff_leaves_slow_daemon_uncapped_when_no_scripts_prepared | shim-structural | Slow-daemon/clock injection needed |
| official_pty.rs:1530 | handoff_caps_by_default_when_code_mode_prepared_scripts | shim-structural | Slow-daemon/clock injection needed |
| official_pty.rs:1538 | handoff_single_flights_concurrent_requests | shim-structural | Daemon-call counting injection needed |
| official_pty.rs:1546 | handoff_shutdown_clears_signal_before_cancelling_saved_scripts | shim-structural | Shutdown + fake-daemon injection needed |
| official_pty.rs:1554 | handoff_shutdown_clears_signal_and_later_request_prepares_new | shim-structural | Shutdown + fake-daemon injection needed |
| official_security.rs:870 | basic_auth_session_token_accepted | real-Rust-gap-with-route | Spawn-env + pairing-token middleware landed (`main.rs:1128`, `start_server_with_env` in test file); rewrite body via real pair flow |
| official_security.rs:923 | remote_access_pair_policy_deny_403 | real-Rust-gap-with-route | No pair-policy gate: add remote-access-off check in `pair_create` (`main.rs:67`) → 403 `ForbiddenError`; password env via `start_server_with_env` |
| official_security.rs:956 | defect_500_unknown_error_shape | shim-structural | Needs SQLITE_FULL/shadow-table defect injection; body has no trigger |
| official_security.rs:970 | unknown_api_route_404 | real-Rust-gap-with-route | `fallback_html` serves SPA for `/api/*` too (`main.rs:1031/1314`); gate to 404 |
| official_session2.rs:730 | session_move_clears_source_interactions_pending | real-Rust-gap-with-route | `session_move`+`purge_session_interactions` landed (`main.rs:526/532`, `routes_misc.rs:6249`); per-location store scoping is residual |
| official_session2.rs:854 | session_diff_range_validation_pending | real-Rust-gap-with-route | `session_diff` landed (`main.rs:849`); unknown-`from` must be 404 `MessageNotFoundError`, 400 needs `field:"from"` |
| official_session2.rs:886 | import_preserves_parent_id_pending | real-Rust-gap-with-route | `session_import`→`import_session_at` landed (`main.rs:690`, `storage.rs:982`); verify parent filter |
| official_session2.rs:913 | import_upgrades_legacy_native_pending | real-Rust-gap-with-route | Legacy native-data transform inside `import_session_at` (`storage.rs:982`); verify |
| official_session2.rs:952 | import_rejects_clone_with_existing_messages_pending | real-Rust-gap-with-route | `MessageConflict`→409 mapped (`main.rs:727`); verify `import_session_at` detection |
| official_session2.rs:991 | import_rejects_duplicate_message_ids_pending | real-Rust-gap-with-route | Duplicate-id validation in `import_session_at` (`storage.rs:982`) |
| official_session2.rs:1013 | import_rejects_invalid_message_pending | real-Rust-gap-with-route | `ImportError::Invalid`→400 mapped (`main.rs:741`); verify payload validation |
| official_session2.rs:1036 | import_rejects_missing_parent_pending | real-Rust-gap-with-route | `ParentNotFound`→404 mapped (`main.rs:736`); verify |
| official_session2.rs:1058 | import_rejects_self_parent_pending | real-Rust-gap-with-route | Self-parent check in `import_session_at`, same 404 mapping |
| official_session2.rs:1092 | session_instances_http_isolation_skeleton | TS-internal C | Per-session Effect instances/plugins/TestLLM internals upstream |
| official_session2.rs:1163 | admit_synthetic_compact_deleted_location_pending | real-Rust-gap-with-route | `session_synthetic`/`session_compact` landed (`main.rs:593/824`); verify deleted-location admission |
| official_session2.rs:1325 | session_shell_unavailable_host_503_pending | shim-structural | Rust always has an execution plane (`session_shell` runs the command, `main.rs:547`); needs a no-execution-plane host toggle |
| official_session2.rs:1339 | global_shell_pty_unavailable_host_503_pending | shim-structural | Same toggle needed for `POST /api/shell` + `/api/pty` (`routes_misc.rs:8630/8626`) |

## Cross-refs

- Upstream A/B/C classification this builds on: `docs/official-classification.md`.
- MCP priorities (P0–P3) cited in ignore strings: `docs/official-mcp-notes.md`.
- PTY/persistent-PTY design notes: `docs/r5-persistent-pty-notes.md`, `docs/r4-pty-notes.md`.
- Media/blob contracts: `docs/r8-media-notes.md`, `docs/r3-generate-notes.md`.
- Route coverage snapshot: `docs/route-coverage.md`.
