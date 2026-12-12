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

## Verification so far

- `cargo test`: 48 unit + 7 conformance PASS (2026-12-12, CARGO_BUILD_JOBS=2).
- Live OpenRouter smoke: session create -> prompt (async inbox) -> assistant `smoke-ok` persisted via message list. PASS.
- Live Go smoke: pending OPENCODE_API_KEY env (OAuth credential not reused).
- Debug idle RSS 13.4 MiB; /api/model 0.47ms, /api/info 0.31ms avg (n=50, docs/PERF.md).
- Official upstream suite (74 files in packages/server/test at v2.5.1): being ported black-box per-file (round 2) + bun shim experiment; results in docs/official-classification.md and docs/upstream-shim.md. Denominator: 74 files; report passes not percentages alone.

## Intended divergences / quirks kept

- Own SQLite file (OPENCODE_RUST_DB) instead of upstream DB path.
- Prompt returns inbox item immediately (V2 semantics); execution async.
- Tool-result messages kept internal (role:tool) — V2 Message.Info union has no tool-result variant.
- Numbers: tokens/counters i64, money f64 (TS number trap recorded in parity contract).

## Follow-ups

- WS PTY transport, plugin JS runtime, voice, machine/push/space: routes exist, implementations pending (see official-classification.md).
- spawn_blocking for sync tools/DB (async-rust), lock unwrap hardening (REVIEW.md).
