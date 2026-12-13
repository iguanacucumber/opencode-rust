# R20 — pending (`#[ignore]`) test audit: all 14, first failures, flip ranking

Scope: docs only (this file). No test edits this round. Method: `grep -rn -A2
'#[ignore' tests/official_*.rs` for the enumeration/reasons, full body reads
for each named test, `git log`/`git show` for rounds 19–20 relevance, and
`src/` reads for the current first-failure path. One candidate was run under
`flock` (see §4 — blocked by concurrent WIP, not by the test).

## 0. Baseline: what "rounds 19–20" are in git

HEAD at audit time is `fcaf08a` (clean tree at start; parallel R20 agents
dirtied it during the audit — see §4). There are no R20 commits yet. The
prompt's fix list maps to the three R19 commits on top of the R17–18
baseline `fce2b00` (which already reported "14 pending"):

| Commit | Fixes named in the brief | Files touching ignored-test code |
|---|---|---|
| `7ae1ce6` | video jobs (OpenRouter submit/poll/blob), config providers, credential parity | `src/routes_misc.rs` (+740), `src/providers/openrouter.rs` (+53: `video_start`/`video_status`), `src/events.rs` (+7, `#[allow(dead_code)]` only), `src/machine.rs` (+25, `#[allow(dead_code)]` only) |
| `bd8760d` | HMAC sessions + pairing cookies, config providers Anthropic/Google/Azure, Go retry policy | `src/pairing.rs`, `src/main.rs`, `src/providers/config_provider.rs`, `src/providers/go.rs`; test-file changes limited to lag-test retune in `official_events.rs` |
| `fcaf08a` | session streaming (prompt loop), catalog models (streaming typed parse, RSS), tool assembly (config-provider raw malformed calls) | `src/session.rs`, `src/catalog.rs`, `src/providers/config_provider.rs`, `src/routes_misc.rs`, `src/pairing.rs`; `official_session_stream.rs` added, no `#[ignore]` changes |

Enumeration (`grep -c '#[ignore =' tests/official_*.rs`): exactly **14** —
7 in `official_events.rs`, 4 in `official_experimental.rs`, 3 in
`official_mcp.rs`, 0 elsewhere (other hits are comments; the
`official_pty.rs` header prose about remaining ignored cases is stale —
that file currently has none).

## 1. Master table

"First failure" = first failing assertion/`panic!`/`todo!` if un-ignored and
run today as written, reasoned from the body + current `src/` (only row 8
was attempted live, §4). Line numbers are HEAD `fcaf08a`.

| # | Test (file:line) | Category | R19–20 changed anything relevant? | First failure today | Flip as-is? |
|---|---|---|---|---|---|
| 1 | `event_encode_once_per_publish` (`official_events.rs:1286`) | TS-internal | No — `events.rs` R19 diff is `#[allow(dead_code)]` only | `todo!` panic `:1288` | No |
| 2 | `event_encoding_failure_disconnects_then_recovers` (`official_events.rs:1729`) | TS-internal | No | `todo!` panic `:1731` | No |
| 3 | `session_log_failure_uses_reserved_failure_event` (`official_events.rs:1812`) | TS-internal | No — session streaming touched the prompt loop, not `session_log` | `:1817` content-type assert (404 JSON, not SSE) | No |
| 4 | `session_log_failure_propagates_to_client` (`official_events.rs:1842`) | TS-internal | No | `todo!` panic `:1844` | No |
| 5 | `generate_text_returns_data_text_envelope` (`official_events.rs:1859`) | needs-live-provider | No — catalog streaming preserves the fallback model; Anthropic/Google/Azure config providers don't affect the pinned OpenRouter model | `:1868` `status == 200` (hermetic: no key → provider error → 502) | No (live-manual only) |
| 6 | `video_generate_lifecycle_and_blob_range` (`official_events.rs:2042`) | needs-live-provider | **Yes — lifecycle implemented in `7ae1ce6`**, but the test still pins fake `test/video` with no key passthrough | `:2095` `started.status == 200` gets 404 `ModelNotFoundError` (blob-seed leg before it passes) | No as written; **yes via hermetic mock rewrite (M)** |
| 7 | `voice_session_transports_and_errors` (`official_events.rs:2530`) | needs-live-provider | No — Go retry policy doesn't move a 403; entitlement/catalog unchanged | `:2538` `rtc.status == 200` gets 503 (with or without key) | No |
| 8 | `artifact_plugin_provider_leg_ignored` (`official_experimental.rs:773`) | structural (full upstream file) | No R19 change needed — the *body* only asserts the disabled-location leg, which already passes | **None expected** — `:777` 403 + `ForbiddenError` should pass | **Yes — slice flip (XS)**, re-run required (§4) |
| 9 | `machine_iroh_ignored` (`official_experimental.rs:1363`) | structural | No — `machine.rs` R19 diff is `#[allow(dead_code)]` only; no `iroh` in `Cargo.toml` | `panic!` `:1365` | No |
| 10 | `space_store_ignored` (`official_experimental.rs:2249`) | TS-internal | No — `src/space.rs` untouched by `7ae1ce6`/`bd8760d`/`fcaf08a` | `panic!` `:2251` | No (mirror tests instead) |
| 11 | `workerd_machine_link_ignored` (`official_experimental.rs:2303`) | structural | No — no workerd/`WebSocketPair` in `src/` | `panic!` `:2305` | No |
| 12 | `rpc_handler_defect_is_500_without_leaking_detail` (`official_mcp.rs:1610`) | structural | No — `rpc_call` unchanged; R16 registry audit verdict stands | `:1614` `status == 500` gets 400 | No |
| 13 | `rpc_schema_defect_is_500_without_leaking_detail` (`official_mcp.rs:1632`) | structural | No | `:1636` `status == 500` gets 400 | No |
| 14 | `rpc_unknown_id_or_method_error_shape` (`official_mcp.rs:1662`) | structural | No | `:1677` `type == "rpc.method_not_found"` gets `rpc.unavailable` (first leg passes) | No |

