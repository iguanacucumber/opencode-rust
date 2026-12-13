# R17 remaining — 18 ignores at HEAD `cb5f860`, capability map, and the 69-file shim-vs-in-process line

Round 17b, subagent 10/12 (docs only; owns only this file, no code
edited, no tests run). Recounts every real `#[ignore]` at HEAD,
classifies the 18 final remainders by the capability that unlocks each,
records the r17 flips still in flight as **pending, not counted**, and
gives an honest per-file acceptance line for the 69 upstream
`packages/server/test/*.test.ts` files: what the black-box shim can
carry, what needs in-process TS, and what "C 18/18" does and does not
mean.

## 0. One-screen answer

- **18** anchored `#[ignore]` at HEAD `cb5f860`: 7 events + 6
  experimental + 3 mcp + 2 pty (0 in `src/**`/`at-src/**`).
- Capability buckets: **JS plugin runtime 1, workerd 2, Iroh 1,
  Effect TS-internal 6, daemon/CodeMode 1, live-entitlement 3,
  rpc registry 3, shim-proxy/wire observation 1** = 18.
- Of the **69** upstream files: **32 have at least some Rust-served
  passing tests** (18 A + 2 B + 4 C-Yes + 8 C-Partial); **37 have
  none** — 34 need in-process TS / a native runtime / a JS plugin host,
  and 3 are operational-only (2 bun-answered, 1 env-gated Rust).
- Whole-file Rust evidence today: **23 stable** at HEAD (A 18 +
  `pty-transport` + C-Yes 4), **+1 pending** (`space`, r17-1). The
  latest in-flight B run (00:37 +04) already shows `space` 2/2 and
  **B 41/42**, with `integration-policy` the sole failure; r17-1's
  formal verdict is still pending. The realistic black-box ceiling is
  **31–32 of 69** (~45–46%), not 69.
- r17 flips expected but **not counted**: workerd profile, artifact
  split, tracing mock, handoff caps, PTY 1012; `space` race pending
  r17-1.

## 1. Snapshot (read first — the tree moved under this audit)

- HEAD `cb5f86039c9345790101b6dcffdcec3d3217a6c5`
  ("feat(official): round-15 C 18/18, pending 37->18, rusqlite 0.44",
  2026-12-13 00:19 +04), verified with `git rev-parse HEAD` this
  round.
- Method: `git grep -nE '^[[:space:]]*#\[ignore\b' cb5f860 --
  'tests/**/*.rs' 'src/**/*.rs' 'at-src/**/*.rs'`. **18 expected,
  18 found** — no discrepancy. Per file:
  `git grep -cE` reports 7 / 6 / 3 / 2.
- The worktree was **dirty with parallel r17 flips throughout the
  audit**: the anchored count moved 18 → 17 → 15 as r17 agents rewrote
  the PTY 1012 body and reworded the handoff / tracing / voice bodies
  (`git status` also showed `scripts/official-{full,pass-rate}.sh`,
  `src/main.rs`, `src/routes_misc.rs`, `tests/official_{events,
  experimental,pty}.rs`, plus untracked `docs/r17-voice.md`). **All
  counts and line numbers below are HEAD** (`git show
  cb5f860:<path>`), never the drifting worktree. Integrator: re-run
  the anchored grep at integration and expect ≤18.
- No tests were run and no repo code was edited this round. All
  "landed" statements are presence-of-code claims at HEAD, or are
  explicitly marked in-flight.

## 2. Recount — 18 at `cb5f860` ✔

| File | `#[ignore]` |
|---|---:|
| `tests/official_events.rs` | 7 |
| `tests/official_experimental.rs` | 6 |
| `tests/official_mcp.rs` | 3 |
| `tests/official_pty.rs` | 2 |
| `tests/official_security.rs`, all other `tests/**`, `src/**`, `at-src/**` | 0 |
| **Total** | **18** |

Delta vs r16 (24 at `4b4e24e`): **net −6**. The diff removes 11 ignore
attributes, but 5 are reworded and re-added (encode-once, throwing
encoder, the two `sse-failure` ports, one handoff row); the 6 genuine
flips are the three handoff daemon cases (explicit timeout env), the
internal-capacity analogue, the voice models catalog, and the
defect-500 fs-write trigger. All six exist as active tests at HEAD.

