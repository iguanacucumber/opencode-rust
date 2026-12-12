# Porting notes (port-to-rust companion to PARITY-CONTRACT.md)

Source: anomalyco/opencode @ v2.5.1 (TypeScript/Effect). Target: standalone Rust binary (end state A).

## Item correspondence

| TS surface | Rust |
|---|---|
| HttpApi routes (171 paths/212 ops) | axum Router in src/main.rs + src/routes_misc.rs |
| Provider runtimes (openrouter, openai-compatible) | src/providers/{openrouter,go}.rs, normalized SSE in providers/mod.rs |
| Session execution + inbox | src/session.rs (tool loop, fork/switch/synthetic) |
| Tools (read/write/edit/bash/grep/glob/list) | src/tools.rs |
| Storage (drizzle-sqlite upstream) | src/storage.rs (own rusqlite schema; interchange pending) |
| Events (107-variant V2Event) | src/events.rs envelope {id,created,type,data} |
| Config/agents/skills discovery | src/config.rs |
| PTY WebSocket transport | src/pty_ws.rs (`PtyHub`/`PtyHandle`, WS handler; `pty_hub` in AppState in src/main.rs) — caveat: stdio shell, resize recorded without ioctl (see src/pty_ws.rs) |
| One-shot text generation | `generate_text` in src/providers/mod.rs + `generate_text_handler` in src/routes_misc.rs |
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

## Intended divergences / quirks kept

- Own SQLite file (OPENCODE_RUST_DB) instead of upstream DB path.
- Prompt returns inbox item immediately (V2 semantics); execution async.
- Tool-result messages kept internal (role:tool) — V2 Message.Info union has no tool-result variant.
- Numbers: tokens/counters i64, money f64 (TS number trap recorded in parity contract).

## Follow-ups

- Plugin JS runtime, voice, machine/push/space: routes exist, implementations pending (see official-classification.md). PTY WS transport landed in src/pty_ws.rs, but resize/ioctl fidelity is still pending (resize recorded, no ioctl; stdio shell).
- spawn_blocking for sync tools/DB (async-rust), lock unwrap hardening (REVIEW.md).
