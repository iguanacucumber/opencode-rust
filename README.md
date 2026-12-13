# opencode-rust

Unofficial Rust rewrite of the [OpenCode](https://github.com/anomalyco/opencode) server — a standalone binary implementing the OpenCode **V2 HTTP API** (upstream `v2.5.1`, `d98c6c1`). Same `/api/*` surface as the TypeScript server, without a Bun/Node runtime.

Not affiliated with Anomaly / OpenCode.

## Status

The V2 surface is registered end to end (**212/212** spec operations across 171 paths), the ported official suites are green (**310/310** active tests, 10 pending; three round-19 auth regressions and five session-stream tests added), and the upstream A/B/C runners were re-verified green on 2026-12-13 (**51/51**, **42/42**, **35/35**). Behavioral fidelity is narrower than route registration — see [Limitations](#limitations).

## Quick start

Requires Rust **1.89+**. The real-PTY path uses util-linux `script(1)` when present and falls back to stdio pipes otherwise.

```sh
cargo build --release
./target/release/opencode-rust --port 4096
```

```sh
curl -s localhost:4096/api/info
curl -s localhost:4096/api/model | head -c 200
```

Provider keys come from the environment (or the credential API):

```sh
export OPENCODE_API_KEY=...      # OpenCode Go
export OPENROUTER_API_KEY=...    # OpenRouter
```

| Variable | Default | Purpose |
|---|---|---|
| `OPENCODE_RUST_PORT` | `4096` | Bind port (`--port` also accepted; env wins) |
| `OPENCODE_RUST_HOST` | `127.0.0.1` | Bind host |
| `OPENCODE_RUST_DIRECTORY` | current directory | Served project directory / default location |
| `OPENCODE_RUST_DB` | `$XDG_DATA_HOME/opencode-rust/opencode-rust.db` (falls back to `~/.local/share/...`) | SQLite database path |
| `OPENCODE_RUST_PASSWORD` | unset | Require `Basic opencode:<password>` on `/api/*` |
| `OPENCODE_RUST_VERSION` | crate version | `/api/info` version override |
| `OPENCODE_RUST_CHANNEL` | unset | `dev`/`latest` flag-default channel |
| `OPENCODE_RUST_MAX_STEPS` | `50` | Maximum provider/tool-loop iterations |

Additional `OPENCODE_RUST_*` knobs exist for harness/test parity (`OPENCODE_RUST_REGISTER_CWD`, `OPENCODE_RUST_MEDIA_BLOB`, `OPENCODE_RUST_NO_EXECUTION_PLANE`); they are not needed for normal use.

## Features

| Surface | State | Notes |
|---|---|---|
| HTTP V2 API | **212/212** spec ops registered (171 paths) | 176 `.route(...)` calls / 231 method bindings; 18 extra non-spec routes. Registration is not behavioral completeness |
| Providers | OpenCode Go, OpenRouter, generic OpenAI-compatible config providers | Shared `Provider` trait and normalized SSE; Go dispatches chat to native Anthropic Messages / OpenAI Responses paths when model hints require it; text/decisions generation, usage mapping |
| Sessions & tools | Async prompt/tool loop, inbox, revert, fork, agent/model/location switch, diffs | SQLite persistence; built-ins: `read`, `write`, `edit`, `bash`, `grep`, `glob`, `list`, `webfetch`, `websearch` |
| PTY | Control plane + WebSocket transport; real PTY via util-linux `script(1)`, stdio fallback | Post-spawn resize is recorded only (no `TIOCSWINSZ`); persistent-PTY snapshot/read report honest empties |
| Space | Spec sync/store, snapshots/deltas, epochs, revisions, tombstones, bus-backed subscribe | In-memory; optional `<db>.space.json` sidecar. No upstream DB layer or offline store |
| Machine | Invite/file-ticket store, machine routes, workspace registry, tunnel WebSocket upgrade/echo | No Noise/Link/Frames/Identity stack, machine driver, or Iroh endpoint; machine routes still use a static duplicate store |
| Artifact | `experimental.artifacts` gate, CRUD/view, local on-disk provider (`meta.json` + `files/<relpath>`) | Local provider only; no S3/JS plugin host |
| Automation | CRUD, pause/resume, run-now, SQLite persistence | Due runs tick lazily on list/get/run; no background scheduler thread |
| MCP runtime | Spawns configured local stdio MCP servers on location load, sends `initialize`/`initialized`, dedupes and keeps them alive | No `tools/list`, tool calls, request routing, or shutdown; no plugin RPC registry |

Subsystems not listed here (config/agents/skills, events/SSE, filesystem, VCS/worktree, integrations, credentials) are present on the HTTP surface; see `docs/PORTING.md` for their implementation notes.

## Parity status

| Check | Result | Evidence |
|---|---|---|
| Spec route registration | **212/212** ops (0 missing) | `docs/route-coverage.md` |
| Ported official suites | **310/310** active pass, 0 fail, **10 pending** | `tests/official_*.rs`; **310 active** incl. 3 round-19 auth tests + 5 session-stream tests (`official_session_stream.rs`: split/parallel tool calls, length continuation, content-filter, interrupt, stream error) added in round 19 (CI block recomputes next run) |
| Upstream A runner | **51/51** pass (20 files) | re-verified 2026-12-13; `docs/UPSTREAM-TESTS.md` |
| Upstream B runner | **42/42** pass (13 files) | re-verified 2026-12-13; `docs/UPSTREAM-TESTS.md` |
| Upstream C-partial runner | **35/35** pass (14 files, 35 cases) | re-verified 2026-12-13; `docs/UPSTREAM-TESTS.md` |
| Live provider smoke | **PASS** | Go `opencode-go/deepseek-v4.1-flash` and OpenRouter `openrouter/meta/muse-ember-1.1:free` both persisted an assistant `smoke-ok`; manual and key-gated |

### Harness provenance

The A/B/C figures were re-run on 2026-12-13 after the tmpfs loss, using a fresh upstream `v2.5.1` (`d98c6c1`) clone plus `bun install` and the shim patches under `/tmp/opencode/upstream` (shim v15). They supersede the `fce2b00` numbers. The Rust port and `tests/official_*.rs` do not depend on the harness. Rebuild steps are in `docs/r19-harness-restore.md`.

The C **35/35** is a runner ledger of 35 passing cases across 14 files, not the strict C classification (unchanged at 4 Yes / 8 Partial / 37 No; not recounted). Several runner passes are shim-assisted — the `createRoutes` forwarder, Job/voice/artifact service intercepts, and OAuth/video fakes answer in Bun. `remote-access` is 2 Rust-served HTTP tests plus one upstream `ServerProcess.start` policy leg (the process gate is A-only). Operationally green under the harness, but not proof that Rust alone served every assertion.

## Performance

Release build, one Linux x86_64 machine (AMD Ryzen 7 7840HS), warm disk catalog cache. Startup/latency are the round-19 release bench (2026-12-13, `docs/PERF.md` Round 19-6, single run); steady idle RSS is current as of the catalog streaming-parse fix (2026-12-13, `docs/PERF.md` "Round 19 catalog memory fix", 415 models, flat over 24 s):

| Metric | Value |
|---|---:|
| Startup (spawn → first `/api/info` 200) | **~57 ms** (57.3 ms in the round-19 bench; the streaming parse may change this slightly — not re-benched, no new figure claimed) |
| `/api/model` | **0.77 ms** avg, 0.99 ms p95 (n=100 sequential, round-19 bench) |
| `/api/info` | 0.56 ms avg (n=100, round-19 bench) |
| Idle RSS at ready + 0.2 s | **26.2 MiB** (26,848 KiB) — pre-refresh startup-phase sample (round-19 bench), not steady state |
| Steady idle RSS after catalog refresh | **32.7 MiB** (32,732 KiB) release; **44.4 MiB** (44,388 KiB) debug — post streaming-parse, 415 models (2026-12-13, `docs/PERF.md` Round 19 catalog memory fix) |
| Historical steady idle RSS (pre-fix, superseded) | ~108–109 MiB release (110,976 KiB in the Round 19-6 follow-up probe; 109.3 MiB "before" in the memory-fix table) — historical only, do not quote as current |
| Binary | 10,026,488 B, release + fat LTO + stripped (round-19 bench) |

Caveats: sequential loopback `curl` including per-request curl process spawn; the machine was under parallel-agent load; RSS is instantaneous `ps` resident set, not peak or leak-tested. **26.2 MiB is the startup-phase sample taken before the background catalog refresh lands — do not quote it as steady idle RSS, and do not quote the pre-fix ~108 MiB figure as current steady state.** Reproduce with `scripts/bench-release.sh`; methodology and raw runs are in `docs/PERF.md`.

## Official test suite pass rate

<!-- OFFICIAL-TESTS:START -->
### Official test suite pass rate: **99.7%** (309/310 active tests pass, 10 pending)

_Auto-updated by CI (`official-tests` workflow) on 2026-12-13. Suites port upstream `packages/server/test` (v2.5.1) black-box; real upstream `bun test` A-class results are in `docs/upstream-shim.md`._

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 15 | 0 | 0 |
| official_events | 55 | 0 | 5 |
| official_experimental | 27 | 0 | 2 |
| official_mcp | 35 | 0 | 3 |
| official_permissions | 8 | 0 | 0 |
| official_providers | 8 | 0 | 0 |
| official_pty | 61 | 1 | 0 |
| official_pty_socket | 12 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 24 | 0 | 0 |
| official_session | 10 | 0 | 0 |
| official_session2 | 38 | 0 | 0 |
| official_session_stream | 7 | 0 | 0 |
| **Total** | **309** | **1** | **10** |
<!-- OFFICIAL-TESTS:END -->

## Limitations

- **No JS plugin runtime.** Plugin routes and config shapes exist, but no plugin package is executed: `ctx.experimental.artifact.transform`/S3 providers, `Plugin.define` hooks, plugin tools, and `ctx.rpc.register` are absent. Plugin-backed artifact ports and the RPC-registry ported tests remain structural in Rust alone (the upstream `provider` and `rpc-handler-errors` suites pass via the local shim's fake plugin/RPC services, not Rust evidence); `browser-tunnel` remains structural.
- **workerd deferred.** No `src/workerd.rs`, Durable-Object storage, or replacement service graph. The machine-link `WebSocketPair` port is still ignored.
- **Iroh deferred.** No `iroh` dependency, endpoint lifecycle, Ed25519 home identity, Noise XX, Frames, Link hello/refusal, or machine driver. `MachineStore` is invite/ticket bookkeeping only; do not claim machine-Iroh parity.
- **23 upstream C files are NOT-RUN.** They need in-process TS/`createRoutes` graphs, direct unit harnesses, fake services/`TestClock`, workerd/Iroh, native PTY daemons, `ServerProcess.start` transforms, or a JS plugin host. `scripts/official-full.sh` lists the per-file reason; this is separate from the 10 pending ported Rust tests.
- **10 structural pending ported tests:** 5 in `official_events` (4 Effect/EventFeed/SSE TS-internal injections + live-xAI voice entitlement), 2 in `official_experimental` (Iroh, workerd machine link; space-store LayerNode remainder documented in the wire-leg test), 3 in `official_mcp` (plugin RPC registry; shim-covered upstream).
- **Subsystem fidelity gaps:** persistent PTY has no live process behind `PersistentPtyHub` and no resize ioctl; machine routes still use a static duplicate store; space has no upstream DB/offline layer; automation has no background scheduler; artifact has only the local provider; config providers are OpenAI-compatible chat only. Sync tools and rusqlite calls still block the async prompt loop.
- **Key-gated provider paths.** Live Go/OpenRouter smokes and live `generate_text` are manual and never CI. Voice is workspace-entitlement blocked (`docs/r17-voice.md`); the video lifecycle needs a fake provider (`docs/r17-video.md`). The 310-test figure is hermetic and excludes these.
- **Benchmark scope.** Single machine, single sequential run, warm catalog cache. Current steady idle RSS is 21.9 MiB release post Arc interning (415 models, 2026-12-13, `docs/PERF.md` Round 20 Arc interning); startup ~57 ms is the round-19 bench (Round 19-6) and may change slightly with the streaming parse (not re-benched). Pre-refresh and pre-fix RSS figures are historical only. See [Performance](#performance) caveats and `docs/PERF.md`.

## License

MIT
