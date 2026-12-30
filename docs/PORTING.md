# Porting notes (port-to-rust companion to PARITY-CONTRACT.md)

Source: anomalyco/opencode @ v2.7.0 (TypeScript/Effect). Target: standalone Rust binary (end state A).

## Current implementation status (post-r48 feature + refactor pass)

This section supersedes earlier-round statements below where they conflict.

- **Route modules:** `src/routes_misc.rs` now holds shared helpers plus `router()`; domain handlers live in `src/routes_misc/{filesystem,permissions,config_patch,automation,env_heap,mcp_routes,media,pty_routes,integrations,vcs,forms,artifact,machines,sessions,codemode}.rs`; route tests live in `src/routes_misc/tests.rs`.
- **Credentials/OAuth:** credentials persist in SQLite and are applied to provider auth at request time; integration/key/external/OAuth flows use bounded PKCE attempts (`src/oauth_flow.rs`), local callback listeners, token exchange/caching and stored `oauth` credentials, with cancel/expiry cleanup and `credential.updated`/`credential.switched` bus events.
- **Providers:** OpenCode Go, OpenRouter, generic config providers, AWS Bedrock Converse streaming (SigV4/bearer, auth-mode/region settings, event-stream parser), Google Vertex AI (publisher URLs, ADC/service-account/authorized-user/metadata credential exchange and token cache), and Bedrock Mantle (OpenAI-compatible transport with bearer/SigV4); tool-error markers map to provider error status and no longer leak into OpenAI-compatible messages.
- **MCP:** local stdio and remote Streamable HTTP runtimes support capability negotiation, paginated tools/resources/templates/prompts, bounded `tools/call`/`resources/read`/`prompts/get`, lazy list-change refresh, reconnect/respawn, MCP skills exposed through `/api/skill` and prompt context, MCP Apps resource/tool routes with feature gates, and session prompt-loop tool/resource/prompt exposure with attached client-MCP precedence.
- **Uploads/blob/media:** `src/upload.rs` streams upload bodies to guarded temp files; blob POST (512 MiB cap) streams to temp, hashes incrementally and writes via incremental SQLite blob I/O into the DB-first catalog store; fs write uses same-directory temp + atomic rename; session import has explicit 2 MiB bounded JSON reader + rollback cleanup. Blob delete atomically drops unreferenced bytes in the same transaction; blob list strictly validates `limit` (`1..=1000`, 400 otherwise).
- **Space/machines/worker/workerd:** space state persists transactionally in SQLite tables (with one-time legacy sidecar import); machine records share a unified `MachineStore`; `opencode-rust worker stdio` (`src/machine_worker.rs`) implements bounded worker stdio framing, fs ops, full process lifecycle (`start`/`stdin`/`attach`/`kill`/`release` with piped stdin, output capture and replay, `outputFile` streaming, signal delivery, exit status/signal and hello process listings), and a direct worker↔worker Iroh peer data plane, with home `MachineDriver` process integration covered by unit tests; `OPENCODE_RUST_PROFILE=workerd` uses DO-backed SQLite snapshot storage, alarms/workspace idle suspension, service gates and WebSocketPair machine-link handling.
- **Plugin host:** `src/plugin_rpc.rs` + `src/plugin_host.rs` + `src/plugin_host_prelude.js` execute local JS/TS plugins with local package resolution/shims, bounded Effect emulation, RPC client/events with host-bus publication, plugin tools/hooks/commands, and artifact-transform providers integrated into artifact routes; no network npm installs.
- **Listener options:** port `0` binds an OS-assigned ephemeral port; the actual port is logged, reserved for tunnel routing, and reported by `GET /api/info` (`docs/r48-ephemeral-port.md`).
- **Tests:** unit suite (`cargo test --bin opencode-rust`) 1340 passed / 2 ignored at this pass; ported official tests 405 active pass / 3 ignored; new suites cover upload streaming, jobs, machine worker, admin/RPC events, OAuth helpers, provider transports, MCP content, and workerd profile. Historical round numbers below are retained as history.


## Item correspondence

