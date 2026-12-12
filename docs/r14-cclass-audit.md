# R14 C-class re-audit — shim entrypoints vs direct TS imports (49 files)

Round 14, subagent 11/12 (docs + runs only; owns only this file, no `src/`
edited). Question: for each of the 49 C-class files in
`/tmp/opencode/upstream/packages/server/test`, does it drive the server
through a shimmed entrypoint — `ServerFetch.make` / `makeWithContext`
(`packages/server/src/fetch.ts`), `serveRoutes`
(`test/fixture/routes.ts`), or `startServer` (`test/fixture/server.ts`) —
or only through direct TS imports / unshimmed harnesses? Cross-reference
`docs/r10-cclass.md`; flag any r10-**No** file that uses a shim entrypoint
and is in **no** runner (`scripts/upstream-{a,b,c}.sh`); trial-run up to 3
such files upstream-c-style and report counts + first failure.

## Method

- C list: `docs/r10-cclass.md` table (49 rows; `pty-socket.property`
  included — a naive `[a-z0-9-]` name regex drops it, the r10 table does
  not). Cross-checked against `ls …/test/*.test.ts` = 69 files.
- Per file (scripted grep over the on-disk upstream test, counts are
  *call sites* `name(`, first-call line cited): `ServerFetch.make`,
  `ServerFetch.makeWithContext`, `serveRoutes(`, `startServer(`;
  separately `ServerProcess.start`, `createRoutes(`, `createEmbeddedRoutes(`,
  `ServerWorkerd`, `ServerFetch.build`, `.node.replace`, `Context.get`,
  `provideService(`, direct `../src/*` / `@opencode/server/*` /
  `@opencode/core/*` imports. Import lines were also checked for alias
  evasion (e.g. destructured `make`): none — every trio user imports the
  names above literally, and every non-user was confirmed by the absence
  of both the import and the call.
- Runners: `FILES=` lists extracted from `scripts/upstream-a.sh` (19:
  18 A + `model`), `upstream-b.sh` (13), `upstream-c.sh` (`vcs`,
  `worktree`, `video-generate`). Distinct C files in any runner: **14**
  (11 in B incl. `model`, 3 in C; `model` is in both A and B).
- Shim state verified on disk: `git -C /tmp/opencode/upstream diff --stat`
  = 4 files, +1479/−36 (`src/fetch.ts` +1267, `src/process.ts` +102,
  `test/fixture/routes.ts`, `test/fixture/server.ts`).

## Shim delta since r10 (what changed the audit, what did not)

r10 (shim v5) → r11 (`docs/r11-structural.md` §4: strict recount
Yes 4 / Partial 8 / No 37, only `media` flipped) → now:

- **Intercepts added in `fetch.ts`** (all narrow, all keyed on detected
  `boot.overrides` replacements): v6a UsageLimits (closed-layer
  extraction, `fetch.ts:117-165`), v7/v7b config-content materialization
  into a set `config.directory` (r11 `media` flip), v8a Generate
  (detection `:184-196`, synthetic answer `:219-222`, dispatch
  `:869-871`), v8a-video (`:875`+), v8b SessionExecution
  (`deps:[Bus.node]` group-build + assistant-row insert, `:425+`).
  These move **Partial files already in B/C** (`generate`, `usage`,
  `session-diff`, `video-generate`) from "fake voided" to "fake
  shim-served" operationally; under r10's strict definition (Rust must
  be under test) they stay Partial — same species as r11's `usage*`.
  One side-effect hits a tier-1 candidate below: `schema-error`'s
  `Generate.node.replace` now trips v8a detection (§4.1).
- **`ServerProcess.start` is now shimmed, gated** (`src/process.ts:205-280`):
  `RUST_SHIM_PROCESS=1` → dedicated Rust via `spawnDedicatedRust`;
  ineligible calls (transform, remoteURLs, non-loopback host, explicit
  port, `:memory:`/relative `database.path`, no Scope) fall back to the
  upstream TS boot. Only `scripts/upstream-a.sh:40` defaults the gate on;
  `upstream-b.sh`/`upstream-c.sh` do not set it. This was r10/r11's
  headline blocker for 8 files — §3 puts them on a watchlist, but they
  are outside this task's trio definition and each carries an
  independent blocker, so **no verdict flips on it**.
