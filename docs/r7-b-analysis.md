# R7 B-class log analysis — 2026-12-12 (docs only, no fresh run)

Scope: newest existing `upstream-b` logs only. No new `upstream-b.sh` run (main owns
integration runs). Per failing file: first failing assertion from the newest log,
categorised, with a concrete next fix.

## Provenance

| Run | Dir | Date (+04) | Pass/Fail | Note |
|---|---|---:|---:|---|
| **Newest (analysed)** | `/tmp/tmp.roRzzQEmDp/logs/` | 21:26 | **13 / 29** | `ls -td /tmp/tmp.*` head; B file list in `logs/`+`results.tsv` |
| Previous | `/tmp/tmp.8jyh7l1OiP/logs/` | 21:15 | 13 / 29 | same totals; different flag test passes (see flag row) |
| R5 baseline | `/tmp/tmp.ZPetGpidBZ/logs/` = copy at `/tmp/opencode/r5-b-baseline/logs/` | 21:09–21:10 | 12 / 30 | binary snapshot `dea1f161…` (see `docs/r5-b-baseline.md`) |

- Excluded interleaved `/tmp/tmp.*`: A-class dirs (`rBFjdSR4UU` 21:26, `nJhg863nf9`,
  `JWiRNABN6C`, …; automation/config/session-… file lists) and cargo-output files
  (`IMNQNlDlQA`, `cCIbg6usyW` — ASCII build logs, not run dirs).
- Newest-run totals: 42 tests, 13 files — **13 pass / 29 fail**, 3/13 files fully
  pass (`pty-transport` 2/0, `cors` 2/0, `model` 1/0), 10/13 files FAIL, 0 ERR rows.
- Delta vs R5 baseline: +1 pass (`flag` 0/5 → 1/4); all other per-file counts identical.
- Caveat: the 21:26 run used the unpinned `target/debug/opencode-rust` (rebuilt
  21:31 during this analysis by parallel work). Source line refs below are
  analysis-time `src/` and may postdate the 21:26 binary (noted where relevant:
  `session_view` route, sec-fetch middleware). Re-run before treating those two
  as still-open.

## Categories

- **Rust gap** — black-box HTTP behaviour wrong/missing; fixable in `src/`; the
  shim faithfully forwards the request that exposes it.
- **Shim structural** — the upstream shim (`src/fetch.ts`, `fixture/{routes,server}.ts`
  in `/tmp/opencode/upstream`) drops a per-`make` option (`password`, `cors`,
  `app.version/channel`, `config.content`, `boot.overrides`, `pluginsLoaded`)
  that never reaches Rust, or falls back shared↔dedicated incorrectly. Rust-only
  fixes cannot make the bun test pass as written.
- **test4C-internals** — test is class C (`docs/official-classification.md`):
  the SUT is an injected TS fake/direct call/raw-DB seed (`*.node.replace`,
  `provideService`, `Layer.succeed/effect`, `bun:sqlite` INSERT, subprocess
  counting). Correct fix is a Rust-native port (`tests/official_*.rs`) or
  wontfix for the upstream-b run — not a Rust hack to mimic the fake.

Primary category = cause of the **first** failing assertion. Mixed files list
secondaries; sub-test tallies for `fetch`/`flag` are given in the notes.

## Counts (primary cause)

| Category | Files | Failing tests (of 29) |
|---|---:|---|
| Rust gap | **6** — fs, space, fetch, media, request-site, session-diff | **17** |
| Shim structural | **2** — flag, integration-policy | **6** |
| test4C-internals | **2** — generate, usage | **6** |
| **Total failing** | **10** | **29** |

Sub-test tally (primary per test): Rust 17 = flag 1 + fs 5 + space 2 + fetch 5 +
media 2 + request-site 1 + session-diff 1; Shim 6 = flag 3 + integration-policy 1 +
fetch 2; C 6 = generate 1 + usage 2 + fetch 3.

## Per-file table (first failing assertion in newest log)