| TS surface | Rust |
|---|---|
| HttpApi routes (175 paths/216 ops) | axum Router in src/main.rs + src/routes_misc.rs (216/216 registered); domain handlers and tests split across src/routes_misc/*.rs |
| Provider runtimes (openrouter, go, config providers) | src/providers/{openrouter,go,config_provider}.rs, normalized SSE in providers/mod.rs |
| Session execution + inbox/revert engines | src/session.rs `Engine` (tool loop, fork/switch/synthetic; inbox `list_inbox`/`get_inbox`/`cancel_inbox`/`patch_inbox` + enqueue/take-next, revert `stage_revert`/`clear_revert`/`commit_revert`), handlers in src/main.rs, persistence via `Db::set_revert`/`inbox_items` in src/storage.rs — caveat: staging only records the `{messageID}` boundary (no message/file touched until commit); commit truncates inclusively to the boundary message |
| Tools (read/write/edit/bash/grep/glob/list) | src/tools.rs |
| Storage (drizzle-sqlite upstream) | src/storage.rs (own rusqlite schema; interchange pending) |
| Events (109-variant V2Event) | src/events.rs envelope {id,created,type,data} |
| Config/agents/skills discovery | src/config.rs |
| PTY WebSocket transport | src/pty_ws.rs (`PtyHub`/`PtyHandle`, WS handler; `pty_hub` in AppState in src/main.rs) — caveat: `ws_handler` spawns via `spawn_terminal`, a real PTY through util-linux `script(1)` when present on PATH (initial winsize via an `stty cols/rows; exec …` prefix; 80x24 for `ws_handler`) with stdio-pipe fallback when `script` is absent/fails; post-spawn resize is real `TIOCSWINSZ` on master-backed (`portable-pty`) terminals, record-only on script/stdio fallbacks (see src/pty_ws.rs) |
| Persistent PTY + connect tickets | src/pty_ws.rs `PersistentPtyHub` + `TicketStore` (both held in AppState as `pty_persistent`/`pty_tickets` in src/main.rs; `TicketStore::mint`/`consume` wired in the persistent-pty handlers in src/routes_misc.rs) — caveat: those handlers are backed by `PtyHub` live children + static `PERSISTENT_PTYS` metadata (round 23: hub children drain stdout/stderr into a bounded 2 MiB replay ring from spawn, and Info `output` offsets, snapshot/read text and connect replay read the live handle directly — `PERSISTENT_REPLAY_CAPACITY_BYTES` in src/pty_ws.rs, persistent handlers in src/routes_misc.rs); `PersistentPtyHub` is bookkeeping only (spawns nothing, no process-global bridge in its `snapshot`) and is not the route backing store |
| Experimental space sync | src/space.rs `SpaceStore` (MVS; `space_store` in AppState, handlers in src/routes_misc/pty_routes.rs) — transactional SQLite persistence in shared `Db` (`space`/`space_state`/`space_order` tables), one-time legacy `.space.json` import, writes fail without mutating memory |
| Experimental blob/media | `blobs`/`blob_catalog`/`blob_refs` tables + DB-first catalog API (`put_catalog2_with_blob`, `put_catalog2_with_blob_file`, `get_catalog_wire`, `list_catalog_wire_page`, `patch_catalog_full`, `delete_catalog`) in src/storage.rs; handlers (`blob_*`/`media_get`) in src/routes_misc.rs, prompt-path externalize in src/session.rs `Engine::externalize_attachments` — DB-first (no full-byte in-memory static): bytes+catalog written atomically in one transaction, newest-first cursor pagination whose cursor carries its session/mime filter, patch/delete persisted in the DB, restart-durable; streaming upload helpers in src/upload.rs: `POST /api/experimental/blob` streams to a bounded temp file (512 MiB cap `BLOB_MAX_UPLOAD_BYTES`) with incremental SHA-256, then inserts bytes into SQLite via incremental blob I/O without a full-body RAM buffer; fs write streams to a same-directory temp and atomically renames (explicit 2 MiB cap, JSON/raw forms preserved); session import uses an explicit bounded 2 MiB body reader with clear 413 and existing rollback cleanup (`tests/upload_streaming.rs`, `tests/blob_store.rs`, `tests/session_import_cleanup.rs`) |
| MCP runtime | `src/mcp_runtime.rs` supports configured local stdio and remote Streamable HTTP servers (spawn per `(directory, name)`, legacy `initialize`/`notifications/initialized` with modern `2026-07-28` `server/discover` fallback, paginated `tools/list`/`resources/list`/`resources/templates/list`/`prompts/list`, capability-gated bounded `resources/read`/`prompts/get`, `tools/call`, lazy list-change refresh, reconnect/respawn, MCP Events `events/list`/local push-schema `check`/live `events/stream` over stdio and HTTP SSE); session prompt-loop exposure in src/session.rs adds configured MCP tools, resources/prompts/skills, `opencode_list_mcp_events`, and attached client-MCP precedence; handlers in src/routes_misc/mcp_routes.rs wire `/api/mcp`, `/api/mcp/resource`, `/api/skill`, connect/disconnect/add/remove and MCP Apps routes; `/api/location/reload` and shutdown reap servers |
| Server pairing | src/pairing.rs `PairingStore` (in-memory codes/tokens) + `pair_create`/`pair_connect` handlers in src/main.rs (`POST /api/pair`, `GET /auth/connect/{code}`) — part of the registered spec route set |
| One-shot text generation | `generate_text` in src/providers/mod.rs + `generate_text_handler` in src/routes_misc.rs |
| Decisions generator | `parse_decisions_request`/`generate_decisions` in src/providers/mod.rs + `generate_decisions_handler` in src/routes_misc.rs (`POST /api/experimental/generate/decisions`) |
| Config documents listing | `config_documents(directory)` in src/config.rs (served from src/main.rs) |
| Usage-limits mapping | `usage_limits_from_go` / `empty_usage_limits` in src/providers/mod.rs, `fetch_usage` in src/providers/go.rs, `usage_limits` handler in src/routes_misc.rs |

## Verification so far

Round 4 end / round 5 facts (supersede earlier-round numbers below):

- Rust tests: 190 unit + 75 official active PASS — 100% of active tests (`cargo test`, CARGO_BUILD_JOBS=2), with 98 official tests still pending/ignored. "100%" covers active tests only, not the pending remainder or the full upstream suite.
- Real upstream A-class (against real TS servers via shim, fresh DB per file): 42/44 tests pass (19 files, 17/19 files fully pass). The 2 failures are shim-structural, not Rust HTTP parity: `automation.test.ts` test 3 (Rust in-memory state invisible to real TS servers sharing a sqlite file) and `heap-dump.test.ts` test 2 (TS Global layer log-dir creation discarded by the shim). See docs/upstream-shim.md.
- Route coverage: 133/212 HttpApi operations implemented (denominator: 212 ops / 171 paths upstream).
- Release bench (docs/PERF.md, `target/release`, single machine): idle RSS 88.6 MB (88,652 KiB) vs cold TS baseline 133.5 MB (133,508 KiB VmRSS, same machine); `/api/model` 2.7 ms avg (2.72 ms, pre-serialized cached body), `/api/info` 0.15 ms avg. Caveats: idle RSS is dominated by startup catalog parse retention (415 models from models.dev); the loaded TS service (~944-965 MiB, hours of real workload) is not like-for-like and must not be quoted as the baseline — only the cold-idle comparison above is.
- CI: `.github/workflows/official-tests.yml` ("Official test suite") runs the official suites on push/PR/manual dispatch; green runs recorded (workflow updates the README pass-rate section on main). CI green covers the active official tests only — not the 98 pending.
- Earlier live smokes (round 1-2, historical): OpenRouter session create -> prompt (async inbox) -> assistant `smoke-ok` persisted via message list. PASS. Live Go smoke pending OPENCODE_API_KEY env (OAuth credential not reused). Earlier debug-bench figures (13.4 MiB idle, /api/model 0.47 ms) are superseded by the release numbers above and are not comparable (debug `opt-level 0`, smaller catalog then).
- Official upstream suite (75 files in packages/server/test at v2.7.0): ported black-box per-file + bun shim; results in docs/official-classification.md, docs/upstream-shim.md, and docs/UPSTREAM-TESTS.md. Report passes against explicit denominators, not percentages alone. Historical round notes below retain the v2.5.1 checkout facts for their dates.

### Round 6 verification (2026-12-12; supersedes the round 4/5 numbers above)

- Rust tests: 303 unit + 105 official active PASS — 100% of active tests, with 98 official tests still pending/ignored. "100%" covers active tests only, not the pending remainder or the full upstream suite.
- Real upstream against real TS servers (shim): A-class 42/44 pass; the 2 failures are shim-structural, not Rust HTTP parity (`automation.test.ts` test 3 — Rust in-memory state invisible to real TS servers sharing a sqlite file; `heap-dump.test.ts` test 2 — TS Global layer log-dir creation discarded by the shim; see bullet above and docs/upstream-shim.md). B-class: 13/42 baseline — a baseline against that denominator, not a completion claim for the class.
- Route coverage: 189/212 HttpApi operations registered (89.2%, 23 missing; denominator 212 ops / 171 paths upstream; regenerated via `python3 scripts/route-coverage.py` into docs/route-coverage.md, inventory in docs/r6-routes-notes.md). Caveat: the script counts normalized path+method registrations in src/main.rs + src/routes_misc.rs only — registration is not full behavioral parity, and the round-6 snapshot was taken on the uncommitted working tree, so re-run at integration.
- Lazy catalog startup: implemented in code — background `tokio::spawn` catalog refresh (10 s timeout) so bind/serve is not blocked, fallback+config catalog served first, `RwLock` registry/`models_json` swapped in on refresh (src/main.rs, src/providers/mod.rs, src/catalog.rs; audit in docs/STARTUP.md §9). Caveat: **not yet re-benched on a rebuilt release binary.** The round-6 PERF probe ran the pre-round6 release binary (sha `6500c773…`, refresh awaited before bind): spawn→first `/api/info` 200 was 552–570 ms and no fallback-catalog phase was observable, so the bind-first improvement and fallback-phase `/api/model` latency remain unmeasured (docs/PERF.md round-6 probe, docs/STARTUP.md §8.1/§9.3 — retry/periodic refresh and the `try_refresh` split are still pending there).
- Release RSS/latency (latest published release figures, docs/PERF.md; `target/release`, single machine): idle RSS 88,652 KiB (round-4 release; round-6 probe of the same-level binary: 86,592–90,880 KiB across 3 spawns) vs cold TS baseline 133,508 KiB VmRSS (same machine); `/api/model` 2.72 ms avg (round-4 release, pre-serialized cached body, 415 models; probe samples 2.9–3.0 ms), `/api/info` 0.15 ms avg, startup 591 ms (round-4) / 552–570 ms (probe). Caveats: idle RSS is dominated by startup catalog parse retention (415 models from models.dev); the loaded TS service (~944–965 MiB, hours of real workload) is not like-for-like and must not be quoted as the baseline — only the cold-idle comparison above is; probe ran on a non-quiet machine (parallel agents) and describes the pre-round6 binary sha, not a build of the current tree — re-run the release bench after rebuild before quoting lazy-startup numbers.

### Round 8 verification (2026-12-12; supersedes the round 6 numbers above)

- Rust tests: 430 unit + 137 official active PASS — 100% of active tests, with 97 official tests still pending/ignored. "100%" covers active tests only, not the pending remainder or the full upstream suite.
- Route coverage: 212/212 HttpApi operations registered (100% of the 212 ops / 171 paths upstream; whole-route gaps closed, including the 23 missing at round 6). Caveat: registration is not full behavioral parity — see Follow-ups for the remaining B-class residuals and C-class internals.
- Real upstream against real TS servers (shim): A-class 42/44 pass (the 2 failures remain shim-structural, not Rust HTTP parity — `automation.test.ts` test 3 and `heap-dump.test.ts` test 2; see the round 4/5 bullet above and docs/upstream-shim.md). B-class: 20/42 pass (up from the 13/42 round-6 baseline) — 22 B-class tests remain as residuals.
- Startup (bind-first lazy catalog): ~39 ms spawn→first response, warm debug build. Caveat: warm debug figure on a single machine; not a cold-start or release figure.
- Release RSS (latest release figures, docs/PERF.md; single machine): idle RSS 88.6 MiB vs cold TS baseline 133.5 MiB. Caveats as in the round-6 bullet above: idle RSS is dominated by startup catalog parse retention (415 models from models.dev); the loaded TS service (~944–965 MiB, hours of real workload) is not like-for-like and must not be quoted as the baseline — only the cold-idle comparison is.

### Round 9 verification (2026-12-12; supersedes the round 8 numbers above)

- Rust tests: 493 unit + 148 official active PASS — 100% of active tests, with 97 official tests still pending/ignored. (493 = `#[test]`/`#[tokio::test]` count in `src/` at round-9 HEAD `ac26806`, with no `#[ignore]` in `src/`; 148 active / 97 pending from the README pass-rate table generated by `scripts/official-pass-rate.sh`.) "100%" covers active tests only, not the pending remainder or the full upstream suite.
- Route coverage: 212/212 HttpApi operations registered (docs/route-coverage.md summary: Registered 212 (100.0%), Missing 0; 212 ops / 171 paths upstream). Caveat: registration is not full behavioral parity — see Follow-ups for the remaining B-class residuals and C-class internals.
- Real upstream against real TS servers (shim; final round-9 `scripts/upstream-a.sh` + `scripts/upstream-b.sh` runs): A-class 42/44 pass (the 2 failures remain shim-structural, not Rust HTTP parity — `automation.test.ts` "starts one child for a due automation when two servers share a database" and `heap-dump.test.ts` "reports a failed write without blocking later snapshots"; see the round 4/5 bullet above and docs/upstream-shim.md). B-class: 23/42 pass / 19 fail / 0 harness errors (`results.json` summary `{"pass":23,"fail":19,"errors":0,"files":13}` in the final run dir `/tmp/tmp.flBgw1LWCd`; up from 20/42 at round 8 — the flips vs the pre-final 20/42 B run are flag +1 and fetch +2). B files fully passing: `flag` 5/5, `pty-transport` 2/2, `cors` 2/2, `model` 1/1.
- Shim env (docs/upstream-shim.md, "Round 9 shim v5"): `Flag.Overrides` is now read from the Effect context and forwarded as `OPENCODE_FLAGS` on dedicated spawns, so `flag.test.ts` passes real 5/5 (was 4/1 — the sole round-8 failure, "lets OPENCODE_FLAGS override config", now passes both `full_codemode` and `-full_codemode` subcases). Password forwarding (`options.password` → `OPENCODE_RUST_PASSWORD`) plus an authenticated readiness probe (bare 401 counts as ready) un-breaks the password spawns: the fetch Basic-auth test is no longer in the final B run's fail list. `options.cors` is materialized into the dedicated config on the content-materialize branch; the round-9 commit also records shim `app.version` → env translation. Remaining shim-structural items are in Follow-ups.
- Media/blob DB: `src/storage.rs` now carries `blobs` (content-addressed bytes) + `blob_catalog` + `blob_refs` tables and the `Db::put_blob`/`put_catalog`/`get_blob`/… API. `blob_create` writes bytes to the DB under their SHA-256 (skipping the write when the hash is already present, upstream `save()` do-nothing-on-conflict semantics) and mirrors a catalog row via `Db::put_catalog` (at round 9 the catalog handlers' wire source was still in-memory; since superseded — handlers are now DB-first via `get_catalog_wire`/`list_catalog_wire_page`/`patch_catalog_full`/`delete_catalog` in src/storage.rs, with atomic bytes+catalog writes, newest-first filter-carrying cursor pagination, and restart durability; see the Item correspondence blob row and `tests/blob_store.rs`). `media_get` serves stored bytes from `Db::get_blob` (referenced-only gating now goes through `Db::blob_referenced` for the opted-in media-ref paths; see `media_transform_message` in src/routes_misc.rs). The prompt path externalizes inline attachments via `Engine::externalize_attachments` (src/session.rs): bytes stored with `Db::put_blob`, `media:<sha256>` ref parts returned and stored on the message. Caveat (round-9 result, superseded by the re-verified B 42/42 in Verified numbers below): real `media.test.ts` passed 0/2 at round 9 — first failure `:108` (opted-in `message.list` receives inline `{data,mime}` vs expected `{uri:"media:…",bytes}`), then `:315` (inbox files).
- Real PTY via `script(1)`: `spawn_terminal` in src/pty_ws.rs prefers util-linux `script -qec <inner> /dev/null`, which allocates a real pty slave for the command (`isatty() == true`, line discipline; ONLCR applies), with the initial winsize set inside the pty by an `stty cols <cols> rows <rows>; exec …` prefix before exec (`script_command`); when `script` is absent from PATH or its spawn fails it falls back to stdio pipes and reports `is_real_pty == false`. It is wired into `ws_handler` for the ordinary PTY WebSocket (spawn size 80x24); src/pty_ws.rs unit tests cover the echo/ONLCR (`hello\r\n`), winsize (`stty size` → `37 123` for 123x37), and empty-cmd default-shell cases, and tests/official_pty.rs adds a real WebSocket client asserting the 101 upgrade + echo round-trip (official_pty: 26 active, was 24 at round 8). Caveats: post-spawn resize is real on master-backed terminals (`portable-pty`, r30) and record-only on script/stdio fallbacks; persistent-PTY snapshot/read come from the live `PtyHub` replay ring (r23).

## Intended divergences / quirks kept

- Own SQLite file (OPENCODE_RUST_DB) instead of upstream DB path.
- Prompt returns inbox item immediately (V2 semantics); execution async.
- Tool-result messages kept internal (role:tool) — V2 Message.Info union has no tool-result variant.
- Numbers: tokens/counters i64, money f64 (TS number trap recorded in parity contract).

## Follow-ups

- Plugin JS runtime: embedded QuickJS RPC slice plus `src/plugin_host.rs` additions (bounded TypeScript stripping, local package resolution/shims, scoped Effect emulation, RPC client/events with host bus publication, plugin tools/hooks/commands and artifact-transform providers); local packages only, no network installs. workerd profile substrate landed in `src/workerd.rs` (DO KV/SQLite snapshot, alarms/idle suspension, replacement graph, WebSocketPair machine links, profile service gates), not a JS isolate runtime. Space sync persisted transactionally in SQLite `Db`; machine records share unified `MachineStore`; in-repo `opencode-rust worker stdio` implements stdio framing, process lifecycle, and worker↔worker peer data plane; PTY WS transport in src/pty_ws.rs remains as previously documented (real PTY resize on master/script paths, stdio fallback record-only).
- B-class residuals (round-10 list; 19/42 B-class tests still fail against real TS servers in the final round-9 B run — 23/42 pass, up from 20/42 at round 8 and 13/42 at round 6; behavioral-parity gaps behind routes that are now all registered (212/212), so registration alone does not close these). Per file, first failing assert in the final-run logs (categories carried from docs/r8-b-analysis.md where the locus is unchanged):
  - `fetch.test.ts` (7/14 fail): missing-folder loop now fails at `/api/session/global/form` 200 vs expected 404 (`:56`; earlier endpoints in that loop now pass); custom-CORS test at `:301` (preflight status/allow-headers parity — Rust now receives the dedicated config, so this is Rust-side); OpenAI OAuth occupy-port tests ×3 at `:453`/`:466`/`:479` (class C, wontfix upstream-b); session-view test at `:516`; pending-session routing test at `:588`. Flipped to pass in round 9: session-interrupt 404 test and the Basic-auth (`password`) test.
  - `fs.test.ts` (3/5 fail): test 1 MCP-reuse 5 s timeout (no assert frame; the local stdio MCP runtime has since landed in `src/mcp_runtime.rs` — spawn-on-location-load, paginated `tools/list`, `tools/call`, reconnect — so the round-9/10 timeout cause was not re-diagnosed here and is not claimed closed by this docs pass); test 2 Range/conditional at `:216` (If-Modified-Since → 304 vs 200); test 4 HEAD/abort fd-count at `:405` (class C — fds of the bun process). Watch and downloads tests now pass.
  - `media.test.ts` (0/2 fail): `:108` opted-in refs (inline `{data,mime}` received vs `{uri:"media:…",bytes}` expected) and `:315` inbox files — Rust gap (shim `config.content`-when-`config.directory` contributing, per docs/r8-b-analysis.md), despite the round-9 DB byte store + prompt externalize.
  - `usage.test.ts` (2/3 fail): `:66` console-limits match and the unavailable-report test — class C (fake `UsageLimits` service voided by the shim), unchanged.
  - `generate.test.ts` (1/2 fail): `:124` fake `Generate.Service` → 503 vs 200 — class C, unchanged.
  - `integration-policy.test.ts` (0/1 fail): `:71` in-process `createRoutes` (Rust never under test) — shim + class-C harness, unchanged; accept wontfix-C upstream-b.
  - `space.test.ts` (1/2 fail): locus moved — the anonymous-401 assert at `:191` now passes (password forwarding landed); now `:225` duplicate-space error shape (plain `Error: duplicate space in spaces` received vs `InvalidRequestError{field:"spaces"}` expected).
  - `request-site.test.ts` (1/2 fail): `:63` expired pairing code 400 vs expected 401 — Rust gap, unchanged (fix per docs/r8-b-analysis.md: every failed `consume` → 401 `UnauthorizedError`).
  - `session-diff.test.ts` (0/1 fail): locus moved — a valid user `?from=` at `:89` now returns 400 `InvalidRequestError` "diff `from` message not found" vs expected 200 `{data:[]}`; the round-8 non-user-`from` validation at `:90` is masked behind it — Rust gap (`from` lookup must find the user message).
  - Closed in round 9: `flag.test.ts` 5/5 (shim `Flag.Overrides` → `OPENCODE_FLAGS` env).
- C-internals: upstream C-class/internal tests (non-black-box, not exercised via the HTTP shim) remain pending porting; the current "100%" figure covers active tests only, with 3 ported official tests still pending/ignored (2 `official_events` + 1 `official_experimental` — see Verified numbers below).
- Go live smoke: blocked on `OPENCODE_API_KEY` env (live Go provider smoke pending a key; OAuth credential not reused — see the round 4/5 bullet above).
- Re-run the release bench on a rebuilt release binary to confirm startup after the catalog streaming-parse change (round-19 bench, 2026-12-13, measured ~57 ms spawn→first `/api/info` and pre-fix ~108.4 MiB post-refresh steady; current post-Arc-interning steady is 21,940 KiB release over 415 models (streaming-parse step was 32.7 MiB release / 44.4 MiB debug, superseded — `docs/PERF.md` Round 19-6 + Round 19 catalog memory fix + Round 20 Arc interning); fallback-phase latency still unmeasured); periodic catalog refresh has since landed as `catalog::refresh_loop` (`src/catalog.rs:1637`, spawned from `src/main.rs:3060`; `try_refresh` split still absent — length guard substitutes, `docs/STARTUP.md` §10.4/§11).
- spawn_blocking for sync tools/DB (async-rust), lock unwrap hardening (REVIEW.md).

## Round 19 status (2026-12-13)

Snapshot at round 19 (landing window rounds 10–18 plus the r19 auth fixes).
The A/B/C matrix was re-run on 2026-12-13 after the harness was rebuilt from
upstream `v2.5.1` (`d98c6c1`) + `bun install`; it supersedes the `fce2b00`
numbers. No Rust/upstream suite was run for this docs pass.

### Architecture

One standalone Rust binary, edition 2024, MSRV 1.91, `#[tokio::main]` runtime
with axum 0.8 (`src/main.rs:2889`, `Cargo.toml`). The axum `Router` is built in
`src/main.rs` and `src/routes_misc.rs`; route handlers share an `AppState`
(`src/main.rs:56`): model `Registry`, session `Engine`, event `Bus`,
served directory, pre-serialized `/api/model` body, PTY hubs, `SpaceStore`,
optional password, pairing store and service status. Config, locations,
events, MCP, worktree/vcs, pairing and service-status sit around that core;
the only JS execution in the process is the E-min plugin-RPC slice
(per-location QuickJS threads, `src/plugin_rpc.rs`, Promise-flavour
`ctx.rpc.register` landed r47, extended with in-process `ctx.rpc.client`
calls and `registration.events.emit` queue/drain via `drain_events` —
host event-bus publication for drained events is not wired, and there
is no full plugin host).

| Layer | Main implementation | Round-19 state |
|---|---|---|
| HTTP surface | `src/main.rs` + `src/routes_misc.rs` | 216/216 spec operations registered (175 paths); 189 `.route(...)` registrations / 248 method bindings (see `docs/route-coverage.md`) |
| Config / agents / skills | `src/config.rs`, `src/catalog.rs` | Per-directory config merge, provider/model catalog, agent/skill discovery; catalog refresh is the background `catalog::refresh_loop` (`src/catalog.rs:1637`) spawned before bind (`src/main.rs:3060`, bind at `:3132`) |
| Events | `src/events.rs`, `EventBus` | SSE envelope `{id,created,type,data}` for the 109-variant V2Event union; broadcast bus feeds event and space streams |
| Providers | `src/providers/{mod,go,openrouter,config_provider}.rs` | Shared `Provider` trait + normalized `StreamEvent`; Go, OpenRouter and generic config providers (package-dispatched: OpenAI-compatible chat, Anthropic Messages, Google GenerateContent, Azure chat completions, AWS Bedrock Converse streaming with SigV4/bearer auth and the AWS binary event-stream parser; `google-vertex` and Bedrock Mantle unclaimed) |
| Storage | `src/storage.rs` | Own SQLite schema via rusqlite 0.44 (bundled), WAL, `user_version=1`; sessions/messages/inbox/events/blobs/catalog/refs/automations/pty state; blob store is DB-first (`put_catalog2_with_blob` atomic bytes+catalog transaction, `list_catalog_wire_page` newest-first cursor pagination, DB-persisted `patch_catalog_full`/`delete_catalog`, restart-durable) |
| Session engine | `src/session.rs` `Engine` | Async prompt/tool loop, inbox, revert, fork/switch, diffs; DB persistence through `Db` |
| Tools | `src/tools.rs` | Built-ins: `read`, `write`, `edit`, `bash`, `grep`, `glob`, `list`, `websearch`, `question`, `skill`, `patch`, `subagent`, `todowrite`, `handoff`, `execute`; `webfetch` moved into Code Mode `fetch` in v2.7.0; snapshots/diffs for write/edit |
| PTY | `src/pty_ws.rs`, PTY routes in `src/routes_misc.rs` | `PtyHub`/`PtyHandle`, `PersistentPtyHub`, `TicketStore`; ordinary WS spawns a real PTY via util-linux `script(1)` when available; hub/persistent children drain output into a 2 MiB replay ring from spawn (r23) |
| Space | `src/space.rs` `SpaceStore` | Spec `Space.*` sync/store, bus-backed subscribe, `<db>.space.json` sidecar persistence by default (`with_db_path`), failures logged |
| Machine | `src/machine.rs` `MachineStore`, `src/machine_workspace.rs`, `src/tunnel_ws.rs`, `src/machine_iroh.rs` | Invite/ticket store, local machine routes, workspace registry, Noise XX Link over WS (Frames echo, r32) and over Iroh QUIC (endpoint/dial/relays/serve, r42–r44); home-side peer dispatch (`src/machine_driver.rs`) landed r42–r46; in-repo `opencode-rust worker stdio` now implements process lifecycle (start/stdin/attach/kill/release/outputFile) and the worker↔worker peer data plane; cross-run against external `opencode-worker` binary remains unverified |
| Artifact | Artifact routes + local store in `src/routes_misc.rs` | `experimental.artifacts` gate, local on-disk provider under `<directory>/.opencode/artifacts/<id>/` |
| Automation | `src/routes_misc/automation.rs`; scheduler in `src/main.rs` | Experimental CRUD/pause/resume/runNow; persisted in SQLite; background scheduler (`spawn_automation_scheduler`, 150 ms) fires due `at`/`every`/`cron` runs with per-id claims (`automation_claim`), serialized runs, and disabled-directory skip, with lazy ticks on list/get/resume. Session tools expose `automation_create/list/pause/resume/delete` and `opencode_list_mcp_events`; event watches validate trigger args, require `opencode_watch_mcp_event`, follow push streams with cursor/seen checkpoints, run prompt/code actions with untrusted event formatting and 32 KiB skip, admit code `send` handoffs before state/done/cursor commit, replay from saved cursor on resume, and pause/expire/disable on revocation/terminal/expiry/config; stateless HTTP event-trigger create still returns the local-session tool-call error |
| MCP runtime | `src/mcp_runtime.rs`; handlers in `src/routes_misc/mcp_routes.rs`; prompt-loop exposure in `src/session.rs` | Configured local stdio and remote Streamable HTTP servers: spawn/handshake (`initialize` with `2026-07-28` `server/discover` fallback), paginated tools/resources/templates/prompts caches with bounded framing/stderr/timeouts, `tools/call` routing, lazy `list_changed` refresh, reconnect/respawn, capability-gated resources/prompts/skills/Apps, MCP Events (`events/list`, local push-schema `check`, `events/stream` over stdio and HTTP SSE with cursor/replay/heartbeat/termination and cancellation); `/api/mcp` lifecycle routes wired; attached client-MCP tools take precedence; `/api/location/reload` and main shutdown reap servers; residual limit: no `subscriptions/listen` auto-relist |

Registration is not behavioral completeness: 216/216 means every spec
operation resolves to a handler, not that every response branch matches
upstream. Some handlers are intentionally shape-only or backed by process-local
stores (see Limitations).

### Provider stack

- `src/providers/mod.rs` is the shared layer: `Provider` trait, `Registry`,
  `StreamEvent` normalization, shared OpenAI SSE reader, model/usage mapping,
  `generate_text` and decisions generation, usage-limit mapping.
- `src/providers/go.rs` speaks OpenCode Go. The default is OpenAI-compatible
  `chat/completions` under `https://opencode.ai/inference/go/openai/v1`; model
  hints dispatch chat to the Anthropic Messages path
  (`/anthropic/v1/messages`, `anthropic-version: 2023-06-01`, Go key still as
  `Authorization: Bearer`, never `x-api-key`), OpenAI Responses, or the
  OpenAI-compatible path. Separate methods cover transcription, speech,
  embeddings, usage and the hosted GPT-Live voice session.
- `src/providers/openrouter.rs` speaks OpenRouter chat completions and the
  OpenRouter model/usage surfaces; trace headers are propagated like the
  config-provider path.
- `src/providers/config_provider.rs` adds generic config-defined providers:
  native `providers.<id>` and legacy `provider.<id>` entries,
  `settings`/`options` merge, `{env:...}`/`${...}` templates,
  provider/model headers, trace-pair propagation, and both SSE and buffered
  non-stream replies. Transport is dispatched by package
  (`Transport::from_package`): `openai-compatible` (or no package with a
  usable `baseURL`) posts `{baseURL}/chat/completions`; an `anthropic`
  package posts native Messages (`{baseURL}/v1/messages`, `x-api-key`); a
  non-Vertex `google` package posts GenerateContent
  (`:streamGenerateContent?alt=sse`, `x-goog-api-key`); an `azure` package
  posts Azure chat completions under `/v1` (`api-key` + `api-version`).
  AWS Bedrock (`amazon-bedrock`/Bedrock packages) uses Converse streaming
  (`/model/{model}/converse-stream`) with SigV4 or bearer auth and the AWS
  binary event-stream parser; Bedrock Mantle and `google-vertex` are not
  claimed.
- Live evidence: OpenRouter free smoke and Go smoke both persisted an assistant
  `smoke-ok` reply through a real session prompt (see Verification). Both are
  manual, env-key-gated checks, not CI.

### Storage and session engine

- `Db::open` creates the port's own SQLite file (`OPENCODE_RUST_DB`), not the
  upstream drizzle database. The schema covers `sessions`, `messages`,
  `inbox_items`, `events`, `blobs`, `blob_catalog`, `blob_refs`, `automations`
  and `pty_state`, with compatibility views/triggers for the upstream `blob`
  and `session_message` shapes. `Db::in_memory()` is the test path. Drizzle
  file-level interchange is still pending.
- Blob store is DB-first: `blob_create` persists bytes and the catalog row
  atomically via `Db::put_catalog2_with_blob` (one transaction; the shared
  `blobs` row is do-nothing-on-conflict by hash), and get/list/content/patch/
  delete all read or write through the DB (`get_catalog_wire`,
  `list_catalog_wire_page`, `patch_catalog_full`, `delete_catalog`) — no
  full-byte in-memory static remains on that path, so blobs survive restart.
  Listing is newest-first (`created DESC, id ASC`) with cursor pagination
  whose opaque anchor carries its session/mime filter and overrides query
  filters (`blob_cursor_encode`/`blob_cursor_decode` in `src/routes_misc.rs`).
  `POST /api/experimental/blob` enforces a 512 MiB streaming cap
  (`BLOB_MAX_UPLOAD_BYTES`; `tests/blob_store.rs` uploads >2 MiB and
  `tests/upload_streaming.rs` covers chunked uploads, incremental SHA-256
  and temp cleanup): the body streams to a guarded temp file while hashing
  and is then written to SQLite via incremental blob I/O in the same
  transaction as the catalog row (`put_catalog2_with_blob_file`), with no
  full-body memory buffer. Session import reads a bounded 2 MiB body
  (`src/upload.rs`) with clear JSON 413 responses; fs write streams to a
  guarded same-directory temp file and atomically renames it over the
  target (explicit 2 MiB cap, JSON/raw forms preserved, temp cleanup on
  errors).
- `Engine` keeps process-local session state (`sessions`, `running`,
  `cancelled`, in-memory `inbox`) and persists messages/sessions through
  `Db`. `run_prompt` drives the provider stream and tool loop, emits events,
  and supports fork and agent/model/location switches. Prompt returns an inbox
  item immediately; execution is asynchronous.
- Inbox items are in-memory only for now (the SQLite `inbox_items` table
  exists but is not the live source), and revert staging records the
  `{messageID}` boundary; commit truncates inclusively to that boundary. No
  message or file is changed at stage time. Diffs are reconstructed from
  recorded `write`/`edit` tool inputs, not stored snapshots.
- Sync tool execution and rusqlite calls still run inline in async
  `run_prompt`; `spawn_blocking` remains a follow-up.

### Subsystems

- **PTY.** The ordinary `/api/pty` control plane is a hub-backed stub (create
  registers a pipe child; the visible shape can report `pid: 0`). A WebSocket
  connect consumes a ticket and calls `ws_handler`, which prefers a
  master-backed `portable-pty` spawn, then a real PTY through util-linux
  `script -qec` (initial winsize via an `stty cols/rows; exec …` prefix),
  and falls back to stdio pipes with `is_real_pty == false`. Post-spawn
  resize (`set_size`) is a real `TIOCSWINSZ` (+ `SIGWINCH`) on the
  master-backed path and, on Linux, on the `script` fallback (r42 slave
  discovery + `stty`); it stays record-only on the stdio fallback and
  off-Linux/no-`stty` fallbacks. Since round 23, `PtyHub` children
  drain stdout/stderr from spawn into a bounded 2 MiB replay ring
  (`PERSISTENT_REPLAY_CAPACITY_BYTES`), independent of any attach; the
  persistent routes read that live handle directly — Info `output`
  head/tail offsets, snapshot/read text, and connect replay via
  `ws_handler_attached` (replays retained bytes from a cursor, then streams
  live output to the same hub child, which survives disconnect).
  `PersistentPtyHub` itself spawns nothing (replay-ring bookkeeping only,
  no process-global bridge in its `snapshot`). Tickets are minted/consumed;
  location reload closes sockets with code 1012.
- **Space.** `SpaceStore` implements the spec write/sync/subscribe/unsubscribe
  shapes, snapshots/deltas, epochs, revisions and tombstones, with closed
  stream pruning and a bus. `src/main.rs` wires
  `SpaceStore::with_db_path(&db_path)` into `AppState`, so a
  `<db>.space.json` sidecar derived from the resolved DB path persists epoch/heads/deleted
  keys across restarts by default; persistence is best-effort atomic
  tmp+rename with failures logged. There is no upstream DB
  `LayerNode`/recorded-SQL transaction layer and no offline store; the
  direct-unit `space-store` LayerNode cases remain pending (paged-sync wire
  leg active).
- **Machine.** `MachineStore` is a process-local invite/file-ticket store
  (`ocjoin_` payloads, URL-only reach); the HTTP machine routes use a separate
  static `MACHINES` subset (`src/routes_misc.rs`, `static MACHINES`), so
  there are still two stores. Machine workspaces are registered from
  config; tunnel/link WebSockets speak Noise XX + Frames/Link (r32) with
  persisted home identity (r32-7). Split: Noise/Link over the WebSocket
  carrier has landed (above), and the Iroh transport has landed since
  r42 — `iroh = "=1.7.0"` (`Cargo.toml`), endpoint lifecycle + relays +
  by-id dial in `src/machine_iroh.rs`, QUIC serve via
  `tunnel_ws::spawn_machine_iroh_serve` (spawned in `src/main.rs` when
  machines are enabled). Home-side peer dispatch/spawn/files and the
  `machine.*` tools over the peer driver landed r42–r46
  (`src/machine_driver.rs` `peer_copy`/`peer_forward`/…). Historical
  P4 note superseded: `src/machine_worker.rs` now implements the process
  lifecycle and worker↔worker data plane; cross-run against the separate
  external `opencode-worker` binary is not claimed yet. Upstream `machine-iroh.test.ts` and
  `machine-link.test.ts` remain NOT-RUN in `scripts/official-full.sh`
  ROWS (TS-fixture/TestClock harness forms; see
  `docs/r47-waivers-final.md` §3) — the r41 `machine-link` probe
  (`docs/r41-machine-link.md`) is bun-shim-only evidence, not a runner
  exit.
- **Artifact.** Artifacts are gated by `experimental.artifacts`, persisted per
  directory as `meta.json` + `files/<relpath>` snapshots, with a process-local
  id→directory index and the spec error shapes. The `local` provider is the
  only provider; there is no artifact-transform/S3 plugin host (the r47
  QuickJS slice covers `ctx.rpc.register` plus in-process `ctx.rpc.client`/queued `events.emit`, not artifact transform).
- **Automation.** Create/list/get/pause/resume/runNow/remove are implemented
  with upstream-shaped validation and errors; records persist in the
  `automations` table and load at startup. A background scheduler spawned at
  startup (`spawn_automation_scheduler`, 150 ms interval) fires due
  `at`/`every`/`cron` automations; each due id is claimed per-id
  (`automation_claim`) before execution, runs sharing a global tick lock are
  serialized, and automations in directories where automations are disabled
  are skipped. List/get/resume also tick synchronously so API reads are
  never stale. Event-trigger watches are created from local session tools
  (`automation_create` with invocation identity) after permission, push
  capability, and input-schema checks, then followed by per-automation
  background tasks (`events/stream`) with `_eventPosition` cursor/seen
  checkpoints hidden from `automation_info`; prompt/code actions receive the
  untrusted event input, oversized prompts skip with cursor advance, code
  `send` handoffs admit before state/done/cursor commit, and pause/resume/
  delete/terminal/expiry/config-disable stop or restart watches as upstream.
  Stateless HTTP event-trigger creation still rejects with
  `"Create an event automation from a tool call in a local session"`.
- **MCP.** Configured `type: "local"` stdio servers run through
  `src/mcp_runtime.rs`: one process per `(directory, name)`, line-delimited
  JSON-RPC `initialize` handshake/response, `notifications/initialized`,
  then paginated `tools/list` (cursor pages capped, cached per server) with
  bounded stdout framing, a bounded stderr tail, and startup/catalog/
  execution timeouts. `tools/call` requests are multiplexed by JSON-RPC id
  to the owning child; a `notifications/tools/list_changed` only marks the
  cache dirty and the next snapshot lazily re-lists. A dead child is
  respawned (single-flight) on the next ensure/call. Lifecycle hooks
  `connect_server`/`disconnect_server`/`remove_server`/`add_server`/
  `shutdown_all`/`shutdown_for_directory` kill and reap children;
  `GET /api/mcp` reports `server_statuses`, and the experimental
  PUT/DELETE/connect/disconnect routes in `src/routes_misc.rs` delegate to
  those hooks. `/api/location/reload` (`src/main.rs::location_reload`) calls
  `shutdown_for_directory`, and graceful main shutdown aborts the automation
  scheduler then calls `shutdown_all` after `axum::serve` returns. In the
  prompt loop (`src/session.rs`), `configured_mcp_tool_defs` exposes the
  runtime's cached tools (malformed entries and `tool.use` denies dropped)
  and `combine_mcp_tool_routes` gives attached client-MCP tools precedence
  over configured local tools of the same mapped name; calls route to
  `client_mcp_call_tool` for attached servers and to the runtime's blocking
  call (offloaded, cancellable) for local ones. Remote Streamable HTTP
  servers share the same runtime with session ids, protocol headers,
  JSON/SSE replies, reconnect handling, and capability-gated
  resources/prompts/skills/Apps. Modern `2026-07-28` servers fall back from
  `initialize` to `server/discover`; MCP Events add paginated `events/list`,
  local push-schema validation, and live `events/stream` over stdio and HTTP
  SSE with cancellation, replay cursor, and heartbeat timeout (all streams).
  Residual MCP event limit: no `subscriptions/listen` auto-relist.
- **Blob/media.** See Storage above: DB-first catalog/bytes, atomic
  `put_catalog2_with_blob`/`put_catalog2_with_blob_file`, newest-first
  filter-carrying cursor pagination (`list_catalog_wire_page`), DB-persisted
  patch (`patch_catalog_full`) and delete (`delete_catalog`, shared bytes
  dropped only when no catalog row or ref still names the hash), restart
  durability, and the bounded 512 MiB streamed `POST /api/experimental/blob`
  upload (bounded temp file + incremental SHA-256 + incremental SQLite blob
  I/O, temp guard cleanup). Session import is explicitly capped at 2 MiB with
  JSON 413 responses; fs write streams to a same-directory temp file with
  atomic rename and temp cleanup under the same explicit 2 MiB cap.

### Verified numbers (A/B/C latest re-verification 2026-12-15; bench rows historical 2026-12-13)

| Check | Result | Provenance / caveat |
|---|---|---|
| Spec route coverage | **216/216** operations (175 paths) | `docs/route-coverage.md`; registration only, behavioral parity is separate |
| Rust ported official suites | **405 active pass, 0 fail, 3 pending** | `tests/official_*.rs`; **405 active** (408 `official_*` attrs − 3 ignores, anchored grep r65); pending = 3 `#[ignore]` anchors (2 events: live-xAI voice entitlement + generated-client SSE propagation; 1 experimental: workerd WebSocketPair); r53 flipped encode-once/encoding-failure/session-log-failure via env-gated seams (`docs/r53-event-feed-seams.md`), r55 flipped the machine-iroh add/join wire leg (`docs/r55-space-store-waiver.md`), r62 added 4 machine-link live-gap mirrors (`docs/r62-machine-link-mirrors.md`), r65 added 2 space-store restart/multi-space legs (`docs/r65-space-legs.md`); newer suites in separate non-`official_*` files do not change the official count |
| Upstream A | **64/64 pass, 0 fail** | 23 files (`automation`, `config`, `heap-dump`, `session-*`, …) incl. `persistent-pty` 7 gated (r26), `process` 4 gated (joined upstream-a r41; T2/T4 Rust-served, T1/T3 vacuous TS-boot), `browser-tunnel` 2 gated (r42), and `machine-routes` 7 Rust-served via process shim + real WS link (r46); arithmetic: 57/57 (22 files) + machine-routes 7 = 64/64 (23 files) |
| Upstream B | **42/42 pass, 0 fail** | re-verified result JSON for 13 files, including `fetch` 14/14, `fs` 5/5, `space` 2/2, `media` 2/2; `integration-policy` now Rust-forwarded via createRoutes (r46) |
| Upstream C-partial | **82/82 pass, 0 fail** | 27 files (upstream-c `FILES=` list, grep-counted): `artifact` 1, `auth` 4, `client-mcp` 6, `codemode-api` 1, `defect-response` 3, `fetch-option` 1, `flag-channel` 2, `handler-policy` 2, `job` 1, `machine-iroh` 12, `machine-workspace-routes` 2, `persistent-pty-handoff` 11, `pty-socket` 4, `pty-socket.property` 1, `provider` 1, `remote-access` 3, `request-tracing` 2, `rpc-handler-errors` 2, `schema-error` 1, `service-status` 3, `session-admit-location` 1, `session-instances` 1, `session-shell` 2, `vcs` 6, `video-generate` 2, `voice` 1, `worktree` 6 = 82 (per-file passes sum to 82 in the cached `upstream-c.json`, verified r73). r46 `createRoutes` forwarder: `codemode-api`/`remote-access` (2 HTTP tests; third is upstream TS boot)/`provider` Rust-forwarded; r48 provider pending-window filtering/404 is Rust-owned via env-gated seam (`docs/r48-provider-pending.md`); r48 `createEmbeddedRoutes` forwarder: `session-admit-location` Rust-forwarded (Session create/inbox HTTP proxies; Location keys via Rust `/api/debug/location`; `docs/r48-session-admit-forwarder.md`); r48 `generate`/`usage`/`schema-error` service outcomes are Rust-owned via env-gated seams (shim only reports injected outcomes; `docs/r48-generate-usage-seam.md`); r48 `artifact` fully Rust-served via Rust plugin host + env-gated artifact transform seam for provider removal (`docs/r48-artifact-transform.md`); r48 `worktree` fully Rust-served (Bun-side worktree plugin engine removed from shim; Rust plugin host boots canonical project config, runs plugin strategies via `ctx.worktree`/`ctx.storage`/`ctx.location.project`, merges rows into inventory; `docs/r48-worktree-plugin-engine.md`); r49 `flag-channel` is Rust-served via exact-shape embedded gate + App/Session/Database fakes + `stored_state` seam (`docs/r49-flag-channel-seam.md`); r49 `session-instances` is Rust-served via Instance-selector transport + per-request outcome seams + per-instance form/permission partitioning (`docs/r49-session-instances-seam.md`); r50 `service-status`/`handler-policy` are Rust-owned via env-gated seams (`docs/r50-service-status-handler-policy.md`); r51 `auth`/`defect-response` are Rust-owned via sync/seam delegation + dedicated-spawn defect plumbing (`docs/r51-auth-defect-seams.md`); r51 `request-tracing` is Rust-owned via verify seam + gated TS tracer proxy (`docs/r51-request-tracing.md`); r52 `persistent-pty-handoff` is Rust-owned via per-instance seam decisions (`docs/r52-pty-handoff-seam.md`); r52 `fetch-option` is Rust-served via reverse embedder-fetch bridge (`docs/r52-fetch-option-seam.md`); r54 `machine-iroh` is Rust-served via gated endpoint injection over real QUIC (`docs/r54-machine-iroh-seam.md`); r73 `pty-socket{,.property}` is Rust-served via gated handler-replacement adapter + Rust pump seam (`docs/r73-pty-socket-seam.md`) |
| Live provider smokes | **PASS** | Go: `opencode-go/deepseek-v4.1-flash` → `smoke-ok` persisted (the first candidate `glm-5.2` was rejected as not included in the account's Go plan). OpenRouter: `openrouter/meta/muse-ember-1.1:free` → `smoke-ok` persisted. Both manual and key-gated. |
| Release bench, startup/latency | **~57 ms** spawn→first `/api/info` (57.3 ms, round-19) | 2026-12-13, `docs/PERF.md` Round 19-6, release binary 10,026,488 B; `/api/model` 0.77 ms avg, `/api/info` 0.56 ms avg (n=100); startup predates the streaming parse and may change slightly — not re-benched, no new figure claimed |
| Release steady idle RSS, post-catalog-refresh | **21,940 KiB release** post Arc interning | 2026-12-13, `docs/PERF.md` Round 20 Arc interning: 415 models, flat ready→+10 s; streaming-parse step was 32.7 MiB release / 44.4 MiB debug (`Round 19 catalog memory fix`, flat over 24 s) — superseded; pre-fix ~108–109 MiB historical |

What these numbers do **not** mean:

- **Harness provenance:** the A/B/C numbers were re-run on 2026-12-13 after
  the tmpfs loss, with a fresh upstream `v2.5.1` (`d98c6c1`) clone,
  `bun install`, and the shim patches under `/tmp/opencode/upstream`
  (shim v15). They supersede the `fce2b00` numbers. The ported Rust
  suites and the Rust code are unaffected by the harness itself.
- **Current steady idle RSS is 21,940 KiB release**, measured post-refresh
  after Arc interning, 415 models, flat ready→+10 s (2026-12-13,
  `docs/PERF.md` Round 20 Arc interning; progression 109.3 MiB full-value
  parse → 32.7 MiB streaming parse → 21,940 KiB Arc interning). Historical
  only (do not quote as current): the streaming-parse step (32.7 MiB
  release / 44.4 MiB debug, `docs/PERF.md` Round 19 catalog memory fix,
  flat over 24 s); 22.6 MiB
  was a prior pre-refresh sample (0.2 s after ready, before the background
  catalog refresh); the round-19 bench measured 26,848 KiB (26.2 MiB)
  pre-refresh and its follow-up probe measured 110,976 KiB (~108.4 MiB)
  post-refresh pre-fix (`docs/PERF.md`, Round 19-6). Quote the pre-refresh
  figures only as startup-phase figures, never as steady idle RSS; the
  loaded TS server is not a like-for-like baseline either.
- **C 82/82 is a runner ledger, not the strict C tally.** It is 82 passing
  cases across 15 files; several remain shim-assisted (Job/voice service
  intercepts, VCS hooks), while `worktree` is now fully Rust-served by the
  r48 plugin-host worktree engine. Since r46 the `src/routes.ts`
  `createRoutes` forwarder sends `codemode-api`, `provider`, and the two HTTP
  tests of `remote-access` through Rust (provider pending filtering is now
  Rust-owned via the r48 seam; the third `remote-access` leg is an upstream TS boot because the C
  runner leaves `RUST_SHIM_PROCESS` unset); r48 forwards
  `session-admit-location` via `createEmbeddedRoutes` and makes `artifact`
  fully Rust-served (Rust plugin host + env-gated transform seam; see
  `docs/r48-artifact-transform.md`); r48 also moves the worktree plugin
  engine into the Rust plugin host (`docs/r48-worktree-plugin-engine.md`)
  and generate/usage/schema-error service outcomes behind Rust env-gated
  seams (`docs/r48-generate-usage-seam.md`), and the video fake-provider
  leg behind a Rust `video_override` seam (`docs/r48-video-seam.md`).
  `client-mcp` is forced onto the
  upstream TS graph because its fake Mcp/Tool/LocationLifecycle services live
  there. The strict C classification remains 4 Yes / 8 Partial / 37 No of 49
  C files unless a future round recounts it from Rust-served evidence.
- **B 42/42 is shim-assisted.** `integration-policy` now forwards through the
  local `src/routes.ts` createRoutes forwarder to Rust (r46), but `space` and
  `fs` still rely on shim-side fixtures. The result is real under that
  harness, but it is not proof that the Rust server alone answered every B
  assertion.

### Honest limitations

1. **Scoped JS plugin slice only (no full plugin host).** An embedded
   QuickJS engine (`rquickjs = "=0.15.0"`, `Cargo.toml`; `src/plugin_rpc.rs`,
   per-location dedicated threads, process-lifetime registrations)
   executes local Promise-flavour plugin files for `ctx.rpc.register`
   (E-min slice, r47): the 3 `official_mcp` RPC-registry ports
   (`broken/handler|schema|nope`) are active and genuine (handler/schema
   defects → fixed 500 `rpc.internal`, unknown method on a known id →
   `rpc.method_not_found`). Still absent: Effect-flavour plugins (refused
   at load, no Effect emulation), npm/remote packages, TypeScript
   sources, plugin tools/hooks (`Plugin.define` session/permission/tool/
   command transforms), host event-bus publication for
   `registration.events.emit` (in-process `ctx.rpc.client` calls are real
   and emitted events are queued host-side and drained via `drain_events`,
   but no coordinator publishes drained events onto the bus yet), and
   `ctx.experimental.artifact.transform`/S3 providers —
   plugin-backed artifact ports remain structural. Upstream `provider`
   (upstream-c 1/1) and `rpc-handler-errors` (upstream-c 2/2) passes via
   the shim remain shim evidence (see `scripts/official-full.sh`,
   `docs/r23-ledger.md`); the Rust trio above is the in-binary evidence.
   The built-in Rust browser surface has landed
   since the r23 assessment: `experimental.browser`
   (`attach`/`state`/`command`/`result`/`tunnel.*`) in
   `routes_misc::rpc_call`, the 30 s single-use ticket gateway
   (`BrowserTicketStore`), attachment registry and StreamMux egress in
   `src/tunnel_ws.rs` (r34–r37, `00d09f0`/`075696e`/`b1e3d27`). Upstream
   `browser-tunnel` exited NOT-RUN in r42 (upstream-a gated 2/2 via the
   ServerProcess shim + this Rust RPC/gateway surface,
   `scripts/official-full.sh` ROWS, commit `a8a8651`) — that supersedes
   the r36 §1 row-2 runner status only: the gated pass is shim+RPC
   evidence (the upstream `opencode.browser` plugin itself is not
   executed in-binary), and beyond the scoped r47 slice general JS
   plugin execution in the Rust binary remains absent as above
   (`docs/r23-browser-tunnel.md` for the original protocol map,
   `docs/r41-browser-tunnel.md` for the pre-fix probe).
2. **workerd deferred.** There is no `src/workerd.rs`, Durable-Object storage
   or replacement service graph. A password-gated `/api/info` can satisfy the
   first profile assertion, but there is no workerd runtime behind it; the
   machine-link `WebSocketPair` port is still `#[ignore]`d.
3. **Iroh transport landed; upstream `machine-iroh.test.ts` NOT-RUN.**
   Landed: the `iroh = "=1.7.0"` dependency (`Cargo.toml`), endpoint
   lifecycle (lazy singleton bound from the persisted home seed,
   `src/machine_iroh.rs::home_endpoint`), relay modes from
   `experimental.machine_relays` (`RelaysConfig`), by-id QUIC dial
   (`dial_reach`/`dial_endpoint`), and the QUIC serve loop
   (`tunnel_ws::spawn_machine_iroh_serve` →
   `machine_iroh_serve_loop`, `endpoint.accept()`), alongside the
   2-byte carrier codec (`src/machine_carrier.rs`, per
   `docs/r17-iroh.md`), Noise XX handshake + Ed25519 home identity
   (`src/machine_noise.rs`; persistent home seed in `src/machine.rs`),
   streammux (`src/tunnel_mux.rs`), and Frames/Link hello/refusal/rekey
   over the WebSocket carrier (`src/tunnel_ws.rs`, black-box interop in
   `official_experimental`). Home-side peer driver dispatch landed
   r42–r46 (`src/machine_driver.rs`). Still NOT-RUN: the upstream
   `machine-iroh.test.ts` harness itself (TS-fixture carrier/binding
   units; transport equivalents tested in-crate/over real QUIC —
   `docs/r47-waivers-final.md` §3). Historical P4 note superseded by the
   in-repo worker runtime; a cross-run against the external
   `opencode-worker` binary remains unverified — do not claim full
   upstream machine-Iroh parity for the upstream file.
4. **19 upstream files are NOT-RUN** (50 unique runnable of 69 files in
   `scripts/official-full.sh` computed table, r46: `--check` OK, 69 embedded =
   69 on disk; runner mentions A 23 / B 13 / C 27 / NOT-RUN 7 = 70 because
   `model` is in both A and B). Exits since the r36 ledger: `process` joined
   upstream-a gated in r41, `browser-tunnel` in r42, and `machine-routes`
   joined upstream-a r46 (Rust-served via process shim + real WS link, 7/7).
   The remaining 19 need in-process TS/`createRoutes`
   graphs, direct unit harnesses, fake services/`TestClock`, workerd/Iroh,
   native PTY daemons, `ServerProcess.start` transforms, or a JS plugin host.
   `scripts/official-full.sh` lists the per-file reason; this is separate from
   the 3 pending ported Rust tests.
5. **7 structural pending ported tests.** Breakdown (anchored
   `^\s*#\[ignore\b` grep, recomputed in r47 —
   373 `#[test]`/`#[tokio::test]` attrs in `tests/official_*.rs`
   − 7 pending = 366 active): 5 in `tests/official_events.rs` (4 Effect/EventFeed/SSE
   TS-internal injections, 1 live-xAI voice entitlement), 2 in
   `tests/official_experimental.rs` (Iroh-fixture, workerd machine link;
   space-store wire leg active, LayerNode remainder documented there),
   0 in `tests/official_mcp.rs` (RPC trio flipped in r47 via the E-min
   plugin-RPC slice: handler/schema defects genuine, method_not_found
   differentiation genuine).
   Several bodies are placeholders; removing an `#[ignore]` is only a flip
   when the body asserts Rust-served behavior.
6. **Subsystem fidelity gaps.** Persistent-PTY routes run on live `PtyHub`
   children with pre-attach replay-ring capture (r23, see PTY above);
   `PersistentPtyHub` itself spawns nothing (bookkeeping only). Winsize
   is real — initial and post-spawn `TIOCSWINSZ` + `SIGWINCH` — on the
   master-backed `portable-pty` path (`src/pty_ws.rs`); the `script`
   fallback also resizes for real on Linux (r42: `/proc` slave discovery
   + `stty`, child-observed) and stays record-only off-Linux/no-`stty`;
   the stdio fallback has no winsize (record-only). Snapshot/`resized`
   `checkpoint` is a segment-equivalent VT repaint via alacritty_terminal
   (r42, `VtFeed`/`checkpoint_base64` in `src/pty_ws.rs`; `snapshot_text`
   now only feeds the `text` field), not byte-identical ghostty VT state
   (waiver W3 in `docs/r45-waivers.md`).
   The defect layer has landed bounded (r33/r37: outermost middleware
   rewrites empty 500s to generic `UnknownError` with redacted-route
   logging + malformed-JSON → `InvalidRequestError{kind:"Payload"}`,
   `src/main.rs::defect_response_middleware`, `docs/r33-defect.md`,
   `docs/r37-defect-legs.md`): the release profile is `panic = "abort"`
   (dev/test uses unwind), so panic catching is active in dev/test and
   inert in release (redacted),
   permanent storage codes (13/8/11/26/14) propagate typed messages at
   sync sites (transient 5/6/10 swallow+log), and upstream
   `defect-response.test.ts` remains NOT-RUN (connection-affine). Machine
   routes still use a static duplicate store; space uses a JSON sidecar
   (no upstream SQLite transaction/offline layer); artifact has only the local provider; config providers dispatch by
   package to OpenAI-compatible chat, Anthropic Messages, Google
   GenerateContent, Azure chat completions, or AWS Bedrock Converse
   streaming (`google-vertex`/Bedrock Mantle unclaimed; see Provider stack).
   Local stdio and remote Streamable HTTP MCP tools run end-to-end
   (handshake with modern `server/discover` fallback, paginated `tools/list`,
   `tools/call`, lazy `list_changed` refresh, respawn), with
   resources/prompts/skills/Apps and MCP Events (`events/list`,
   `events/stream` with local schema checks; residual limit: no
   `subscriptions/listen` auto-relist).
   Blob storage is DB-first with
   a bounded 512 MiB streamed upload on `POST /api/experimental/blob`
   (guarded temp file + incremental SHA-256 + incremental SQLite blob I/O),
   session import uses an explicit bounded 2 MiB streaming body reader with
   clear 413s, and fs write uses a guarded same-directory temp + atomic
   rename under the same explicit 2 MiB cap. Automation's background scheduler
   (`spawn_automation_scheduler`) covers `at`/`every`/`cron` with per-id
   claims and disabled-directory skip (plus lazy ticks on list/get/resume);
   event watches run via local session tools with MCP event follow,
   checkpointing and pause/resume authorization, while stateless HTTP event
   creation remains rejected.
   Sync tools/DB still block the async prompt loop.
7. **Key-gated provider paths.** Go/OpenRouter live smokes and live
   `generate_text` are manual and never CI. Voice is workspace-entitlement
   blocked and cannot be fixed with a key/header (`docs/r17-voice.md`); video
   lifecycle needs a fake provider (the blob/Range leg is Rust-ready,
   `docs/r17-video.md`). The 366-test figure (373 `official_*` attrs − 7 anchored
   ignores; bot block 366/366 at `cb49fc9`) is hermetic and excludes
   these; `tests/automation_events.rs`, `tests/automation_scheduler.rs`,
   `tests/blob_store.rs`, `tests/local_mcp_runtime.rs`, and
   `tests/remote_mcp_runtime.rs` are separate suites outside `official_*`
   and do not change the 366/7 count.
   Live Go smoke re-verified r45 (`docs/r45-live-smoke.md`): exit 0,
   `deepseek-v4.1-flash` persisted (glm-5.2 leg provider-entitlement).
8. **Benchmark scope.** Single machine, single sequential run, warm catalog
   cache, `ps` instantaneous RSS; no peak/leak measurement. Current
   post-refresh steady idle is 21,940 KiB release (Arc interning, 415
   models, 2026-12-13, `docs/PERF.md` Round 20 Arc interning); startup
   ~57 ms is the round-19 bench (Round 19-6) and may change slightly with
   the streaming parse (not re-benched). Post-r36 perf fix: shim
   global-dir resolution is now cached (`SHIM_GLOBAL_CACHE` in
   `src/config.rs`, applied 2026-12-13 17:06 UTC — see the fix section
   at the end of `docs/PERF.md`), removing the per-request `/tmp` walk
   that inflated that probe's `/api/info` latency on a dirty `/tmp`;
   quote post-fix bench figures only from `docs/PERF.md`. Historical pre-refresh
   (22.6 / 26.2 MiB), streaming-parse (32.7 MiB release / 44.4 MiB debug),
   and pre-fix (~108 MiB) figures are not
   current and not comparable to the loaded TS baseline.

### Verification for this section

- Architecture claims checked against `Cargo.toml`, `src/main.rs` (`AppState`,
  `#[tokio::main]`), `src/storage.rs` (`Db::open`, `in_memory`, schema),
  `src/session.rs` (`Engine`, inbox/revert fields), `src/tools.rs`
  (`tool_defs`), `src/pty_ws.rs` (`PtyHub`, `PersistentPtyHub`, spawn/resize
  comments), `src/space.rs` (`SpaceStore::with_db_path`/sidecar), `src/machine.rs`
  (`MachineStore`), the machine/artifact/automation sections of
  `src/routes_misc.rs`, and `src/providers/config_provider.rs`/`go.rs`.
- Route count from `docs/route-coverage.md` (216 registered / 0 missing; 189
  `.route(...)` registrations, 248 method bindings).
- Pending count re-checked in r47 with the anchored grep
  (`^\s*#\[ignore\b` over `tests/official_*.rs`, plus a
  `#[test]`/`#[tokio::test]` attr count): 7 = 5 events + 2 experimental
  + 0 mcp (373 attrs − 7 anchored ignores = 366 active). The three
  round-19 auth regressions are active, so the ported suite is
  366 active / 0 fail — bot-confirmed block: 366/366 at `cb49fc9`.
- A/B/C sums re-verified 2026-12-15 against the rebuilt binary (base
  `6d8c057` + r46/r48 changes): A 64/64 across 23 files, B 42/42, C 36/36, all
  runners exit 0; Rust test suites 1809 passed, 0 failed. See
  `docs/r46-strict-parity-slice.md` for the machine-routes enablement,
  machine file range/symlink/auth Rust fixes, createRoutes Rust forwarder
  (integration-policy/codemode-api/remote-access/provider), plus r48's
  `createEmbeddedRoutes` forwarder for session-admit-location; shim
  snapshots `docs/r46-shim.diff` / `docs/r48-shim.diff`. Earlier r45 baseline:
  A 57/57, B 42/42, C 36/36, 1782 passed (`docs/r45-parity-reverify.md`).
- A/B/C sums re-run in r44 after the tmpfs harness restore
  (`docs/r44-harness-restore.md`, full matrix exit 0): A 57/57
  across 22 files, B 42/42 across 13 files, C 36/36 across 15 files.
  File counts grep-verified against the `FILES=` lists in
  `scripts/upstream-{a,b,c}.sh` (22/13/15) and `scripts/official-full.sh`
  runner mentions (22/13/15/20; 69 files, 49 runnable-unique, 20
  NOT-RUN, `model` double-counted in A+B mentions); C per-file passes
  sum to 36 in the cached `upstream-c.json` (verified this round);
  A 57 = r36 ledger 51 (20 files) + `process` 4 (r41) +
  `browser-tunnel` 2 (r42, commit `a8a8651` records "A now 57/57,
  22 files; NOT-RUN 20"). Harness provenance and limits as in
  `docs/UPSTREAM-TESTS.md` "Round 19 re-verification" and its Round 42
  current-state summary.
- Live smoke lines re-read from the recorded smoke outputs (Go:
  `deepseek-v4.1-flash` → `smoke-ok`; OpenRouter:
  `meta/muse-ember-1.1:free` → `smoke-ok`).
- Bench/memory context cross-checked against `docs/PERF.md` Round 19-6
  (2026-12-13: startup 57.3 ms, 26,848 KiB pre-refresh, 110,976 KiB
  pre-fix post-refresh — historical), Round 19 catalog memory fix
  (2026-12-13: streaming-parse step 32,732 KiB release / 44,388 KiB debug,
  415 models — superseded; pre-fix "before" 109.3 MiB release —
  historical), and Round 20 Arc interning (current post-interning steady
  21,940 KiB release, 415 models).
- Cross-checks: `docs/r17-remaining.md` (dated r17 audit: 18 pending
  capability buckets at that time; superseded by the anchored HEAD count
  above, 7), `docs/r17-iroh.md` (dated r17 defer-Iroh audit: carrier
  first; transport has since landed r42–r44, see limitation 3),
  `docs/r18-createroutes.md` (dated r18 audit: 30 NOT-RUN C files at that
  time and createRoutes ceiling; current r46:
  **19 NOT-RUN / 50 runnable-unique** per the `scripts/official-full.sh`
  computed table — this supersedes the stale "27 NOT-RUN (42 runnable)"
  prose flagged in `docs/r36-final-assessment.md` §5, and r36's own
  22/47 ledger predates the r41 `process` and r42 `browser-tunnel`
  exits above).
  Method for this refresh: `scripts/official-full.sh --check` (69
  embedded = 69 on disk) + its computed counts, anchored-ignore and
  test-attr greps over `tests/official_*.rs`, and `FILES=` grep counts
  in `scripts/upstream-{a,b,c}.sh`. No code was edited and no
  Rust/upstream suite was re-run for this section.
