# R45 — structural waivers after r42–r44 (docs only)

Scope: this file only (new). No code edits, no builds, no test runs.
HEAD **`b46e9be`** (`docs: update official test suite pass rate [skip ci]`,
bot commit on top of `74fe1b3`). This doc **supersedes**
`docs/r36-final-assessment.md` for classification purposes; the r36
doc is historical and was not edited. Method: `scripts/official-full.sh`
ROWS + `--check` at HEAD, anchored `^\s*#\[ignore\b` grep over
`tests/official_*.rs`, upstream test files read in-tree at
`/tmp/opencode/upstream/packages/server/test`, Rust anchors
grep-verified by name. No secrets read or printed.

Class definitions carry over from r36 §"Class definitions":
**(a)** permanently structural (absent substrate; sub-leg mirrors do
not flip the class), **(b)** achievable with bounded named work,
**(c)** done-equivalent via active mirrors while the upstream TS
harness itself stays NOT-RUN.

## 1. Tallies at HEAD (verified this round)

| Surface | Figure | Method / provenance |
|---|---|---|
| Ported official suites | **357 active / 0 fail claimed / 10 pending** | Anchored grep this round: 367 `#[test]`/`#[tokio::test]` attrs in `tests/official_*.rs` − 10 `#[ignore]` anchors = 357 active (config 18, events 55+5 pending, experimental 52+2, mcp 36+3, permissions 8, providers 8, pty 72, pty_socket 13, r10 3, r10b 4, r10c 2, security 31, session 10, session2 38, session_stream 7). Matches the bot block at `b46e9be` in `README.md` (357/357 active, 10 pending, `official_experimental` 50→52 from the r44 commit). `docs/PORTING.md` still quotes the older 342 figure from `a29c5a5` — stale prose, not a count dispute. |
| Upstream A | **57/57 pass, 0 fail** (22 files) | `FILES=` list in `scripts/upstream-a.sh` grep-counted: 22 entries (incl. `browser-tunnel`, `process`, `model`). Last completed full run is r42 (`docs/r42-matrix.md`, on the `a29c5a5` tree); cached summary `~/.cache/opencode-rust/upstream-a.json` reads pass 57 / fail 0 / files 22. **Not re-run on the r43/r44 tree**: `docs/r44-matrix.md` records the full matrix BLOCKED (shimmed harness lost to tmpfs wipes, exit 2 preflight). |
| Upstream B | **42/42 pass, 0 fail** (13 files) | `FILES=` in `scripts/upstream-b.sh`: 13 entries; cached `upstream-b.json` pass 42 / fail 0. Same r42-run provenance and r44 NOT-RUN caveat as A. Shim-assisted (see r36 §3). |
| Upstream C runner | **36/36 pass, 0 fail** (15 files) | `FILES=` in `scripts/upstream-c.sh`: 15 entries; cached `upstream-c.json` pass 36 / fail 0 (per-file: artifact 1, client-mcp 6, codemode-api 1, job 1, machine-workspace-routes 2, provider 1, remote-access 3, rpc-handler-errors 2, schema-error 1, session-admit-location 1, session-shell 2, vcs 6, video-generate 2, voice 1, worktree 6). Runner ledger, **not** the strict C tally (strict remains 4 Yes / 8 Partial / 37 No of 49 per r36 §3). Several legs shim-served. |
| NOT-RUN ledger | **20 files** | `bash scripts/official-full.sh --check` → `official-full: check OK: embedded 69 files match /tmp/opencode/upstream/packages/server/test (69 on disk)`. Script table (`--check` companion, no-args mode): A 18 / B 2 / C 49, total 69, runnable unique 49, **NOT-RUN 20**; runner mentions A 22 / B 13 / C 15 / NOT-RUN 20 = 70 (`model` double-counted in A+B). The 20: `auth`, `defect-response`, `event-feed`, `fetch-option`, `flag-channel`, `handler-policy`, `machine-iroh`, `machine-link`, `machine-routes`, `options`, `persistent-pty-handoff`, `pty-socket.property`, `pty-socket`, `request-tracing`, `service-status`, `session-instances`, `space-store`, `sse-failure`, `workerd-machine-link`, `workerd`. |

## 2. Closed since r36 (`075696e` → `b46e9be`) — removed from structural

These were (a) or (b) in r36. Each entry names the landing commit(s)
and the honest residual. "Closed" here means the *substrate/behavior
gap* is gone; several upstream files legitimately remain NOT-RUN rows
because their harness is in-process TS (class (c)), which is not a
structural waiver.

