# R26-5 — final triage: 10 ignored + 26 NOT-RUN (docs only)

Scope: this file only (new). No code edits, no builds, no test runs.
Method: anchored `^#[ignore` grep over `tests/official_*.rs` at HEAD
`7ec1c9a` (r24-25: workspace shim, PTY external daemon, client-MCP
direction); `scripts/official-full.sh` table + `--check` (69 embedded =
69 on disk, exit 0; NOT-RUN computed 26); upstream shim sources read
read-only in `/tmp/opencode/upstream/packages/server/src/{routes,fetch,process}.ts`;
Rust substrates re-grepped at HEAD. Counts by grep, not by run:
302 `#[test]` attrs − 10 anchored ignores = **292 active / 10 pending**
(matches HEAD commit claim). Prior audits: `docs/r23-events-ignored.md`
(r23 events/RPC verdicts, re-verified below), `docs/r19-notrun.md`
(master table), `docs/r23-persistent-pty.md`, `docs/r23-client-mcp.md`,
`docs/r24-pty-daemon.md`, `docs/r24-client-mcp-ws.md`, `docs/r16-rpc-registry.md`.

**Bottom line:** all 10 ignores stay. Post-r25 changes moved substrates
*around* them (upstream RPC shim green in upstream-c; PTY daemon and
client-MCP direction landed Rust-side) without creating a wire surface
for any ignored body. Of the 26 NOT-RUN files, exactly two are now
shim-gated rather than Rust-gated (persistent-pty, client-mcp); the
rest are direct-unit mirrors, embedded-graph builds, or absent
runtimes (Iroh/workerd). Top-5 ranking in §3.

## 1. The 10 `#[ignore]` — one-line substrate each, post-r25

