# opencode-rust

> Unofficial Rust rewrite of the [OpenCode](https://github.com/anomalyco/opencode) server (upstream `v2.5.1`, `d98c6c1`): one native binary serving the OpenCode V2 HTTP API — no Bun/Node runtime.

[![Official test suite](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml/badge.svg)](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![Rust 1.91+](https://img.shields.io/badge/Rust-1.91%2B-orange)

Not affiliated with Anomaly / OpenCode.

## At a glance

|  | opencode-rust | TypeScript server (`opencode serve` v2.5.1) |
|---|---|---|
| Runtime | Single native binary, 24.3 MiB, embedded QuickJS plugin-RPC slice (no Bun/Node) | 262 MiB `opencode.exe` (Bun-compiled) |
| Cold startup → first `/api/info` | **23 ms** tight-poll (61 ms by `bench-release.sh`'s 50 ms poll) | 118–172 ms tight-poll to first HTTP response |
| Idle RSS | **26.4 MiB** steady (15.6 MiB pre-refresh) | ~136 MiB cold idle; ~314 MiB observed after first authenticated `/api/model` |
| `/api/info` latency, n=100 sequential `curl` | **0.147 ms avg** (post-fix, see [Performance](#performance)) | 0.62 ms authenticated |
| V2 API surface | **212/212 spec operations** registered (171 paths) | Reference implementation |
| Official-suite pass rate | **366/366 active tests (100%)**, 7 pending | 69 upstream test files (`packages/server/test`) — see [below](#official-test-suite-pass-rate) |

Same machine, same day — methodology and caveats in [Performance](#performance). Startup, memory, footprint, and per-request latency are where the rewrite wins on this host.

## Quick start

Requires Rust **1.91+**. The real-PTY path uses util-linux `script(1)` when present and falls back to stdio pipes otherwise.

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

## Performance

Fresh measurements, 2026-12-13, one Linux x86_64 machine (AMD Ryzen 7 7840HS, 16 logical CPUs), release build (fat LTO, stripped), `sha256 3c12b5ca…`. Rust: throwaway DB/directory, warm model catalog cache (415 models, 314,204-byte `/api/model` payload). TypeScript: `opencode v2.5.1 serve` with a fresh `HOME`, authenticated with the password it prints at startup. Host load average 2–3 during the runs (other OpenCode servers were running) — treat absolute latencies as load-contaminated; startup and RSS comparisons were consistent across repeated runs. The `/api/info` n=100 row was re-measured separately on 2026-12-13 16:56 UTC (release sha256 `d7733553…`) at **5.521 / 5.559 ms avg**, then traced to the per-request shim config search walking a debris-filled `/tmp`; that search is now cached (temp-root-mtime + 1 s TTL validation, preserving per-test discovery), and the 17:06 UTC re-run (release sha256 `d165efdc…`, 11,723,512 B, `TMPDIR` unset) measures **0.147 ms avg** (p95 0.232) — see [docs/PERF.md](docs/PERF.md); all other rows in this section remain the earlier `3c12b5ca…` measurements.

| Metric | opencode-rust | TypeScript v2.5.1 |
|---|---:|---:|
| Startup, spawn → first `/api/info` (tight poll) | **23 ms** | 118–172 ms (first HTTP response is 401; auth required) |
| Startup, `scripts/bench-release.sh` method (50 ms poll) | 61 ms | — |
| Idle RSS, ready + 0.2 s | 15.6 MiB (15,948 KiB) | ~136 MiB (138,948–141,672 KiB) |
| Steady idle RSS (post catalog refresh, ~5 s) | **26.4 MiB** (27,036 KiB) | ~136 MiB cold; **314 MiB** (321,728 KiB) after first authenticated `/api/model` in one run |
| `/api/model`, n=100 sequential curl | 4.1 ms avg (p95 4.8) | not comparable fresh (72-byte empty catalog); first burst had a 330 ms catalog-init outlier |
| `/api/info`, n=100 sequential curl | **0.147 ms avg** (p95 0.232; post-fix release `d165efdc…`, 2026-12-13 — see [docs/PERF.md](docs/PERF.md)) | **0.62 ms avg** authenticated |
| `/api/info`, keep-alive (Python `http.client`, n=300) | **0.092 ms avg** (p95 0.102; post-fix release) | **0.28 ms avg** authenticated |
| Binary / install footprint | **24.3 MiB** single file (25,451,056 B, release `22696ad5…`; incl. Iroh transport + QuickJS slice) | 262 MiB ELF executable |

Honest reading: the rewrite is ~5–7× faster to first response and ~5× lighter at steady idle, in an 11× smaller footprint, and after the shim-cache fix it also answers the trivial `/api/info` endpoint faster on this host (0.147 ms vs 0.62 ms authenticated TypeScript per-request `curl`; the earlier ~5.5 ms Rust figure was a per-request shim config search walking a debris-filled `/tmp` — see [docs/PERF.md](docs/PERF.md)). Earlier quiet-machine Rust benches recorded sub-millisecond `/api/model` (0.77 ms, round 19, [docs/PERF.md](docs/PERF.md)), so re-run on a quiet machine before drawing conclusions either way.

Caveats: sequential loopback `curl` includes per-request process spawn and a new connection; the TypeScript `/api/model` payload is not comparable on a fresh `HOME`; RSS is instantaneous `ps` resident set, not peak or leak-tested. Reproduce Rust with `scripts/bench-release.sh [--skip-build]`; full methodology and history in [docs/PERF.md](docs/PERF.md).

## Official test suite pass rate

The ported official suites (`tests/official_*.rs`) re-implement upstream `packages/server/test` (v2.5.1) as black-box HTTP tests against this binary, re-run by CI on every push:

<!-- OFFICIAL-TESTS:START -->
### Official test suite pass rate: **100.0%** (366/366 active tests pass, 7 pending)

_Auto-updated by CI (`official-tests` workflow) on 2026-12-14. Suites port upstream `packages/server/test` (v2.5.1) black-box; real upstream `bun test` A-class results are in `docs/upstream-shim.md`._

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 18 | 0 | 0 |
| official_events | 55 | 0 | 5 |
| official_experimental | 57 | 0 | 2 |
| official_mcp | 40 | 0 | 0 |
| official_permissions | 8 | 0 | 0 |
| official_providers | 8 | 0 | 0 |
| official_pty | 72 | 0 | 0 |
| official_pty_socket | 13 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 31 | 0 | 0 |
| official_session | 10 | 0 | 0 |
| official_session2 | 38 | 0 | 0 |
| official_session_stream | 7 | 0 | 0 |
| **Total** | **366** | **0** | **7** |
<!-- OFFICIAL-TESTS:END -->

What the percentage does and does not mean:

| Check | Result | Evidence |
|---|---|---|
| Ported official suites (above) | **366/366 active (100%)**, 7 pending | `tests/official_*.rs`; pending = 5 in `official_events` (4 Effect/EventFeed/SSE TS-internal injections + live-xAI voice entitlement) + 2 in `official_experimental` (Iroh-fixture placeholder, workerd machine link); 0 in `official_mcp` (RPC trio active via the r47 slice) — not failures |
| Spec route registration | **212/212 operations** (171 paths, 0 missing) | `docs/route-coverage.md` (generated by `scripts/route-coverage.py`) |
| Real upstream `bun test` runners (A/B/C) | A **57/57**, B **42/42**, C **36/36** at the latest re-verification (2026-12-13) | `docs/UPSTREAM-TESTS.md`, `docs/upstream-shim.md` — C legs are partly shim-assisted (fake plugin/RPC/voice services in Bun), see [Limitations](#limitations); remaining C files are NOT-RUN, listed per-file in `scripts/official-full.sh` |

`100%` counts active tests only (pass / (pass + fail)); the 7 pending and the 20 NOT-RUN upstream files are excluded from the denominator and listed under [Limitations](#limitations). Route registration is not behavioral completeness.

## Features

| Surface | State | Notes |
|---|---|---|
| HTTP V2 API | **212/212** spec ops registered (171 paths) | 178 `.route(...)` calls / 234 method bindings; 18 extra non-spec routes |
| Providers | OpenCode Go, OpenRouter, generic OpenAI-compatible config providers | Shared `Provider` trait and normalized SSE; Go dispatches chat to native Anthropic Messages / OpenAI Responses paths when model hints require it; config providers dispatch by package, including AWS Bedrock Converse streaming (SigV4/bearer, binary event-stream parser) — `google-vertex` and Bedrock Mantle unclaimed |
| Sessions & tools | Async prompt/tool loop, inbox, revert, fork, agent/model/location switch, diffs | SQLite persistence; built-ins: `read`, `write`, `edit`, `bash`, `grep`, `glob`, `list`, `webfetch`, `websearch` |
| PTY | Control plane + WebSocket transport; preferred real PTY via `portable-pty` master, `script(1)`+fd-scrub wrapper and stdio fallbacks | Post-spawn resize is a real `TIOCSWINSZ` on master-backed terminals and on the Linux `script` fallback (r42); record-only on stdio/off-Linux fallbacks |
| Space | Spec sync/store, snapshots/deltas, epochs, revisions, tombstones, bus-backed subscribe | DB-backed by default via `<db>.space.json` sidecar derived from the resolved DB path (`SpaceStore::with_db_path`, atomic tmp+rename, failures logged); no upstream DB transaction/layer or offline store |
| Machine | Invite/file-ticket store, machine routes, workspace registry, Noise XX Link over WebSocket (Frames echo), persisted home identity | Iroh transport landed (`iroh` dep, endpoint/dial/relays/QUIC serve in `src/machine_iroh.rs` + `tunnel_ws::spawn_machine_iroh_serve`); carrier codec + handshake landed r30-r32; worker↔worker data plane is the external `opencode-worker` binary (P4), not claimed |
| Artifact | `experimental.artifacts` gate, CRUD/view, local on-disk provider (`meta.json` + `files/<relpath>`) | Local provider only; no S3/JS plugin host |
| Automation | CRUD, pause/resume, run-now, SQLite persistence | Background scheduler (`spawn_automation_scheduler`, 150 ms poll) fires due `at`/`every`/`cron` automations with per-id claims, serialized runs, and disabled-directory skip; list/get/resume also tick synchronously; event-trigger automations are still rejected over stateless HTTP |
| Blob/media | Experimental blob store, content/media routes | DB-first SQLite store (`src/storage.rs` + blob handlers in `src/routes_misc.rs`): atomic bytes+catalog writes, newest-first cursor pagination with filter-carrying cursors, DB-persisted patch/delete, restart durability, no full-byte in-memory static; `POST /api/experimental/blob` has a bounded 512 MiB route body limit (tested >2 MiB) — the upload body is still buffered in memory, and session import / fs write keep the 2 MiB default |
| MCP runtime | Local stdio MCP lifecycle (`src/mcp_runtime.rs`): spawn on location load, `initialize` handshake/response, `notifications/initialized`, paginated `tools/list`, bounded framing/stderr/timeouts, `tools/call` routing, lazy `tools/list_changed` refresh, reconnect/respawn; session prompt loop exposes configured local tools with attached client-MCP precedence (`src/session.rs`); `/api/mcp` plus PUT/DELETE/connect/disconnect wired to the runtime (`src/routes_misc.rs`), `/api/location/reload` shuts down directory servers, and main shutdown calls `shutdown_all` | Still no remote MCP runtime, MCP resources/prompts/skills, or real MCP Apps calls (app route returns a stub `isError`); plugin RPC registry is the separate r47 QuickJS slice (`official_mcp` trio active) |

Subsystems not listed here (config/agents/skills, events/SSE, filesystem, VCS/worktree, integrations, credentials) are present on the HTTP surface; see `docs/PORTING.md` for implementation notes.

## Limitations

- **Scoped JS plugin slice only.** An embedded QuickJS engine executes local Promise-flavour plugin files for `ctx.rpc.register` (E-min slice, r47: RPC handler/schema defects genuine, trio ports active), plus in-process `ctx.rpc.client` calls and `registration.events.emit` queuing/drain (`drain_events` in `src/plugin_rpc.rs`); Effect-flavour plugins, npm packages, TypeScript sources, plugin tools/hooks, host bus publication for drained plugin events, and artifact transforms/S3 providers are still absent, and no full plugin host is run — plugin-backed artifact ports remain structural. Upstream `browser-tunnel.test.ts` is gated upstream-a 2/2 via the shim + built-in Rust RPC/gateway surface (r42), not via executing the upstream `opencode.browser` plugin in-binary. Formal waiver record: `docs/r47-waivers-final.md` (status header: slice implemented, remainder awaiting sign-off). The built-in Rust browser surface is implemented — `experimental.browser` (`attach`/`state`/`command`/`result`/`tunnel.*`) in `routes_misc::rpc_call`, the 30 s single-use ticket gateway, attachment registry and StreamMux egress in `src/tunnel_ws.rs`.
- **workerd deferred.** No `src/workerd.rs`, Durable-Object storage, or replacement service graph. The machine-link `WebSocketPair` port is still ignored.
- **Iroh transport landed; upstream `machine-iroh.test.ts` still NOT-RUN.** The `iroh` dependency (`=1.7.0`, `Cargo.toml`), endpoint lifecycle (lazy singleton home endpoint from the persisted seed, `src/machine_iroh.rs`), relay modes (`experimental.machine_relays`), QUIC dial (`dial_reach`/`dial_endpoint`) and QUIC serve (`tunnel_ws::spawn_machine_iroh_serve` → `machine_iroh_serve_loop`, `endpoint.accept()`) have landed, alongside the 2-byte carrier codec (`src/machine_carrier.rs`), Noise XX handshake + Ed25519 home identity (`src/machine_noise.rs`, persistent seed in `src/machine.rs`), streammux (`src/tunnel_mux.rs`), and Frames/Link over WebSocket (`src/tunnel_ws.rs`). Remaining: the upstream file's TS-fixture legs stay NOT-RUN (transport tested in-crate/over real QUIC; see `docs/r47-waivers-final.md` §3 `machine-iroh` row), the worker↔worker data plane is the external `opencode-worker` binary (P4), and machine routes still use a static duplicate store — do not claim full upstream machine-Iroh parity.
- **7 structural pending ported tests:** 5 in `official_events` (4 Effect/EventFeed/SSE TS-internal injections + live-xAI voice entitlement), 2 in `official_experimental` (Iroh-fixture placeholder, workerd machine link), 0 in `official_mcp` (RPC trio flipped r47 via the E-min slice). Separately, 20 upstream files are NOT-RUN in the bun runners (49 runnable-unique of 69; in-process TS graphs, fake services, workerd, JS plugin host) — `scripts/official-full.sh` lists the per-file reason (`docs/r47-waivers-final.md` §3).
- **Subsystem fidelity gaps:** persistent PTY routes run on live `PtyHub` children with a 2 MiB pre-attach replay ring (`PersistentPtyHub` itself spawns nothing, bookkeeping only); winsize is real (initial + post-spawn `TIOCSWINSZ`/`SIGWINCH`) on the preferred master-backed `portable-pty` path, also real on the Linux `script` fallback (r42 `/proc` slave discovery + `stty`; record-only off-Linux/no-`stty`), and record-only with no winsize on the stdio fallback (`src/pty_ws.rs`); snapshot/`resized` `checkpoint` is a segment-equivalent VT repaint via `alacritty_terminal` (`VtFeed`/`checkpoint_base64`, `src/pty_ws.rs`), not byte-identical serialized ghostty VT state; machine routes still use a static duplicate store; space persists to a JSON sidecar by default but has no upstream SQLite transaction/offline layer; artifact has only the local provider; config providers dispatch by package (OpenAI-compatible chat, Anthropic Messages, Google GenerateContent, Azure chat completions, AWS Bedrock Converse streaming with SigV4/bearer auth and binary event-stream parser — `google-vertex` and Bedrock Mantle unclaimed), not chat-only. Local stdio MCP tools run end-to-end in the prompt loop, but there is still no remote MCP runtime, no MCP resources/prompts/skills, and no real MCP Apps calls. Blob uploads are DB-first and bounded to 512 MiB on `POST /api/experimental/blob` (body still buffered in memory); session import and fs write keep the 2 MiB default body limit. Automation runs due `at`/`every`/`cron` work from a background scheduler (`spawn_automation_scheduler`, per-id claims, disabled-directory skip) with lazy ticks on list/get/resume; event triggers remain rejected over stateless HTTP.
- **Defect layer landed, bounded.** The outermost defect middleware rewrites empty 500s to the generic `UnknownError` shape with a redacted-route log and maps malformed JSON to `InvalidRequestError{kind:"Payload"}` (`src/main.rs::defect_response_middleware`, `docs/r33-defect.md`, `docs/r37-defect-legs.md`). Since r43 the release profile is `panic = "unwind"` (`Cargo.toml`) so panic catching (`catch_unwind`) is live in release, and permanent storage codes (13/8/11/26/14) propagate typed messages at sync sites while transient codes (5/6/10) swallow+log (`src/session.rs::storage_permanent_error`); upstream `defect-response.test.ts` stays NOT-RUN (connection-affine `Database.Service` seeding).
- **Key-gated provider paths.** Live Go/OpenRouter smokes and live `generate_text` are manual and never CI. Voice is workspace-entitlement blocked (`docs/r17-voice.md`); the video lifecycle needs a fake provider (`docs/r17-video.md`). The 366-test figure (373 `official_*` `#[test]`/`#[tokio::test]` attrs − 7 anchored ignores; bot block above) is hermetic and excludes these; the newer `tests/automation_scheduler.rs`, `tests/blob_store.rs`, and `tests/local_mcp_runtime.rs` suites live in separate files and do not change the official count.

## Development

```sh
cargo test --locked                      # unit + integration suites (MSRV 1.91 in CI)
scripts/official-pass-rate.sh            # ported official suites; updates the pass-rate section above
python3 scripts/route-coverage.py        # regenerates docs/route-coverage.md
scripts/bench-release.sh                 # release bench: startup, RSS, /api/model + /api/info latency
```

Benchmark and parity methodology: [docs/PERF.md](docs/PERF.md), [docs/UPSTREAM-TESTS.md](docs/UPSTREAM-TESTS.md), [docs/route-coverage.md](docs/route-coverage.md), [docs/PORTING.md](docs/PORTING.md).

## License

MIT — see [LICENSE](LICENSE).