- **Unchanged blockers** (verified in current `fetch.ts`/`routes.ts`):
  `serveRoutes` context is `Context.empty()` (`fixture/routes.ts:55`),
  behaviour `overrides` are voided except the four intercepts above
  (grep: no `Voice`, `Job`, `WorkspaceDriver`, `CrossSpawn`,
  `EnvironmentHost`, or artifact handling anywhere in `fetch.ts`),
  `ServerFetch.build`/`serve` (`fetch.ts:1301-1326`) still build the TS
  route layer in-process (unshimmed).

## Headline counts

| Bucket | Count | Files |
|---|---:|---|
| Trio entrypoint used (make/makeWithContext/serveRoutes/startServer) | **21** | Yes 3 + Partial 9 + **No 9** |
| — of which in a runner | 12 | all Yes/Partial (B: 9 trio C-files incl. `model`, which is also in A; C: `vcs`, `worktree`, `video-generate`) |
| — **flagged: r10 No + trio + no runner** | **9** | §2 |
| `ServerProcess.start` only (watchlist, §3) | 7 (+`machine-routes` overlap) | §3 |
| Direct TS imports / `createRoutes` only | 21 | §5 table (incl. `cors`, `integration-policy` — in B but vacuous, r10) |
| Total C | **49** | 21 + 7 + 21 = 49 ✔ (`machine-routes` counted in trio) |

r10's harness inventory reproduces exactly on current files:
`ServerFetch.make/makeWithContext` 13 files, `serveRoutes` 6,
`startServer` 4, union 21. **r10 did not miss shim usage** — its No
verdicts on trio files rest on voided fakes / empty context / plugin
runtime, not on absence of an entrypoint. "Flagged" below therefore
means *trial-worthy*, and §4 shows the 3 trials all confirm No.

## 1. Flagged tier-1: r10 No + trio entrypoint + in no runner (9)

| File | Entrypoint (first call) | Why r10 said No (still present) | Trial |
|---|---|---|---|
| `schema-error` | `SF.make`@32 | Fake `Generate.text`→`42` forces encoding failure; now v8a-detected but answered synthetically | **run: 0/1 (§4.1)** |
| `session-shell` | `SF.makeWithContext`@20 ×2 | Asserts 503s that exist only because execution plane is replaced (`:13-14`); replacements voided | **run: 0/2 (§4.2)** |
| `voice` | `SF.make`@80 | Fake `Voice` catalog/SDP is the SUT (`:87`); no Voice intercept | **run: 0/1 (§4.3)** |
| `job` | `SF.make`@38 | Fake `Job.Service` creates the entities under test; `Deferred.await(captured)` @50 only completes if the fake layer builds in bun — shim voids it, so predicted timeout, not a parity signal. Not run (hang risk, zero expected information) | not run |
| `artifact` | `serveRoutes`@93 | JS plugin (`ctx.experimental.artifact.transform`) registers the `s3` provider under assert (`:111-115`); Rust has no JS plugin host | not run |
| `defect-response` | `serveRoutes`@16 | `Context.get(server.context, Database.Service)` @25 on `Context.empty()` → dies pre-HTTP; PRAGMA/TEMP-table + `Logger` capture are in-process | not run |
| `machine-workspace-routes` | `serveRoutes`@31 | Fake `WorkspaceDriver` registry (`:44`) is the SUT; `Context.get(…, Workspace.Service)` @52 on empty context → dies pre-HTTP | not run |
| `machine-routes` | `serveRoutes`@710 (last test only) | Main harness is `ServerProcess.start`@36 with `database.path: ":memory:"` → process-shim *ineligible* even gated on (TS fallback); Iroh `Link`/`Join` dialers + native binding are the SUT. The @710 serveRoutes file-ticket test is one test in a 733-line Iroh file | not run |
| `workerd-machine-link` | `SF.makeWithContext`@339 ×2 (one test) | Main harness `ServerWorkerd.create` + in-memory `WebSocketPair`; the makeWithContext test feeds `off.context` (= `Context.empty()` under shim) into `WorkerdMachineLink.make()` — not fetch-driven (r10) | not run |

