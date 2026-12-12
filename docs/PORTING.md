# Porting notes (port-to-rust companion to PARITY-CONTRACT.md)

Source: anomalyco/opencode @ v2.5.1 (TypeScript/Effect). Target: standalone Rust binary (end state A).

## Item correspondence

| TS surface | Rust |
|---|---|
| HttpApi routes (171 paths/212 ops) | axum Router in src/main.rs + src/routes_misc.rs (212/212 registered at round-8 — see Verification; registration count, not behavioral completeness) |
| Provider runtimes (openrouter, openai-compatible) | src/providers/{openrouter,go}.rs, normalized SSE in providers/mod.rs |
| Session execution + inbox/revert engines | src/session.rs `Engine` (tool loop, fork/switch/synthetic; inbox `list_inbox`/`get_inbox`/`cancel_inbox`/`patch_inbox` + enqueue/take-next, revert `stage_revert`/`clear_revert`/`commit_revert`), handlers in src/main.rs, persistence via `Db::set_revert`/`inbox_items` in src/storage.rs — caveat: staging only records the `{messageID}` boundary (no message/file touched until commit); commit truncates inclusively to the boundary message |
| Tools (read/write/edit/bash/grep/glob/list) | src/tools.rs |
| Storage (drizzle-sqlite upstream) | src/storage.rs (own rusqlite schema; interchange pending) |
| Events (107-variant V2Event) | src/events.rs envelope {id,created,type,data} |
| Config/agents/skills discovery | src/config.rs |
| PTY WebSocket transport | src/pty_ws.rs (`PtyHub`/`PtyHandle`, WS handler; `pty_hub` in AppState in src/main.rs) — caveat: stdio shell, resize recorded without ioctl (see src/pty_ws.rs) |
| Persistent PTY + connect tickets | src/pty_ws.rs `PersistentPtyHub` + `TicketStore` (both held in AppState as `pty_persistent`/`pty_tickets` in src/main.rs; `TicketStore::mint`/`consume` wired in the persistent-pty handlers in src/routes_misc.rs) — caveat: those handlers are currently backed by `PtyHub` + static `PERSISTENT_PTYS` metadata, so snapshot/read report honest empties (hub children spawn with null output); `PersistentPtyHub` is not yet the backing store for the routes |
| Experimental space sync | src/space.rs `SpaceStore` (in-memory MVS; `space_store` in AppState, handlers in src/routes_misc.rs) — caveat: in-memory only, no persistence/offline store |
| Server pairing | src/pairing.rs `PairingStore` (in-memory codes/tokens) + `pair_create`/`pair_connect` handlers in src/main.rs (`POST /api/pair`, `GET /auth/connect/{code}`) — registered as part of the round-8 212/212 route set |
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
- Official upstream suite (74 files in packages/server/test at v2.5.1): ported black-box per-file + bun shim; results in docs/official-classification.md, docs/upstream-shim.md, and docs/UPSTREAM-TESTS.md. Report passes against explicit denominators, not percentages alone.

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

## Intended divergences / quirks kept

- Own SQLite file (OPENCODE_RUST_DB) instead of upstream DB path.
- Prompt returns inbox item immediately (V2 semantics); execution async.
- Tool-result messages kept internal (role:tool) — V2 Message.Info union has no tool-result variant.
- Numbers: tokens/counters i64, money f64 (TS number trap recorded in parity contract).

## Follow-ups

- Plugin JS runtime, voice, machine/push: routes exist, implementations pending (see official-classification.md). Space sync landed as in-memory `SpaceStore` in src/space.rs (no persistence). PTY WS transport landed in src/pty_ws.rs, but resize/ioctl fidelity is still pending (resize recorded, no ioctl; stdio shell), and persistent-PTY snapshot/read still report honest empties until the routes are backed by `PersistentPtyHub` output capture instead of `PtyHub` null-output children.
- B-class residuals: 22/42 B-class tests still fail against real TS servers (20/42 pass at round 8, up from 13/42 at round 6) — behavioral-parity gaps behind routes that are now all registered (212/212); registration alone does not close these.
- C-internals: upstream C-class/internal tests (non-black-box, not exercised via the HTTP shim) remain pending porting; the round-8 "100%" figure covers active tests only, with 97 official tests still pending/ignored.
- Go live smoke: blocked on `OPENCODE_API_KEY` env (live Go provider smoke pending a key; OAuth credential not reused — see the round 4/5 bullet above).
- Rebuild `--release` from the current tree and re-run the PERF/STARTUP probes to measure lazy catalog startup on release (bind-first is measured warm-debug at ~39 ms, round 8; fallback phase + post-refresh on release still unmeasured); retry/periodic catalog refresh still pending (docs/STARTUP.md §9.3).
- spawn_blocking for sync tools/DB (async-rust), lock unwrap hardening (REVIEW.md).