Body honesty check (matters for §3 flips): **9 of the 18 bodies are
real assertions** (session-log reserved failure, generate text, video,
voice session, artifact, workerd profile, rpc trio) and **9 are
`panic!`/`todo!` placeholders** (encode, encoding failure, client
propagation, Iroh, tracing, space-store, workerd machine link,
PTY 1012, handoff cap). Unignoring a placeholder is not a flip.

## 3. The 18 by unlock capability

Summary:

| Capability | # | Tests (HEAD line, fn) |
|---|---:|---|
| JS plugin runtime | 1 | `official_experimental.rs:660 artifact_plugin_backed_ignored` |
| workerd | 2 | `official_experimental.rs:1934 workerd_profile_ignored`, `:1956 workerd_machine_link_ignored` |
| Iroh | 1 | `official_experimental.rs:1250 machine_iroh_ignored` |
| Effect TS-internal | 6 | `official_events.rs:1281 event_encode_once_per_publish`, `:1715 event_encoding_failure_disconnects_then_recovers`, `:1798 session_log_failure_uses_reserved_failure_event`, `:1828 session_log_failure_propagates_to_client`; `official_experimental.rs:1683 request_tracing_ignored`, `:1914 space_store_ignored` |
| daemon/CodeMode | 1 | `official_pty.rs:2614 handoff_caps_by_default_when_code_mode_prepared_scripts` |
| live-entitlement | 3 | `official_events.rs:1845 generate_text_returns_data_text_envelope`, `:2028 video_generate_lifecycle_and_blob_range`, `:2512 voice_session_transports_and_errors` |
| rpc registry | 3 | `official_mcp.rs:1610 rpc_handler_defect_is_500_without_leaking_detail`, `:1632 rpc_schema_defect_is_500_without_leaking_detail`, `:1662 rpc_unknown_id_or_method_error_shape` |
| shim-proxy / wire observation | 1 | `official_pty.rs:1934 pty_transport_closes_1012_when_location_reloads` |
| **Total** | **18** | 1+2+1+6+1+3+3+1 = 18 ✔ |

### 3.1 JS plugin runtime — 1

`artifact_plugin_backed_ignored` (`:660`): body is real and only
asserts the **disabled-location** 403 (`artifact.test.ts:106-108`), so
unignoring it would pass and falsely claim the plugin-backed port. The
file's SUT is `ctx.experimental.artifact.transform` registering an `s3`
provider through `serveRoutes`/`pluginsLoaded`
(`artifact.test.ts:29-115`). Unlock: a JS plugin host that feeds
`artifact_providers` / `artifact_create` in `src/routes_misc.rs`.
r17 "artifact split" is pending (§4); the honest disposition is to
split the active disabled leg from a still-ignored plugin leg, not to
unignore the current body.

### 3.2 workerd — 2

- `workerd_profile_ignored` (`:1934`): real first assertion,
  unauthenticated `GET /api/info` must be 401 and echo the injected
  `version` (`workerd.test.ts:41-59`). Needs a workerd-profile entry
  point: password-gated info, Durable-Object-backed storage, and the
  ~24-service replacement graph. No `src/workerd.rs` exists at HEAD.
  r17 profile work is pending.
- `workerd_machine_link_ignored` (`:1956`): placeholder. Needs
  `ServerWorkerd` plus an in-memory `WebSocketPair` and a WS machine
  link (`workerd-machine-link.test.ts:133-150`); depends on the
  profile above and on the machine-link handler.

### 3.3 Iroh — 1

`machine_iroh_ignored` (`:1250`): placeholder. Native binding
(`loadBinding`), core machine services, and a carrier that reassembles
900 length-prefixed messages in order (`machine-iroh.test.ts:52-60`).
`src/machine.rs` is an invite/ticket store only. No HTTP surface, no
shim path.

### 3.4 Effect TS-internal — 6

No wire equivalent exists for any of these; the disposition is a
Rust-native unit test or deletion with a pointer, not a shim feature.