## 2. Per-test detail

### `official_events.rs`

**1. `event_encode_once_per_publish` (:1286–1289) — TS-internal.**
Body is `todo!`. Upstream injects a counting `encode` into
`EventFeed.make` and asserts `encodes == 1` for two subscribers
(`event-feed.test.ts:47-69`); Rust broadcasts `Value` and each SSE
connection encodes its own copy (`src/main.rs` `event_stream`
`json_data(v)` per recipient; `src/events.rs:79-88` `encode_event`
docstring explicitly notes the per-connection caveat still today). No
wire counter/hook exists. R19 `events.rs` changes are seven
`#[allow(dead_code)]` lines (`7ae1ce6`). First failure if un-ignored:
the `todo!` panic at `:1288`, before any HTTP. A frame-equality rewrite
would fake-pass a property Rust does not implement (the test's own doc
comment says so, `:1281-1284`).

**2. `event_encoding_failure_disconnects_then_recovers` (:1729–1732) —
TS-internal.** Body is `todo!`. Upstream's throwing injected encoder
fails all subscribers (`event-feed.ts:77-90`). Rust `Value`s are
acyclic valid-UTF-8 trees; both encode sites swallow errors into a
`{}` frame instead of failing streams (`events.rs:79`
`unwrap_or_else(|_| "{}")`; `main.rs` `event_stream`
`json_data(v).unwrap_or_else(|_| data("{}"))`). The wire probe
(invalid-UTF-8 title) still 400s pre-handler. First failure: `todo!`
panic `:1731`. No R19 change to either encode site.

