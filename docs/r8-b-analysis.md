# R8 B-class log analysis — 2026-12-12 (docs only, no fresh run)

Scope: newest existing `upstream-b` logs only. No new `upstream-b.sh` run (main owns
integration runs). Update of `docs/r7-b-analysis.md`: deltas called out, unchanged
rows carried forward condensed. Per failing file: first failing assertion from the
newest log, categorised, with a concrete next fix.

## Provenance

| Run | Dir | Date (+04) | Pass/Fail | Note |
|---|---|---:|---:|---|
| **Newest (analysed)** | `/tmp/tmp.EgNTI9faHw/logs/` | 21:35 | **19 / 23** | `ls -td /tmp/tmp.*` head; B file list in `logs/`+`results.tsv` |
| R7 analysed | `/tmp/tmp.roRzzQEmDp/logs/` | 21:26 | 13 / 29 | see `docs/r7-b-analysis.md` |
| R5 baseline | `/tmp/tmp.ZPetGpidBZ/logs/` = copy at `/tmp/opencode/r5-b-baseline/logs/` | 21:09–21:10 | 12 / 30 | binary snapshot `dea1f161…` (`/tmp/opencode/r5-b-baseline/binary-before.sha256`) |

- Excluded interleaved `/tmp/tmp.*`: A-class dirs (`77wwVz7vo9` 21:35,
  `rBFjdSR4UU`, … — automation/config/session-… file lists) and non-run dirs
  (`B778V7SHrO`, cargo-output files).
- Newest-run totals: 42 tests, 13 files — **19 pass / 23 fail**, 3/13 files fully
  pass (`pty-transport` 2/0, `cors` 2/0, `model` 1/0), 10/13 files FAIL, 0 ERR rows.
- **Delta vs R7 (13/29): +6 passes.** `flag` +3 (1/4 → 4/1: channel + project
  `opencode.json` + key-order now work), `fs` +1 (0/5 → 1/4: downloads test passes),
  `fetch` +1 (4/10 → 5/9: deleted-file 404 test passes), `space` +1 (0/2 → 1/1:
  two-clients stream test passes). All other per-file counts identical.
- **Delta vs R5 baseline (12/30): +7 passes** (flag +4, fs +1, fetch +1, space +1).
- Within-file progress without a new pass: `request-site` first fail moved
  `:33` (fs/read 404) → `:63`; `fetch` view test `:516` (405) → `:521`;
  `fs` test 1 location error → MCP-count timeout; `space` test 1
  `stream_not_found` → anon-401 assert.
- Caveat: the 21:35 run used `target/debug/opencode-rust` built 21:34:32, while
  analysis-time `src/routes_misc.rs` (21:35:53) and `src/config.rs` (21:37:52)
  were edited *after* the run by parallel work. Line refs below are
  analysis-time `src/`; the `fs` If-Modified-Since item in particular may
  already be fixed in current src — re-run before treating it as still-open.

## Categories

- **Rust gap** — black-box HTTP behaviour wrong/missing; fixable in `src/`; the
  shim faithfully forwards the request that exposes it.
- **Shim structural** — the upstream shim (`packages/server/src/fetch.ts` in
  `/tmp/opencode/upstream`) drops a per-`make` option (`password`, `cors`,
  `app.version`, `Flag.Overrides`) that never reaches Rust. `spawnDedicatedRust`
  (`fetch.ts:108`) receives only `(directory, dbPath, channel)` and sets only
  `OPENCODE_RUST_CHANNEL` (`fetch.ts:127-136`); `makeWithContext` voids `boot`
  (`fetch.ts:198`). Rust-only fixes cannot make the bun test pass as written.
- **test4C-internals** — test is class C (`docs/official-classification.md`):
  the SUT is an injected TS fake/direct call/raw-DB seed or same-process
  observation (`*.node.replace`, `provideService`, `Layer.succeed/effect`,
  `bun:sqlite` INSERT, `/proc/self/fd` of the bun process). Correct fix is a
  Rust-native port (`tests/official_*.rs`) or wontfix for the upstream-b run.

Primary category = cause of the **first** failing assertion. Mixed files list
sub-test categories; sub-test tallies for `fetch`/`fs` are given in the notes.

## Counts (primary cause)

| Category | Files | Failing tests (of 23) |
|---|---:|---|
| Rust gap | **5** — fs, fetch, media, request-site, session-diff | **11** |
| Shim structural | **3** — flag, space, integration-policy | **5** |
| test4C-internals | **2** — generate, usage | **7** |
| **Total failing** | **10** | **23** |