- `event_encode_once_per_publish` (`:1281`): placeholder. Upstream
  injects a counting encoder into `EventFeed.make`
  (`event-feed.test.ts:47-69`); Rust encodes per SSE connection, so
  the counter is not on the wire.
- `event_encoding_failure_disconnects_then_recovers` (`:1715`):
  placeholder. Upstream injects a throwing encoder
  (`event-feed.test.ts:176-200`); a JSON `Value` cannot be
  unencodable through the public surface.
- `session_log_failure_uses_reserved_failure_event` (`:1798`): real
  body, fails at content-type/404. Upstream builds its **own**
  `HttpApi` whose stream dies (`sse-failure.test.ts:15-49`); Rust's
  `session_log` is 404-pre-stream or stored-only.
- `session_log_failure_propagates_to_client` (`:1828`): placeholder.
  Generated Effect client + mock `HttpClient` `Cause.hasDies`
  (`sse-failure.test.ts:51-71`); no Rust Effect client.
- `request_tracing_ignored` (`:1683`): placeholder. Effect
  `Tracer`/`NativeSpan` parentage. `providers::traceparent_headers`
  landed as a helper but is unwired; an HTTP integration test cannot
  observe spans even after wiring. Honest home = in-crate header/span
  unit tests.
- `space_store_ignored` (`:1914`): placeholder. `LayerNode.compile`,
  `recordedSql`, `Deferred` revision gates, `EventFeed.make`
  (`space-store.test.ts:18-140`). `src/space.rs` is binary-internal;
  the honest home is `#[cfg(test)]` pagination/gate tests there.

### 3.5 daemon / CodeMode — 1

`handoff_caps_by_default_when_code_mode_prepared_scripts` (`:2614`):
placeholder. The three sibling daemon cases flipped using an explicit
timeout env, but the **default** cap needs a CodeMode prepare hook
reporting `scripts > 0`; `savedScripts` is always `[]` here
(`persistent-pty-handoff.test.ts:157`). r17's
`OPENCODE_RUST_HANDOFF_PREPARED_SCRIPTS` work is pending (§4). The cap
must be Rust-served, not a bun-synthesized delay.

### 3.6 live-entitlement — 3

Three different blockers share the live label; credentials alone fix
only the first.

- `generate_text_returns_data_text_envelope` (`:1845`): real body.
  Needs `OPENROUTER_API_KEY` in the parent env, then passes locally
  (`--ignored`); never CI.
- `video_generate_lifecycle_and_blob_range` (`:2028`): real body but
  two legs. The seeded blob / ETag / `Range` legs are Rust-ready; the
  lifecycle leg posts `{"providerID":"test","id":"video"}` and polls
  for `completed` + an attached blob — no fake `test/video` provider
  exists and the create path only ever reports `running`. This is a
  fake-provider/lifecycle gap, **not** an entitlement gap. A split
  (blob leg active, lifecycle ignored) is available and would be
  honest.
- `voice_session_transports_and_errors` (`:2512`): real body. The
  broker now reaches the Go provider, and the workspace itself blocks
  it: `gpt-live-1` → 403 workspace model access, `gpt-live-1.1` → 402
  balance, org header a no-op, `gpt-live-1` absent from the live
  catalog (`docs/r17-voice.md`, r17b probe). Grok WS URL and the fake
  `unavailable` 503 are still absent. **No key or header unlocks
  voice**; this needs a fake broker/entitlement seam.

### 3.7 rpc registry — 3

All three bodies are real and fail at HTTP-shape asserts:
`broken/handler` and `broken/schema` get 400 `rpc.unavailable`, not
500 `rpc.internal`; `broken/nope` cannot differentiate
`rpc.method_not_found` because the registry does not know id `broken`.
Structural per `docs/r16-rpc-registry.md`: registration is executing JS
closures (`ctx.rpc.register`, `SdkPlugins.register`), with no config or
wire form, and Effect-Schema input filters are JS code. A Rust-only
`experimental.rpc_handlers` command registry is designable but
divergent and cannot make these tests pass; the honest unlock is the
JS plugin runtime, not a handler hard-coded to `broken`.

### 3.8 shim proxy / wire observation — 1

