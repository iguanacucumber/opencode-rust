# R15 remaining — `#[ignore]` re-inventory (snapshot) + C-class tally post-r14

Round 15, subagent 12/12 (docs only; owns only this file, no code edited,
no tests run). Re-inventories every `#[ignore]` in the Rust port at the
pre-flip snapshot, classifies each into exactly one bucket, gives the
exact next step for the wire-feasible remainder, and updates the
C-class tally after r14 — with the pending r15 session-shell / voice
shim attempts recorded as *pending*, not counted.

## Snapshot (read this first — the tree moved during the audit)

- Counted **2026-12-12T23:54+04**, HEAD `e9b2bcd`
  ("feat(official): round-14 C-partial 14/14, pending 54->37, A/B stable").
- Method: anchored `^#\[ignore` over `src/**/*.rs` + `tests/**/*.rs`
  (`at-src/` also scanned: 0). An indented-any variant
  (`^\s*#\[ignore`) returns the identical set — no indented/clutter
  ignores exist, so the anchored count is the true count.
- The working tree was **dirty from parallel r15 agents during the
  audit** (`src/pty_ws.rs`, `tests/official_mcp.rs`,
  `scripts/upstream-c.sh` modified underneath; the
  `OPENCODE_RUST_NO_EXECUTION_PLANE` gate and `client_mcp_ws_handler`
  wiring appeared in-tree while counting). This doc is therefore the
  **before-r15-flips snapshot (~37, as expected)**. Integrator: re-run
  the anchored grep at integration; rows below marked "landed in-tree"
  were grep-verified present but **not run-verified** this round.

## Count by file

| File | `#[ignore]` | TS-internal | defect-injection | wire-feasible-next | daemon-handoff | live-provider | workerd-Iroh |
|---|---:|---:|---:|---:|---:|---:|---:|
| `tests/official_events.rs` | 12 | 3 | 2 | 4 | 0 | 3 | 0 |
| `tests/official_mcp.rs` | 9 | 3 | 3 | 3 | 0 | 0 | 0 |
| `tests/official_pty.rs` | 8 | 1 | 2 | 1 | 4 | 0 | 0 |
| `tests/official_experimental.rs` | 7 | 4 | 0 | 0 | 0 | 0 | 3 |
| `tests/official_security.rs` | 1 | 0 | 1 | 0 | 0 | 0 | 0 |
| `src/**`, `at-src/**` | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| **Total** | **37** | **11** | **8** | **8** | **4** | **3** | **3** |

Bucket definitions (one per test, first blocker wins):

- **TS-internal** — upstream asserts on in-process TS objects (counters,
  Effect spans, LayerNode graphs, direct schema decode, generated-client
  `Cause`s); no HTTP-observable equivalent exists to port.
- **defect-injection** — behaviour is wire-shaped, but reaching it needs
  a fault/control injection seam (throwing handler/encoder, blocked
  outbox, dying stream) that the public surface does not expose.
- **wire-feasible-next** — observable over HTTP/WS today; missing piece
  is a bounded handler/harness fix. Exact next step in §3.
- **daemon-handoff** — needs a real (slow/capped) persistent-PTY daemon
  pair + CodeMode prepare hook; the no-daemon path answers immediately.
- **live-provider** — needs a real credentialed provider call (or a
  broker/job lifecycle that only a live model completes).
- **workerd-Iroh** — needs the workerd Durable Object profile, in-memory
  `WebSocketPair`, or the native Iroh binding/carrier.

## 1. Full inventory (37)

Line = `#[ignore]` line at snapshot. `WF-n` → §3 exact next step.

### `tests/official_events.rs` (12)

