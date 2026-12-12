# R16 remaining — post-r15 inventory at HEAD `4b4e24e` (24 ignores, B structural pair, C NOT-RUN 35)

Round 16, subagent 12/12 (docs only; owns only this file, no code
edited, no tests run). Post-r15 recount of every `#[ignore]` in the
Rust port, classification of the two remaining B-class structural
items with proof pointers, and the C-class NOT-RUN set grouped by
blocker — each group with the capability that would unlock it.

## Snapshot (read this first — the tree moved during the audit)

- Counted at **HEAD `4b4e24e`**
  (`4b4e24edd4732599585ddd26948c16609ac97e39`, "feat(official):
  round-15 C 17/17, pending 37->24, bench synthesis"), verified
  `git rev-parse HEAD` this round.
- Method: `git grep -E '^[[:space:]]*#\[ignore' HEAD -- '*.rs'`
  (HEAD content, not the working tree). **24 expected, 24 found** —
  expectation verified, no discrepancy.
- The working tree was **dirty from parallel r16 agents during the
  audit** (`Cargo.toml`/`Cargo.lock`, `src/providers/go.rs`,
  `src/routes_misc.rs`, `src/types.rs`, `tests/official_events.rs`,
  `tests/official_pty.rs` modified underneath; line numbers in the
  working-tree test files shifted mid-audit). All line numbers below
  are **HEAD** (`git show HEAD:<path>`) for repo files, or on-disk
  upstream/shim files under `/tmp/opencode/upstream` for harness
  proofs. Integrator: re-run the anchored grep at integration —
  parallel r16 flips in flight may already have moved the count.

## 1. `#[ignore]` recount by file — 24 at `4b4e24e` ✔

| File | `#[ignore]` |
|---|---:|
| `tests/official_events.rs` | 9 |
| `tests/official_experimental.rs` | 6 |
| `tests/official_pty.rs` | 5 |
| `tests/official_mcp.rs` | 3 |
| `tests/official_security.rs` | 1 |
| `tests/official_providers.rs`, all other `tests/**`, `src/**`, `at-src/**` | 0 |
| **Total** | **24** |

Bucket definitions (one per test, first blocker wins; names aligned
with the C-group taxonomy in §3 where the blocker is shared):

- **plugin-js-runtime** — needs a JS plugin/RPC registration host
  (plugin packages executed, or a registry seam to register handlers).
- **workerd / iroh** — needs the workerd emulation or the Iroh carrier.
- **direct-unit / TS-internal** — upstream asserts on in-process TS
  objects (counters, spans, LayerNode graphs); no HTTP equivalent.
- **sql-seeding** — needs raw DB writes/PRAGMA/recorded SQL against
  the server's database.
- **fake-services / defect-seams** — wire-shaped, but reaching it
  needs a fault/fake seam (throwing encoder, fake provider/broker,
  dying stream) the public surface does not expose.
- **daemon-handoff** — needs a real (slow/capped) persistent-PTY
  daemon pair + CodeMode prepare hook.
- **live-provider** — needs a real credentialed provider call.
- **wire-feasible-stale** — product code landed; attr/body stale.
  Exact next step in §4.

| Group | Count | Tests (HEAD line, fn) |
|---|---:|---|
| plugin-js-runtime | 4 | `official_experimental.rs:660 artifact_plugin_backed_ignored`; `official_mcp.rs:1610 rpc_handler_defect_is_500_without_leaking_detail`, `:1632 rpc_schema_defect_is_500_without_leaking_detail`, `:1662 rpc_unknown_id_or_method_error_shape` |
| workerd | 2 | `official_experimental.rs:1934 workerd_profile_ignored`, `:1956 workerd_machine_link_ignored` |
| iroh | 1 | `official_experimental.rs:1250 machine_iroh_ignored` |
| direct-unit / TS-internal | 4 | `official_events.rs:1266 event_encode_once_per_publish`, `:1597 event_internal_events_do_not_consume_capacity`, `:1706 session_log_failure_propagates_to_client`; `official_experimental.rs:1683 request_tracing_ignored` |
| sql-seeding | 2 | `official_experimental.rs:1914 space_store_ignored`; `official_security.rs:1019 defect_500_unknown_error_shape` |
| fake-services / defect-seams | 4 | `official_events.rs:1609 event_encoding_failure_disconnects_then_recovers`, `:1684 session_log_failure_uses_reserved_failure_event`, `:1906 video_generate_lifecycle_and_blob_range`, `:2386 voice_session_transports_and_errors` |
| daemon-handoff | 4 | `official_pty.rs:2462 handoff_caps_slow_daemon_and_clears_signal_on_timeout`, `:2474 handoff_leaves_slow_daemon_uncapped_without_code_mode_budget`, `:2483 handoff_leaves_slow_daemon_uncapped_when_no_scripts_prepared`, `:2492 handoff_caps_by_default_when_code_mode_prepared_scripts` |
| live-provider | 1 | `official_events.rs:1723 generate_text_returns_data_text_envelope` |
| wire-feasible-stale | 2 | `official_events.rs:2355 voice_models_exact_catalog_shape`; `official_pty.rs:1890 pty_transport_closes_1012_when_location_reloads` |
| **Total** | **24** | 4+2+1+4+2+4+4+1+2 = 24 ✔ |

Per-test blockers are carried verbatim in each attr at HEAD (quoted
in the r15 inventory, `docs/r15-remaining.md` §1, for the 22 rows
unchanged since; the 2 stale rows are re-proofed in §4). Notable
attr-vs-substance mismatches at HEAD, kept in their r15 buckets
above except where noted:

- `video_generate_lifecycle_and_blob_range` (`official_events.rs:1906`)
  is labelled live-provider but the key changes nothing: no fake
  `test/video` provider exists and `generate_video_create` only
  pushes `{status:"running"}` — the job never completes/attaches a
  blob (body comment at HEAD). Grouped fake-services above.
- `voice_session_transports_and_errors` (`official_events.rs:2386`):
  broker absent; the Go key is ignored by the stub path (r13 probe,
  body comment at HEAD). Grouped fake-services above.

## 2. B-class structural remainders (2)

Post-r15 headline (commit `4b4e24e` body): **A 44/44, B 39–40/42**
(space race flake — a flake, not structural),
routes 212/212. The two structural B items below are the final
classifiable remainders. Neither has a Rust-side fix.

### 2.1 `fs` HEAD/abort fd-count — shim-structural; fixture fork pending r16-5

Proof chain (full analysis `docs/r11-structural.md` §1; re-verified
this round):

- Upstream `fs.test.ts:375-414` test 4 counts the **test process's
  own** fds: `openHandles` reads `/proc/self/fd` + `readlink`
  (`:391-393`), expects `1` while streaming (`:405`), `0` for HEAD
  (`:399`) and after abort. Upstream works because
  `ServerProcess.start` boots TS in the same bun process.
- B-run failure signature: `fs.test.ts:405 Expected: 1 Received: 0`
  (`docs/r11-structural.md` §1.2, B log
  `/tmp/tmp.UqFmROcUmT/logs/fs.log:55-83`).
- Shim fixture drops the child pid, **still true on disk at audit
  time**: `test/fixture/server.ts:61` spawns via
  `spawnDedicatedRust(...)`, but `:77-80` returns only
  `{base, headers}`. The pid exists — `src/fetch.ts:61-66`
  (`RustDedicatedServer.pid`), populated `child.pid` at
  `fetch.ts:3235` — and is used only for exit cleanup
  (`fixture/server.ts:39-41`), never returned to tests.
- Rust already implements the invariant in the child:
  `serve_file` (`src/routes_misc.rs:1175` at HEAD) returns HEAD
  metadata-only before any open (`:1269` "Metadata-only: no file
  open/read"), GET opens once (`File::open`, `:1278`) and holds the
  fd in the stream until end/abort-drop. Under the shim the bun
  count is 0/0/0 regardless of Rust correctness — test 4 is
  evidence in neither direction (`docs/r11-structural.md` §1.3).

**Status: pending r16-5.** Per assignment, the shim-fixture fork is
r16-5's item; it has **not landed** as of this audit (fixture on
disk above). Unlock options, unchanged from
`docs/r11-structural.md` §1.4: (a) accept structural fail, keep `fs`
Partial (recommended default); (b) r16-5 fork — return
`pid: dedicated.pid` from `startServer` and fork test 4 to count
`/proc/<pid>/fd` (linux) / `lsof -p <pid>` (darwin): predicted pass
(child holds the fd before first client byte, abort poll absorbs
drop timing), at the cost of a permanent upstream-test fork and
loss of direct comparability. (c) Rust-side fix: impossible — no
Rust change creates an fd in the bun process.

### 2.2 `integration-policy` — in-process `createRoutes`, Rust never under test

Proof chain (full proof `docs/r11-integration-policy.md`; harness
lines re-verified this round):

- Upstream `integration-policy.test.ts` imports only `createRoutes`
  (`:6`, from `../src/routes`) and `pluginsLoaded` (`:7`):
  `Layer.build(createRoutes({password:"secret",
  database:{path:":memory:"}, config:{content: …policies…}}))`
  (`:12-39`), handler = `HttpRouter…toWebHandlerWith(context)`
  (`:41-43`), every request `handler(new Request(…))` in-process
  (`:44-60`). No `ServerFetch.make` / `serveRoutes` / `startServer`
  import or call — every shim entrypoint (`spawnDedicatedRust`,
  `rustForwardTo`) is unreachable (`docs/r11-integration-policy.md`
  §2 table). `src/routes.ts` is unshimmed upstream code.
- The sole shim touchpoint, `pluginsLoaded` (`:62`), is stubbed to
  a no-op in `test/fixture/routes.ts` — removing the
  materialise-and-wait step the real TS context needs, so MCP
  registration races and `mcp?.id` is `undefined` at `:71`
  (B-run 0/1; `:67-69` pass against TS). Fixing the stub back would
  pass against TS and prove nothing about Rust.
- Rust behaviour is covered black-box by active ported tests at
  HEAD: `tests/official_mcp.rs:581
  integration_policy_provider_use_deny_blocks_openrouter_connect_key`,
  `:595 …_deny_empties_provider_list`, `:636
  integration_get_openrouter_located_info_shape`, `:662
  integration_get_unknown_is_404_integration_not_found`, `:679
  experimental_integration_wellknown_empty_body_is_400_invalid_request`,
  `:692 integration_connect_key_allowed_without_policy_stores_active_credential`.
  Known gaps vs the upstream assertions are listed in
  `docs/r11-integration-policy.md` §4 (exact `GET /api/integration`
  list shape + MCP exemption, credential-deny empty list,
  wellknown deny kind, MCP-OAuth exemption, and the predicted
  residual: upstream `integration.use` deny does not trigger
  Rust's `provider.use`-keyed startup provider filter). Note: the
  verbatim ignored port `r11-integration-policy.md` §4 cites in
  `official_providers.rs` no longer exists at HEAD (0 ignores in
  that file, grep-verified) — integrator re-checks its disposition
  (flipped or deleted in an intervening round) before relying on it.

**Unlock:** a `make`-based rewrite of the upstream harness
(`docs/r11-integration-policy.md` §5): `ServerFetch.make` with the
identical options object already translates `config.directory` →
dedicated Rust, `config.content` → materialised `opencode.json`,
`password` → `OPENCODE_RUST_PASSWORD`, `:memory:` → fresh temp DB.
No `make`/`serveRoutes`/`spawnDedicatedRust` shim change can affect
the current file. Expected residual after rewrite: the
`GET /api/provider == []` leg under `integration.use` policies
(Rust change, not shim). Until then this file stays **wontfix-C for
`upstream-b.sh`** — its 0/1 is a TS-server result.

## 3. C-class NOT-RUN — 35 files grouped by blocker

Definitions: 49 C files (`docs/official-classification.md` §Counts;
`docs/r10-cclass.md` table, reproduced in `docs/r14-cclass-audit.md`
§4).

**Ledger warning — two NOT-RUN counts, both correct under stated
definitions:**

- *Strict (Rust-evidence) NOT-RUN = 35.* The strict run set is the
  14 distinct C files in a runner at r14
  (`docs/r14-cclass-audit.md` Method): B-runner 11 (`flag`, `fs`,
  `generate`, `integration-policy`, `usage`, `fetch`, `media`,
  `cors`, `request-site`, `session-diff`, `model`) + C-runner 3
  (`vcs`, `video-generate`, `worktree`). 49 − 14 = **35**.
- *Operational NOT-RUN = 33 at HEAD.* r15 added `session-shell` and
  `voice` to `scripts/upstream-c.sh` FILES (`:77-83` at HEAD), so
  the operational runner list is now 16 distinct. But the script
  header (`scripts/upstream-c.sh:34-39`) states both rely on shim
  intercepts manufacturing the asserted behaviour in bun — under
  the strict definition (r10/r11 precedent: `usage`* stays Partial
  because shim-served) they are not Rust-evidence runs. This doc
  groups the strict 35, `session-shell`/`voice` included in
  fake-services below. Never mix the two ledgers.

Proof pointers are upstream call-site lines re-grepped this round
(`/tmp/opencode/upstream/packages/server/test/<file>.test.ts`),
cross-checked against `docs/r14-cclass-audit.md` §4 and
`docs/official-classification.md` §1. First blocker wins; secondary
blockers noted where they change the unlock.

| Group | Count | Files (proof pointer) |
|---|---:|---|
| plugin JS runtime | 4 | `artifact` (`ctx.experimental.artifact.transform` `:46`, `pluginsLoaded` `:102`); `browser-tunnel` (waits for plugin `opencode.browser` `:97`, `client.rpc(Browser.Definition)` `:102`); `provider` (`Plugin.define` `:42` via `SdkPlugins.Service` `:40`, `createRoutes` `:18`); `rpc-handler-errors` (`define` `:42`/`SdkPlugins` `:40`, `pluginsLoaded` `:56`, `createEmbeddedRoutes` `:33`) |
| workerd | 2 | `workerd` (`ServerWorkerd.create` `:37`, ×38 per r14; `TestClock` `:4` secondary); `workerd-machine-link` (`ServerWorkerd` `:36`, in-memory `WebSocketPair` `:39-40`) |
| Iroh | 2 | `machine-iroh` (`loadBinding` `:11/:101`, `Iroh.Testing` `:27`, `createRoutes` `:143`); `machine-routes` (`loadBinding`/`Iroh.Testing` `:12-13`, `ServerProcess.start` `:36` with `:memory:` DB → process-shim-ineligible) |
| TestClock | 2 | `machine-link` (`TestClock` `:33`, adjustments `:679+`; Iroh `Link` dials + `makeWorker` `:38` secondary); `persistent-pty-handoff` (`TestClock` `:5`, adjustments `:110+`; also direct-unit, below) |
| direct-unit | 8 | `auth` (`ServerAuth` import `:2`); `event-feed` (`EventFeed` import `:9`, `EventFeed.make` describe `:41`); `handler-policy` (`failedMessageDecode` import `:6`); `options` (`ServerOptions` import `:2`, `Schema.decode` `:5`); `pty-socket` (`runPtySocket` import `:5`); `pty-socket.property` (`runPtySocket` `:5` + fast-check `:4`); `request-tracing` (`Tracer.make` `:10`, `withoutParentSpan` import `:6`); `service-status` (`Status` import `:4`) |
| SQL seeding | 2 | `defect-response` (`Context.get(…, Database.Service).db` `:25`, `PRAGMA max_page_count = 1` `:55`, TEMP shadow table `:72`); `space-store` (`recordedSql` `:10/:19`, `Database.node.replace` `:24`, LayerNode graph) |
| fake services | 15 | `client-mcp` (`createRoutes` `:31`, recording MCP-over-WS host); `codemode-api` (`createRoutes` `:27`, core `CodeModeApi` `:4`); `fetch-option` (`createRoutes` `:36`, embedder `fetch` is the SUT); `flag-channel` (`createEmbeddedRoutes` `:51`, `TestAI` `:61`, `.node.replace` `:60-68`); `job` (`.node.replace` `:46` fake `Job.Service` + captured `Deferred`); `machine-workspace-routes` (`WorkspaceDriver.node.replace` `:44`); `persistent-pty` (`fakeDaemon` `:218`, native `@opencode/pty` binary); `process` (`ServerProcess.start` `:12` + frontend `transform` callback → shim-ineligible by design); `remote-access` (`createRoutes` `:20`, direct `ServerAuth.issueSession`, peer-address spoof); `schema-error` (`Generate.node.replace` `:39`, measured 0/1 r14 §3.1); `session-admit-location` (`createEmbeddedRoutes` `:44`, `.node.replace`×7 `:34-40`); `session-instances` (`createEmbeddedRoutes` `:169`, `.node.replace`×10, `TestAI` `:67`); `session-shell` (`CrossSpawnSpawner`/`EnvironmentHost` `.node.replace` `:13-14`, measured 0/2 r14 §3.2); `sse-failure` (own `HttpApi` mock `:15-29`, `provideService` `:64`); `voice` (`Voice.node.replace` `:87`, measured 0/1 r14 §3.3) |
| **Total** | **35** | 4+2+2+2+8+2+15 = 35 ✔ |

### What capability unlocks each group

- **plugin JS runtime (4)** — a JS plugin host: execute plugin
  packages in bun/node against the Rust server's plugin API
  (`ctx.experimental.artifact.transform`, `Browser.Definition` RPC,
  `Plugin.define`/`ctx.rpc.register`), or a hybrid shim that builds
  the real plugin layer in bun (un-voiding `pluginsLoaded`) while
  forwarding HTTP to Rust. A Rust-native RPC-registry seam alone
  unlocks the *ported* rpc trio (§1/§4), not these upstream files.
- **workerd (2)** — workerd emulation: `ServerWorkerd.create` /
  `ServerFetch.build` route layer, Durable Object storage, and the
  in-memory `WebSocketPair` server half. No workerd module exists
  in Rust today (`official_experimental.rs:1934` attr).
- **Iroh (2)** — an Iroh carrier: the native binding
  (`loadBinding`), `Link`/`Join` peer dials (`makeWorker`), and the
  core machine services behind them. (`machine-link` in TestClock
  below is the third carrier consumer.)
- **TestClock (2)** — Effect `TestClock` in the harness *plus* a
  Rust clock-control seam. Building `TestClock` in bun only makes
  TS timers deterministic; Rust timers run real-time, so upstream
  runs stay TS-evidence unless Rust exposes deterministic time
  control (env/wire seam) — or the cases are ported to Rust-native
  tests with paused time. `persistent-pty-handoff` additionally
  needs the daemon pair (§1 daemon-handoff group).
- **direct-unit (8)** — no shim capability unlocks these as Rust
  evidence: there is no HTTP seam to forward to. Unlock = Rust-
  native unit ports, file by file. Two already landed and flipped
  in r15 (`service-status` → `src/service_status.rs` equivalents;
  `options` → `src/options.rs` decode/startup rejection, r15
  commit `4b4e24e`) — their upstream files remain NOT-RUN
  permanently, correctly. The other six need equivalents written
  (note the ported pending rows that mirror them in §1:
  `event-feed`/`sse-failure`/`request-tracing`/`space-store`).
- **SQL seeding (2)** — a SQL seeding channel into the Rust
  database: shim-side `bun:sqlite` writes translated through
  upstream-schema compat views / INSTEAD OF triggers (the pattern
  that flipped `media`, `docs/r11-structural.md` §4.1), extended
  with `PRAGMA`/TEMP-table support for `defect-response` and
  `recordedSql` statement capture for `space-store` (the latter
  also needs its LayerNode graph built in bun).
- **fake services (15)** — a per-service fake-service intercept
  registry in the shim: detect each closed `.node.replace` /
  `provideService` substitution, build the fake in bun, and
  answer or forward (precedents: v6a UsageLimits extraction, v8a
  Generate — `docs/r14-cclass-audit.md` shim delta), **or**
  Rust-native test seams per service (env-gated unavailable
  execution plane, fake `test/video` provider, recording MCP host,
  fake PTY daemon). There is no generic unlock: each of the 15 is
  separate intercept/seam work, and bun-answered intercepts
  (`schema-error`, `session-shell`, `voice` today) are
  operational-only — they do not move the strict tally.

## 4. Ported pending groups — the 24 mapped to unlocks (§1 detail)

| Group (§1) | Count | Capability that unlocks it | Next step / note |
|---|---:|---|---|
| plugin-js-runtime | 4 | JS plugin runtime (upstream files); for the ported trio, a Rust-side plugin RPC registry seam (register `broken/handler`, `broken/schema` + input-schema evaluation) suffices — no JS execution needed | `artifact_plugin_backed_ignored` stays structural until the plugin-backed `s3` provider exists; the rpc trio's first failures are proofed in each body comment at HEAD (`400 rpc.unavailable != 500`, `rpc.unavailable != rpc.method_not_found`) |
| workerd | 2 | workerd emulation (as §3) | — |
| iroh | 1 | Iroh carrier (as §3) | First unreachable assert: carrier reassembles 900 messages (`machine-iroh.test.ts:52-60`, attr) |
| direct-unit / TS-internal | 4 | None — no wire equivalent exists. Disposition is delete/replace with pointer to Rust-native equivalents where they exist, else accept as permanently pending | `event_encode_once_per_publish` counter is `EventFeed`-internal; capacity/ephemeral and Effect-client cases have no HTTP trigger (attrs at HEAD) |
| sql-seeding | 2 | SQL seeding channel (as §3) | `defect_500_unknown_error_shape` needs a full-disk/shadow-table defect the std-only harness cannot force (`defect-response.test.ts:67-80`) |
| fake-services / defect-seams | 4 | Per-case seams: throwing-encoder injection, fake HttpApi stream death, fake `test/video` provider + completed job lifecycle, voice SDP/WS broker | Video/voice-session attrs read "needs-live-provider" but credentials alone unblock neither (see §1) |
| daemon-handoff | 4 | Slow/capped daemon pair + CodeMode prepare hook (`scripts=false/true` reporting) | No-daemon handoff answers `{handoff:null}` immediately; timeout is handler config, not a wire input (attrs at HEAD) |
| live-provider | 1 | `OPENROUTER_API_KEY` set in parent env; run with `--ignored` locally, never in CI | `generate_text_returns_data_text_envelope` body is real (HEAD) |
| wire-feasible-stale | 2 | Nothing structural — rewrite bodies, unignore, run | See below |

### The 2 stale rows (proofed at HEAD, flip candidates)

- **`voice_models_exact_catalog_shape`** (`official_events.rs:2355`):
  attr says "stub returns []" — stale. At HEAD `voice_models` is a
  static catalog handler (`src/routes_misc.rs:65`, entries to
  `:106`: `gpt-live-1`/"GPT-Live 1", `gpt-realtime-2.1`,
  `grok-voice-3.0`, `gemini-3.8-live`, `"default":"gpt-live-1"` —
  every needle the body asserts at `:2355+`). Body is real
  (200 + needles), not `todo!()`. Predicted flip with zero product
  change. Caveat: flipping this *ported* test claims nothing about
  upstream `voice.test.ts` (exact bare-body shape via the fake,
  §3 fake-services; ported body asserts needles + 200 only, and
  Rust wraps in the `located()` envelope).
- **`pty_transport_closes_1012_when_location_reloads`**
  (`official_pty.rs:1890`): attr/body say no reload trigger and
  `Close(None)` only — stale at HEAD. `location_reload`
  (`src/main.rs:224-226`) calls `close_all_pty_sockets(1012)`;
  `PTY_CLOSE_LOCATION_RELOAD = 1012` (`src/pty_ws.rs:419`) with a
  coded `CloseFrame` at `:469`. Body is still a `panic!`
  placeholder — rewrite it as a real WS reload assert (1012 code),
  then verify the remaining upstream legs (shell dies, terminal
  gone, `pty-transport.test.ts:131`) before unignoring; those two
  legs are the only unproofed part.

## 5. Ledger warnings

- Three different counts must never be merged: **24** `#[ignore]`d
  *ported Rust tests* (§1), **35** strict NOT-RUN *upstream C
  files* of 49 (§3; 33 operational at HEAD), and the strict
  C-class verdict tally (Yes 4 / Partial 8 / No 37 at r14,
  `docs/r15-remaining.md` §4 — `session-shell`/`voice` intercepts
  move the first two ledgers' operational counts, not the strict
  verdicts). Flipping a ported test (e.g. the voice catalog
  needles) does not run its upstream C file, and vice versa.
- `fs` appears in both B ledgers: B-runner file with one
  structural test (§2.1) and a C-class Partial file
  (`docs/official-classification.md:107` — the MCP-subprocess
  fixture leg). Keep its rows separate.

## Verification

- Counts: anchored `git grep` at HEAD `4b4e24e` = **24**
  (9/6/5/3/1 by file, 0 elsewhere incl. `src/**`/`at-src/**`);
  expected 24 ✔. §1 bucket column sums per file-group to
  4+2+1+4+2+4+4+1+2 = 24 ✔. Every row carries its HEAD line + fn
  name (next `fn` after the attr, script-derived).
- C counts: 49 C files (`docs/official-classification.md` §Counts,
  cross-checked `ls /tmp/opencode/upstream/packages/server/test/
  *.test.ts` = 69 files); strict run 14 + NOT-RUN 35 = 49 ✔;
  operational run 16 (`scripts/upstream-{a,b,c}.sh` FILES lists at
  HEAD: A 19 incl. `model`, B 13, C 5) + 33 = 49 ✔. §3 groups sum
  4+2+2+2+8+2+15 = 35 ✔, each file's proof pointer re-grepped
  this round over the on-disk upstream test.
- B proofs: `fs` fixture pid-drop re-read on disk
  (`fixture/server.ts:61,77-80`; `fetch.ts:61-66,3235`);
  `integration-policy` harness re-read (`:6,12-39,41-43`);
  Rust-side lines from `git grep HEAD`/`git show HEAD:` only.
- No tests run and no code edited this round (docs only, this
  file only); all "landed" statements are presence-of-code claims.
- Integrator re-checks before closing r16: re-run the anchored
  grep (parallel r16 flips were in flight — expect ≤24; the 2
  wire-feasible-stale rows in §4 are the predicted first flips);
  re-check `fixture/server.ts` return shape for the r16-5 fork;
  re-trial upstream `voice` only if a Rust-served (not
  bun-intercepted) catalog path lands — strict C counts move only
  on Rust-served trials, never on intercept existence.