## 2. Watchlist tier-2: `ServerProcess.start` files (not in task trio)

These flip from "boots TS by construction" to "boots Rust iff
`RUST_SHIM_PROCESS=1` **and** eligible" — but upstream-b/c never set the
gate, and every file below has an independent C blocker. Recorded so the
next audit does not re-derive it; **none is flagged misclassified**.

| File | `ServerProcess.start` | Independent blocker |
|---|---|---|
| `browser-tunnel` | ×1@72 | JS plugin `opencode.browser`, `Browser.Definition` RPC + WS `StreamWire` |
| `client-mcp` | ×1@323 | Also `createRoutes`@31 + `Context.get`×4; recording MCP-over-WS host, global `WebSocket` swap |
| `machine-link` | ×3@476 | Also `createRoutes`/`createEmbeddedRoutes`, `TestClock`, `Link.connect` dials |
| `machine-routes` | ×1@36 | `:memory:` DB → shim-ineligible; Iroh (see §1) |
| `persistent-pty` | ×10@29 | `fakeDaemon()` injection + recorded-op asserts, native `@opencode/pty`, WS |
| `process` | ×4@12 | Frontend `transform` callback (test 1) → shim-ineligible by design; handle-driven SSE, direct `ServerAuth` |
| `remote-access` | ×1@85 | Also `createRoutes`; tokens via direct `ServerAuth.issueSession`, peer spoofed via `HttpServerRequest` service override |
| `request-tracing` | ×2@62 | Direct `withoutParentSpan` + custom `Tracer.make`; asserts are on Effect span parentage |

## 3. Trials (upstream-c pattern, port 15272)

`scripts/upstream-c.sh` cannot take these names (its `FILES` filter
exits 2, `:104-132`), so its loop was replicated manually, exactly as
r12 did for `worktree`/`video-generate`:

- Shared Rust server on own port **15272**, temp DB under
  `/tmp/opencode/r14-cclass/work/` (`OPENCODE_RUST_DB`, fresh DB per file:
  kill, `rm` db/-wal/-shm, restart), readiness probe `GET /api/info`.
- Env: `RUST_TEST_URL=http://127.0.0.1:15272`,
  `OPENCODE_RUST_BIN` + `RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust`,
  `RUST_SHIM_OAUTH=1` (upstream-c default). No `OPENCODE_FLAGS`,
  `RUST_SHIM_CHANNEL`, or `RUST_SHIM_PROCESS` (upstream-c sets none;
  none of the 3 files uses `ServerProcess.start`).
- Per file from `/tmp/opencode/upstream/packages/server`:
  `timeout 240 nice -n 10 bun run ../core/script/test.ts test/<file>.test.ts`,
  sequential. Server killed after via PID + `fuser -k 15272/tcp`; verified
  free three ways (curl fails, `fuser` none, `ss` no listener).
- Selection: the 3 smallest trio files with no pre-HTTP crash and no
  hang path (skipped `job`'s never-completing `Deferred`, `artifact`'s
  plugin runtime, context-empty crashes, Iroh/workerd). Run
  2026-12-12 23:16 +04; binary built 23:09 +04 (HEAD `cb1b574`), src
  touched 23:15 by parallel agents — counts describe the on-disk binary.
- Logs: `/tmp/opencode/r14-cclass/work/logs/{schema-error,session-shell,voice}.log`.

| File | Pass | Fail | Ran | rc |
|---|---:|---:|---:|---:|
| `schema-error.test.ts` | 0 | 1 | 1 | 1 |
| `session-shell.test.ts` | 0 | 2 | 2 | 1 |
| `voice.test.ts` | 0 | 1 | 1 | 1 |
| **Total** | **0** | **4** | **4** | — |

### 3.1 schema-error — 0/1, first failure `:43` (expected 500, received 200): shim-structural

Single test. Session boot succeeds (`ServerFetch.make`@32, dedicated
spawn via `config.directory`), then:

```ts
const encoding = yield* request(handler, { prompt: "hello" })   // :42 POST /api/experimental/generate
expect(encoding.status).toBe(500)                               // :43 — Received: 200
```