| Line | Test | Class | Blocker (snapshot attr/body) |
|---:|---|---|---|
| 1188 | `event_encode_once_per_publish` | TS-internal | Encode-once counter (`encodes==1`) is `EventFeed`-internal, not black-box observable |
| 1298 | `event_lag_overflow_fails_only_slow_subscriber` | wire-feasible-next (WF-1) | Body real, passes locally 28.6s (20 MB stall + 5200 posts), but trigger depends on host `tcp_wmem` caps + settle sleep |
| 1518 | `event_internal_events_do_not_consume_capacity` | TS-internal | Upstream `capacity:1` + `Bus.ephemeral` injection (`event-feed.test.ts:162-174`); no route publishes internal events |
| 1530 | `event_encoding_failure_disconnects_then_recovers` | defect-injection | Injected throwing encoder (`event-feed.test.ts:176-200`); Rust encodes a `Value` with `"{}"` fallback — a wire `Value` cannot be unencodable, no seam exists |
| 1605 | `session_log_failure_uses_reserved_failure_event` | defect-injection | Upstream fake HttpApi `Stream.die` (`sse-failure.test.ts:15-49`); Rust `session_log` is stored-only SSE, unknown session 404s pre-stream |
| 1627 | `session_log_failure_propagates_to_client` | TS-internal | Generated Effect client defect propagation (`sse-failure.test.ts:51-71`); no Rust Effect client |
| 1644 | `generate_text_returns_data_text_envelope` | live-provider | Needs `OPENROUTER_API_KEY` (free model `meta/muse-ember-1.1:free`); correctly ignored for CI hermeticity |
| 1827 | `video_generate_lifecycle_and_blob_range` | live-provider | Attr label; real blocker is absent lifecycle — no `test/video` fake provider, job never completes/attaches blob (see §2) |
| 2066 | `media_capability_gated_refs` | wire-feasible-next (WF-2) | `todo!()` body; handlers present in-tree (§2), seed recipe exists in active tests |
| 2072 | `media_project_flag_serves_only_referenced_blobs` | wire-feasible-next (WF-3) | `todo!()` body; `media_get` referenced-only serving present in-tree (§2) |
| 2110 | `voice_models_exact_catalog_shape` | wire-feasible-next (WF-4) | `voice_models` still `stub_get!(…, json!([]))` (`src/routes_misc.rs:65`, grep-verified); body real, asserts catalog needles + 200 |
| 2141 | `voice_session_transports_and_errors` | live-provider | Broker absent: route is `accept_empty`, ignores credentials incl. Go key (probe-verified r13); key alone changes nothing (§2) |

### `tests/official_mcp.rs` (9)

| Line | Test | Class | Blocker |
|---:|---|---|---|
| 1327 | `client_mcp_single_use_ticket_flow` | wire-feasible-next (WF-5) | Ticket upgrades 101 for mismatched name (bound to `client-mcp` label only, not name/directory); other-directory leg 400 ≠ 403. Mint-403 / unauth-never-opens / fresh-opens / reuse-403 legs already probe-verified |
| 1379 | `client_mcp_rejects_invalid_name` | wire-feasible-next (WF-6) | HTTP bad-name 400 slice passes (validation before ticket); WS `bad.name` pre-open close needs a raw WS + JSON-RPC client in the harness |
| 1441 | `client_mcp_server_shutdown_while_attached` | wire-feasible-next (WF-7) | No graceful-shutdown path closes attached client-MCP sockets (persistent-pty shutdown 204 probe: no frame in 3 s); `close_all_client_mcp` exists but only the reload caller reaches it |
| 1606 | `rpc_handler_defect_is_500_without_leaking_detail` | defect-injection | No plugin RPC registry to register throwing `broken/handler`; empty-registry 400 `rpc.unavailable` correct for unregistered id (500 ≠ 400 first failure) |
| 1628 | `rpc_schema_defect_is_500_without_leaking_detail` | defect-injection | Same registry gap for throwing `broken/schema` input filter |
| 1658 | `rpc_unknown_id_or_method_error_shape` | defect-injection | Unknown-id leg extracted active; `broken/nope` differentiation needs a registry that knows id `broken` — ranked with the rpc-defect pair (r12 runner-up), not standalone |
| 1690 | `service_status_starting_to_ready` | TS-internal | Upstream direct `Status` unit transitions; Rust unit equivalent landed (§2) — attr reason now stale |
| 1702 | `service_status_failure_is_sticky` | TS-internal | Same; fail-sticky unit semantics landed in `src/service_status.rs` (§2) |
| 1715 | `service_status_stopping_is_sticky` | TS-internal | Same; `beginStopping` idempotence landed as unit tests (§2) |