| File (P/F) | First failing assertion — expected vs received | Category | Concrete next fix |
|---|---|---|---|
| `flag.test.ts` (1/4) | `reports full_codemode off by default in releases` `flag.test.ts:47`: `data` = `{full_codemode:false,mcp_apps:false,env_secrets:false}` vs received `{…,full_codemode:true,mcp_apps:true}` (dev defaults) | **Shim structural** (1 Rust sub-test) | Rust (trivial, do first): `src/routes_misc.rs:56-61` `list_flags_out` round-trips `feature_flags_response` through `serde_json::to_value` → keys re-sort alphabetically; return `Json(feature_flags_response(..))` typed instead. Fixes test 4 (`:76` key order). Shim: prove why per-make `app.channel:"latest"` didn't take effect (dev test `:37` now passes only because unset→`dev`, `src/config.rs:392-400`); probe with `RUST_SHIM_DEBUG=1` — suspected no-Scope dedicated spawn is stopped/exited and shared fallback serves dev defaults (`fetch.ts` `makeWithContext`: dedicated retained only with `Scope`). Fix: retain dedicated till process exit (mirror `startServer` registry) and translate `Flag.Overrides` provideService → `OPENCODE_RUST_FLAGS`/`OPENCODE_FLAGS` env on spawn. |
| `fs.test.ts` (0/5) | `browsing parents…` `fs.test.ts:45`: `location.directory` = `…/root/current` vs received `…/config` (startup dir) | **Rust gap** | Make `/api/fs/list|read` (and watch, test 5 `:440` 503-vs-404) resolve `location[directory]` per request: load that Location, confine reads/listing to it, echo it in `location`, 404 `FileNotFoundError` for missing, `LocationNotFoundError` for missing dir. Unmasks tests 2–4 (Range/ETag/HEAD currently 404 at `:120/:343/:397`). Secondary C (later sub-assertions): MCP subprocess spawn counting (`fixture/mcp-starts.cjs`, `:53-64`) and `/proc/self/fd` readlink counting (`:392-397`) — port or wontfix after location lands. |
| `generate.test.ts` (1/1) | `uses base configuration…` `generate.test.ts:124`: status 200 vs received **503** | **test4C-internals** | No Rust change for this test: it injects a fake `Generate.Service` (`Generate.node.replace`, `:12-61`) returning config-model as text; shim voids `boot.overrides`, Rust real handler correctly 503s with no provider/model. Port the config-resolution slice ("base/global model wins over project + legacy `location[directory]` ignored") to `tests/official_events.rs` behind a Rust test seam; keep upstream-b test 1 as wontfix-C. Test 2 (unknown model 404 / duplicate 400) already passes. |
| `integration-policy.test.ts` (0/1) | `:71`: `mcp?.id` starts with `mcp_` vs received `undefined` (non-MCP filter `:67` and status 200 passed) | **Shim structural** (+C harness) | Test builds TS `createRoutes` in-process (`:13-43`) — Rust is never under test; only `pluginsLoaded` is shim-stubbed to a no-op (`fixture/routes.ts`), so the MCP plugin that registers `mcp_*` integrations (`mcp.servers.wiki`, `:30`) never loads. Fix options: (a) accept wontfix-C for upstream-b and port policy checks (deny `integration.connect/use`, `/api/provider` filtering) to `tests/official_providers.rs`; (b) shim-side materialise `config.content` + spawn dedicated Rust — only helps `make`/`serveRoutes` paths, **not** this `createRoutes` path. Do (a); optionally direct-curl-verify policy against a dedicated Rust with `opencode.json` written into its dir. |
| `usage.test.ts` (1/2) | `returns the usage limits…` `usage.test.ts:66`: `body` matches `{data:{budgets:[rule_monthly…],workspace:{id:"wrk_anomaly"…}}}` vs received `{data:null,location:{…/global}}` | **test4C-internals** | Fake `UsageLimits.node.replace(Layer.succeed(…{get}))` (`:26-35`) is voided by shim; Rust unsigned-in → `data:null` is correct real behaviour (passes test 2 `:75`). Test 3 (`:85` fake `UnavailableError` → 503 `{message,service:"opencode"}`) likewise unreachable black-box: received 200. Port both slices to Rust-native with a stub seam in `tests/official_providers.rs`; mark upstream-b usage wontfix-C. Optional Rust slice: signed-in-but-Console-unreachable → 503 shape. |
| `space.test.ts` (0/2) | Uncaught `InvalidRequestError: stream_not_found {_tag,field:"stream",kind:"stream_not_found"}` thrown by generated client (`client.ts:3461/475`); earliest unexpected subscribe is `space.test.ts:120` (inferred — stack has no test frame) | **Rust gap** (class B, no injected service) | Probe live-stream path on one instance: `curl -N /api/event` → read `server.connected` stream id → `POST /api/experimental/space/subscribe` same instance. Registration exists (`src/main.rs:922-924` registers bus + store; `routes_misc.rs:6680,6683` checks **both** registries) — find the mismatch: premature `StreamGuard` drop when the shim forwards SSE, divergent registry instances, or seed id ≠ registered id. Fix registration so the emitted id is subscribable while the SSE connection is open (and `stream_not_found` only after close, `:145-153`). Secondary: password `secret` (`:52`) is shim-dropped — translate `options.password` → `OPENCODE_RUST_PASSWORD` on spawn, else anon-401 sub-assertions (`:186-192`) will fail next. |
| `fetch.test.ts` (4/10) | Test 1 `returns LocationNotFoundError…` `fetch.test.ts:56`: `{endpoint:"/api/integration",status:200}` vs expected `404` (missing-folder location via `x-opencode-directory`) | **Rust gap** primary (mixed file: 5 Rust / 2 shim / 3 C sub-tests) | Rust, in order: (1) missing-location 404 `{_tag:"LocationNotFoundError",location:{directory},message}` for `/api/model|integration|session/{id}/permission|session/global/form`, recovering 200 once dir exists (`:56-62`); (2) `POST /api/session/ses_missing/interrupt` → 404 `SessionNotFoundError` (test 2, `:123` received 200; earlier deleted-dir asserts `:104-120` pass); (3) fs-read location (test 5 `:430`, same fix as fs); (4) `/api/debug/location` lazy-load semantics (test 10 `:566`: received `[{directory:config}]`, expected `[]` before any session-scoped request); (5) verify `POST /api/session/{id}/view` → 204 (test 9 `:516` received 405; route present in current `src/main.rs:1259` — likely already fixed post-binary, confirm on rerun). Shim: translate `password`→`OPENCODE_RUST_PASSWORD`, `cors:[…]`→server config, `app.version`→`/api/info.version` (tests 3–4, `:214` 401-vs-200, `:299` preflight 204-vs-405 — also Rust preflight must return **204**, current src returns 200). C: OAuth tests 6–8 (`occupy(1455/1457)` in-process `node:http` servers `:130-168` + `provideService(CallbackBindRetryDelay,0)` `:175`, 2s timeouts) — wontfix upstream-b; port callback-port fallback only if Rust implements chatgpt-browser connect. |
| `media.test.ts` (0/2) | Test 1 `:108`: opted-in `message.list` files = `{uri:"media:431ced…",bytes:68,…}` vs received inline `{data:"iVBOR…",mime:…}` (no `uri`/`bytes`); test 2 `:315`: `inbox.list` = `[{id,payload.files[{uri:"media:431c…"}]}]` vs received `[]` | **Rust gap** (shim contributing; C later) | Rust: implement media-ref serving — when `experimental.media_blob` resolved for the session's project/global config **and** client sends `X-OpenCode-Capabilities: …Experimental-Media-URI`, message/inbox file parts return `{uri:"media:<sha256>",bytes}` with no `data`, tool-file `uri` rewritten likewise; `GET /api/experimental/media/{hash}` referenced-only (200 if referenced, 404 unreferenced/missing, 400 malformed), missing blob → `[media unavailable: …]` text/plain placeholder. Also fix `session.prompt(delivery:"queue",resume:false)` not appearing in `inbox.list` (test 2 `:315` received `[]`). Shim contributing: `config.content` ignored when `config.directory` set (`fetch.ts:199` `directory ?? materialize(content)`) — materialise content into the dedicated dir when no `opencode.json` exists there. Secondary C: raw `bun:sqlite` blob/message seeding (`:220-249`, `:324-330`) — port to Rust-native DB seeding. |
| `request-site.test.ts` (1/1) | `rejects API navigations…` `request-site.test.ts:33`: `status(read,{})` 200 vs received **404** | **Rust gap** | Same root as fs: `startServer(<tmp>/config)` dedicated server serves startup dir, `/api/fs/read/page.html?location[directory]=<tmp>` 404s before any Sec-Fetch logic is exercised. Land per-request location resolution for fs reads, then re-run to expose the actual 403 matrix (`:39-65`); sec-fetch middleware exists in current `src/main.rs:1091-1102` — confirm behaviour in the rerun binary. Test 2 (direct `RequestSite.rejected` unit calls, `:75-92`) passes in-process and is not Rust evidence — leave TS-only. |
| `session-diff.test.ts` (0/1) | `serves turn diffs…` `session-diff.test.ts:90`: `diff(?from=<assistant-id>)` = `{status:400,body:{_tag:"InvalidRequestError",field:"from"}}` vs received `{status:200,body:{data:[]}}` | **Rust gap** | Validate `from` in `GET /api/session/{id}/diff`: must be a **user** message of that session — non-user → 400 `InvalidRequestError{field:"from"}` (`:90`), unknown id → 404 `MessageNotFoundError` (`:94`), unknown session → 404 (`:98`). Preceding asserts (`:86-89` empty diffs) pass; progress vs baseline (21:10 first error was JSON-parse `<` HTML fallback at `:80`). Secondary C: fake `SessionExecution` (`:24-70`) only seeds step events — not load-bearing for these validation asserts; non-empty snapshot diffs would need a Rust-native port. |