Sub-test tally (primary per test): Rust 11 = fs 3 + fetch 4 + media 2 +
request-site 1 + session-diff 1; Shim 5 = flag 1 + space 1 + integration-policy 1
+ fetch 2; C 7 = fs 1 (HEAD/abort fd count) + generate 1 + usage 2 + fetch 3.

## Per-file table (first failing assertion in newest log)

| File (P/F) | First failing assertion — expected vs received | Category | Concrete next fix |
|---|---|---|---|
| `flag.test.ts` (4/1) | `lets OPENCODE_FLAGS override config` `flag.test.ts:68`: `on.body.data` (`channel:"latest"`, `overrides:"full_codemode"`, project `full_codemode:false`) expected `{full_codemode:true,mcp_apps:false,env_secrets:false}` vs received `full_codemode:false`. Tests 1,2,3,5 now pass (channel, project config, key order all fixed since R7). | **Shim structural** | Test supplies overrides via `provideService(Flag.Overrides, …)` (`flag.test.ts:18-24`), which the shim voids (`fetch.ts:198 void boot`; `spawnDedicatedRust` env `fetch.ts:128-136` never sets flags). Rust already resolves `OPENCODE_FLAGS` (`src/config.rs:591,598`). Shim: read `Flag.Overrides` from the Effect context in `makeWithContext` before voiding `boot`, pass through `spawnDedicatedRust`, set `OPENCODE_FLAGS=<overrides>` on the dedicated spawn. The `-full_codemode` off-case (`:67-69`) is unreached behind this assert. |
| `fs.test.ts` (1/4) | Test 1 `browsing parents…`: `TimeoutError: Operation timed out after '5s'` waiting for the MCP-start count to reach 1 (`fs.test.ts:63-68`, inferred — Effect timeout carries no test frame; the earlier `location.directory` assert at `:45` that failed in R7 now passes, as does `loaded == [{directory:current}]`). | **Rust gap** (C-flavoured probe) | Location reuse for `fs/list` now works; what is missing is MCP process management: on first load of a location, Rust should spawn local servers from that location's merged config (`mcp.servers.*` in ancestor `opencode.json` → `fixture/mcp-starts.cjs`) once per (location, server), handshake, and reuse across subsequent requests — count must stay 1 (`:79`). Rust currently only normalises `mcp.servers` config (`src/config.rs:325,1827`); no MCP subprocess spawn exists. If MCP spawning is out of R8 scope, mark test 1 wontfix-C instead of faking a spawn. Sub-tests: test 2 IMS → 304 vs 200 at `:216` = Rust gap (compare mtimes at 1-second granularity in `src/routes_misc.rs:977-981`; current src parses the truncated `last-modified` string — may already postdate the binary, confirm on rerun, else unit-test the `format_http_date`/`parse_http_date` round-trip `routes_misc.rs:188-224`); test 4 HEAD/abort `:405` openHandles 1 vs 0 = **C-internals** (`/proc/self/fd` of the *bun* process — the Rust child's fds are invisible to it by construction; port to a Rust-native test counting `/proc/<rust-pid>/fd`); test 5 watch `:440` 503 vs 404 = Rust gap (`fs_watch_create` `routes_misc.rs:1060` confines against `s.directory`, ignoring `location[directory]` — resolve via `request_dir` like `fs_read:946`, keep 404 confinement, then the existing 503-disabled branch fires). |
| `generate.test.ts` (1/1) | `uses base configuration…` `generate.test.ts:124`: status 200 vs received **503** (unchanged from R7) | **test4C-internals** | No Rust change for this test: it injects a fake `Generate.Service` (`Generate.node.replace`, `:12-61`); shim voids `boot.overrides`, Rust real handler correctly 503s with no provider/model. Port the config-resolution slice to a Rust-native test behind a seam; keep upstream-b test 1 as wontfix-C. Test 2 already passes. |
| `integration-policy.test.ts` (0/1) | `:71`: `mcp?.id` starts with `mcp_` vs received `undefined` (unchanged from R7; in-process `createRoutes`, Rust never under test) | **Shim structural** (+C harness, unchanged) | Accept wontfix-C for upstream-b and port policy checks (deny `integration.connect/use`, `/api/provider` filtering) to `tests/official_providers.rs`. Shim-side dedicated Rust cannot help this `createRoutes` path. |
| `usage.test.ts` (1/2) | `returns the usage limits…` `usage.test.ts:66`: `body` matches `{data:{budgets:[rule_monthly…],workspace:{id:"wrk_anomaly"…}}}` vs received `{data:null,location:{…/global}}`; test 3 `:85` fake `UnavailableError` → 503 vs received 200 (both unchanged from R7) | **test4C-internals** | Fake `UsageLimits.node.replace(Layer.succeed(…))` (`:26-35`) is voided by shim; Rust unsigned-in → `data:null` is correct real behaviour (passes test 2). Port both slices to Rust-native with a stub seam in `tests/official_providers.rs`; mark upstream-b usage wontfix-C. |
| `space.test.ts` (1/1) | `syncs a space…` `space.test.ts:191`: anonymous `space.write/sync/subscribe/unsubscribe` expected to reject `{_tag:"UnauthorizedError"}` vs received promise that **resolved**. Test 2 (two clients, unsubscribe/reconnect) now passes — the R7 `stream_not_found` registry bug is fixed. | **Shim structural** | `password:"secret"` in `make` (`space.test.ts:52`) is dropped by the shim (`fetch.ts:108,202` never forwards it), so the dedicated Rust runs unauthenticated and anon calls succeed. Shim: translate `options.password` → `OPENCODE_RUST_PASSWORD` env on spawn. Rust already enforces Basic auth from that var (`src/main.rs:1086-1102,1216`), which also covers the following `:192` unauthenticated-subscribe 401 assert. |
| `fetch.test.ts` (5/9) | Test 1 `returns LocationNotFoundError…` `fetch.test.ts:56`: `{endpoint:"/api/integration",status:200}` vs expected `404` (missing-folder location via `x-opencode-directory`). `/api/model` (first endpoint) now passes. | **Rust gap** primary (mixed file: 4 Rust / 2 shim / 3 C sub-tests) | Rust, in order: (1) `integration_list` (`src/routes_misc.rs:5342`) ignores the request location — add `RawQuery`+headers, `request_dir`, `loc_gate` (pattern `list_models` `src/main.rs:207-216`), `located(dir,…)`; endpoints 3–4 (session permission, global form) are unreached behind this assert — `permission_list_for_session` (`routes_misc.rs:1284`) likewise needs header-dir `loc_gate` first, then the session check. (2) `session_interrupt` (`src/main.rs:910-913`) always returns 200 — missing session → 404 `SessionNotFoundError` (test 2 `:123`). (3) `session_view` (`src/main.rs:856-869`) ignores body — `:516` 204 now passes, but no-body POST must be 400 (test 9 `:521`, received 204). (4) `permission_list_for_session` returns 200 `[]` for `ses_missing_pending` — add `State` + `session_exists` → 404 (test 10 `:577`; `session_forms` already has `form_session_missing:5947`, so the form half is likely fine). Shim: `password`→`OPENCODE_RUST_PASSWORD` (test 3 `:214` 401-vs-200; then unmasks `app.version`→`OPENCODE_RUST_VERSION` for `/api/info` `src/main.rs:83-93`, expected `"test-version"`) and `cors:[…]`→dedicated config/env (test 4 `:299` preflight 204-vs-405 — Rust secondary: allowed preflight currently returns 200 with static allow-headers and disallowed falls through to 405 at `src/main.rs:1119-1135`; must answer **204** for every preflight, echo `access-control-request-headers`, omit ACAO for disallowed). C: OAuth tests 6–8 (`occupy(1455/1457)` in-process `node:http` servers, 2s timeouts) — wontfix upstream-b. New pass since R7: `returns 404 when a previously readable file is deleted`. |
| `media.test.ts` (0/2) | Test 1 `:108`: opted-in `message.list` files = `{uri:"media:431ced…",bytes:68,…}` vs received inline `{data:"iVBOR…",mime:…}` (no `uri`/`bytes`); test 2 `:315`: `inbox.list` = `[{id,payload.files[{uri:"media:431c…"}]}]` vs received `[]` (both unchanged from R7) | **Rust gap** (shim contributing; C later) | Rust: implement media-ref serving — when `experimental.media_blob` resolved for the session's project/global config **and** client sends `X-OpenCode-Capabilities: …Experimental-Media-URI`, message/inbox file parts return `{uri:"media:<sha256>",bytes}` with no `data`, tool-file `uri` rewritten likewise; `GET /api/experimental/media/{hash}` referenced-only (current stub always 404s at `src/routes_misc.rs:4768-4785`), missing blob → `[media unavailable: …]` text/plain placeholder. Inbox half: `session_prompt` enqueues only `{"text":…}` (`src/main.rs:666-667`), dropping `files`, and spawns `run_prompt` immediately regardless of `delivery:"queue",resume:false` — retain `files` in the payload and keep queue+`resume:false` items pending until resume. Shim contributing: `config.content` ignored when `config.directory` set (`fetch.ts:199`). |
| `request-site.test.ts` (1/1) | `rejects API navigations…` `request-site.test.ts:63`: `status("/auth/connect/expired",{…navigate("cross-site"),accept:"text/html"})` expected **401** vs received **400**. All asserts `:33-:60` now pass (fs/read location + Sec-Fetch matrix fixed since R7). | **Rust gap** | `pair_connect` (`src/main.rs:69-81`) maps unknown/expired pairing codes to 400 `InvalidRequestError` (already-redeemed to 403). Upstream maps *every* failed `consume` to 401 `UnauthorizedError` "Pairing link expired or already used" (`handlers/server.ts:47-52`; browser+html gets the same 401 as text). Fix: all redeem errors → 401 `UnauthorizedError` with that message (also matches upstream `process.test.ts:232-233` unknown-code 401). Test 2 (in-process `RequestSite` unit calls) passes and is TS-only evidence — leave it. |
| `session-diff.test.ts` (0/1) | `serves turn diffs…` `session-diff.test.ts:90`: `diff(?from=<assistant-id>)` = `{status:400,body:{_tag:"InvalidRequestError",field:"from"}}` vs received `{status:200,body:{data:[]}}` (unchanged from R7) | **Rust gap** | `session_diff` (`src/main.rs:841-846`) takes no query and ignores `from`. Parse `from`, look the message up in that session: found but non-user → 400 `InvalidRequestError{field:"from"}` (`:90`); unknown id → 404 `MessageNotFoundError` (`:94`); unknown session → 404 (existing `exists` check, `:98`). Valid user `from` → existing `diff_turns` filtered from that message. |