### `tests/official_pty.rs` (8)

| Line | Test | Class | Blocker |
|---:|---|---|---|
| 1550 | `pty_socket_detaches_when_socket_fails_while_outbox_drain_blocked` | defect-injection | Blocked-outbox fault injection not exposed by `ws_handler` (`pty-socket.test.ts:70`) |
| 1561 | `pty_socket_detaches_when_interrupted` | defect-injection | Interrupt is an internal run/AbortSignal seam; `pty_delete` kills only the hub child, not the per-connection child — no injection surface for a live connection |
| 1575 | `pty_socket_property_ordering_detach_once_and_termination` | TS-internal | 300-run fast-check harness quantifies over internal onOpen/detach/failure/interrupt callbacks; observable slices covered by flipped tests above it |
| 1681 | `pty_transport_closes_1012_when_location_reloads` | wire-feasible-next (WF-8) | No reload trigger reaches live PTY sockets; `pty_ws` sends only bare `Close(None)` — no 1012 path |
| 2253 | `handoff_caps_slow_daemon_and_clears_signal_on_timeout` | daemon-handoff | No daemon call to hang: no-daemon handoff answers immediate `{handoff:null}`; timeout is handler config, not a wire input |
| 2265 | `handoff_leaves_slow_daemon_uncapped_without_code_mode_budget` | daemon-handoff | Same no-slow-daemon root cause |
| 2274 | `handoff_leaves_slow_daemon_uncapped_when_no_scripts_prepared` | daemon-handoff | No prepare hook reporting `scripts=false`, no slow daemon |
| 2283 | `handoff_caps_by_default_when_code_mode_prepared_scripts` | daemon-handoff | No CodeMode prepare hook reporting `scripts=true`, no slow daemon to cap |

### `tests/official_experimental.rs` (7)

| Line | Test | Class | Blocker |
|---:|---|---|---|
| 636 | `artifact_plugin_backed_ignored` | TS-internal | JS plugin host (`serveRoutes`/`pluginsLoaded`, `ctx.experimental.artifact.transform` registering `s3`) has no Rust counterpart; disabled leg 403 + enabled local store landed r13 as separate active tests — flipping this would pass on the disabled leg alone |
| 1226 | `machine_iroh_ignored` | workerd-Iroh | Native Iroh binding + core machine services; first unreachable assert: carrier reassembles 900 messages (`machine-iroh.test.ts:52-60`) |
| 1381 | `options_schema_ignored` | TS-internal | Direct `ServerOptions` schema-decode unit tests (`decode({port:0})`), no HTTP |
| 1606 | `request_tracing_ignored` | TS-internal | Effect `Tracer`/`NativeSpan` parentage internals |
| 1836 | `space_store_ignored` | TS-internal | `SpaceStore`/`Bus`/`Database` LayerNode graph + recorded SQL |
| 1856 | `workerd_profile_ignored` | workerd-Iroh | `ServerWorkerd` Durable Object profile; unauthenticated `/api/info` 200 ≠ 401, no workerd module |
| 1878 | `workerd_machine_link_ignored` | workerd-Iroh | `WorkerdMachineLink` over in-memory `WebSocketPair`; main harness is `ServerWorkerd.create` (r14 §1) |

### `tests/official_security.rs` (1)