| # | Test (file:line) | Substrate today (one line) | Verdict |
|---|---|---|---|
| 1 | `event_encode_once_per_publish` (`official_events.rs:1311`) | TS counting-closure injection (`event-feed.test.ts:47-69`); Rust bus still broadcasts `Value` cloned per receiver, `encode_event` dead-code (`src/events.rs:65-81`), per-connection `json_data` (`src/main.rs:1502,1510,1516`) | STRUCTURAL — see §1.1 |
| 2 | `event_encoding_failure_disconnects_then_recovers` (`official_events.rs:1754`) | TS throwing-encoder injection on `evt_bad` (`event-feed.test.ts:176-200`); Rust has no encoder option, no `EncodingError`, SSE item is `Ok<_, Infallible>` with `{}` fallback | STRUCTURAL |
| 3 | `session_log_failure_uses_reserved_failure_event` (`official_events.rs:1837`) | Fake-app `Stream.die` injection (`sse-failure.test.ts:15-49`); Rust `session_log` (`src/routes_misc.rs:13889`) is 404-pre-stream / buffered-stored-only, reader breaks quietly on error | STRUCTURAL |
| 4 | `session_log_failure_propagates_to_client` (`official_events.rs:1867`) | Generated Effect client over mock `HttpClient` (`sse-failure.test.ts:51-71`); neither half exists in Rust (no reserved failure frame, no Effect `Cause` client) | STRUCTURAL (depends on #3) |
| 5 | `voice_grok_session_live_xai_ignored` (`official_events.rs:2979`) | Real xAI `client_secrets` mint + wss handshake are live-only (real `XAI_API_KEY` entitlement); hermetic fake-mint legs already active (`voice_grok_session_websocket_via_fake_xai`) | LIVE-ONLY — manual smoke with real key; never CI |
| 6 | `machine_iroh_ignored` (`official_experimental.rs:1371`) | Native Iroh binding + core `Machines`/`Link` services absent (`src/machine.rs` is invite-store only); first assertion 900-message carrier reassembly (`machine-iroh.test.ts:52-60`) | STRUCTURAL (XL) |
| 7 | `workerd_machine_link_ignored` (`official_experimental.rs:2657`) | Workerd runtime / `WebSocketPair` absent in Rust; first assertion `socket.binaryType` after serve/join (`workerd-machine-link.test.ts:133-150`) has no HTTP surface | STRUCTURAL (XL) |
| 8 | `rpc_handler_defect_is_500_without_leaking_detail` (`official_mcp.rs:1852`) | No plugin RPC registry in Rust to register `broken/handler`; `rpc_call` empty-registry 400 `rpc.unavailable` is correct for unregistered id (`src/routes_misc.rs:10042-10054`); first failure 400≠500 | STRUCTURAL — Rust-alone (see §1.2) |
| 9 | `rpc_schema_defect_is_500_without_leaking_detail` (`official_mcp.rs:1874`) | Same, plus no input-schema evaluation to register the throwing `broken/schema` filter | STRUCTURAL — Rust-alone |
| 10 | `rpc_unknown_id_or_method_error_shape` (`official_mcp.rs:1904`) | Unknown-id leg already extracted active (`rpc_unknown_id_error_shape`); `broken` known-id leg needs a registry — `rpc.unavailable`≠`rpc.method_not_found` | STRUCTURAL — Rust-alone |

Notes: #1–#4 re-verified against r23-audit claims at HEAD — encode
sites, `session_log` shape, and the reserved-failure name's absence
from `src/` are unchanged since `aeb1b5d` (grep: `effect/http-api/stream/failure`
occurs only in the test file). The neighboring `machine_link_ignored`
body (`official_experimental.rs:1390`) is **active** (no `#[ignore]`;
name is stale) and the r24 `space_store_paged_sync_wire_leg` is active —
neither is in the 10.

### 1.1 Encode-once: honest cost/benefit of a pre-encoded payload

R23 verdict (§1 of `docs/r23-events-ignored.md`): STRUCTURAL for any
HTTP flip; honest conversion is an in-crate mirror gated on the
`Value`→pre-encoded-`String` broadcast change flagged at
`src/events.rs:72-76`. Re-assessed at HEAD — that verdict stands, and
the prompt's hypothesis needs sharpening:

**Pre-encoded String makes encode-once *implementable*, not
*wire-observable*.** Upstream's assertion is a counting closure
injected via `EventFeed.make(source, {encode})` (`event-feed.test.ts:47-69`);
the encoded output is even replaced by bare `event.type`. Rust's
encoder is deterministic `serde_json::to_string`, so 1 encode and
N encodes produce byte-identical frames — no wire client can count
them. The only wire surfaces would be invented: a debug counter
endpoint (SSE headers are sent at connect, before any publish exists
to count — r23 §1) or a timing measurement (flaky, non-assertable).
So even after the payload change, #1 stays `#[ignore]`d as a
black-box body; what it unlocks is a new in-crate unit test over the
bus (count publish-side encodes == 1), i.e. mirror coverage, not a flip.
Sibling #2 stays structural regardless: a `Value`/`String` is
encodable by construction, so no wire payload can be `evt_bad`;
a throwing encoder remains an injectable-only fault.

**Cost (M, mechanical):** `EventBus::publish`/`subscribe`/
`subscribe_filtered`/`fanout_filtered` (`src/events.rs:714-790`) change
payload `Value`→`Arc<str>` (plus the event `type` extracted pre-encode
for the filter gate — upstream encodes lazily on first *matching*
subscriber, so eager publish-time encoding also changes the
zero-subscriber case: encode-even-if-unused). Publishers are
centralized (`session_event` helper `src/events.rs:839`, a few direct
`bus.publish` in `routes_misc.rs`), consumers are the three
`json_data` sites in `main.rs` event_stream. Space-store frames ride
the separate `store_rx` branch and are untouched. Risk is semantic,
not size: publishers that mutate a `Value` after publish currently
snapshot via clone-at-fanout; global-broadcast (non-SSE) consumers
expect `Value` today and would need a parse or a typed struct.

**Benefit:** real but parity-irrelevant — one encode + `Arc` clones
instead of N encodes + deep `Value` clones per fanout (perf under
many-subscriber load), and the in-crate mirror becomes writable.
No upstream test flips; no wire byte changes.

**Verdict:** do not do this for parity. Bundle with a future
SSE-fanout perf round if profiling ever indicts per-connection
encoding; then land payload + in-crate mirror together and keep #1
ignored. Ranked deferred in §3.

### 1.2 RPC trio: upstream shim landed, Rust-alone trio stays

The upstream file is green where it can be: `rpc-handler-errors` runs
in upstream-c (12 files, `scripts/upstream-c.sh:102`) via the shim —
`routes.ts:431-447` captures `ctx.rpc.register(definition, handlers)`
into the `fetch.ts` registry (`fetch.ts:626-662`), and the captured
executor maps defects to 500 `rpc.internal` without leaking detail
(`fetch.ts:735,745-849`); unregistered ids forward to Rust. That is
shim-served evidence: the JS planner registered `broken` *in the shim
process*, which is exactly the in-process registration upstream does
(`rpc-handler-errors.test.ts:41-50`, `docs/r16-rpc-registry.md` §1).

Rust-alone is unchanged: `rpc_call` (`src/routes_misc.rs:10042-10054`)
still answers every id 400 `rpc.unavailable` (dynamic id), which is
the *correct* dispatch result for its empty registry
(`core/rpc.ts:109-114` order). No honest Rust-only rule registers
`broken/handler` or its throwing schema filter: registration is
executing JS closures with Effect Schema codecs (r16 §1.4). The only
Rust-side paths are (a) a divergent `experimental.rpc_handlers`
command registry (r16 §3 design + prototype — explicitly *not*
parity, and it still cannot un-ignore these bodies), or (b) a
JS-plugin runtime (r16 §4, XL). **Trio stays ignored; do not credit
the upstream-c shim pass to the Rust binary.**

## 2. NOT-RUN ledger — 26 files (post-r25)

Source of truth: `scripts/official-full.sh` ROWS (26 `NOT-RUN` rows,
computed by the script's own table mode; `--check` green 69=69).
`machine-workspace-routes` left this set in r24 (upstream-c 2/2 via
shim fake `Workspace.Service` → Rust workspace registry,
`official-full.sh:88`) and `rpc-handler-errors` in r23 (§1.2) —
28 (r23 ledger) − 2 = **26**. Effort = work to make the *upstream
file* meaningful evidence, not to force it green.

| File | Substrate (post-r25) | Next feasible step | Effort |
|---|---|---|---|
| `auth.test.ts` | U direct `ServerAuth` import; Rust mirror now exact — empty-password guards + sentinel `issue_session("")=""`, verify rejects empty (`src/pairing.rs:170-215`, tests `:1064,1212`) | Coverage audit of mirror legs only; upstream file permanently NOT-RUN (no HTTP seam) | S audit |
| `browser-tunnel.test.ts` | SP + raw `node:net` upgrade + plugin-browser RPC / `StreamWire` host; r23: shim recipe feasible mechanically but rejected as evidence | Honest Rust plugin-tunnel host (`docs/r23-browser-tunnel.md` §6) only if product wants browser plugin; else defer | L |
| `client-mcp.test.ts` | CR `Layer.build`; **Rust direction done r25** (server-initiated `initialize`→`tools/list` cache→`tools/call` relay seam, registry keyed `(directory,name)`, `src/pty_ws.rs:5236,5320,5435,5480`); shim has no WS bridge and no `Mcp`/`Tool`/`McpTool`/`LocationLifecycle` fakes | §2.2 — bridge is r26-in-flight dependency; then fakes + Rust HTTP tools surface | M–L |
| `defect-response.test.ts` | SF `serveRoutes` + `Database.Service`; needs connection-affine `SQLITE_FULL`/TEMP-shadow injection into Rust's own SQLite connection — a bun handle cannot set Rust's PRAGMA | Invented Rust fault route only (divergent surface); defer | L |
| `event-feed.test.ts` | U `EventFeed.make` + core `Bus`/`Agent`; Rust `EventBus` mirrors filters/lag/extension isolation in unit tests | In-crate mirror completion gated on encode-once payload (§1.1); file stays NOT-RUN | M |
| `fetch-option.test.ts` | CR; embedder-provided `options.fetch` *is* the SUT (r23) | None honest — forced-green shim only; accept | — |
| `flag-channel.test.ts` | CR `createEmbeddedRoutes` + 4 replacements; router never used, direct service asserts | Embedded service-graph shim; defer | L |
| `handler-policy.test.ts` | U `handlers/session-error` direct; **decode half landed r25** — `log_message_decode_failure` (`src/session.rs:150`) + `message_decode_error_body` (`src/types.rs:227`) with unit tests; missing-session HTTP half already in Rust | In-crate mirror completion: audit `missingSession`/`UnknownError` ref-shape/logger legs against helpers | S–M |
| `machine-iroh.test.ts` | Native `iroh-binding` + `Iroh.Testing` + `makeWorker` dial | Rust Iroh binding + QUIC carrier; defer | XL |
| `machine-link.test.ts` | Direct `handlers/machine` imports + `TestClock` + fake worker; Rust WS-upgrade leg active (`tunnel_ws::machine_link_ws`, active test body) | In-crate `Link`/`Frames`/TestClock mirror; file stays NOT-RUN | L |
| `machine-routes.test.ts` | SP `ServerProcess.start` + `Iroh.Testing` `provideService` (`:45`) — pairing legs need the offline binding | Split-leg gated probe via existing process gate (HTTP CRUD legs only, M); pairing stays XL | M probe |
| `options.test.ts` | U `Schema.decodeUnknownOption(ServerOptions)`; Rust `src/options.rs` mirror with *deliberate* port-0 divergence (`options.rs:70-76`) | Accept/document divergence (embedder-only decode vs standalone binary); audit S | S |
| `persistent-pty-handoff.test.ts` | U `makePersistentPtyHandoff` + `TestClock`; Rust `ServerHandoff` analogue exists (`src/routes_misc.rs:7373-7566`: TTL, single-flight, in-flight) | In-crate mirror: TTL/single-flight/prepare-discard order vs analogue | M |
| `persistent-pty.test.ts` | SP + `fakeDaemon` injection + native PTY binary + WS; **Rust external daemon done r25** (§2.1); shim forwards no PTY env and excludes handoff starts (`process.ts:77`) | §2.1 — shim env forwarding + gated run; Rust side ready | S–M shim |
| `process.test.ts` | SP: frontend `transform` callback is SUT (gate refuses it) + direct `ServerAuth` + raw `node:net` smuggling legs (4 `it.live`) | Partial probe: smuggling/auth legs may ride the process gate; transform leg permanent | M probe |
| `pty-socket.property.test.ts` | U `runPtySocket` + fake Effect `Socket` + fast-check random interleavings | Rust deterministic-interleaving mirror in `pty_ws` tests (no proptest dep in tree — hand-rolled schedules) | M |
| `pty-socket.test.ts` | U `runPtySocket` + fake `Socket` (ordered input, close frame, read/write failure, interrupt, detach) | Rust mirror against `pty_ws` handler/registry semantics | S–M |
| `request-tracing.test.ts` | U `Tracer.make`/`withoutParentSpan` span parentage + SP startup span | None wire-observable; accept permanent | — |
| `schema-error.test.ts` | SF `ServerFetch.make` + `Generate.node.replace` returning 42; shim intercept (`fetch.ts:2382-2388`) still returns stringified-model 200 and never calls the replacement — r19's sole "S unlock" is still open | Shim fix: call replacement `text()`, map non-string → 500 encoding error (shim-served caveat: encoding failure is manufactured shim-side) | S |
| `service-status.test.ts` | U `Status.make`; Rust `service_status` transitions exact + wired surface already covered by active analogues (`official_mcp.rs:1927ff`) | Zero-code audit; file permanent NOT-RUN | S |
| `session-admit-location.test.ts` | CR `createEmbeddedRoutes` + 7 replacements; direct `Session.Service`/`LocationServiceMap` asserts | Embedded-graph shim; defer | L |
| `session-instances.test.ts` | CR `createEmbeddedRoutes` + 9+ replacements + `TestAI` substitution | Embedded-graph shim; defer | L |
| `space-store.test.ts` | U `LayerNode.compile` + `recordedSql` + `Deferred` gates; Rust `SpaceStore` + paged-sync wire leg now active (r24, `space_store_paged_sync_wire_leg`) | In-crate pagination/gate mirror in `src/space.rs`; file stays NOT-RUN | M |
| `sse-failure.test.ts` | Own fake `HttpApi` app + mock `HttpClient` + generated Effect client; not the real routes | None honest (§1 #3–#4); accept | — |
| `workerd-machine-link.test.ts` | `ServerWorkerd` + `WebSocketPair` + `makeWorker` `Link.connect` | Workerd runtime; defer | XL |
| `workerd.test.ts` | `ServerWorkerd` DurableObject storage + ~24-service replacement graph + `TestClock` alarms | Workerd runtime; defer | XL |

Substrate codes: U = direct TS unit import, CR = `createRoutes`/
`createEmbeddedRoutes` Layer.build, SF = shimmed facade
(`ServerFetch.make`/`serveRoutes`), SP = `ServerProcess.start`
(r19 §1 definitions). "Permanent NOT-RUN" = the upstream file cannot
become Rust evidence by any forwarding shim; only a Rust mirror
(in-crate test) covers the semantics.

### 2.1 Persistent-pty: which legs remain after daemon r25

R25-2 landed the blocker r24 priced as XL: when `OPENCODE_RUST_PTY_ROOT`
is set, the server spawns this binary detached as `__pty-daemon <root>`
(`src/pty_ws.rs:3046-3063,3158,3290` — own process group + SIGHUP
ignored, so server SIGKILL cannot reach it); the daemon owns terminals
and the replay ring, `service.json` pid is the *daemon* pid, and a
replacement server adopts it via the protocol-9 socket
(`ping`/`own`/`prepare_handoff`/`list`/`get`/`snapshot`/`read_rows`/
`rename`/`terminate` + `create_pty`/`write`/`input`/`resize`/
streaming `subscribe`; unsupported: `create_pipe`/`control`/`signal`/
`wait`/`replay`/`set_metadata` → upstream-style error, `:1821-1828`).
Rust routes already proxy list/get/rename/resize/terminate/snapshot
to a live external registration (`daemon_request_once`,
`src/routes_misc.rs:6567-7314`) and `ensure_external_daemon`
(`src/pty_ws.rs:3208`) adopts any ping-ok foreign registration.

What remains is **shim-side only** — verified this round in
`/tmp/opencode/upstream`: `spawnDedicatedRust` (`fetch.ts:266,320-337`)
forwards no PTY env vars, and `process.ts:77` still excludes every
`options.pty?.handoff` start (boots real TS).

| Test (`persistent-pty.test.ts`) | Rust leg (r25) | Shim leg remaining | State |
|---|---|---|---|
| 1 reads latest via SDK (`:24`) | Pre-attach capture done (r23-14); exact shapes gated on root configured; daemon ring survives | Forward `OPENCODE_RUST_PTY_ROOT` on dedicated spawn | Plausible gated pass — unverified |
| 2 renames/resizes via SDK (`:140`) | Same + `rename`/`resize` socket ops (resize record-only) | Forward root | Plausible — unverified |
| 3 renames, `fakeDaemon` injection (`:215`) | Client-mode socket ops now exist (foreign ping-ok registration adopted, `pty_ws.rs:3208`; rename via `daemon_request_once`) — r24's "not implemented" is stale | Forward root + `…_HANDOFF_*` envs, drop `process.ts:77` exclusion for this start; verify fakeDaemon op shapes (`create_pty` via socket) | Narrowed, unverified |
| 4 rejects bad cwd (`:269`) | Passed gated already in r23 (exact 400) | None | Done (gated evidence r23) |
| 5 two terminals via client (`:318`) | Exact `{handoff:null}` + one-uuid daemon dir now produced by detached daemon | Forward root | Plausible — unverified |
| 6 restart handoff survival (`:490`) | Daemon pid survives server SIGKILL; adoption via socket `list/get/snapshot/subscribe`; `prepare_handoff` ticket chain | Forward root (original) + `HANDOFF_*` (replacement); exclusion removal must not break mixed TS starts | Plausible, riskiest leg (stdio-ring replay fidelity; snapshot checkpoint empty — no ghostty state) |
| 7 fresh boot, registration gone (`:571`) | Deleted `service.json` → scan finds none → spawns fresh daemon under root; handoff decodable | Forwarding on both starts | Plausible — unverified |

Residual risks (no gated run this round — do not pre-credit):
stdio-pipe terminals vs native PTY (module limitation, `pty_ws.rs:1827`),
empty snapshot checkpoint, record-only resize, and the six unsupported
ops if any leg reaches them. First step is the env-forwarding patch in
`fetch.ts`/`process.ts` (contract already documented,
`docs/r24-pty-daemon.md` §Env contract) + one gated run of the file.

### 2.2 Client-mcp: r26 bridge dependency (not yet landed)

Rust direction is done (r25): on attach Rust sends `initialize`
(protocol `2025-11-25`, `clientInfo{name:"opencode",version:"unknown"}`),
awaits the correlated reply (reject → close `1011`), sends
`notifications/initialized`, caches paginated `tools/list`, registers
keyed `(directory, name)`, and exposes `client_mcp_call_tool`
(`src/pty_ws.rs:5236-5480`; reload `1012` via existing close registry).
As of this read the shim has **no bridge**: `rustShimRouter`
(`routes.ts:181-205`) still `toWeb`+`fetch`-forwards (WS upgrade →
`1006`), and no `Mcp.Service`/`Tool.Service`/`McpTool.Service`/
stateful `LocationLifecycle` fakes exist in the shim context — so
tests 1/3 still die `Service not found` before any socket.

The r26 bridge (frame proxy per `docs/r24-client-mcp-ws.md` §4:
detect upgrade *before* `toWeb`, `request.upgrade` downstream +
one-shot `Socket.makeWebSocket` to dedicated Rust with verbatim
query/headers, upstream-reader-first for single-use tickets,
close-code propagation) is **in flight with a parallel owner — this
doc credits nothing from it**. Expected transitions once it lands
(r24 §6/§8): test 4's WS leg becomes real; test 5 `1006`→`1011`
pass path (Rust direction now exists); tests 1/2/3 still need the
shim fakes fed by attach events, and `tools/call` assertions need a
Rust HTTP surface over `client_mcp_call_tool` (currently `pub(crate)`
seam only — no route; `client-mcp` routes are token + attach only,
`src/routes_misc.rs:14299-14300`). Do not add `client-mcp` to
`upstream-c.sh` FILES until bridge + fakes land together.

## 3. Ranking — remaining work by value × feasibility (top 5)

Scores 1–5; effort = implementation + gated verification.

| Rank | Work | V | F | V×F | Effort | First step |
|---:|---|---:|---:|---:|---|---|
| 1 | **persistent-pty shim forwarding** (§2.1): `OPENCODE_RUST_PTY_ROOT`/`…_HANDOFF_*` through `spawnDedicatedRust`/`process.ts`, one gated run | 5 | 4 | 20 | S–M (shim only; Rust done) | Env patch per r24 contract; run file gated, triage stdio/checkpoint fallout |
| 2 | **client-mcp bridge + fakes** (§2.2): finish r26 frame proxy, add `Mcp`/`Tool`/`McpTool`/`LocationLifecycle` shim fakes, expose Rust tools surface | 5 | 3 | 15 | M–L | Land bridge (in flight), probe test 5 `1011` + test 4 real leg, then fakes |
| 3 | **pty-socket mirror** (both files): deterministic Rust mirror of `runPtySocket` ordering/close/failure/interrupt/detach + property schedules | 3 | 4 | 12 | S–M / M | In-crate tests over `pty_ws` handler semantics; hand-rolled interleavings (no proptest dep) |
| 4 | **schema-error shim intercept**: call fake `Generate.text()`, non-string → 500 | 2 | 5 | 10 | S | One shim hunk at `fetch.ts:2382`; label shim-served (encoding failure manufactured shim-side) |
| 5 | **handler-policy mirror completion**: audit remaining legs vs r25 helpers | 3 | 3 | 9 | S–M | Leg-by-leg diff of `handler-policy.test.ts` vs `session.rs:150`/`types.rs:227` + HTTP missing-session; fill gaps in-crate |

Deferred, honestly priced: encode-once payload (V2×F3=6, M — perf
only, §1.1); `event-feed`/`space-store`/`persistent-pty-handoff`
mirrors (M each, no runner movement); `machine-routes`/`process`
split-leg probes (M, files stay NOT-RUN); `browser-tunnel` honest
build (L); embedded-graph files `flag-channel`/`session-admit-location`/
`session-instances` (L); `defect-response` fault route (L, divergent);
Iroh + both workerd files (XL each); `fetch-option`/`request-tracing`/
`sse-failure` accept permanent (no honest path).

## 4. Ledger discrepancies noticed (not owned here)

- `scripts/official-full.sh:28` header claims "runner mentions total
  72"; ROWS arithmetic gives 70 (19+13+12+26, `model` double-counted
  once). Computed table counts are correct; static text is stale.
- `scripts/official-full.sh:146` `usage()` still says "C-runner
  eleven" and omits `machine-workspace-routes` (now twelve).
- `docs/UPSTREAM-TESTS.md` master table predates r24: line 84 still
  lists `machine-workspace-routes` "Not run" and the Total row
  (`:129`) C count (25/11) excludes it. Needs an owner update pass;
  script ROWS are the current ledger.

## Bottom line

The 10 ignores are correctly ignored — six need runtimes Rust does
not have (JS plugin execution ×3 RPC, Iroh, workerd, Effect client),
three need in-process injection points with no wire analogue
(encode-once, throwing encoder, fake-app `Stream.die`), one needs a
live provider secret. R25's real unlocks (external PTY daemon,
client-MCP direction) converted two NOT-RUN files from Rust-gated to
shim-gated; both are now one shim patch + one gated run away from a
verdict, with client-mcp additionally blocked on the in-flight r26
bridge and its fake services. Everything else in the 26 is mirror
work or permanent — schedule it as such, not as runner rows.
