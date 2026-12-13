# R36-4 — final NOT-RUN / ignored completion assessment (docs only)

Scope: this file only (new). No code edits, no builds, no test runs.
Method: `scripts/official-full.sh` ROWS at HEAD `075696e` (22
`NOT-RUN` rows, lines 68–134); anchored `^\s*#\[ignore\b` grep over
`tests/official_*.rs` (exactly 10); every `(c)` claim below verified
by grepping the named active test in-tree (no `#[ignore]` anchor on
it). Prior ledgers `docs/r26-remaining.md`, `docs/r28-ledger.md`,
`docs/r31-ledger.md` are superseded where post-r31 commits
(`20195e0` encode-once/noise/streammux, `64152f0` link transport/
raw-target guard/handoff, `00d09f0` streammux gateway/defect layer,
`075696e` tunnel egress/link interop/auth legs) changed the answer;
those deltas are called out per row.

## Class definitions

- **(a) PERMANENTLY STRUCTURAL** — the upstream file/body cannot
  become Rust evidence without the named absent substrate (JS plugin
  runtime, workerd, Iroh transport, or the precisely-named Effect.js
  in-process equivalent / live entitlement). Sub-leg mirrors may
  exist; they do not flip the class. Do not force these green with
  shims — a shim pass is bun-process evidence, not Rust evidence.