`pty_transport_closes_1012_when_location_reloads` (`:1934`):
placeholder body, but **no product capability is missing**. At HEAD
`POST /api/location/reload` calls `close_all_pty_sockets(1012)`
(`src/main.rs:224-226`); `PTY_CLOSE_LOCATION_RELOAD = 1012`
(`src/pty_ws.rs:419`), the registry/close path is `:451-466`, and the
coded `CloseFrame` is emitted at `:468-475`. The ignore body is stale
(`panic!("no location-reload trigger …")`). r17's real-body rewrite is
in flight (§4). This is the only remainder whose **full upstream
behaviour is already implemented** and only the body is stale. The
other member of this class is the B-runner `fs` fd-count
test, which needs a shim-side fd proxy/fork because the assertion
counts the **test process's** fds (`fs.test.ts:375-414`), not Rust's.

## 4. r17 in flight — pending, not counted

Expected flips this round, none counted until integrated and run:

1. **workerd profile** (`official_experimental.rs:1934`).
2. **artifact split** (`:660`).
3. **tracing mock** (`:1683`).
4. **handoff caps** (`official_pty.rs:2614`).
5. **PTY 1012** (`official_pty.rs:1934`).
6. **`space` race verification by r17-1** (B-class file, not an
   ignore).

Observed in the worktree at audit time (evidence the work is live, not
acceptance):

- **PTY 1012**: real body added (`recv_close_code` helper, assert
  `Some(1012)`, socket ends after the close) and the ignore removed.
- **handoff**: ignore still present, reworded to "expected red until
  rebuild: pre-round-17b binary ignores
  `OPENCODE_RUST_HANDOFF_PREPARED_SCRIPTS` (5s delay completes
  uncapped, 200)". Still ignored at that instant.
- **tracing**: ignore reworded from "Effect Tracer/NativeSpan" to
  "blocked on config-provider dispatch: generate/text 502 provider
  not registered: mockprov … trace wiring itself landed". Still
  ignored; the blocker moved to mock-provider dispatch.
- **voice session**: reworded with the 403 entitlement / org no-op /
  absent catalog findings and the missing grok WS + fake 503.
- **artifact / workerd**: no diff observed at the instant; still
  pending.
- **C runner list**: the worktree added `job` to
  `scripts/upstream-c.sh` FILES, and the 00:37 C run is **19/19 across
  7 files** (`job` 1/1 included) versus HEAD's 18/18 across 6.
  `job`'s pass is the shim's **v12 Job-mock extraction** (bun-side fake
  registry, Rust only for session/descendant lookups;
  `fetch.ts:698-717,3213,3675`) — operational-only, so it does not
  move the strict tally. A new runner entry is not an acceptance claim
  until its serving path is classified.

Risks to check at integration:

- **Artifact split**: if it activates only the disabled-leg 403 and
  keeps/deletes the plugin leg, the ignore count drops without the
  plugin capability landing. Do not book it as a plugin flip.
- **Tracing mock**: if the mock provider is answered in bun (the v8a
  Generate pattern), the pass is operational-only; Rust span/header
  behaviour remains unproven. Require a Rust-served traceparent/span
  assertion before promoting.
- **Handoff**: `OPENCODE_RUST_HANDOFF_PREPARED_SCRIPTS` must make Rust
  apply the default budget; a shim-side delay would be evidence in
  neither direction.
- **Workerd profile**: 401 on `/api/info` is only the first assert.
  The file stays No until DO storage and the replacement graph are
  real.
- **Space race**: `space.test.ts` has two tests, both exercising the
  same close/subscribe path. r15 landed `prune_closed_streams`
  (`src/space.rs:187`, called `:547`, `:628`) plus bus rollback; the
  residual is the closed-stream leg `space.test.ts:144-153` — after
  `reader.close()` / `plain.close()`, an immediate subscribe or
  unsubscribe must be `stream_not_found`, racing FIN processing
  against the prune. The r17-1 verification is in flight; a
  close/subscribe probe present during the audit
  (`/tmp/opencode/probe_space_close.py`) repeatedly opens a stream,
  subscribes, closes, and polls for the 400 `stream_not_found`.
  **Latest in-flight B run (observed 2026-12-13 00:37 +04,
  `~/.cache/opencode-rust/upstream-b.json`): `space` 2/2 PASS and
  B 41/42; the sole failure is `integration-policy` 0/1.** So the
  space race looks fixed, but the **B ceiling under this shim is
  41/42, not 42/42**: the last leg is the in-process `createRoutes`
  file, which no shim patch can carry; only a harness rewrite to
  `ServerFetch.make` (`docs/r11-integration-policy.md` §5) could move
  it. Do not write 41/42 until r17-1 reports; do not expect 42/42 this
  round.