| Line | Test | Class | Blocker |
|---:|---|---|---|
| 1019 | `defect_500_unknown_error_shape` | defect-injection | Needs a defect-injection harness (upstream: full disk / shadow table, `defect-response.test.ts:67-80`); black-box std-only cannot force a handler defect (`500 UnknownError` + `err_*` ref) |

## 2. Stale ignore reasons (landed in-tree, grep-verified, not run)

These attrs describe blockers that no longer hold at snapshot. The
classification above already reflects this; integrator should refresh
the attr text when flipping (or deleting) each body:

- **Service-status trio** (`official_mcp.rs:1690,1702,1715`): attrs say
  "no service-status module in `src/`". At snapshot `src/service_status.rs`
  exists (529 lines) with unit tests mirroring all three upstream cases
  (`moves_from_starting_to_ready:301`, `keeps_a_startup_failure_until_shutdown:313`,
  `keeps_stopping_after_shutdown_begins:323`, plus stickiness/alias cases),
  and `/api/info` readiness gating is wired (`src/main.rs:115-133`:
  `info_status_for` + `Retry-After`). Correct disposition is code-side:
  these HTTP-harness `panic!` bodies are the wrong home (per their own
  doc comments) — delete/replace with a pointer to the unit equivalents.
- **Media pair** (`official_events.rs:2066,2072`): attrs say refs/flag
  "absent". At snapshot the handlers are present: `wants_media_refs`
  (`src/routes_misc.rs:5277`), `media_transform_message` (`:5294`),
  `media_get` (`:5402`, referenced-only), `config::experimental_media_blob`
  (`src/config.rs`), `keep_refs` wiring (`src/main.rs:803,1394`). Both
  bodies are still `todo!()` — rewrite-only flips (WF-2/WF-3). Matches
  r12-pending §3.4/§4 #9–#10.
- **Client-MCP ticket flow** (`official_mcp.rs:1327`): attr cites
  pre-wiring line numbers (`routes_misc.rs:11863,11881`, label-only
  binding). At snapshot `client_mcp_ws_handler` is wired
  (`src/pty_ws.rs:2567`, `on_upgrade` `src/routes_misc.rs:12294`) and
  `close_all_client_mcp` (`src/pty_ws.rs:2477`) gained a second caller
  (`src/routes_misc.rs:6183`). Re-verify the mismatched-name leg before
  writing WF-5; the attr's line refs are stale, its first-failure
  claim is the snapshot input.
- **Live-provider labels on video/voice-session** (`official_events.rs:1827,2141`):
  setting the key does not unblock either. Video: job lifecycle +
  fake `test/video` provider absent. Voice session: `accept_empty`
  stub ignores the Go key (r13 probe: all four bodies → 200 `{data:{}}`).
  Both stay live-provider bucketed, but the next step is product
  lifecycle/broker work, not credentials.

## 3. Wire-feasible-next (8) — exact next step each

1. **WF-1 `event_lag_overflow…`** (`official_events.rs:1298`): make the
   stall deterministic independent of host buffer autotuning — e.g.
   honour a test-only small send-buffer/broadcast-capacity knob on the
   SSE accept path (`event_stream`, `src/main.rs`) so the 4096-cap
   `Lagged` terminates the slow stream without the ~20 MB flood +
   settle sleep. Body already passes stochastically (28.6 s); only the
   trigger needs determinism, then unignore and run `--ignored`.
2. **WF-2 `media_capability_gated_refs`** (`official_events.rs:2066`):
   rewrite the `todo!()` body reusing the active seed recipe
   (`media_stored_blob_headers_and_304`: `blob_create` → prompt with
   `files[{mime,data}]` → referenced `media:<hash>`), spawn with
   `{"experimental":{"media_blob":true}}` config, read the message
   with `X-OpenCode-Capabilities: experimental-media-uri` (assert
   `uri:"media:<hash>"` + `bytes`) vs without (assert inline `data:`).
   Predicted zero product change (`media_transform_message` +
   `keep_refs` present, §2).