Passing files (no action): `pty-transport.test.ts` 2/0, `cors.test.ts` 2/0,
`model.test.ts` 1/0.

## Notes on mixed files

- **flag is now a shim-only residual:** channel translation (`OPENCODE_RUST_CHANNEL`,
  `fetch.ts:135`), per-location `opencode.json`, and the ordered-key fix
  (`FeatureFlagData`, `src/config.rs:499-532`; handler `src/routes_misc.rs:63`)
  all landed between R7 and R8. The sole remaining failure is the
  `Flag.Overrides` provideService the shim still voids — same one-line env
  translation pattern as `password`.
- **fetch sub-tests:** 9 fails = Rust 4 (tests 1 integration loc-gate, 2 interrupt
  404, 9 view body 400, 10 pending-session 404), shim 2 (tests 3–4:
  `password`/`cors`/`app.version`), C 3 (OAuth `occupy()` tests 6–8). Test 5
  (deleted-file 404) flipped to pass; test 9 flipped its *first* failure from
  `:516` to `:521`. Fixes must land in the listed order or later tests stay masked.
- **fs sub-tests:** 4 fails = Rust 3 (test 1 MCP spawn/reuse, test 2 IMS-304,
  test 5 watch location) + C 1 (test 4 `/proc/self/fd` of the bun process).
  Test 3 (downloads/headers) flipped to pass. Test 1's timeout has no test
  frame in the log — the MCP-count locus (`fs.test.ts:63-68`) is inferred from
  the 5069ms duration and the passing `:45` location assert sequence.