## 5. Honest acceptance — 69 files, black-box shim vs in-process TS

### 5.1 Ledgers first (never merge these)

| Ledger | Value | Meaning |
|---|---:|---|
| `#[ignore]` ported Rust tests at HEAD | **18** | §2; drops only when a body flips |
| Strict C-class NOT-RUN upstream files | **35** of 49 | r10 strict: Rust must serve the asserted behaviour; bun intercepts don't count |
| Operational C NOT-RUN upstream files | **32** of 49 | 17 distinct C files are in runners at HEAD (B 11 + C 6) |
| C runner green | **18/18 cases, 6 files** | operational, not strict |
| Upstream files | **69** | A 18 / B 2 / C 49 |

Correction to r16 §3: the operational runner list is **17** distinct C
files, not 16 — `artifact` was added to `scripts/upstream-c.sh` FILES
in r15 along with `session-shell` and `voice`. Hence operational
NOT-RUN is **32**, not 33. The strict 35 is unaffected (intercepts are
not Rust evidence).

### 5.2 What the shim can carry — the 69 split

`A`/`B` are black-box by classification. `C` is 4 Yes / 8 Partial /
37 No under the r10 strict tally (unchanged since r14).

| Bucket | Files | # |
|---|---|---:|
| Black-box whole-file, Rust-served, green | A 18; `pty-transport`; C-Yes `fetch`, `flag`, `model`, `media` | **23** |
| Black-box, pending r17-1 | `space` | **1** |
| C-Partial: mixed Rust-served + shim-served legs | `fs`, `generate`, `request-site`, `session-diff`, `usage`, `vcs`, `video-generate`, `worktree` | **8** |
| Operational green, strict No (2 bun-answered, 1 env-gated Rust) | `artifact`, `session-shell`, `voice` | **3** |
| Require in-process TS / native runtime / plugin host | §5.3 | **34** |
| **Total** | | **69** ✔ |

So, on the acceptance axis:

- **32 files have at least some Rust-served passing tests**: the 20
  A/B files, the 4 C-Yes, and the 8 C-Partial. Only **24 of those 32
  are whole-file Rust-served green or pending confirmation** (23 stable
  + `space`); the 8 Partial mix Rust-served and shim-served legs, so
  they pass some tests, not the file. If r17-1 confirms `space`, the
  stable whole-file count is 24. Note the B-run residual: the sole
  failure in the latest run is `integration-policy` (C, in-process),
  not a space leg.
- **37 files have no Rust-served acceptance**: 34 structural (§5.3)
  plus 3 operational-only (`artifact` and `voice` are answered in bun;
  `session-shell` is Rust-served behind a shim-detected env gate but
  strict-No until a recount). The in-flight C run adds `job` as a
  fourth operational-only file (§4), not a strict movement.
- Black-box **ceiling**: 32. Even if every Partial's remaining leg were
  closed with Rust-side seams (not bun intercepts), the ceiling is
  31–32 — `request-site` can never be whole-file Rust evidence because
  its second test imports `RequestSite.rejected` directly
  (`request-site.test.ts:82`). **37 of 69 (54%) are not Rust-served
  acceptance today**, and another 8 have one foot on each side.
- **Operational green is not acceptance.** The latest in-flight run has
  **30 of 31 A/B-runner files green** (A 19/19, B 12/13; the one B
  failure is `integration-policy`) and **all 7 C-runner files green**,
  but several of those greens are TS-unit (`cors`, `request-site`
  test 2), bun-served (`artifact`, `voice`, `job`), or env-gated
  (`session-shell`). Only **24** are whole-file Rust-served (23 stable
  + `space` pending). Never quote the operational greens as the parity
  number.