Mechanism (changed since r10, verdict unchanged): the fake
`Generate.node.replace(generate)` (`:39`, `text` → `42`, closed `deps:[]`)
is now *detected* by v8a (`fetch.ts:184-196`) and the legacy generate
path is intercepted at `:869-871` with the synthetic canned answer
(`runGenerateIntercept`, `:219-222`: `200 {data:{text:"{}"}}` — the
fake layer is deliberately never built, `:181-182`). The 42-returning
fake, the Rust handler, and upstream's response-encoding validation are
all bypassed, so the 500 `UnknownError` encoding leg (`:44-48`) and the
400 decoding leg (`:50-51`) are unreached. **Class: shim-structural.**
r10's "masked behind the fake-dependent first assert" is still exact;
only voided→intercepted changed. Note for a future shim owner: this
fake *is* closed (`deps:[]`), so a v6a-style extraction could call
`text()` — but returning its 500 in bun would still be shim-served
encoding behaviour, zero Rust evidence. Keep No. Live-provider: none.

### 3.2 session-shell — 0/2, first failures `:43` (503→204) and `:77` (503→200): shim-structural

Both tests boot via `makeWithContext` (@20, @54; no `config.directory`,
so the shared 15272 server is the fallback — exercised here). Test 1
gets furthest: session create succeeds (`:38-40`, id decoded), then
`POST /api/session/{id}/shell {command:"echo hi"}`:

```ts
expect(failed.status).toBe(503)   // :43 — Received: 204
```

Test 2 dies at its first assert (`POST /api/shell`, `:77`: expected
503, received 200); the `/api/pty` leg (`:81+`) is unreached. Mechanism:
the asserted 503s exist only because `CrossSpawnSpawner`/`EnvironmentHost`
are replaced with unavailable layers (`:13-14`) — opaque replacements,
voided by the shim (no intercept for either service in `fetch.ts`, §Shim
delta). Rust's real execution plane runs `echo hi` (204/200), which is
correct behaviour for a real host; the no-execution-plane premise cannot
be reproduced cross-process. **Class: shim-structural (voided fake), not
Rust-gap.** Keep No.

### 3.3 voice — 0/1, first failure `:93` (catalog body): shim-structural first, Rust-gap shape underneath

Single test, boot succeeds (`SF.make`@80, dedicated spawn). Status leg
passes (`:92` 200), body leg fails immediately:

```ts
expect(yield* Effect.promise(() => modelsRes.json())).toEqual({ data: { models: […4 fake…], default: "gpt-live-1" } })
// Received: { data: [], location: { directory: "…/opencode-voice-endpoint-…/global" } }   (:93)
```

Mechanism: fake `Voice.node.replace(voice)` (`:87`, closed `deps:[]`)
supplies the catalog + SDP/WS-token fabrication under assert; `fetch.ts`
has no Voice intercept (grep: 0 hits), so the replacement is voided and
the request reaches Rust's stub `voice_models = stub_get!(…, json!([]))`
(`src/routes_misc.rs:65`, routed `:12153`) — hence `data: []` plus the
`located()` envelope upstream's bare `{data:{models,default}}` shape
does not have. Primary class is the voided fake (even a shape-fixed Rust
handler cannot pass `:93` without the bun-side catalog); the envelope/
stub is a secondary Rust-gap noted for completeness. Session legs
(`:120+`: webrtc SDP echo, ws token, 400 invalid, 503 unavailable) are
unreached. **Keep No.** Live-provider: none (no network in either fake
or stub path).

**Trial conclusion: 0 of 3 flips.** All three execute end-to-end
against Rust/shim entrypoints (no harness crash, no hang, <1 s each) and
all three fail at the fake-dependent first assert, exactly as r10
predicted. Zero files are proven misclassified; the 9 tier-1 flags are
"runnable-but-fake-blocked", indistinguishable in kind from the Partial
files already in B/C whose fakes have no intercept.

## 4. Full 49-file table (r10 order)

Call-site counts (`×n@first-line`); `SF` = `ServerFetch`.
`direct` = first `../src/*`/`@opencode/server/*`/`@opencode/core/*` import
(the shimmed `../src/fetch` import itself is not counted as a blocker —
see trio column). Assessment applies r10 definitions to current shim.