- **(b) ACHIEVABLE** — bounded Rust work remains (named, with
  effort S/M/L/XL). The upstream file typically stays NOT-RUN; the
  work closes a behavior gap via mirror/parity/probe, not a runner
  row (except `process`, §1 #13).
- **(c) DONE-EQUIVALENT** — behavior is covered by active mirror(s)
  named in the row (grep-verified). The file stays NOT-RUN because
  its harness is in-process TS, not because behavior is missing.

Mixed files carry one primary class; residual sub-legs are named in
the row. Tally: NOT-RUN **(a) 8 · (b) 5 · (c) 9 = 22**; ignored
**(a) 9 · (b) 0 · (c) 1 = 10**; combined **(a) 17 · (b) 5 · (c) 10 = 32**.

## 1. The 22 NOT-RUN upstream files (`scripts/official-full.sh`)

| # | File | Class | Basis: substrate, or work + effort | Active mirror evidence (grep-verified) / residual |
|---|---|---|---|---|
| 1 | `auth.test.ts` | (c) | Direct `ServerAuth` import; no HTTP surface mints/forges tokens. File permanently NOT-RUN. | `src/pairing.rs` units `session_token_matches_upstream_issue_session`, `empty_password_issues_and_verifies_no_session` (plus `verify_session_*` stamp variants); HTTP `session_cookie_hmac_auth_matches_upstream`, `pairing_browser_redeem_wire_flow`, `pairing_token_as_basic_password_200_wrong_token_401`. Residual noted r32 §3: API-token cross-restart portability is unit-only (store-random token vs upstream HMAC session token; same-process behavior identical). |
| 2 | `browser-tunnel.test.ts` | (a) | **JS plugin runtime substrate:** `opencode.browser` plugin (`Plugin.define`, `Browser.Definition` RPC registration), plugin-attach ticket minting, `StreamWire` frames inside the plugin host; secondary `ServerProcess.start` boot. First assertion (`STREAM_CAPABILITY`, :140) unreachable without a plugin attach. Closing it = honest plugin host, L–XL, product-gated. | Sub-legs only: `browser_tunnel_upgrade_refused_without_plugin`; `official_pty.rs` `browser_tunnel_ws_without_ticket_is_401`, `browser_tunnel_ws_with_empty_ticket_is_401`, `browser_tunnel_ws_with_fake_ticket_is_403`, `browser_tunnel_ws_without_ticket_but_credentialed_is_403`; `tunnel_ws` unit `tunnel_egress_ws_duplex_loopback_echo` (gateway egress mechanics, not plugin RPC). |
| 3 | `defect-response.test.ts` | (b) | **Work M–L:** storage primary-code mapping beyond the SQLITE_FULL text match (`types::db_error_message`, codes 5/6/8/10/11/26/14 via `sqlite_error_code`), ENOSPC black-box analogue for legs 1–2, mutex-poison sweep (`session.rs`/`main.rs` lock unwraps); decisions owed: release `panic="unwind"` flip, `record_event` failure propagation (r33 §6). File stays NOT-RUN regardless: connection-affine PRAGMA/TEMP injection into Rust's own SQLite connection is unreachable from a bun harness (`docs/r27-defect.md` §2, `docs/r33-defect.md` §6). | `official_security.rs` `defect_500_unknown_error_shape`, `unknown_api_route_404`; `src/main.rs` `defect_middleware_tests` (r33 §5: empty-500 rewrite to generic `UnknownError` + redacted-route log; panic catch dev/test only, inert under release `panic="abort"`). |
| 4 | `event-feed.test.ts` | (c)* | `EventFeed.make` + core Bus/Agent in-process imports. *Residual injected-fault legs are the two ignored rows in §2 (`event_encode_once_per_publish` wire-counter form, `event_encoding_failure…`); all wire-observable legs mirrored. | `official_events.rs`: `event_sse_delivers_to_multiple_subscribers`, `event_types_filter`, `event_lag_overflow_fails_only_slow_subscriber`, `event_sse_triggered_frame_framing_and_envelope`; `src/events.rs` `encode_once_filtered_subscribers_share_one_frame_arc`. (Post-r31 delta: encode-once payload landed in `20195e0`.) |
| 5 | `fetch-option.test.ts` | (a) | **Embedder substrate:** the embedder-provided `options.fetch` *is* the SUT (`createRoutes` Layer.build); a standalone binary has no embedder fetch surface. No honest forcing shim exists. Permanent. | None (`official_pty.rs` header: context only, no case ported). |
| 6 | `flag-channel.test.ts` | (c) | `createEmbeddedRoutes` + Global/TestAI/Image layer substitution; router never used upstream. Rust-native port covers channel + media-blob behavior (r30 verdict: coverage CLOSED by port). File stays NOT-RUN. | `official_config.rs`: `flag_channel_endpoint_defaults_dev_latest_unknown_unset_and_all`, `flag_channel_media_blob_prompt_channel_defaults_and_env_overrides`, `flag_media_blob_env_precedence_over_config_and_wildcards_prompt`; `official_events.rs` `media_flag_off_prompt_keeps_inline_and_mints_no_blob`; `src/config.rs` `feature_flags_*` units. |
| 7 | `handler-policy.test.ts` | (c) | Direct `handlers/session-error` imports (`missingSession`, `failedMessageDecode`). Residual optional only: log-line capture needs a tracing-subscriber harness (S–M if ever built; helpers already log ref+ids only). | `official_security.rs`: `handler_policy_missing_session_exact_body`, `handler_policy_missing_message_exact_body`; `src/session.rs` `missing_session_mapping_matches_upstream`, `failed_message_decode_body_matches_upstream`; `src/types.rs` `message_decode_error_body_exact_keys_and_message`. |
| 8 | `machine-iroh.test.ts` | (a) | **Iroh transport substrate:** native `iroh-binding` endpoint lifecycle + dial, QUIC carrier over Iroh endpoints, `makeWorker` dial, core Machines/Link services, `Iroh.Testing`. Landed ≠ transport: `machine_carrier.rs` 2-byte carrier codec + `machine_noise.rs` Noise XX (WS carrier) + `tunnel_mux.rs` streammux exist, but there is no `iroh` dependency or endpoint in `Cargo.toml`. XL. | Sub-legs: `machine_carrier.rs` `validate_machine_relays`, `validate_invite_reach_url_and_iroh_items`; `machine_noise.rs` `published_noise_xx_vectors_known_answer`. First unreachable assertion: 900-message carrier reassembly (`machine-iroh.test.ts:52-60`, §2 row 6). |
| 9 | `machine-link.test.ts` | (b) | **Work M (remainder):** injected-clock keepalive mirror (TestClock equivalent; no keepalive path found by grep at HEAD), paired-worker state-transition pins, fake-worker-process fixture equivalent (in-process `snow` initiator in the black-box test already replaces most of it). File stays NOT-RUN (direct `handlers/machine` imports). Post-r31 delta: Noise XX handshake + hello admission over WS landed, so the r23 STRUCTURAL core is now mirrored. | `official_experimental.rs`: `machine_link_black_box_interop`, `machine_link_garbage_frames_close_1008`, `machine_link_upgrade_101_leg` (plus active 101 assert in `machine_link_ignored`); `tunnel_ws` units `link_handshake_hello_and_frames_echo_duplex`, `link_refusals_bad_proof_flag_and_unknown_key`, `link_rekey_at_small_interval_echoes_across_thresholds`, `link_frames_resume_mid_message_restores_reassembly`. |
| 10 | `machine-routes.test.ts` | (b) | **Work M:** split-leg gated probe (HTTP legs via the process gate; file stays NOT-RUN) + paired/online/offline/incompatible transition pins, update-success/worker-refusal legs, file-ops-via-remote-worker legs. Residual (a) sub-leg: `Iroh.Testing` `provideService` offline binding cannot cross into the Rust child (needs Iroh transport, row 8). | `official_experimental.rs`: `machine_routes_http_crud_leg`, `machine_routes_ignored` (active; name stale); the `ws:` dial leg is now exercised inside `machine_link_black_box_interop`. |
| 11 | `options.test.ts` | (c)* | Direct `Schema.decodeUnknownOption(ServerOptions)` unit. *Deliberate divergence, pinned:* port `0` rejected (standalone binary cannot report an ephemeral bind; upstream accepts `0..=65535`); embedder-only fields (`app`, `events.persist`, `cors`, `fetch`) have no counterpart in the Rust `{port, host}` shape and are explicitly not claimed. | `src/options.rs` units incl. `port_zero_rejected`, `port_boundaries_and_typical_values_accepted`, `options_valid_port_and_host`, `options_invalid_port_is_err_not_fallback`; `official_experimental.rs` `options_schema` (process-level exit 2 pin). |
| 12 | `persistent-pty-handoff.test.ts` | (c) | `makePersistentPtyHandoff` + `TestClock` + fake `pty.handoff`. Post-r31 delta: both r31 remainders closed — timeout message now byte-identical upstream text, single-flight now truly concurrent. Wire counterpart covered by `persistent-pty` 7/7 gated (upstream-a). File stays NOT-RUN. | `official_pty.rs`: `handoff_caps_slow_daemon_and_clears_signal_on_timeout`, `handoff_single_flights_concurrent_requests`, `handoff_single_flights_truly_concurrent_requests`, `handoff_concurrent_callers_share_timeout_and_upstream_message` (11 handoff mirrors total there); `HANDOFF_TIMEOUT_MESSAGE` = `"process daemon handoff preparation timed out"` (`src/routes_misc.rs:7650`). |
| 13 | `process.test.ts` | (b) | **Work S (runner/policy decision):** r33 flip condition is now met (raw-target guard + in-crate mirrors landed), so the remaining step is a gated re-verify plus adding the file to `scripts/upstream-a.sh` FILES *with* the annotation "T2/T4 Rust-served via dedicated spawn; T1/T3 vacuous TS-boot" — a policy call on vacuous-leg credit in runner totals (r32 §7 / r33 §Recommendation). Residual (a) sub-legs, permanent: T1 frontend `transform` callback is the SUT (SSE `updateAvailable` stubs, `br` compression, dropped `cors:` origins) and T3 `remoteURLs` closure — callbacks cannot cross the process boundary. | `official_security.rs`: `raw_target_guard_password_server`, `raw_target_guard_no_password_server`; `official_mcp.rs` `pairing_browser_redeem_wire_flow`; `official_experimental.rs` `session_cookie_hmac_auth_matches_upstream`. Gated evidence record: r33-process 4/0/147 with spawns only for T2/T4 (2 genuine Rust passes, 2 vacuous). |
| 14 | `pty-socket.property.test.ts` | (c) | `runPtySocket` + fake Effect `Socket` + fast-check. Wire invariants (ordered outbound, nothing after close, detach-once) mirrored; in-process latency/coalescing schedules excluded by design (TCP/tungstenite internals, not wire-observable — suite header). | `official_pty_socket.rs` (12 active tests; property leg per header leg-map) + `official_pty.rs` `pty_socket_property_ordering_detach_once_and_termination`. |
| 15 | `pty-socket.test.ts` | (c) | `runPtySocket` + fake `Socket`/`Queue`. Documented excluded residuals: blocked-drain flood precondition (flaky, excluded), interrupt mapped to the reload-1012 analogue (no Fiber on the wire). | `official_pty.rs`: `pty_socket_delivers_input_in_order_and_detaches_on_client_close`, `pty_socket_writes_queued_output_through_close_frame_and_detaches`, `pty_socket_detaches_when_socket_fails_while_outbox_drain_blocked`, `pty_socket_detaches_when_interrupted`; `official_pty_socket.rs` wire legs (12 active). |
| 16 | `request-tracing.test.ts` | (a) | **Effect.js substrate:** custom `Tracer.make` / `NativeSpan` parentage + `withoutParentSpan` direct imports — the in-process span tree is the SUT; no HTTP surface can observe it. Permanent. | Wire sub-leg only: `request_tracing_propagates_traceparent_active` (inbound `traceparent`/`tracestate` forwarding to providers). |
| 17 | `service-status.test.ts` | (c) | Direct `Status.make` unit. HTTP cannot drive Starting/Failed/Stopping (no endpoint flips `fail`/`begin_stopping`); transition semantics are exact in Rust. File permanently NOT-RUN. | `src/service_status.rs` `mod tests` (starting→ready only-from-starting, sticky fail, idempotent `begin_stopping` — names enumerated at `official_mcp.rs:1940-1958`); `official_mcp.rs` `service_status_fresh_server_info_is_ready`, `service_status_fresh_server_info_is_not_failed`, `service_status_fresh_server_info_is_not_stopping`. |
| 18 | `session-instances.test.ts` | (a) | **Embedded-graph + JS plugin substrate:** `createEmbeddedRoutes` with 13 core imports, per-session `Instance.Service` LayerMap selector, JS plugin hooks (prompt/context/generate/permission/tool/command transforms), `TestAI`/`aiClient.replace` scripted-LLM substitution. No bounded seam; a Rust-native analogue is an XL new-surface design, and hook parity still needs the plugin runtime (row 2). | HTTP-observable half: `official_session2.rs` `session_instances_http_isolation_active` (own/foreign form+permission isolation, 404/204). |
| 19 | `space-store.test.ts` | (b) | **Work M:** in-crate direct-store mirror in `src/space.rs` for `SpaceRows.remove/purge/floor` raw semantics and `hold()`/`Deferred`-gate commit/delivery/subscribe interleavings. Residual (a) sub-leg: `recordedSql` statement-count assertions and Fiber lock-ordering (upstream DB `LayerNode` recording substrate; Rust storage is direct rusqlite — counted statements have no counterpart by design). | `official_experimental.rs`: `space_store_paged_sync_wire_leg`, `space_purge_floor_wire_leg`; `src/space.rs` units incl. `sync_spaces_validates_and_preserves_request_order`, `sync_one_empty_space_foreign_cursor_and_invalid_space`. |
| 20 | `sse-failure.test.ts` | (a) | **Effect.js substrate:** own fake `HttpApi` app + `Stream.die` injection + `schemaErrorLayer`, plus generated Effect client over a mock `HttpClient` (`Cause` propagation). Not the real routes; no Rust wire trigger exists. Permanent. | None active (see §2 rows 3–4). |
| 21 | `workerd-machine-link.test.ts` | (a) | **workerd runtime substrate:** `ServerWorkerd` + in-memory `WebSocketPair` + `WorkerdMachineLink.serve`/join + `makeWorker` `Link.connect`. XL. (The Link transport over real WS has landed — `tunnel_ws` — but pair/serve/join semantics are the SUT here.) | None for pair semantics (§2 row 7); real-WS link behavior is covered under row 9. |
| 22 | `workerd.test.ts` | (a) | **workerd runtime substrate:** DurableObject storage, ~24-service replacement graph, `TestClock` alarms. XL. | Profile sub-leg only: `workerd_profile_ignored` in `official_experimental.rs` is active despite its name (401/200 `/api/info` legs, `workerd.test.ts:51-61`); DO storage/alarms legs have no counterpart. |

Category tally (primary substrate): TS-unit 11 (`auth`, `event-feed`,
`handler-policy`, `options`, `persistent-pty-handoff`, both
`pty-socket`, `request-tracing`, `service-status`, `space-store`,
`sse-failure`) · createRoutes/embedded-graph 5 (`defect-response`,
`fetch-option`, `flag-channel`, `machine-link`, `session-instances`)
· ServerProcess-transform 2 (`machine-routes`, `process`) ·
plugin-host 1 (`browser-tunnel`) · workerd 2 · Iroh 1. Total 22.

## 2. The 10 ignored ported tests (`tests/official_*.rs`)

Anchored grep at HEAD: `official_events.rs` 5, `official_experimental.rs`
2, `official_mcp.rs` 3. Several bodies are `todo!`/panic placeholders;
removing an `#[ignore]` is only a flip when the body asserts
Rust-served behavior — none of the (a) rows below can flip that way.

| # | Test (anchor line) | Class | Substrate / work | Mirror evidence |
|---|---|---|---|---|
| 1 | `event_encode_once_per_publish` (`official_events.rs:1318`) | (c)* | TS-internal counting-`encode()` injection (`EventFeed.make(source, {encode})`; output even replaced by bare `event.type`). Post-r31 (`20195e0`): bus payload is now a pre-encoded `Arc<str>` shared by every matching subscriber, so encode-once *semantics* are covered in-crate. *Wire form permanently structural:* deterministic `serde_json` output is byte-identical for 1 vs N encodes, so no wire client can count them; a counter endpoint would be invented divergent surface. Body stays ignored by design. | `src/events.rs` unit `encode_once_filtered_subscribers_share_one_frame_arc` (:2502, `Arc::ptr_eq` assert across filtered subscribers). |
| 2 | `event_encoding_failure_disconnects_then_recovers` (`official_events.rs:1761`) | (a) | Throwing-encoder injection on `evt_bad` (`event-feed.test.ts:176-200`); Rust has no encoder option or `EncodingError` surface — a `Value` is encodable by construction, so no wire payload can be the bad event. Permanent. | None. |
| 3 | `session_log_failure_uses_reserved_failure_event` (`official_events.rs:1844`) | (a) | Fake-app `Stream.die` injection (`sse-failure.test.ts:15-49`); Rust `session_log` is 404-pre-stream / buffered-stored-only with no reserved failure frame. Permanent. | None. |
| 4 | `session_log_failure_propagates_to_client` (`official_events.rs:1874`) | (a) | Generated Effect client over mock `HttpClient` (`sse-failure.test.ts:51-71`); neither half exists in Rust (no reserved failure frame, no Effect `Cause` client). Depends on row 3. Permanent. | None. |
| 5 | `voice_grok_session_live_xai_ignored` (`official_events.rs:3054`) | (a) | **Live-entitlement substrate (account):** a real `XAI_API_KEY` must be *accepted* by `https://api.x.ai/v1/realtime/client_secrets` and the client WS handshake completed against the returned live `wss` URL. Live-only manual smoke; never CI. Not fixable with code alone. | Hermetic mirrors active: `voice_grok_session_websocket_via_fake_xai`, `voice_grok_session_websocket_via_stored_xai_credential` (fake-mint service). |
| 6 | `machine_iroh_ignored` (`official_experimental.rs:1371`) | (a) | **Iroh transport:** native Iroh binding/endpoint/dial absent (no `iroh` dep); first unreachable assertion is 900-message carrier reassembly (`machine-iroh.test.ts:52-60`). Carrier codec + Noise-over-WS landed; Iroh QUIC dial did not. XL (see §1 row 8). | `machine_carrier.rs` / `machine_noise.rs` sub-legs only. |
| 7 | `workerd_machine_link_ignored` (`official_experimental.rs:3083`) | (a) | **workerd runtime:** `WebSocketPair` / `ServerWorkerd` absent; first unreachable assertion `socket.binaryType` after serve/join (`workerd-machine-link.test.ts:133-150`). Note: the stale header text "machine link is `accept_empty` stub" is superseded — the real-WS link is live (row 9 mirrors); pair semantics remain workerd-only. XL. | None for pair semantics. |
| 8 | `rpc_handler_defect_is_500_without_leaking_detail` (`official_mcp.rs:1852`) | (a) | **JS plugin runtime:** no plugin RPC registry in Rust to register `broken/handler` (upstream registers JS closures in-process, `rpc-handler-errors.test.ts:41-50`); `rpc_call` empty-registry 400 `rpc.unavailable` is the correct unregistered result. First failure 400 ≠ 500. The upstream-c 2/2 pass is shim-captured-registry evidence, not the Rust binary — do not credit it here. | None Rust-side. Upstream file is shim-covered in upstream-c. |
| 9 | `rpc_schema_defect_is_500_without_leaking_detail` (`official_mcp.rs:1874`) | (a) | **JS plugin runtime:** same registry absence, plus no input-schema evaluation to register the throwing `broken/schema` filter (Effect Schema codecs live in the JS closures). Permanent without plugin execution. | None Rust-side (upstream-c shim pass as row 8). |
| 10 | `rpc_unknown_id_or_method_error_shape` (`official_mcp.rs:1904`) | (a) | **JS plugin runtime (known-id leg):** differentiating `broken/nope` (`rpc.method_not_found`) from unknown-id (`rpc.unavailable`) requires a registry that knows `broken`. First failure is that type mismatch. | Unknown-id leg already extracted active: `rpc_unknown_id_error_shape` (`official_mcp.rs:1814`). |

## 3. Verification matrix state

| Surface | State | Provenance / caveat |
|---|---|---|
| Spec routes | **212/212 registered** (171 paths, 0 missing) | `docs/route-coverage.md` (generated): 212 ops matched by path+method. Registration only — behavioral parity is the table above, not this number. |
| Ported official suites | **323 active / 0 fail claimed / 10 pending** | Static count recomputed this round by grep (no build): 333 `#[test]`/`#[tokio::test]` attrs − 10 anchored ignores = 323 (config 18, events 55+5, experimental 30+2, mcp 36+3, permissions 8, providers 8, pty 66, pty_socket 12, r10 3, r10b 4, r10c 2, security 26, session 10, session2 38, session_stream 7). **CI provenance lags by one commit:** last CI-confirmed in-tree run is r35 (below) at 322; HEAD `075696e` adds one active experimental test (29→30) whose CI pass-rate recompute has not landed yet (`docs/PORTING.md`: "CI pass-rate block recomputes next run"). |
| Upstream A | **51/51 pass, 0 fail** (20 files) | Recorded result JSON, re-verified 2026-12-13 after the tmpfs-loss harness rebuild (`docs/PORTING.md:341-342`, `docs/UPSTREAM-TESTS.md` r19/r21 updates). Includes C-class `model` and `persistent-pty` (7) via the gated process shim. **Not re-run this round** (docs-only; harness lives in `/tmp/opencode/upstream`). |
| Upstream B | **42/42 pass, 0 fail** (13 files) | Same recorded ledger. Shim-assisted: `integration-policy` passes through the local `createRoutes` forwarder; `space`/`fs` rely on shim-side fixtures. Real under that harness; not proof the Rust server alone answered every assertion. |
| Upstream C runner | **36/36 pass, 0 fail** (15 files) | Runner ledger, **not** the strict C tally (strict classification remains 4 Yes / 8 Partial / 37 No of 49 C files unless recounted from Rust-served evidence — `docs/PORTING.md:251-257`). Several legs are shim-served: `client-mcp` 6 incl. 1 TS-boot leg without the process gate, `schema-error` encoding failure synthesized shim-side, `remote-access` 2 Rust-served HTTP tests + 1 upstream policy leg (C runner leaves `RUST_SHIM_PROCESS` unset). |
| NOT-RUN ledger | **22** (this doc §1) | 69 files = 47 runnable-unique + 22 NOT-RUN; runner mentions 20+13+15+22 = 70 (`model` double-counted once). `scripts/official-full.sh` ROWS are authoritative. |

CI history (documented runs, `docs/r30-ci.md` … `docs/r35-ci.md`;
all via GitHub CLI, no local builds in those rounds either):

| Round doc | Head | Official suites | cargo-test primary unit binary |
|---|---|---|---|
| r30-ci | (pre-`0ee5eac` tree) | 309/310 = 99.7% (1 fail: PTY snapshot race, later fixed atomically) | 910 passed |
| r31-ci (run 49111284960) | `0ee5eac` | **315/315 = 100.0%**, 10 pending | 929 passed |
| r32-ci | (`20195e0` tree) | 314/315 = 99.7% (1 fail; bot recorded the dip) | 954 passed |
| r33-ci | (`64152f0` tree) | **320/320 = 100.0%**, 10 pending | — |
| r35-ci (run 49117609624) | `00d09f0` | **322/322 = 100.0%**, 10 pending (bot `178b7d1`) | 989 passed (0 failed overall) |
| HEAD `075696e` | — | 323 by static count; **CI run not yet documented** | pending next run |

The pending count was 10 in every run from r31 through r35 — the
same 10 anchors as §2 (flips since then were of previously-ignored
bodies in other files, keeping the total at 10 while active grew).
Harness durability caveat applies to all upstream numbers: the
checkout + shim patches live only under `/tmp/opencode/upstream`
(tmpfs); a host restart wipes them and results stand as the last
recorded measurements until rebuilt (documented in
`docs/UPSTREAM-TESTS.md` r18/r19 and r32/r33 freshness notes).

## 4. Remaining gaps for a 1:1 claim

The honest current claim is: routes 212/212 *registered*, 323
active ported tests green (CI-pending for the +1 at HEAD), upstream
runner ledgers A 51/51 · B 42/42 · C 36/36 *shim-assisted*. A 1:1
claim additionally requires closing — or explicitly waiving — the
17 (a)-class items in §1–§2 and these seven named gaps:

1. **Plugin JS execution.** There is no JS plugin runtime:
   `Plugin.define` hooks, `ctx.rpc.register` handler/schema
   closures (ignored rows 8–10), `Browser.Definition` RPC and ticket
   minting (§1 row 2), session-instance hook transforms (row 18),
   and artifact S3/transform providers are absent. `provider` and
   `rpc-handler-errors` pass upstream only because the *shim*
   registers the pending plugin / captured RPC executor in the bun
   process. 1:1 needs a JS execution host in the Rust binary (XL)
   or a scoped waiver listing plugin-backed surfaces as divergent.
2. **workerd.** No `ServerWorkerd`, DurableObject storage,
   `WebSocketPair`, ~24-service replacement graph, or `TestClock`
   alarms (§1 rows 21–22, §2 row 7). Only the `/api/info` profile
   sub-leg is mirrored. 1:1 needs a workerd-compatible runtime (XL)
   or waiver of the two workerd files.
3. **Iroh dial/transport.** No `iroh` dependency, endpoint
   lifecycle, QUIC dial, relay modes, or `makeWorker`-over-Iroh
   fixture (§1 row 8, §2 row 6). What exists is substrate-adjacent:
   2-byte carrier codec (`machine_carrier.rs`), Noise XX handshake
   and Frames/Link over **WebSocket** (`machine_noise.rs`,
   `tunnel_ws.rs`, `snow` dep), and the streammux codec
   (`tunnel_mux.rs`). None of that dials Iroh. 1:1 needs the Iroh
   endpoint/dial path (XL), after which legs 3–12 of
   `machine-iroh.test.ts` become reachable.
4. **VT checkpoint exact bytes.** `resized.checkpoint_base64` /
   snapshot `checkpoint` is `base64(snapshot_text(screen))` — a
   documented approximation (`src/pty_ws.rs:3066` ff.,
   `tests/official_pty_socket.rs:85-91`). Upstream sends base64
   serialized **ghostty VT state**. No upstream test asserts exact
   VT bytes (shape only: string, non-empty when content exists), so
   runner legs pass — but a byte-exact 1:1 claim fails here. Closing
   it means embedding a VT emulator with upstream-compatible state
   serialization (new dependency/emulator work, L–XL), not a tweak.
5. **PTY winsize fallback paths.** Preferred spawn is master-backed
   `portable-pty`: real `TIOCSWINSZ` + `SIGWINCH`, child observes
   `stty size` after resize. On the `script`+fd-scrub fallback only
   the *initial* size is real (post-spawn resize record-only); on
   the stdio fallback there is no winsize at all (record-only, no
   `isatty`) — `tests/official_pty_socket.rs:92-101`. 1:1 on
   fallback environments (no master spawn possible) is structurally
   record-only; the gap is environment-conditional and must be
   called out in any parity claim.
6. **Encode-once counter wire observability.** Semantics are done
   (pre-encoded `Arc<str>` shared per publish; in-crate mirror
   active, §2 row 1). What cannot exist without inventing surface
   is the upstream *assertion form*: counting injected `encode()`
   calls whose output is replaced by `event.type`. No header,
   endpoint, or timing channel exposes an encode count, and
   deterministic serialization makes counts wire-invisible. This
   one is closed as "behavior equivalent, assertion form
   unobservable" — a 1:1 claim should say exactly that, not claim
   the ignored body flips.
7. **Live-xAI entitlement (account).** `voice_grok_session_live_xai_ignored`
   needs a real xAI account whose key the live
   `api.x.ai/v1/realtime/client_secrets` endpoint accepts, plus a
   WS handshake to the returned live URL. Fake-mint mirrors are
   active and green; the live leg is a manual, key-gated smoke —
   never CI, and not closable by code in this repo. A 1:1 claim
   must either run that smoke with a real entitlement or waive the
   live leg explicitly.

Adjacent known remainders (already tabled as (b) above, not
separate 1:1 blockers): defect storage-code mapping beyond
SQLITE_FULL and the `panic="abort"` release caveat (§1 row 3);
machine paired-state transitions and link keepalive timing (rows
9–10); `space-store` direct-store/recordedSql legs (row 19).

## 5. Ledger discrepancies noticed (not owned here)

- `docs/PORTING.md:286-291` still says "27 upstream C files are
  NOT-RUN (42 unique runnable)". At HEAD the script ROWS compute
  **22 NOT-RUN / 47 runnable-unique** (r31 ledger verified this;
  `session-admit-location` exited in r30). Computed table output
  is correct; the prose is stale.
- `docs/PORTING.md:292-299` breakdown text sums to 11
  ("3 in `official_experimental.rs`") and `:336-340` repeats a
  garbled subtraction ("298 attrs minus 11"). Anchored grep at
  HEAD: **5 events + 2 experimental + 3 mcp = 10**; 333 attrs −
  10 = 323 active. The 323/10 headline is right; the parenthetical
  arithmetic is not.
- `docs/PORTING.md:203-208` machine paragraph ("no
  Noise/Link/Frames/Identity stack") is superseded for the WS
  carrier by `machine_noise.rs` + `tunnel_ws` link + black-box
  interop at HEAD. The load-bearing half stands: no Iroh endpoint
  or dial (§4 gap 3). The paragraph needs a split, not a flip.
- `docs/UPSTREAM-TESTS.md` master table still predates the r26+
  runner exits (e.g. `flag-channel` "no Rust port", `pty-socket*`
  "ignored-only"); `scripts/official-full.sh` ROWS + `docs/r31-ledger.md`
  are the current ledger. (Carried from r31 §1.2; still true.)

## Bottom line

32 items assessed: **(a) 17 permanently structural** on named
absent substrates (JS plugin runtime ×5 rows incl. RPC trio,
workerd ×3, Iroh transport ×2, Effect.js graph/client ×5,
live-xAI account ×1, embedder-fetch SUT ×1), **(b) 5 achievable** with bounded work (`defect-response`
M–L, `machine-link` M, `machine-routes` M probe, `space-store` M,
`process` S runner decision), **(c) 10 done-equivalent** with
grep-verified active mirrors (9 NOT-RUN files + encode-once
in-crate). The bounded remainder is five files, none of which
moves a runner row except the `process` policy call. Everything
else is either honestly covered by mirrors while its in-process
TS harness stays NOT-RUN, or waits on a named runtime substrate.
No 1:1 claim is supportable until the (a) set and the seven gaps
in §4 are closed or explicitly waived.