- **First-failure masking reduced:** request-site Sec-Fetch matrix and fs
  Range/ETag chains are now exercised (they fail further along, not at the
  door). Remaining masked asserts: fetch test 1 endpoints 3–4, test 3
  `app.version`, test 4 ticket checks behind preflight; media route/placeholder
  asserts behind `:108`; space restart/epoch asserts behind `:191`.

## Suggested fix order for main

1. Shim env translations in `spawnDedicatedRust` (`fetch.ts:108,127-202`):
   `password`→`OPENCODE_RUST_PASSWORD`, `Flag.Overrides`→`OPENCODE_FLAGS`,
   `app.version`→`OPENCODE_RUST_VERSION`, `cors`→config/env. Unblocks flag 1,
   space 1, fetch tests 3–4 (partially) in one patch.
2. Rust one-liners: `integration_list` loc-gate (`routes_misc.rs:5342`),
   `permission_list_for_session` loc-gate+exists (`routes_misc.rs:1284`),
   `session_interrupt` 404 (`main.rs:910`), `session_view` body-required 400
   (`main.rs:856`), `pair_connect` 401 (`main.rs:69`), session-diff `from`
   validation (`main.rs:841`), `fs_watch_create` location (`routes_misc.rs:1054`).
3. Rust CORS preflight: always 204 + echo request-headers (`main.rs:1119-1135`).
4. Confirm-or-fix fs IMS 304 at 1-second granularity on rerun (`routes_misc.rs:977`).
5. Larger Rust features: MCP spawn-on-location-load (fs test 1) or wontfix-C;
   media_blob refs + inbox `files`/queue semantics (media 2 tests).
6. Reclassify C residuals (fs HEAD fd-count, generate, usage, fetch OAuth ×3,
   integration-policy) as wontfix-C for upstream-b and port slices to
   `tests/official_*.rs`; rebuild binary and rerun `upstream-b.sh`.