| file | r10 | runner | trio entrypoint | other harness / direct | r14 assessment |
|---|---|---|---|---|---|
| `artifact` | No | — | serveRoutes×1@93 | Context.get×1, direct@5 | No ✔ (plugin SUT) |
| `auth` | No | — | — | direct@2 | No ✔ direct unit |
| `browser-tunnel` | No | — | — | ServerProcess.start×1@72, provideService×1, direct@21 | No ✔ (§2) |
| `client-mcp` | No | — | — | ServerProcess.start×1@323, createRoutes×1@31, Context.get×4, direct@3 | No ✔ |
| `codemode-api` | No | — | — | createRoutes×1@27, Context.get×3, direct@4 | No ✔ |
| `cors` | No | B | — | direct@2 | No ✔ vacuous in B |
| `defect-response` | No | — | serveRoutes×1@16 | .node.replace×1, Context.get×1, direct@4 | No ✔ pre-HTTP crash |
| `event-feed` | No | — | — | direct@2 | No ✔ direct unit |
| `fetch-option` | No | — | — | createRoutes×1@36, Context.get×1, direct@2 | No ✔ |
| `fetch` | Yes | B | SF.make×12@27 | provideService×1, direct@12 | Yes ✔ |
| `flag-channel` | No | — | — | createEmbeddedRoutes×1@51, .node.replace×3, Context.get×4, provideService×1, direct@3 | No ✔ |
| `flag` | Yes | B | SF.make×1@20 | provideService×1, direct@4 | Yes ✔ |
| `fs` | Partial | B | startServer×5@36 | — | Partial ✔ (r11 §1) |
| `generate` | Partial | B | SF.make×2@53 | .node.replace×1, direct@4 | Partial ✔ (v8a-served leg) |
| `handler-policy` | No | — | — | direct@1 | No ✔ direct unit |
| `integration-policy` | No | B | — | createRoutes×1@13, Context.get×1, direct@6 | No ✔ TS server in B |
| `job` | No | — | SF.make×1@38 | .node.replace×1, direct@5 | No ✔ flagged, not run |
| `machine-iroh` | No | — | — | createRoutes×1@143, .node.replace×1, Context.get×5, provideService×4, direct@4 | No ✔ |
| `machine-link` | No | — | — | ServerProcess.start×3@476, createRoutes×1@129, createEmbeddedRoutes×1@128, .node.replace×1, Context.get×2, provideService×2, direct@4 | No ✔ (§2) |
| `machine-routes` | No | — | serveRoutes×1@710 | ServerProcess.start×1@36, .node.replace×1, provideService×1, direct@10 | No ✔ flagged, not run |
| `machine-workspace-routes` | No | — | serveRoutes×1@31 | .node.replace×1, Context.get×1, direct@2 | No ✔ pre-HTTP crash |
| `media` | Partial | B | SF.make×2@63 | direct@11 | **Yes\*** (r11 flip; v7 + compat views) |
| `model` | Yes | A/B | serveRoutes×1@26 | — | Yes ✔ |
| `options` | No | — | — | direct@2 | No ✔ direct unit |
| `persistent-pty-handoff` | No | — | — | direct@2 | No ✔ direct unit |
| `persistent-pty` | No | — | — | ServerProcess.start×10@29, provideService×3, direct@14 | No ✔ (§2) |
| `process` | No | — | — | ServerProcess.start×4@12, direct@6 | No ✔ (§2, transform) |
| `provider` | No | — | — | createRoutes×1@18, Context.get×2, direct@2 | No ✔ |
| `pty-socket.property` | No | — | — | direct@5 | No ✔ direct unit |
| `pty-socket` | No | — | — | direct@5 | No ✔ direct unit |
| `remote-access` | No | — | — | ServerProcess.start×1@85, createRoutes×1@20, Context.get×1, direct@6 | No ✔ (§2) |
| `request-site` | Partial | B | startServer×1@15 | direct@6 | Partial ✔ |
| `request-tracing` | No | — | — | ServerProcess.start×2@62, provideService×2, direct@5 | No ✔ (§2) |
| `rpc-handler-errors` | No | — | — | createEmbeddedRoutes×1@33, Context.get×2, direct@2 | No ✔ |
| `schema-error` | No | — | SF.make×1@32 | .node.replace×1, direct@2 | No ✔ **measured 0/1** |
| `service-status` | No | — | — | direct@4 | No ✔ direct unit |
| `session-admit-location` | No | — | — | createEmbeddedRoutes×1@44, .node.replace×7, Context.get×3, direct@3 | No ✔ |
| `session-diff` | Partial | B | SF.make×1@55 | .node.replace×1, direct@2 | Partial ✔ (v8b-served leg) |
| `session-instances` | No | — | — | createEmbeddedRoutes×1@169, .node.replace×10, Context.get×4, direct@3 | No ✔ |
| `session-shell` | No | — | SF.makeWithContext×2@20 | .node.replace×2, direct@2 | No ✔ **measured 0/2** |
| `space-store` | No | — | — | .node.replace×1, Context.get×3, provideService×1, direct@2 | No ✔ |
| `sse-failure` | No | — | — | provideService×1, direct@11 | No ✔ own HttpApi mock |
| `usage` | Partial | B | SF.make×1@18 | .node.replace×1, direct@4 | Partial ✔ (v6a-served, r11) |
| `vcs` | Partial | C | SF.make×1@279, serveRoutes×4@19, startServer×2@72 | .node.replace×2, direct@4 | Partial ✔ |
| `video-generate` | Partial | C | SF.make×1@36 | .node.replace×2, direct@3 | Partial ✔ (v8a-video leg) |
| `voice` | No | — | SF.make×1@80 | .node.replace×1, direct@4 | No ✔ **measured 0/1** |
| `workerd-machine-link` | No | — | SF.makeWithContext×2@339 | ServerWorkerd×3@36, ServerFetch.build×1@384, .node.replace×2, Context.get×1, direct@4 | No ✔ flagged, not run |
| `workerd` | No | — | — | ServerWorkerd×38@37, ServerFetch.build×4@526, .node.replace×8, Context.get×8, provideService×10, direct@5 | No ✔ (`build` ≠ shim) |
| `worktree` | Partial | C | startServer×6@22 | — | Partial ✔ |