| Item (r36 class) | Landed | Evidence today | Honest residual |
|---|---|---|---|
| **Iroh transport** (r36 §1 #8 (a), §2 #6 (a), §4 gap 3) | `ae793c0` (r43: `iroh = "=1.7.0"` adopted, MSRV 1.89→1.91, endpoint from persisted home seed, QUIC serve loop sharing WS admission/claim/driver); `4f7046b` (r44: custom relays via `experimental.machine_relays`, reach entry, status `route`/`rtt` from `conn.paths()`, worker file-write HTTP leg). Re-probe after those fixes: **ungated 12/12, 130 expects** (commit `4f7046b` message). | `Cargo.toml:5` `rust-version = "1.91"`, `:47` iroh pin; `src/machine_iroh.rs` (endpoint, `RelaysConfig`, by-id dial, loopback binder); leg classification in `docs/r44-iroh-probe.md` §"Per-leg classification" (T3/T4/T8 Rust-served over real QUIC: stranger refuse 1008, pairing, hello, flush-before-close). | **`machine-iroh.test.ts` stays NOT-RUN in the ledger, and `machine_iroh_ignored` (`tests/official_experimental.rs:1371`) stays `#[ignore]`d — classify honestly: not for missing transport.** The r44 probe verdict was *do not promote to a runner*: legs 1/2/5/9/12 are pure TS-fixture units (carrier unit, direct `Iroh.listen`, recording-binding call-order, schema unit), legs 6/10/11 lean on shim emulation for their core assertions (`loads` counter, preset call order), and the 12/12 re-probe is probe evidence with a local-only shim, not a gated runner row. The ignored test's panic text ("no Iroh binding… `src/machine.rs` is invite-store only") is now stale prose describing a pre-r43 tree; removing the ignore without rewriting the body would assert nothing. Waiver status: **transport closed; runner promotion is a harness-policy decision, not substrate.** |
| **browser-tunnel** (r36 §1 #2 (a)) | `a8a8651` (r42): browser control envelopes carry `location:{directory}`, own-port reservation, process-shim config materialization; gated **2/2 in upstream-a** (`docs/r42-matrix.md` A table). Row moved to upstream-a in `scripts/official-full.sh:72`. | Runner exit; Rust surface is the built-in browser RPC (`experimental.browser` attach/state/command/result/tunnel.* in `routes_misc::rpc_call`, ticket gateway + StreamMux egress in `src/tunnel_ws.rs`). | Closed **for this file**. Does **not** close general JS plugin execution (§3.1): the pass is shim + built-in Rust RPC evidence; arbitrary JS `Plugin.define` packages still never execute in-binary. |
| **process** (r36 §1 #13 (b)) | Joined upstream-a gated in r41 (`scripts/official-full.sh:103`; `docs/r42-matrix.md`: process 4 PASS). | A-runner 4/4 gated. | T2 pairing + T4 raw-target legs are Rust-served; **T1 `transform` callback and T3 `remoteURLs` closure remain vacuous TS-boot legs by eligibility design** (callbacks cannot cross the process boundary). Runner credit is a policy call recorded in the row reason, not full-file Rust evidence. |
| **persistent-pty handoff mirrors** (r36 §1 #12 (c), unchanged) | Already (c) at r36; no regression since. | `tests/official_pty.rs` handoff mirrors incl. `handoff_caps_slow_daemon_and_clears_signal_on_timeout` (:2582), `handoff_single_flights_truly_concurrent_requests` (:2794); upstream `persistent-pty` 7/7 gated in upstream-a. | Still (c): file stays NOT-RUN (`makePersistentPtyHandoff` + `TestClock`, no HTTP). Behavioral coverage complete. |
| **defect storage codes** (r36 §1 #3 (b), §4 adjacents) | `98618c2` (r42: `storage_failure_message_for_code` maps primary codes 5/6/8/10/11/13/14/26 via `sqlite_error_code`, lock-poison sweep); `eb45f69` (r43: permanent codes 13/8/11/26/14 propagate as typed 500 `UnknownError` at sync sites, transient 5/6/10 swallow+log, `panic = "unwind"` flip — `Cargo.toml:68` — panic catch ungated); `de6121d`/`c714f5d` PRAGMA legs + log seam. | `src/session.rs:232` `storage_permanent_error` (+ call sites :823, :935, :1919…); `src/types.rs` `storage_failure_message_for_code`; tests named in both commit messages (defect 6, db_error 3, storage 64, types 59, session 68). | **File stays NOT-RUN, connection-affine:** upstream seeds `SQLITE_FULL` via `Database` context + PRAGMA against *its own* SQLite connection (`defect-response.test.ts`); a bun harness cannot inject faults into the Rust binary's rusqlite connection, so the upstream file can never be Rust evidence regardless of mapping completeness. Behavior is covered by in-crate legs + the `OPENCODE_RUST_MAX_PAGE_COUNT` seam; do not force the file green with a shim. (c)-equivalent behavior, permanently NOT-RUN harness. |
| **space-store direct mirrors** (r36 §1 #19 (b)) | `8f73c34` (r42): 11 in-crate direct-store tests pinning purge/floor/sync semantics (purge no-op/limit/floor monotonicity, remove-missing creates no revision, every-64th cadence, below-floor snapshot/resync paging, purge-mid-delta reconvergence, rewrite-after-purge continuity, floor persistence, subscribe serialisations). | `src/space.rs` units incl. `purge_tombstones_noop_at_or_below_limit_keeps_newest_and_raises_floor` (:1684), `purge_tombstones_idempotent_and_floor_monotonic` (:1731), `cursor_below_floor_snapshots_at_and_above_floor_deltas` (:1873), `floor_survives_restart_and_first_delete_rechecks` (:2125); wire legs `space_store_paged_sync_wire_leg` / `space_purge_floor_wire_leg` in `official_experimental.rs`. | Direct-store semantics now (c). Residual structural sub-legs, by design: `recordedSql` statement-count assertions and `hold()`/`Deferred`-gate Fiber interleavings have no counterpart in direct rusqlite storage (counted statements are an upstream DB `LayerNode` artifact). File stays NOT-RUN. |
| **machine-link keepalive / T13 / binding / files / spawn** (r36 §1 #9–10 (b) remainder) | `b7e1244` (r42: store-link binding with online/offline/incompatible overlays, paired re-add 409, bare-1008 on DELETE/supersede (T13), 30 s wire keepalive tick-for-tick, worker files RPC 8 ops, HTTP file read/list over live link); `ae793c0` (r43: spawn S1–S5 — process wire types, driver process table, shell-over-worker incl. `shell_create` machine branch); `4f7046b` (r44: peer P1 dispatch — §3.8); earlier `94d0c4a`/`de6121d`/`c714f5d` link gates (non-upgrade 404, machines gate, 401-close legs). | `src/tunnel_ws.rs:3272` `LinkKeepalive` state machine (+ :4333 `sleep_until` loop, :4250 interval note); `src/machine_driver.rs` process table; `machine_link_black_box_interop` (`tests/official_experimental.rs:4613`) active. | **File stays NOT-RUN** (direct `handlers/machine` imports). Remaining pieces are *not* in this closed list: the `TestClock` legs (§3.7) and peer P2/P3/P4 (§3.8). The `machine_link_ignored` test name in `official_experimental.rs` is stale — its body is active despite the name (r36 already noted this). |
| **encode-once semantics** (r36 §2 #1 (c)*) | Landed pre-r36 (`20195e0`); unchanged since. | `src/events.rs:2509` `encode_once_filtered_subscribers_share_one_frame_arc` (`Arc::ptr_eq` across filtered subscribers); the ignored wire-counter body stays ignored by design. | Semantics done. The upstream *assertion form* (counting injected `encode()` calls whose output is replaced by `event.type`) is permanently wire-unobservable — see §3.5, where it is waived as "behavior equivalent, assertion form unobservable", not as a missing behavior. |

## 3. Still structural — the waiver list

For each: substrate, first unreachable assertion (`file:line`,
upstream tree unless prefixed `tests/`/`src/`), what closing it
requires, evidence today, and waiver wording suitable for a
README/PORTING parity claim. Estimates are XL unless stated — these
are substrate acquisitions, not bounded fixes.

### 3.1 JS plugin runtime — no in-binary JS execution, by design

- **Substrate:** a JS execution host inside the Rust binary able to
  load `Plugin.define` packages, run `ctx.rpc.register` /
  `ctx.session.hook` / `ctx.tool.transform` / `ctx.experimental.
  artifact.transform` closures, and evaluate Effect Schema codecs.
  Absent by design: in-binary JS execution conflicts with the
  low-memory objective (embedder fetch SUT aside, every other exit
  in §2 was achieved *without* a JS engine).
- **First unreachable assertions:**
  - RPC trio: `rpc-handler-errors.test.ts:68`
    (`expect(response.status).toBe(500)`) after in-process
    registration at `:41-50` (`sdk.register(define({… ctx.rpc
    .register(Broken, {handler: () => Effect.die(…)})}))`). Rust
    anchors (all still `#[ignore]`d): `rpc_handler_defect_…`
    (`tests/official_mcp.rs:1858`, first failure 400 ≠ 500),
    `rpc_schema_defect_…` (`:1880`, same), `rpc_unknown_id_or_
    method_error_shape` (`:1910`, first failure
    `rpc.unavailable` ≠ `rpc.method_not_found` for `broken/nope`
    because no registry knows id `broken`).
  - Session-instance hooks: `session-instances.test.ts:214-215`
    (prompt text mutated by the plugin `prompt` hook:
    `` admitted.payload.text === `run [${config.tool}]` ``; hook
    installed at `:100-102`), boots-once assert at `:217`.
  - Artifact transform providers: `artifact.test.ts:46-73` (JS
    `index.js` plugin calling
    `ctx.experimental.artifact.transform((editor) => editor.add({
    id: "s3", … destination/create/read/update/delete }))`).
- **Closing it requires:** embedding a JS engine (runtime, module
  loader, Effect-compatible plugin host shims) — **XL**, and a
  product decision reversing the low-memory positioning. Not a
  bounded port.
- **Evidence today:** the unregistered-id legs are honestly active
  (`rpc_unknown_id_error_shape`, `tests/official_mcp.rs:1820`;
  `rpc_call` empty-registry 400 `rpc.unavailable` is the *correct*
  unregistered result); HTTP half of session instances active
  (`session_instances_http_isolation_active`,
  `tests/official_session2.rs:1122`); artifact local provider
  lifecycle active (`artifact_local_store_lifecycle`,
  `tests/official_experimental.rs:679`; plugin-provider config
  entry alone neither enables nor registers —
  `src/config.rs:6074`). Upstream `rpc-handler-errors` 2/2 and
  `provider` 1/1 pass upstream-c **only** because the shim captures
  `rpc.register` / registers the pending plugin in the bun process
  — shim evidence, never Rust plugin execution. Do not credit
  shim greens here.
- **Waiver wording:** *"JavaScript plugin execution is out of
  scope by design: no JS plugin package runs inside this binary.
  Plugin-backed surfaces — `ctx.rpc.register` handler/schema
  defects, session hook transforms (prompt/context/generate/
  permission/tool/command), and artifact transform providers
  (e.g. S3) — are divergent. Where upstream tests register JS
  closures in-process, the Rust port returns the correct
  unregistered result (400 `rpc.unavailable`) and those legs are
  waived, not failed."*

### 3.2 workerd — no V8-worker / Durable Objects / `WebSocketPair`

- **Substrate:** `ServerWorkerd` profile: Durable Object storage
  (+ alarms/`TestClock`), the ~24-service replacement graph,
  in-memory `WebSocketPair`, `WorkerdMachineLink.serve`/join.
- **First unreachable assertions:** `workerd.test.ts:44-45`
  (`ServerWorkerd.create({ storage: makeDurableObjectStorage(),
  … })` — no DO storage exists to inject); first *behavioral*
  unreachable leg is DO-backed persistence
  (`workerd.test.ts:151`, Identity in DO KV) / alarm suspension
  (`:164-192`). `workerd-machine-link.test.ts:147`
  (`expect(pair.socket.binaryType).toBe("arraybuffer")`) after
  `WorkerdMachineLink.serve(pair.socket, …)` at `:141-146` — the
  `WebSocketPair` pair semantics are the SUT (Rust anchor:
  `tests/official_experimental.rs:3084`, still ignored; its panic
  text still calls the HTTP machine link an `accept_empty` stub —
  stale since r38, the real WS link is live; pair semantics remain
  workerd-only).
- **Closing it requires:** a workerd-compatible runtime (V8
  isolate or equivalent, DO storage/alarms, replacement graph) —
  **XL**.
- **Evidence today:** profile sub-leg only —
  `workerd_profile_ignored` (`tests/official_experimental.rs:3058`)
  is *active* despite its name (401/200 `/api/info` legs,
  `workerd.test.ts:51-61`, `expect(body).toMatchObject({version:
  "workerd-test"})` at `:64` shape); real-WS machine-link behavior
  is covered under §2. No DO-storage, alarm, or pair-semantics
  counterpart exists.
- **Waiver wording:** *"The workerd profile is not implemented:
  no Durable Object storage or alarms, no service-replacement
  graph, and no `WebSocketPair`. `workerd.test.ts` and
  `workerd-machine-link.test.ts` are waived in full except the
  `/api/info` profile sub-leg (401 without / 200 with password),
  which is mirrored. Machine-link behavior over real WebSockets
  is implemented and tested separately; in-memory pair semantics
  are not claimed."*

### 3.3 VT checkpoint — byte-identical ghostty state (libghostty pin)

- **Substrate:** upstream's daemon formats checkpoints with
  libghostty (`ghostty-revision ab0b9da…`, Zig 0.16 build,
  `GHOSTTY_FORMATTER_FORMAT_VT` with upstream's exact options +
  daemon CUP suffix; `docs/r42-vt-checkpoint.md` §2). Byte-identity
  requires that same revision built via Zig.
- **First unreachable assertion:** *none upstream* — and that is
  the honest point. No upstream test asserts exact VT bytes
  (`persistent-pty.test.ts:408-414` shape-only: string, base64
  decodes non-empty; `:882` resized checkpoint is a string). The
  waived claim is therefore not a test leg but **byte-identity of
  `checkpoint`/`checkpoint_base64` payloads** against upstream's
  formatter output. Any byte-equality claim is unreachable today.
- **Closing it requires:** Zig ≥0.16 build substrate (or prebuilt
  static lib), a scoped exception to `unsafe_code = "forbid"`
  (`Cargo.toml` lints), vendoring upstream's FFI module at the
  pinned revision — **XL**. (MSRV is no longer the blocker: the
  iroh adoption raised the floor to 1.91, `Cargo.toml:5`.)
- **Evidence today:** segment-equivalent landed in r42
  (`a932d85`): `alacritty_terminal = "=0.26.0"` (`Cargo.toml:41`),
  stateful `VtFeed` tapped at output append, one
  `checkpoint_base64` mint path, real cursor
  (`src/pty_ws.rs:473` `VtFeed`, `:517` `checkpoint_base64`, `:635`
  `format_vt`). The client replays VT bytes into ghostty-web, so
  visible screen + styles + cursor + emitted modes round-trip;
  documented losses: tabstops, scroll-region, charsets, OSC-7 pwd,
  forwarded terminal query replies (discarded), resize-shrink
  anomaly pinned (`docs/r42-vt-checkpoint.md` §4/§5).
- **Waiver wording:** *"PTY checkpoints are segment-equivalent,
  not byte-identical: they are VT byte streams (via
  `alacritty_terminal`) that restore the visible screen, styles,
  cursor, and alt-screen on reconnect, but they are not the
  serialized libghostty state upstream emits. Byte-exact
  checkpoint parity is waived pending a libghostty/Zig build
  substrate; no upstream test asserts exact bytes."*

### 3.4 Live-xAI voice entitlement — account-gated

- **Substrate:** a real xAI account whose key
  `https://api.x.ai/v1/realtime/client_secrets` *accepts*, plus a
  client WS handshake to the returned live `wss` URL. Not code.
- **First unreachable assertion:** `tests/official_events.rs:3054`
  (`voice_grok_session_live_xai_ignored`; body posts to the live
  mint with `XAI_BASE_URL=https://api.x.ai/v1`). Ignored reason is
  accurate as written.
- **Closing it requires:** obtaining/using a real entitlement and
  running the manual live smoke — **not estimable in code**;
  never CI. (Workspace-entitlement gating documented in
  `docs/r17-voice.md`; a key/header alone does not fix it.)
- **Evidence today:** hermetic fake-mint mirrors active and
  green — `voice_grok_session_websocket_via_fake_xai`
  (`tests/official_events.rs:2929`) and
  `…_via_stored_xai_credential` (`:2965`) against a fake
  `client_secrets` service + WS handshake.
- **Waiver wording:** *"The live-xAI voice leg requires a real
  xAI realtime entitlement and is account-gated; it is a manual
  smoke, never CI. The hermetic path (fake-mint service, stored
  credential, WS handshake) is implemented and tested; the live
  mint is waived pending an entitlement, not a code change."*

### 3.5 sse-failure / event-feed injected-fault legs — no wire trigger

- **Substrate:** Effect.js in-process fault injection: a fake
  `HttpApi` app whose handler `Stream.die`s mid-stream, a throwing
  injected `encode()` on `evt_bad`, and the generated Effect
  client over a mock `HttpClient`. None of these exist on the Rust
  wire: there is no encoder option, no `EncodingError` surface,
  no reserved failure frame, and no Effect `Cause` client.
- **First unreachable assertions:** `sse-failure.test.ts:47`
  (`expect(body).toContain("event: effect/http-api/stream/
  failure")`, after `Stream.die(new Error("log reader failed"))`
  injection at `:25`); `sse-failure.test.ts:66-69` (generated
  client receives `[synced]` then fails with the server's defect —
  needs both the reserved frame and an Effect client);
  `event-feed.test.ts:195-197` (`Exit` is failure,
  `EncodingError` instance) after the throwing encoder at
  `:180-182`. Rust anchors (still ignored):
  `event_encoding_failure_disconnects_then_recovers`
  (`tests/official_events.rs:1761`), `session_log_failure_uses_
  reserved_failure_event` (`:1844`),
  `session_log_failure_propagates_to_client` (`:1874`).
  Encode-once counter form (`event-feed.test.ts:68`,
  `expect(encodes).toBe(1)`) is *semantics-done* (§2) but its
  assertion form is wire-unobservable: deterministic serialization
  is byte-identical for 1 vs N encodes, so no wire client can
  count them and a counter endpoint would be invented divergent
  surface.
- **Closing it requires:** inventing a wire-triggerable
  fault-injection surface (throwing encoder option / reserved
  failure frame) that upstream's real routes do not expose —
  divergent by construction. **XL / by-design-never**; do not
  shim these green.
- **Evidence today:** all wire-observable legs mirrored —
  `official_events.rs` active SSE/subscriber/filter/lag tests +
  `encode_once_filtered_subscribers_share_one_frame_arc`
  (`src/events.rs:2509`). The ignored bodies above are the only
  unreachable forms.
- **Waiver wording:** *"Injected-fault SSE legs are waived: they
  inject defects inside the Effect.js process (throwing encoder,
  `Stream.die`) or assert through a generated Effect client, none
  of which has a wire trigger in this server. All wire-observable
  event behavior (framing, filtering, lag, encode-once semantics)
  is implemented and mirrored; the injected-fault assertion forms
  are unobservable by design."*

### 3.6 In-process TS units with Rust mirrors — split classification

Three files, three different current classes. Do not lump them.

**(a) `fetch-option.test.ts` — (a) permanently structural, no mirror.**

- **Substrate:** the embedder-provided `options.fetch` *is* the
  SUT (`createRoutes({…, fetch})`, `fetch-option.test.ts:35-47`;
  the fake fetch at `:24-34` answers `console.invalid` /
  `mcp.invalid` hosts that never resolve). A standalone binary has
  no embedder fetch surface to inject.
- **First unreachable assertion:** `:86`
  (`waitUntil(() => requested.includes(consoleServer +
  "/api/v2/config"))` — the embedder fetch must have been called);
  provider-200 legs at `:79-85` are reachable only *through* that
  injection.
- **Closing it requires:** an embedder/library API surface
  (in-process embedding with a caller-supplied fetch) — **XL**,
  product-gated; no honest forcing shim exists.
- **Evidence today:** none (`official_pty.rs` header: context
  only, no case ported). Codemode/fetch *transport* parity is a
  different, covered surface (`codemode-api` upstream-c 1/1) and
  must not be cited as this file's evidence.
- **Waiver wording:** *"`fetch-option.test.ts` is waived: the
  embedder-supplied `fetch` option is the system under test, and
  a standalone binary exposes no embedder fetch surface. Console
  config and remote-MCP routing through an injected fetch are
  not claimed."*

**(a) `request-tracing.test.ts` span tree — (a), with a (c) wire sub-leg.**

- **Substrate:** Effect.js `Tracer.make` / `NativeSpan` parentage
  + direct `withoutParentSpan` imports — the in-process span tree
  is the SUT; no HTTP surface can observe it.
- **First unreachable assertion:** `request-tracing.test.ts:43-49`
  (`requests` filtered from captured spans: distinct traceIds,
  no ambient parent, inbound `traceparent` continues trace
  `1111…` with parent span `2222…`). Capturing tracer installed
  at `:10-16`, applied via `withoutParentSpan` at `:31`.
- **Closing it requires:** an in-process span substrate with
  upstream-compatible parentage semantics observable to tests —
  **XL** and divergent (a span *tree* API has no wire counterpart).
- **Evidence today:** wire sub-leg only, active —
  `request_tracing_propagates_traceparent_active`
  (`tests/official_experimental.rs:1862`: inbound
  `traceparent`/`tracestate` forwarded to providers). Parentage,
  `withoutParentSpan`, and startup-vs-request nesting (`:83-85`)
  have no Rust counterpart.
- **Waiver wording:** *"Request-tracing span-tree semantics are
  waived: upstream asserts in-process Effect span parentage,
  which no HTTP surface can observe. Inbound `traceparent`
  propagation to providers is implemented and tested; the span
  tree itself is not claimed."*

**(c) `flag-channel.test.ts` embedded layers — (c) done-equivalent.**

- **Substrate:** `createEmbeddedRoutes` + Global/TestAI/Image
  layer substitution; the router is never used upstream
  (`flag-channel.test.ts:50-71` layer build + replacements;
  channel assert at `:76`).
- **First unreachable assertion *as an upstream-file run*:**
  `:76` (`App.Service` equals `{name:"opencode", version:"test",
  channel}` from the built context) — reachable only inside the
  embedded Effect graph. **Class is (c), not (a):** the behavior
  (channel defaults + media-blob prompt channel) is covered by
  active Rust mirrors, so nothing behavioral is waived.
- **Closing the file itself** (running the embedded graph) would
  require porting the Layer graph — XL and pointless; the (c)
  verdict from r30 stands ("coverage CLOSED by port").
- **Evidence today:** `flag_channel_endpoint_defaults_dev_
  latest_unknown_unset_and_all`
  (`tests/official_config.rs:1420`),
  `flag_channel_media_blob_prompt_channel_defaults_and_env_
  overrides` (`:1471`), `flag_media_blob_env_precedence_…`;
  `src/config.rs:619` `flag_channel_from` + units (`:4692`).
- **Waiver wording (for the ledger, not a behavior waiver):**
  *"`flag-channel.test.ts` stays NOT-RUN because its harness is
  embedded Effect layers; channel and media-blob behavior are
  covered by Rust-native mirrors. No behavioral waiver."*

### 3.7 machine-link `TestClock` legs — structural clock substrate

- **Substrate:** Effect `TestClock` (`effect/testing`): tests move
  a virtual clock past waits that wall-clock timers would take
  10–60 s to reach (`machine-link.test.ts:49-56` header explains
  the discipline). The Rust link serve loop runs on real timers
  (`tokio::time::sleep_until`, `src/tunnel_ws.rs:4333`).
- **First unreachable assertion:** `machine-link.test.ts:671-683`
  (`it.effect("closes a peer that says nothing ten seconds after
  it connected")`, `TestClock.adjust("9999 millis")` at `:679`
  then `"1 millis"` at `:683` — the boundary *is* the assertion):
  sibling legs at keepalive `:996-1024` (30 s ping maintenance /
  silent drop), close-grace `:826-859`, send-stall `:1239-1261`,
  shutdown `:930-989`. A wall-clock test could only assert these
  by waiting real 10–60 s intervals (flaky, slow) or by a clock
  seam that does not exist in the serve loop.
- **Closing it requires:** an injectable clock (tokio paused time
  or a `Clock` trait) threaded through the link serve loop and
  every wait it owns — **L** (bounded, but invasive: every
  `sleep_until`/`timeout`/`Instant::now()` in the link path must
  move to the seam without changing production behavior).
- **Evidence today:** the keepalive *state machine* is landed
  tick-for-tick (`src/tunnel_ws.rs:3272` `LinkKeepalive`,
  tick-for-tick mirror of upstream `keepalive`; r42 `b7e1244`)
  and is unit-verifiable without a clock; black-box interop over
  real sockets is active (`machine_link_black_box_interop`,
  `tests/official_experimental.rs:4613`). What is waived is the
  *TestClock assertion form* (adjust-to-boundary determinism),
  not the timing behavior.
- **Waiver wording:** *"Machine-link timing legs that move a
  virtual `TestClock` to exact boundaries (10 s silent-peer close,
  30 s keepalive maintenance/drop, 5 s close grace) are waived
  in their upstream form: this server's link loop runs on
  wall-clock timers. The keepalive/close state machines are
  mirrored tick-for-tick and unit-tested; boundary determinism
  via a virtual clock is not claimed."*

### 3.8 Peer P3 tool consumer + P4 worker data plane — pending / external

Tree state at writing (HEAD `b46e9be`, `git status` clean for
`src/`; the only untracked file is a parallel session's
`docs/r45-live-smoke.md`, unrelated to peer work):

- **P1 — LANDED** (`4f7046b`, r44): home dispatch only — 8 peer
  wire ops (`src/machine_wire.rs:284` `PeerCall`), shared-req
  `peer_call` + links set seeded from `hello.links`
  (`src/machine_driver.rs:1001`, `:1058`), `peer`/`peer-closed`
  consumed, never echoed. This fixed a live wire bug (echoed
  `peer-closed`). **P1 alone is not "peer links working"** (r44
  verdict, `docs/r44-peer.md` §6).
- **P2 — NOT landed** (neither committed nor in-tree uncommitted):
  `Machines` orchestration (pair map/lock, `copy`/`forward`/
  `unforward` error policy, `endedLinks` recording + reconnect
  replay) is explicitly deferred in code —
  `src/machine_driver.rs:59-61` ("synthetic peer-close replays…
  are P2 and deliberately NOT implemented here: no producer
  records ended links yet"), `:1041-1047` (seed minus P2's
  ended-links exclusion), `:1078-1079` (closed-callback wiring
  is P2). No `endedLink`/`endPair` symbol exists in `src/`.
  Tasked to land separately in r45; this doc records the state
  as found, not as planned.
- **P3 — pending, no consumer:** no `machine.copy/move/forward/
  unforward` tool exists in `src/tools.rs` (grep: zero hits) —
  and upstream has no HTTP copy/forward route either
  (`docs/r44-peer.md` §1.8), so P2 without P3 would be dead code
  with no caller and no black-box trigger. First unreachable
  assertion (upstream, fixture-level): `machines.test.ts:904-907` /
  `tool-machine.test.ts:226-265` (peer copy over the link with
  matching tokens) — in-process fake-worker legs with no Rust
  surface to assert against.
- **P4 — external, not this repo:** the worker↔worker Iroh data
  plane (accept/connect rendezvous, atomic file receive, TCP
  forwarding) lives in the external `opencode-worker` binary;
  upstream core contains no implementation
  (`docs/r44-peer.md` §1.4: grep `peer-accept` hits only wire/
  machines/driver/tests). The Rust binary is the *home*: it can
  grant peer links but cannot move one byte worker↔worker, and
  no home-side Rust test can verify the real data plane (only an
  in-process fake, which is what upstream's own tests do).
- **Closing it requires:** P2 **M** (2–4 d per `docs/r44-peer.md`
  §4, on P1) + P3 **M–L** (tool namespace + permissions +
  through-server fallback) in this repo; P4 **L+ external**
  (the worker program — different codebase, different release).
- **Waiver wording:** *"Peer links are home-dispatched but not
  yet usable end-to-end: grant/control RPCs (`peer-*`) are
  implemented on the home, but the `Machines` copy/forward
  orchestration (P2), the `machine.copy/move/forward/unforward`
  tools (P3), and the worker-to-worker data plane in the
  external `opencode-worker` binary (P4) are pending. No claim
  is made that files or ports move between paired workers."*

## 4. The 20 NOT-RUN files, reclassified

Primary class per file at HEAD (r36 classes updated for §2):

| File | Class now | Basis (one line) |
|---|---|---|
| `auth.test.ts` | (c) | Mirrors active since r36 (`src/pairing.rs` units + HTTP session legs); harness permanently NOT-RUN. |
| `defect-response.test.ts` | (c)*behavior / NOT-RUN harness | Storage codes + propagation landed (§2); fault injection is connection-affine, unreachable from bun. |
| `event-feed.test.ts` | (c)* | Wire legs mirrored; injected-fault legs waived (§3.5). |
| `fetch-option.test.ts` | **(a)** | Embedder fetch is the SUT (§3.6). |
| `flag-channel.test.ts` | (c) | §3.6. |
| `handler-policy.test.ts` | (c) | Mirrors active since r36. |
| `machine-iroh.test.ts` | (c)*transport / NOT-RUN ledger | Transport closed (§2); TS-fixture legs + promotion policy keep the row. |
| `machine-link.test.ts` | (c)*behavior / NOT-RUN harness | Binding/keepalive/files/spawn landed (§2); `TestClock` legs waived (§3.7), peer P2–P4 pending (§3.8). |
| `machine-routes.test.ts` | (b) residual | HTTP legs active (`machine_routes_http_crud_leg`); paired-state transition pins + `Iroh.Testing` offline-binding sub-leg remain — the latter now needs only a fixture decision, not transport (Iroh landed). |
| `options.test.ts` | (c)* | Units active; `port 0` divergence pinned since r36. |
| `persistent-pty-handoff.test.ts` | (c) | §2. |
| `pty-socket.property.test.ts` | (c) | `official_pty_socket.rs` wire legs active since r36. |
| `pty-socket.test.ts` | (c) | Same. |
| `request-tracing.test.ts` | **(a)** | Span tree (§3.6); wire sub-leg (c). |
| `service-status.test.ts` | (c) | `src/service_status.rs` units + HTTP legs since r36. |
| `session-instances.test.ts` | **(a)** | JS plugin hooks + embedded graph (§3.1); HTTP half (c). |
| `space-store.test.ts` | (c)* | Direct mirrors landed (§2); `recordedSql`/Fiber sub-legs structural by design. |
| `sse-failure.test.ts` | **(a)** | §3.5. |
| `workerd-machine-link.test.ts` | **(a)** | §3.2. |
| `workerd.test.ts` | **(a)** | §3.2; profile sub-leg (c). |

Ignored-row recount (10 anchors, unchanged set): JS plugin RPC
trio ×3 (`official_mcp.rs:1858,1880,1910`) → §3.1(a); workerd
pair ×1 (`official_experimental.rs:3084`) → §3.2(a); live-xAI ×1
(`official_events.rs:3054`) → §3.4(a-account); injected-fault ×3
(`official_events.rs:1761,1844,1874`) → §3.5(a); encode-once
counter ×1 (`official_events.rs:1318`) → §2/§3.5 semantics-done;
machine-iroh placeholder ×1 (`official_experimental.rs:1371`) →
§2 transport-closed, body stale. Note the placeholder's ignore
reason text is now factually wrong (transport exists) — recorded
here, not edited (docs-only round).

## 5. Paste-ready 1:1-claim paragraph (for `docs/PORTING.md` later)

> **Parity claim, scoped.** Registered-route parity is 212/212
> (`docs/route-coverage.md`, registration only). Behavioral parity
> is claimed for: the 357 active ported official tests (10 pending,
> all waived below), and the upstream runner ledgers A 57/57 ·
> B 42/42 · C 36/36 — the last completed full matrix is r42 on the
> `a29c5a5` tree (`docs/r42-matrix.md`); the r44 full matrix was
> NOT RUN (harness tmpfs loss), so A/B/C figures are not yet
> re-confirmed on the r43/r44 tree, and both B and C ledgers are
> shim-assisted in part (strict C tally remains 4 Yes / 8 Partial /
> 37 No of 49). Machine transport parity includes Iroh (adopted
> r43, relays + status r44, ungated probe 12/12) and the
> machine-link binding/keepalive/files/spawn legs (r42–r43).
> **Waived (permanently structural or pending):** (1) JavaScript
> plugin execution in-binary — plugin RPC handler/schema defects,
> session hook transforms, and artifact transform providers are
> divergent by design (low-memory objective); upstream greens for
> these are shim evidence, not Rust execution. (2) workerd —
> Durable Objects/alarms, replacement graph, `WebSocketPair`
> (except the `/api/info` profile sub-leg). (3) VT checkpoint
> byte-identity — checkpoints are segment-equivalent VT streams,
> not serialized libghostty state. (4) Live-xAI voice entitlement
> — account-gated manual smoke; fake-mint path is tested.
> (5) Injected-fault SSE/event legs (throwing encoder,
> `Stream.die`, generated Effect client) — no wire trigger;
> wire-observable event behavior is covered. (6) `fetch-option`
> embedder-fetch SUT and `request-tracing` span-tree parentage —
> in-process TS substrates; `flag-channel` behavior is covered by
> mirrors and needs no waiver. (7) Machine-link `TestClock`
> boundary legs — wall-clock timers by design; state machines are
> mirrored tick-for-tick. (8) Peer copy/forward end-to-end —
> home dispatch (P1) landed; `Machines` orchestration (P2), the
> `machine.*` tools (P3), and the external worker data plane (P4)
> are pending, so no worker-to-worker transfer is claimed.
> NOT-RUN rows that are done-equivalent (c) rather than waived
> behaviors: `auth`, `handler-policy`, `options`,
> `persistent-pty-handoff`, both `pty-socket` files,
> `service-status`, `flag-channel`, plus the behavior-covered
> remainders of `defect-response`, `event-feed`, `machine-iroh`,
> `machine-link`, and `space-store` (residuals per
> `docs/r45-waivers.md` §4). No unqualified 1:1 claim is made.

## Bottom line

Of the r36 (a) 17: **closed** — Iroh transport (2 rows),
browser-tunnel runner exit in the narrow sense, `process` runner
exit, defect propagation, space-store direct semantics, machine-
link binding/files/spawn/keepalive behavior, encode-once semantics.
**Still structural (waived above):** JS plugin runtime (RPC trio +
session hooks + artifact providers), workerd (2 files + pair leg),
VT byte-identity, live-xAI entitlement, injected-fault SSE legs,
`fetch-option` SUT, request-tracing span tree, machine-link
`TestClock` form, peer P2/P3/P4. Everything else in the 20-file
NOT-RUN ledger is (c) done-equivalent behavior under a permanently
NOT-RUN in-process harness — covered, not missing. The paragraph
in §5 is the strongest parity claim the evidence at `b46e9be`
supports.