3. **WF-3 `media_project_flag_serves_only_referenced_blobs`**
   (`official_events.rs:2072`): same seed recipe — unreferenced blob
   `GET /api/experimental/media/{hash}` → 404; after the prompt records
   the ref → 200 with and without `experimental.media_blob` (`media_get`
   is flag-agnostic referenced-only by design). Rewrite body, unignore.
4. **WF-4 `voice_models_exact_catalog_shape`** (`official_events.rs:2110`):
   replace `stub_get!(voice_models, json!([]))` (`src/routes_misc.rs:65`)
   with a static catalog handler for `GET /api/experimental/voice/models`
   returning the asserted entries — `gpt-live-1` / "GPT-Live 1" (default),
   `gpt-realtime-2.1`, `grok-voice-3.0`, `gemini-3.8-live`, `"default":"gpt-live-1"`
   (needles `:2115-2122`; check the upstream catalog before inventing
   unasserted name fields). No provider call. Note: this port's body
   asserts needles + 200 only; the upstream C-class `voice.test.ts`
   asserts an exact bare `{data:{models,default}}` body via the fake —
   see §4 before claiming a C flip.
5. **WF-5 `client_mcp_single_use_ticket_flow`** (`official_mcp.rs:1327`):
   bind tickets to name+directory at mint (`client_mcp_token`) and
   enforce at attach (`client_mcp_attach`): mismatched name → 403
   (today upgrades 101 as `other`), other-directory → 403 (today 400).
   The mint-403, unauth-never-opens, fresh-opens, reuse-403 legs are
   already probe-verified — only the binding legs are red.
6. **WF-6 `client_mcp_rejects_invalid_name`** (`official_mcp.rs:1379`):
   add a std-only raw WS client (handshake + framing) to the
   `official_mcp.rs` harness (the P3-14 transport item in
   `docs/official-mcp-notes.md`), then assert the WS `bad.name`
   pre-open close. HTTP 400 slice already passes; no product change
   predicted beyond verifying the close on the now-wired handler.
7. **WF-7 `client_mcp_server_shutdown_while_attached`**
   (`official_mcp.rs:1441`): call `close_all_client_mcp` (§2,
   `src/pty_ws.rs:2477`) from the server-shutdown path (today only
   reload callers reach it: `src/main.rs:224`, `src/routes_misc.rs:6183`;
   the persistent-pty shutdown 204 leaves the socket open). Assert a
   close frame within 5 s, per `client-mcp.test.ts:316-348`.
8. **WF-8 `pty_transport_closes_1012_when_location_reloads`**
   (`official_pty.rs:1681`): track live `pty_ws` sockets and, on
   `POST /api/location/reload`, send `Close(1012)` + kill the child
   (today only bare `Close(None)` exists in `ws_handler`). Mirror the
   client-MCP reload-close precedent (`CLIENT_MCP_CLOSE_SERVICE_RESTART`).
   Assert 1012, shell dead, terminal gone (`pty-transport.test.ts:131`).

## 4. C-class tally post-r14 — unchanged at snapshot: Yes 4 / Partial 8 / No 37

Strict tally (r10 definitions, `docs/r14-cclass-audit.md` §4; identical
to r11 §4 — r14 flipped nothing, its three shim trials `schema-error` /
`session-shell` / `voice` all measured 0-pass at the fake-dependent
first assert):

| Verdict (strict) | Post-r14 | Files |
|---|---:|---|
| Yes | **4** | `fetch`, `flag`, `model`, `media`* |
| Partial | **8** | `fs`, `generate`, `request-site`, `session-diff`, `usage`*, `vcs`, `video-generate`, `worktree` |
| No | **37** | unchanged set (r14 §4 table) |
| Total | **49** | |

### Pending r15 shim attempts — recorded, NOT counted