### 5.3 The 34 that require in-process TS / native runtime

| Group | # | Files | What actually unlocks it |
|---|---:|---|---|
| Direct unit, no HTTP | 8 | `auth`, `event-feed`, `handler-policy`, `options`, `pty-socket`, `pty-socket.property`, `request-tracing`, `service-status` | Rust-native unit ports, not shim work. `options` and `service-status` already have Rust equivalents that flipped ported tests; their upstream files still stay NOT-RUN, correctly. |
| In-process route/service graph | 9 | `client-mcp`, `codemode-api`, `fetch-option`, `flag-channel`, `remote-access`, `session-admit-location`, `session-instances`, `sse-failure`, `machine-workspace-routes` | `createRoutes` / `createEmbeddedRoutes` + `.node.replace` / `Context.get`; no shim entrypoint reaches the SUT. A Rust-native seam per case, or accept NOT-RUN. |
| Fake service via `node.replace` | 3 | `job`, `schema-error`, `persistent-pty` | Fake `Job.Service` with a captured `Deferred`, fake `Generate.text`, fake PTY daemon + native `@opencode/pty`. Needs Rust test seams (env-gated fake provider/daemon), not a browser-side fake. The r17 v12 Job intercept already answers `job` in bun — operational only, no strict movement. |
| workerd | 2 | `workerd`, `workerd-machine-link` | Workerd profile + in-memory `WebSocketPair`; no Rust module. |
| Iroh | 2 | `machine-iroh`, `machine-routes` | Native binding/carrier; `machine-routes` also boots with `:memory:` DB and is process-shim-ineligible. |
| TestClock | 2 | `machine-link`, `persistent-pty-handoff` | Effect `TestClock` in the harness **and** a Rust clock-control seam; bun-side clock control alone leaves Rust timers real-time. |
| SQL seeding | 2 | `defect-response`, `space-store` | `PRAGMA max_page_count` / TEMP shadow table (`defect-response.test.ts:25-80`) and `recordedSql` + LayerNode graph. The first is shim-seedable in principle; the second is direct-unit. |
| JS plugin runtime | 3 | `browser-tunnel`, `provider`, `rpc-handler-errors` | Execute plugin packages in bun against Rust's plugin API (`ctx.experimental.artifact.transform`, `Browser.Definition`, `Plugin.define` / `ctx.rpc.register`). A Rust RPC-registry seam alone unlocks only the ported trio, not the upstream files. |
| `createRoutes` + `pluginsLoaded` | 1 | `integration-policy` | Harness rewrite to `ServerFetch.make` with the identical options object (`docs/r11-integration-policy.md` §5), not a shim patch. |
| Direct unit, green in B | 1 | `cors` | Passes in the B runner because it imports `../src/cors` and runs in bun; **zero Rust evidence**. |
| Frontend transform callback | 1 | `process` | `ServerProcess.start` with a custom transform is shim-ineligible by design; the SSE/raw-socket legs are B, the transform is C. |
| **Total** | **34** | 8+9+3+2+2+2+2+3+1+1+1 = 34 ✔ | |

### 5.4 What "C 18/18" does and does not mean

The r15 headline is **18 test cases across 6 C files**
(`artifact`, `session-shell`, `vcs`, `video-generate`, `voice`,
`worktree`) green in the C runner. It is not 18 C files and it is not a
strict recount:

- `artifact` and `voice` are answered in bun (SdkPlugins artifact
  providers + fake LocationServiceMap context; Voice catalog
  intercept). They are operational-only, strict **No**.
- `session-shell` is the strongest of the three: the shim detects the
  replaced `CrossSpawnSpawner`/`EnvironmentHost`, sets
  `OPENCODE_RUST_NO_EXECUTION_PLANE=1` on the dedicated Rust child
  (shim `fetch.ts:3383,3421,3667`), and **Rust produces the 503**.
  Under r10's letter it was not Rust-served at r14, so it remains
  **No** until a documented recount; a recount could move it
  No → Partial (4/9/36). Do not pre-count.