Passing files (no action): `pty-transport.test.ts` 2/0, `cors.test.ts` 2/0,
`model.test.ts` 1/0.

## Notes on mixed files

- **flag flip-flop:** 21:10 data `{}` (endpoint unimplemented) → 21:15 receives
  latest-defaults for `dev` (test 1 fails, test 2 passes) → 21:26 receives
  dev-defaults for `latest` (inverse). Both flips are consistent with a
  single fixed channel (shared/unset) serving every per-make case, i.e. the
  channel translation is not effective end-to-end in either binary — hence
  shim-structural primary, with the key-order Rust bug (`:76`) independent.
- **fetch sub-tests:** 10 fails = Rust 5 (tests 1,2,5,9,10), shim 2 (tests 3,4:
  `password`/`cors`/`app.version` options), C 3 (OAuth `occupy()` tests 6–8).
  Fixes must land in that order or later tests stay masked.
- **First-failure masking:** fs tests 2–5, request-site test 1, and media test 1
  sub-assertions after the first failure are currently unreachable; their true
  state (Range/ETag/watch-503, Sec-Fetch 403 matrix, media route/placeholder)
  is unknown until the location/media roots land. Do not pre-fix blindly.
- **Space mechanism is inferred** (generated-client throw, no test frame in
  stack). The curl probe above is the cheapest discriminator before editing
  `src/main.rs`/`routes_misc.rs` space registration.

## Suggested fix order for main

1. Rust one-liners/slices: flag key order (`routes_misc.rs:56-61`), session-diff
   `from` validation, fetch interrupt-missing 404.
2. Rust location resolution (`location[directory]`/`x-opencode-directory`) for
   fs + fetch test 1/5 + request-site — unblocks 7 tests across 3 files.
3. Shim translations: `password`/`cors`/`app.version`/`config.content`→dedicated
   spawn env/files; dedicated-retention when no `Scope` (flag channel).
4. Rust space stream-registry probe/fix; Rust media_blob refs + inbox queue.
5. Reclassify generate/usage/integration-policy/oauth sub-tests as wontfix-C
   for upstream-b and port slices to `tests/official_*.rs`; rerun `upstream-b.sh`.