- **`session-shell` (No, r14 measured 0/2): Rust-side half landed, shim
  half pending.** The Rust port is no longer blocked: the
  `OPENCODE_RUST_NO_EXECUTION_PLANE=1` gate exists in-tree
  (`src/main.rs:718`, `src/routes_misc.rs:5493,6777`) and the two
  `official_session2.rs` ports are **active** tests
  (`session_shell_unavailable_host_503_active:1368`,
  `global_shell_pty_unavailable_host_503_active:1381`, harness
  `start_server_no_execution_plane:94`). That flips **zero** upstream
  C files: via the shim the asserted 503s still exist only because
  `CrossSpawnSpawner`/`EnvironmentHost` are replaced unavailable
  (`session-shell.test.ts:13-14`), replacements are voided, and Rust
  runs `echo hi` (204/200, r14 §3.2). *If* the pending r15 shim attempt
  forwards that gate to the dedicated Rust spawn (env-configured,
  Rust-served 503), `session-shell` becomes a genuine Partial
  candidate (→ 4/9/36). *If* instead a `fetch.ts` intercept synthesises
  the 503 in bun, it is operational-only and strict stays **No**
  (`usage` precedent: shim-served, Rust bypassed). Either way:
  **pending, tally unchanged at snapshot.**
- **`voice` (No, r14 measured 0/1): both halves pending.** Shim side:
  `fetch.ts` has no Voice intercept (r14 grep: 0 hits); a v6a-style
  closed-`deps:[]` extraction answering catalog/SDP in bun would be
  shim-served → strict **No** retained (primary class is the voided
  fake, r14 §3.3). Rust side: WF-4 static catalog — if it lands *and*
  the `located()` envelope divergence is fixed to upstream's bare
  `{data:{models,default}}`, re-trial upstream `voice.test.ts`: the
  catalog leg could pass Rust-served while session legs stay
  broker/provider-blocked → at best No→Partial (→ 4/9/36 alone,
  4/10/35 if both land Rust-served). **Speculative — do not pre-count.**
- **`schema-error` note:** same shape as voice (v8a now *detects* its
  closed fake but answers synthetically in bun, r14-cclass-audit
  §3.1) — any r15 extraction there is likewise
  operational-only unless it drives Rust. Not in the r15 attempt list;
  recorded so nobody recounts it by analogy.

### Ledger warning — two different 37s

The `#[ignore]` snapshot total (**37 tests** in 5 files, §1) and the
C-class **No 37** (upstream files of 49) are a coincidence. Different
denominators, different owners (Rust port bodies vs upstream shim
runnability); never sum, merge, or use one as evidence for the other.
Flipping WF-2/WF-3/WF-4 reduces the first 37; only a Rust-served shim
trial moves the second.

## Verification

- Counts: anchored grep = 37 (12/9/8/7/1 by file, 0 in `src/`/`at-src/`);
  indented-any variant identical; bucket columns sum per file and to
  11+8+8+4+3+3 = 37 ✔. Every row carries its snapshot line + test fn
  (next `fn` after the attr) + attr reason read from the current body.
- Landed-in-tree claims (§2, §4 session-shell) from same-day grep over
  `src/` (handler/fn/test line numbers cited); r12-pending §3.4/§4 and
  r14-cclass-audit §3–§4 cross-read for the media recipe and trial
  first-failures (`session-shell:43/:77`, `voice:93`).
- No tests run and no code edited this round (per assignment); all
  "landed" statements are presence-of-code claims, re-verifiable by the
  integrator with the `cargo test -- --ignored <fn>` commands named in
  WF-1/WF-4 once flips are written.
- Integrator re-checks before closing r15: re-run the anchored grep
  (tree was dirty mid-audit — expect < 37 after flips land); re-trial
  upstream `voice`/`session-shell` c-style **only** if a Rust-served
  (not bun-intercepted) shim path lands; recount C strictly from the
  trial, never from the intercept's existence.