- `vcs`, `video-generate`, `worktree` were already strict Partial.
- The 00:37 worktree C run is **19/19 across 7 files** with `job`
  added; `job` is shim v12's bun-side mock (§4), so it is a fourth
  operational-only file in that run, not a strict movement.

Strict tally therefore stays **Yes 4 / Partial 8 / No 37**. The
`C-partial 18/18` line and the strict tally are different ledgers; both
can be true at once.

### 5.5 Current run state (for orientation, not acceptance)

- Real upstream at HEAD (commit body): **A 44/44** (19 files incl.
  C-class `model`), **B 40/42** (space race named as residual; the fs
  fd-hold shim fixture passes), **C runner 18/18** operational. The
  latest in-flight worktree run (00:37 +04) is **A 44/44, B 41/42,
  C 19/19**; see §4 for why B stops at 41/42.
- Rust suites: **239 active green, 0 failing, 18 pending**; routes
  **212/212** registered (registration ≠ behavioural parity).
- Live: `generate_text` is key-gated and passable locally; video needs
  a fake provider/lifecycle; voice is workspace-entitlement-blocked
  and cannot be fixed by credentials (`docs/r17-voice.md`).

## 6. Ledger warnings

- Three counts must never be merged: **18** ignored ported Rust tests
  (§2), **35** strict C NOT-RUN upstream files / **32** operational
  (§5.1), and **6** C-runner files / **18** cases (§5.4). Flipping a
  ported test does not run its upstream file, and a handful of
  upstream C files are now "green" without being Rust evidence.
- A count drop is not an acceptance claim. The six net flips include
  adapted bodies (internal-capacity analogue, handoff timeout env,
  defect-500 fs-write trigger); they are green ported tests, not proof
  that the corresponding upstream C files run. The r17 in-flight five
  still need the checks in §4.
- The 69-file ledger classifies **upstream files**, not Rust test
  functions. The 8 C-Partial files and the 3 operational-only files
  are where the two ledgers are easiest to conflate.
- If a future round wants a strict recount, the only movements
  available without new capabilities are: `session-shell`
  No → Partial (env-gated Rust 503), and `fs` Partial → Yes* if the
  fd proxy is accepted as Rust-child evidence. Neither should be
  booked from this doc.

## 7. Verification

- Recount: anchored `git grep` at HEAD `cb5f860` = **18**
  (7/6/3/2 by file, 0 elsewhere); `git grep -cE` per file reproduced
  the sum. The 24 → 18 delta was checked as 11 removed attrs − 5
  reworded-and-re-added = net 6.
- Every row carries its HEAD line and the next `fn` after the attr
  (script-derived); `git show cb5f860:<path>` used for all bodies and
  doc comments.
- Capability map sums: 1+2+1+6+1+3+3+1 = 18 ✔. Acceptance split sums:
  23+1+8+3+34 = 69 ✔. Structural groups sum:
  8+9+3+2+2+2+2+3+1+1+1 = 34 ✔.
- Classification counts: 69 files = A 18 / B 2 / C 49
  (`docs/official-classification.md` §Counts); strict C tally 4/8/37
  from `docs/r14-cclass-audit.md` §4, unchanged since (r16 §5).
  Runner lists read from `scripts/upstream-{a,b,c}.sh` at HEAD:
  A 19, B 13, C 6; distinct C in runners 17.
- Rust-side claims: `src/main.rs:224-226`,
  `src/pty_ws.rs:419,451-466,468-475`, `src/space.rs:187,547,628`,
  `src/routes_misc.rs` rpc handler per `docs/r16-rpc-registry.md`;
  absence of `src/workerd.rs` checked with `ls`.
- Worktree drift was observed, not used: the anchored count moved
  18 → 17 → 15 during the audit while r17 rewrote PTY 1012 and
  reworded handoff/tracing/voice; `docs/r17-voice.md` appeared
  untracked. No worktree number is quoted as a result.
- No tests run, no code edited. Integrator re-checks: re-run the
  anchored grep (expect ≤18); confirm r17-1's space verdict before
  writing B 41/42 (42/42 is not reachable by shim patches —
  `integration-policy` is in-process TS); require Rust-served proofs
  for the artifact/tracing/handoff flips; and recount strict C only
  from Rust-served trials, never from intercept existence.