Strict tally (r10 definitions, current shim): **Yes 4** (`fetch`,
`flag`, `model`, `media`*) / **Partial 8** / **No 37** = 49 ✔ — identical
to r11's recount. No file changed class this round; the only deltas vs
r10 are (i) `media` Partial→Yes* (r11, pre-existing), (ii) four Partial
files' fake legs moving voided→shim-intercepted (operational only),
(iii) the gated `ServerProcess.start` shim existing but flipping
nothing (§2).

## Verification

- Counts: trio union 21 = 13 SF + 6 serveRoutes + 4 startServer files
  minus overlaps (`vcs` triple-counted) ✔ reproduces r10 inventory;
  buckets 21 trio + 7 process-only + 21 direct-only = 49 ✔; strict
  4+8+37 = 49 ✔. Every table cell from scripted grep over current
  upstream files (call-site counts, first-call lines), runners from
  `FILES=` extraction, shim claims read in `fetch.ts`/`process.ts`/
  `fixture/routes.ts` at the lines cited.
- Trials: logs show `0 pass` with the exact first-failure lines cited
  (`schema-error:43`, `session-shell:43/:77`, `voice:93`); totals
  0/4/4 ✔. Port 15272 free after run (curl fail + `fuser` none + `ss`
  none) ✔. All three suites <1 s — no timeouts, no hangs, no live
  provider touched.
- No `src/` edits by this subagent (scratch only under
  `/tmp/opencode/r14-cclass/`); binary provenance caveat in §3 applies —
  re-run after integrating parallel `src/` changes if strict HEAD
  numbers are wanted. Integrator re-checks: the §1 un-run six need no
  run to keep No (pre-HTTP crash / plugin / Iroh / hang arguments are
  static); if a future shim adds Voice/Job intercepts, re-trial
  `voice`/`job` first (both closed-`deps:[]`-adjacent fakes, but `job`'s
  `Deferred` capture needs the layer built, not just detected).