**3. `session_log_failure_uses_reserved_failure_event` (:1812–1826) —
TS-internal (fake app).** Real body, but upstream
`sse-failure.test.ts:15-49` builds its own `HttpApi` whose handler is
`Stream.die(...)` — never the real server. Rust `session_log`
(`src/routes_misc.rs:12767`) 404s unknown sessions pre-stream
(`:12772-12773` `session_not_found_resp`) and streams stored events +
`log.synced` for known ones (`:12782-12810`, comment "Stored events
only … `follow=true` live tail is not held open"). First failure:
`:1817` `ct.contains("text/event-stream")` — for `ses_test` the
response is 404 `application/json`. R19 session streaming (`fcaf08a`,
`src/session.rs` prompt loop) did not touch this handler or add a
mid-stream failure trigger; DB read errors in `Engine::session_log`
(`src/session.rs:3975`) still break quietly. The stored-events happy
path is already covered by the active
`session_log_streams_stored_session_created_then_log_synced` (:1763).

**4. `session_log_failure_propagates_to_client` (:1842–1845) —
TS-internal.** Body is `todo!`. Needs both a generated Effect client
with `Cause.hasDies` semantics and a server-side mid-stream defect;
the harness client is std `TcpStream` (`SseConn`). First failure:
`todo!` panic `:1844`. Nothing in R19 adds either half.

**5. `generate_text_returns_data_text_envelope` (:1859–1872) —
needs-live-provider.** Pins model
`openrouter/meta/muse-ember-1.1:free`, passthrough
`OPENROUTER_API_KEY` only (`start_server_with_passthrough`, harness
strips all provider keys by default, `official_events.rs:152-168`).
Model resolution is fine today: the fallback catalog carries that
chat model (`src/catalog.rs:66-67`) and R19's streaming parse
(`fcaf08a`) preserves it (parity-tested:
`streaming_parse_matches_value_parse`). Hermetic run (no parent key,
i.e. CI): the call reaches `run_text_generation_traced`
(`src/routes_misc.rs:4572`) and `generate_text_traced`
(`src/providers/mod.rs:926`); the keyless OpenRouter `stream_chat`
errors before any text, mapped to 502 `ProviderRequestError`
(`routes_misc.rs:4602-4609`). First failure: `:1868`
`assert_eq!(resp.status, 200)`. R19 config providers
(Anthropic/Google/Azure transports, `bd8760d`; tool assembly,
`fcaf08a`) do not change this path — the model is pinned to
OpenRouter and no fake test provider is wired into this harness. With
a funded parent key it is a live-manual `--ignored` run by design;
that is an operational pass, not a CI flip.

**6. `video_generate_lifecycle_and_blob_range` (:2042–2132) —
needs-live-provider as written; R19 changed the implementation.**
This is the one row where R19 genuinely moved the substrate:
`7ae1ce6` replaced the pure stub with a real lifecycle —
`resolve_video_model` auto-accepts any `openrouter` slug
(`routes_misc.rs:4827-4836`), `start_video_job` submits to OpenRouter
`/videos` and spawns the poller (`:5021-5061`), `poll_video_job`
polls/downloads/stores (`:4960-5019`, `store_video_output`
`:4893-4930`), and `video_job_wire` returns `completed` + blobs
(`:5063-5089`). Unit coverage with a fake server already exists
(`FakeVideoServer`, `routes_misc.rs:13334+`, Completed case `:13525`,
failed `:13581`, submit-402 `:13612`). The test's own doc comment
(`:2034-2040`, "create only pushes `{status:"running"}` — the job
never completes") is **stale post-R19** and should be updated when
this is next touched.

  First failure today, exactly: the seeded-blob leg (`:2056-2087`)
  passes, then `:2095` `assert_eq!(started.status, 200)` fails with
  **404** — the body posts model `{"providerID":"test","id":"video"}`
  (`:2093`), which is neither an `openrouter` slug (auto-accept) nor a
  catalogued video model, so `resolve_generate_model` 404s
  `ModelNotFoundError` (`routes_misc.rs:4554-4562`). Behind that gate,
  in order: an `openrouter/<slug>` model with the harness's stripped
  env hits the credential gate → 503 (`:5110-5111`); with the R17
  account key it hits OpenRouter 402 → 502 `ProviderRequestError`,
  no job (`docs/r17-video.md:22`; unit-pinned at `:13612`); with a
  funded key the test's own 50×200 ms = 10 s poll window (`:2102`)
  races the 2 s poll interval plus real generation time, so `:2110`
  (`"status":"completed"`) is the likely failure. Flip path (no `src/`
  change expected): hermetic rewrite — spawn a `FakeVideo`-style mock
  in the test, passthrough `OPENROUTER_BASE_URL` + dummy key
  (`openrouter_provider_for` honors the env override,
  `routes_misc.rs:4842`), model `openrouter/<slug>`, mock content =
  the same 20-byte fixture so the Range leg (`bytes 2-5/20`) holds,
  and a poll deadline sized for the 2 s interval. Effort M.

**7. `voice_session_transports_and_errors` (:2530–2566) —
needs-live-provider.** First failure: `:2538`
`assert_eq!(rtc.status, 200)` — got **503** either way. Hermetic (no
`OPENCODE_GO_API_KEY` passthrough): `voice_session_handler`
(`routes_misc.rs:10758-10778`) calls
`GoProvider::voice_session_for`, which errors on the missing key and
maps to 503 `ServiceUnavailableError`. Keyed (R17 probe, test doc
`:2515-2526`): live `POST /live/sessions` answers 403
`permission_error` (gpt-live-1 workspace entitlement; only
`gpt-live-1.1` is in the live catalog) → same 503 mapping, no SDP
answer. Later legs also fail if reached: grok websocket → 503
`"voice transport unavailable"` (handler fall-through
`:10780-10790`, no xAI creds/broker), and the fake `"unavailable"`
model → 400 `"unknown voice model"` (`:10755-10757`) where upstream's
fake service returns 503 (`:2565` would fail). R19's Go retry policy
(`bd8760d`, `src/providers/go.rs`) retries transient failures only —
a 403 entitlement error is terminal; catalog/entitlement facts are
unchanged since `docs/r17-voice.md`. The `invalid` → 400 leg
(`:2558`) is the only passing leg and is not extracted (it is already
the shape pinned by the handler's model check).

### `official_experimental.rs`

**8. `artifact_plugin_provider_leg_ignored` (:773–783) — structural
for the upstream file; flippable slice as written.** The ignore
reason cites the JS plugin `s3` leg (`ctx.experimental.artifact.transform`,
`pluginsLoaded`), which is genuinely structural: Rust has no JS
plugin runtime, `config::artifact_providers` returns the built-in
`local` only (`src/config.rs:5539-5540`, with the plugin-entry-alone
test at `:5657`), and a `provider:"s3"` create 404s
`ProviderNotFoundError` (`routes_misc.rs:9662`). **But the body does
not test that leg.** It asserts only the disabled-location leg:
`GET /api/experimental/artifacts` → 403 `ForbiddenError`
(`:777-782`), which the test's own doc comment records as verified
against the binary (`:758-766`). Code confirms the path today:
`artifact_list` → `artifacts_gate_dir` (`routes_misc.rs:9624-9637`)
returns 403 when `config::artifacts_enabled(dir)` is false; the
harness spawns with a fresh temp dir and no config. R19 HMAC/pairing
work (`bd8760d`/`fcaf08a`) touches `src/pairing.rs`/auth middleware,
not this config-based gate, and the spawn sets no password. Expected
first failure: **none** — this is the one body that should pass
un-ignored today. Flip = drop `#[ignore]` (XS), ideally rename/suffix
and rewrite the doc comment to "disabled-leg slice active; plugin s3
leg still pending" so the pending count stays honest. Caveat: the
live run attempt was blocked by concurrent WIP (§4) — re-run green
before committing the flip.

**9. `machine_iroh_ignored` (:1363–1369) — structural.** Body is a
`panic!` (`:1365`): no HTTP surface, first unreachable assertion is
the Iroh carrier reassembling 900 messages
(`machine-iroh.test.ts:52-60`). R19 `src/machine.rs` changes are
`#[allow(dead_code)]` only (`7ae1ce6`); `Cargo.toml` gains no `iroh`
dependency; `src/machine.rs` remains an invite/ticket store. Needs a
native Iroh binding + carrier + core machine services. XL.

**10. `space_store_ignored` (:2249–2255) — TS-internal.** Body is a
`panic!` (`:2251`): upstream drives `LayerNode.compile(Database/
Bus/SpaceStore)` + `recordedSql` + `Deferred` gates directly; none of
that is reachable over HTTP. `src/space.rs` was not touched by any
R19 commit. The HTTP-level sync/subscribe behaviour is already
covered by active tests (`space_sse` etc. in the same file). This
body never flips; the honest conversion is new in-crate pagination/
gate unit tests in `src/space.rs` (M), which is new coverage, not a
flip.

**11. `workerd_machine_link_ignored` (:2303–2309) — structural.**
Body is a `panic!` (`:2305`): upstream uses an in-memory workerd
`WebSocketPair` (`socket.binaryType == "arraybuffer"`,
`workerd-machine-link.test.ts:133-150`); no workerd runtime or
`WebSocketPair` exists in `src/` (grep: nil). The standalone machine
link WS upgrade now exists (`machine_link_upgrade`,
`routes_misc.rs:10797`), but that does not make the in-memory pair
semantics reachable. XL (workerd profile + machine-link handler
parity).

### `official_mcp.rs` (all three: no plugin RPC registry)

Current dispatch is one hardcoded arm: `rpc_call`
(`src/routes_misc.rs:9150-9162`) always answers 400
`{"_tag":"RpcError","type":"rpc.unavailable","message":"RPC is
unavailable: {rpcID}"}` — its comment (`:9151-9157`) states the
empty-registry reasoning verbatim. `docs/r16-rpc-registry.md`
already audited the design space: registration is executing JS
closures in-process (`SdkPlugins.register` →
`ctx.rpc.register`), there is no config/wire/webhook form upstream,
and a Rust-only command registry would be a divergent feature that
"cannot make the ignored tests pass and must not be sold as parity".
No R19 commit touches `rpc_call` (the listed fixes — HMAC, catalog,
session streaming, tool assembly, video, config providers — have no
RPC-registry component).

**12. `rpc_handler_defect_is_500_without_leaking_detail`
(:1610–1619) — structural.** Posts `/api/rpc/broken/handler`
expecting 500 `RpcInternalError`/`rpc.internal`/"RPC call failed"
with no detail leak. First failure: `:1614`
`assert_eq!(status, 500)` — actual **400** `rpc.unavailable`
(`broken` is an unknown id; upstream defects only because the test
registers `Broken` in-process, `rpc-handler-errors.test.ts:41-50`).

**13. `rpc_schema_defect_is_500_without_leaking_detail`
(:1632–1641) — structural.** Same shape for `/api/rpc/broken/schema`
(throwing input-schema filter). First failure: `:1636`
`status == 500` — actual **400**. Rust has no input-schema
evaluation to defect in.

**14. `rpc_unknown_id_or_method_error_shape` (:1662–1683) —
structural.** First leg passes today (`nope/method` → 400
`rpc.unavailable` "RPC is unavailable: nope", `:1666-1673`; the same
assertions are already active as `rpc_unknown_id_error_shape`).
First failure: `:1677` `type == "rpc.method_not_found"` — actual
`rpc.unavailable`, because without a registry `broken` is unknown
and upstream's own missing-entry check (`core/rpc.ts:112`) precedes
the method check (`:113-114`). Depends on the same JS-plugin-runtime
work as 12–13.

## 3. Flip ranking (effort ascending)

Effort key: XS = comment/attribute only · S = small test-only change ·
M = test/harness rewrite or new mirror tests · L = new subsystem ·
XL = new runtime/native binding.

| Rank | Test | Action | Effort |
|---|---|---|---|
| 1 | #8 `artifact_plugin_provider_leg_ignored` | Drop `#[ignore]`; rename/doc as disabled-leg slice (plugin s3 leg stays tracked as pending in docs). **Re-run first** (§4). | XS |
| 2 | #6 `video_generate_lifecycle_and_blob_range` | Hermetic mock rewrite (mock `OPENROUTER_BASE_URL`, dummy key passthrough, `openrouter/<slug>` model, 20-byte fixture content, poll deadline ≥2 s interval); fix stale doc comment. Implementation already landed in R19. | M |
| 3 | #5 `generate_text_returns_data_text_envelope` | Live-manual only: `--ignored` with a funded `OPENROUTER_API_KEY` in the parent env. Not a CI flip. A hermetic version needs a stub config-provider or mock transport in the harness. | XS operational / M hermetic |
| 4 | #10 `space_store_ignored` | Not flippable as a body; convert to in-crate `src/space.rs` pagination/gate unit tests mirroring `space-store.test.ts:123-140`, retire the panic placeholder. | M |
| 5 | #1/#2 event-feed pair | Black-box bodies cannot observe encode count/failure; conversion = in-crate mirror, which first needs the payload-type change `events.rs` docstring already flags (broadcast `String`, not `Value`). | M–L, partial fidelity |
| 6 | #3/#4 `session_log` pair | Would require inventing a mid-stream failure trigger upstream's fake-app test injects in-process; happy path already active. Not recommended as parity. | L (invented surface) |
| 7 | #7 `voice_session_transports_and_errors` | Blocked externally: gpt-live-1 workspace entitlement (403) + xAI WS credentials/broker. No code-only flip. | L + external |
| 8 | #12/#13/#14 RPC trio | Needs a JS plugin runtime (registration = executing closures, per `docs/r16-rpc-registry.md`). An invented command registry is divergent, not parity. | XL |
| 9 | #9/#11 Iroh / workerd-link | Native Iroh binding/carrier; workerd runtime + `WebSocketPair`. | XL |

Nothing else is flippable by a test-only change: rows 1–4, 9–11 are
`todo!`/`panic!` placeholders for TS-internal or native surfaces
rows 12–14 fail on the hardcoded empty-registry `rpc_call`, and
rows 5/7 fail on live-provider facts (missing key / 403 entitlement)
that R19 did not change.

## 4. Run attempt (one candidate, under flock)

Attempted the rank-1 candidate:

```
flock /tmp/opencode/cargo-bench.lock cargo test --test official_experimental \
  -- --ignored artifact_plugin_provider_leg_ignored --exact --nocapture
```

Result: **did not execute** — compilation failed in unrelated
concurrent R20 WIP: `src/catalog.rs:34` E0308 (`expected Value, found
Arc<Value>` in a new `effort_variant` interning helper; the tree was
dirtied by parallel agents during the audit: `src/catalog.rs`,
`src/session.rs`, `src/tools.rs`, `README.md`, `docs/PORTING.md`
modified, `docs/r20-ci.md`/`docs/r20-openapi.md` untracked). No test
file was modified by this audit (`git diff HEAD -- tests/official_*`
empty from this session). Row 8's verdict therefore rests on the
body read + `artifacts_gate_dir` code path + the test doc's recorded
binary verification — **the flip must be re-run green once the
catalog WIP lands** before committing. No second candidate was run
(per brief: one candidate, alongside code-reading verdicts for the
rest).
