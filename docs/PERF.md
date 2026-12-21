# Performance

## Methodology

`scripts/bench.sh` (bash + awk only):

1. Starts `target/debug/opencode-rust` on `127.0.0.1:14201`
   (`OPENCODE_RUST_PORT=14201`) with a throwaway DB
   (`OPENCODE_RUST_DB=<mktemp>/opencode-rust.db`,
   `OPENCODE_RUST_DIRECTORY=<mktemp>`).
2. Polls `/api/info` until ready (max ~10 s), then measures idle RSS
   via `ps -o rss=`.
3. Measures 50 sequential `curl` requests each to `/api/model` and
   `/api/info`, using curl's `%{time_total}` write-out; averages,
   min, and max are computed with awk.
4. Kills the server (trap cleanup also removes the temp dir) and
   prints one TSV header row + one data row.

Reproduce:

```sh
scripts/bench.sh
# idle_rss_kb<TAB>model_n<TAB>model_avg_ms<TAB>...
```

## Long-context workload benchmark

`scripts/bench-workload.py` (run by `scripts/bench-readme.sh` after
`scripts/bench-release.sh` in the CI `bench` job) exercises a realistic
loaded session against the real server binary with deterministic local
fixtures — no live provider or network access:

1. Starts a throwaway server with hermetic config/cache directories and a
   local OpenAI-compatible mock provider (dead `HTTPS_PROXY` blocks the
   background models.dev refresh so it does not add noise) plus a temporary
   SQLite DB and project directory.
2. Seeds a session to ~200K estimated context tokens
   (`BENCH_CONTEXT_TOKENS`, default 200000). The prompt-level skill is
   attached on the workload turn, and the project contains:
   - skill `.opencode/skills/bench/SKILL.md`,
   - local QuickJS plugin `./bench-plugin` registered as tool `bench_plugin`,
   - local stdio MCP server `benchmcp` exposing `ping` as `benchmcp_ping`,
   - 8 generated PNG fixtures (`BENCH_IMAGE_BYTES`, default 256 KiB each).
3. Sends one workload turn whose mock response requests 8 `subagent` tool
   calls, 8 `read` calls on the PNGs, one `skill` load, one plugin tool call,
   and one MCP tool call. All 8 subagent provider requests meet at a barrier
   in the mock provider, so the benchmark fails unless all 8 run
   concurrently. Child completions are then released one at a time so each
   `<background-result>` parent wake is exercised serially and measured.
4. Measures the server process for the whole workload window:
   - RAM: `/proc/<pid>/status` `VmHWM` (peak RSS) + 10 ms `VmRSS` sampling
     and final `VmRSS`; `idle_rss_kb` is sampled after readiness settle,
   - CPU: `/proc/<pid>/stat` `utime` + `stime` delta (user/sys/total ms) and
     `cpu_pct = cpu_ms / wall_ms * 100` (can exceed 100% on multi-core
     runners; it is server-process CPU, not MCP child process CPU).
5. Verifies all 8 image tool results, 8 distinct completed subagent jobs,
   the 8 synthetic completion notices, skill/plugin/MCP tool results, and
   the plugin/skill inventory before printing one TSV header + data row.

Reproduce locally after a release build:

```sh
python3 scripts/bench-workload.py --bin target/release/opencode-rust
scripts/bench-readme.sh   # runs release bench + workload, rewrites README section
```

Caveats: the mock provider stubs model latency/token usage, so this measures
server-side request serialization, tool execution, context retention, plugin
hook/QuickJS overhead, image read/externalization, MCP call overhead, and
subagent session/wake handling — not provider network or model compute time.
Image fixtures are synthetic PNG-signature files of fixed byte size (the read
tool base64-encodes them without decoding pixels). Numbers are single-run on
shared CI runners; compare trends, not exact values.

## Results — 2026-12-12

Single run, one machine, sequential curl (new connection per
request, loopback). Debug build — see caveat below.

| Metric | Value |
|---|---|
| Date (UTC) | 2026-12-12 16:13 |
| Binary | `target/debug/opencode-rust`, 13,857,008 bytes, sha256 `f2447994d44730b7c2f07172a64b12895480a0bc5039bc1972f406f8ea922b1c` |
| Host | Linux x86_64, AMD Ryzen 7 7840HS, 16 logical CPUs (`nproc`) |
| Port | 14201 |

Raw TSV from that run:

```tsv
idle_rss_kb	model_n	model_avg_ms	model_min_ms	model_max_ms	info_n	info_avg_ms	info_min_ms	info_max_ms	binary	port
13748	50	0.467	0.297	0.754	50	0.307	0.227	0.564	/home/user/projects/opencode-rust/target/debug/opencode-rust	14201
```

Headline:

- **Idle RSS: 13,748 KiB (~13.4 MiB)**
- **`/api/model`: 0.467 ms avg** (min 0.297, max 0.754, n=50 sequential)
- **`/api/info`: 0.307 ms avg** (min 0.227, max 0.564, n=50 sequential)

## Caveats

- **Debug build.** Binary is `target/debug/opencode-rust`. The dev
  profile in `Cargo.toml` sets `debug = 0`, `incremental = false`,
  but `opt-level` stays at the Cargo default (0) for dev, so this is
  unoptimized code. Do not compare these latencies against a
  `--release` build (profile.release: opt-level 3, fat LTO,
  codegen-units 1, panic abort, strip) without re-running the bench.
- Endpoints measured are trivial local handlers
  (`/api/model` serializes the in-memory catalog; `/api/info`
  returns static-ish info). No provider/network/tool work is
  exercised; streaming/tool-loop latency is unmeasured here.
- Latency is client-observed `curl` wall time for sequential
  requests on loopback, including curl process startup per request
  (fork+exec dominates at sub-ms scale). It is a smoke/regression
  signal, not a throughput benchmark — no concurrency, no warm-up
  separate from readiness poll, single sample run.
- RSS is `ps` resident set at idle, just after readiness, before
  load. It excludes page cache and does not measure peak RSS under
  load, nor growth over a long session (sessions/messages are held
  in memory — see `docs/REVIEW.md`).
- Numbers are one run on one developer machine under unknown
  background load; treat ±50% swings at this scale as noise.

## What would make this comparable

- Re-run against a `--release` binary (`OPENCODE_RUST_BIN=...`)
  on a quiet machine, a few times, and record all runs.
- Add a payload-size column and a concurrent mode before drawing
  throughput conclusions.
- Track idle RSS trend: the in-memory session/message store grows
  with use, so idle-after-load RSS matters more than cold idle RSS.

## Round 4 — 2026-12-12 16:49 UTC

Same harness (`scripts/bench.sh`, sequential curl, n=50/endpoint),
run twice back-to-back on port 14612 (`BENCH_PORT=14612`; script
default is 14201) against the existing debug binary — no rebuild
(task constraint: main session does the release build later).

| Metric | Value |
|---|---|
| Date (UTC) | 2026-12-12 16:49 |
| Binary | `target/debug/opencode-rust`, 16,426,360 bytes, built 16:42 UTC, sha256 `0284d9a2c8db933d0a19421a9060bfc5101550577db769418b113ca1019f3508` |
| Host | Linux x86_64, 16 logical CPUs (`nproc`); load average 2.56 at bench time — machine not quiet (parallel round-4 agents, other debug instances running) |

Raw TSV, both runs:

```tsv
idle_rss_kb	model_n	model_avg_ms	model_min_ms	model_max_ms	info_n	info_avg_ms	info_min_ms	info_max_ms	binary	port
89724	50	22.339	20.154	25.243	50	0.577	0.320	0.906	/home/user/projects/opencode-rust/target/debug/opencode-rust	14612
90116	50	20.927	18.493	26.734	50	0.486	0.246	0.973	/home/user/projects/opencode-rust/target/debug/opencode-rust	14612
```

Headline:

- **Rust idle RSS (debug, cold): 89,724 / 90,116 KiB (87.6 / 88.0 MiB)**
  — up from 13,748 KiB in the round-1 run above, and the binary grew
  13,857,008 → 16,426,360 bytes. Two runs agree within 0.5%, so this
  is a level shift in the current build, not noise.
- **`/api/model`: 22.339 / 20.927 ms avg** (was 0.467 ms round 1).
  Measured payload (separate probe, same binary): **258,054 bytes,
  415 models**. The handler clones the whole registry per request
  (`s.registry.models.clone()`, `src/main.rs:136`) and serializes it
  to `Value`; that clone+serialize of a now-large catalog in a debug
  (`opt-level 0`) build is the visible cost. Confirm on release.
- **`/api/info`: 0.577 / 0.486 ms avg** — essentially unchanged.

### TS server comparison (live service, not cold idle)

Local TypeScript service measured read-only via `/proc/<pid>/status`
(`ss` is not installed on this host; the listener was confirmed by
matching socket inode in `/proc/net/tcp` to pid 44369's fds):

- Process: `opencode serve --service` (Bun), pid 44369, listening on
  `127.0.0.1:49374`, 33 threads, elapsed 07:45:11 at last sample.
- `VmRSS` samples during the window: **966,572–987,732 KiB
  (944–965 MiB)**, drifting ±2% as the live service works;
  `VmHWM` (peak) **1,416,604 KiB (1.35 GiB)**.

That is ~10.8× the Rust cold-idle figure — but it is **not**
like-for-like: the TS number is a production service 7¾ hours into
real sessions, not a cold idle process. No cold-idle TS baseline was
taken (that would mean spawning a second TS server; not done here),
so do not quote an idle-vs-idle ratio from this. The honest claim is
narrower: current Rust debug cold idle is ~88 MiB, and the loaded TS
service it would replace is sitting near 1 GiB RSS / 1.35 GiB peak.

### Caveats (round 4, in addition to the section above)

- **Debug build, as before.** All latencies are `opt-level 0`.
- **Machine not quiet.** Load average 2.56, parallel subagents and
  two other `opencode-rust` debug instances were running. The
  0.4 MiB RSS agreement and 7% model-latency agreement between runs
  suggest the level is real, but absolute ms values carry load noise.
- **Source moved after the bench.** Parallel round-4 edits landed
  in `src/storage.rs`, `src/routes_misc.rs`, and `src/session.rs`
  minutes after the bench run. Numbers above describe binary sha256
  `0284d9a2…` (built 16:42 UTC), not a build of the current tree.
- `/api/model` payload is per-request work now: 258 KiB response
  generated from a full registry clone each call. Any future
  "model latency" comparisons must note catalog size.
- TS RSS is one live sample series on one machine; `VmRSS` of a
  working Bun service is a moving target (±2% seen in minutes).

## Round 4 release (2026-12-12, target/release, sha 6500c7734b52...)

scripts/bench-release.sh --skip-build (after cache fix): idle RSS 88,652 KiB, startup 591 ms,
/api/model avg 2.72 ms p95 3.35 ms (pre-serialized cached body; was 6.87 ms with per-request deep clone),
/api/info avg 0.15 ms. Binary 7,679,320 B (LTO fat, stripped).

Cold TS baseline (same machine, `opencode serve --port 14205`, idle after /api/info 401):
VmRSS 133,508 KiB. Ratio cold-idle: Rust ~1.5x lower RSS, startup sub-second both.
Loaded TS service (7h45m uptime, real workload): 944-965 MiB — not like-for-like, do not quote as baseline.

MALLOC_ARENA_MAX=1: 84,940 KiB (marginal). Remaining RSS is startup catalog parse retention
(415 models from models.dev) + runtime; acceptable for now, revisit with lazy catalog loading.

## Round 6 — 2026-12-12 17:18 UTC (lazy-startup probe, pre-round6 binary)

Probe (bash + curl + `date +%s%N` + `ps -o rss=`, no cargo build):
existing release binary spawned briefly on own port `14824` with a
throwaway DB/dir under `/tmp/opencode/`, killed after each run
(verified: no listener left). Startup = spawn → first `/api/info`
200, tight poll with no sleep (curl fork-paced, ~2 ms/attempt).
Idle RSS sampled 0.2 s after first 200. `/api/model` measured
immediately at startup (n=10 sequential `time_total`), then polled
every 0.25 s until `data` length >10 or 8 s from spawn, then n=20.
Three spawns total: 1 detailed + 2 quick (startup/RSS/first model).
Python was used only to cross-check `len(data)` on saved payloads
(415, matches the `"modelID":` count).

| Metric | Value |
|---|---|
| Date (UTC) | 2026-12-12 17:18 |
| Binary | `target/release/opencode-rust`, 7,679,320 bytes, mtime 2026-12-12 21:06:59 +0400, sha256 `6500c7734b5203806b5bbb6adaf76c69de88b6500d6922d03959ea9e93b61242` |
| Host / load | Linux x86_64, 16 logical CPUs; load average 2.83 / 2.06 / 1.83 — machine not quiet (parallel round-6 agents) |
| Port | 14824 (own port, throwaway DB/dir per run) |

Startup and idle RSS (3 spawns):

| Run | Spawn → first `/api/info` 200 | Poll attempts | Idle RSS (0.2 s after ready) |
|---|---|---|---|
| run1 (detailed) | 570.499 ms | 267 | 87,512 KiB |
| run2 | 562.054 ms | 257 | 86,592 KiB |
| run3 | 551.861 ms | 252 | 90,880 KiB |

`/api/model` (run1 detailed; payload 314,209 bytes, 415 models in
every sample):

- **Immediate (n=10): avg 3.020 ms, min 2.667, max 4.084**
  (first request 3.095 ms). Every sample already carried the full
  415-model catalog — no 3-model fallback phase was observable.
  Run2/run3 first requests agreed: 5.802 ms / 3.228 ms, both
  314,209 bytes, 415 models.
- **Poll:** first poll already >10 models, at 848.180 ms after
  spawn (that timestamp includes the 0.2 s RSS sleep and the 10
  immediate requests before polling started, so it is **not** a
  refresh-duration measurement; in this binary the refresh had
  already completed before the first model response).
- **Post-poll phase (labelled "after refresh", same population):
  n=20 avg 2.946 ms, min 2.594, max 4.505.** RSS after the model
  traffic: 92,840 KiB (after immediate), 92,868 KiB (after poll
  phase) in run1.

### Interpretation — no lazy-startup improvement measured here

- **Startup 552–570 ms reproduces the round-4 release figure
  (591 ms) within load noise; the ~50–150 ms bind-first target was
  NOT observed.** This binary does not contain the lazy path:
  sha `6500c773…` was built 21:06:59 +0400 from the `ec0a721`-era
  tree, where `catalog::refresh` was awaited before
  `TcpListener::bind` (`ec0a721:src/main.rs:761` await, `:811`
  bind). HEAD (`987f744`, committed 21:15:53 +0400, after the
  binary was built) moves the refresh into a `tokio::spawn`
  background task before bind (`src/main.rs:875–899`, bind `:942`)
  with the 3-model fallback catalog (`src/catalog.rs:33`,
  `src/providers/mod.rs:442`) served in the meantime. The
  first-model-already-415 behaviour above corroborates the
  await-before-bind archaeology.
- **Fallback-phase `/api/model` latency remains UNMEASURED.**
  The immediate and post-poll samples above are the same
  already-refreshed population (415 models / 314,209 bytes), so
  do not quote 3.020 ms vs 2.946 ms as a fallback-vs-live
  comparison — they are two samples of one phase.
- Idle RSS 86,592–90,880 KiB (~5% spread) is the same level as
  the round-4 release figure (88,652 KiB); this probe says
  nothing about RSS after the round-6 rebuild (background refresh
  may shift when catalog memory is retained, not whether).
- Main session must rebuild `--release` from the current tree and
  re-run this exact probe. Only then can the bind-first claim be
  tested: expected signatures are startup ≪ 550 ms, first
  `/api/model` returning the small fallback catalog (3 models),
  then `len(data) > 10` (full live catalog) appearing on a later
  poll within the 8 s window.

### Caveats (round 6 probe)

- **Pre-round6 / pre-HEAD binary.** All numbers describe sha
  `6500c773…` only, not a build of the current tree. No cargo
  build was run for this probe (task constraint).
- Live models.dev catalog at probe time: 415 models, 314,209-byte
  payload (round-4 debug measured 258,054 bytes / 415 models —
  catalog/serialization drift between snapshots; do not compare
  byte counts across dates).
- Startup includes curl process spawn per poll attempt
  (fork-paced quantization ~2 ms) and engine/DB/config init
  before bind; it is a client-observed spawn→200 wall time.
- Machine under parallel-agent load; treat ±10% swings as noise.
  Only run1 got the full immediate/poll/post-poll treatment;
  runs 2–3 confirm startup/RSS/first-model only.

## Round 8 — 2026-12-12 17:37 UTC (debug binary, bind-first probe)

Docs-only probe, no cargo build. Existing debug binary
spawned briefly on own port `15019` (throwaway
DB/dir under `/tmp/opencode/` per run, killed after every spawn;
port verified free — `000` — after each run and at the end).
Startup = spawn → first `/api/info` 200, tight poll with no
sleep, `date +%s%N` timestamps. Primary protocol (3 warm-cache
spawns, mirroring round 6): idle RSS 0.2 s after ready, immediate
`/api/model` burst n=10, wait until spawn+3 s (probe), after-3s
burst n=10, RSS after model traffic. One supplementary
cold-cache spawn (empty throwaway `XDG_CACHE_HOME`, tight
model loop from ready) was added because the warm host showed
no fallback phase at all — see Interpretation.

| Metric | Value |
|---|---|
| Date (UTC) | 2026-12-12 17:37 (warm runs) / 17:38 (cold probe) |
| Binary | `target/debug/opencode-rust`, 20,532,896 bytes, mtime 2026-12-12 21:34:32 +0400 (17:34:32 UTC), sha256 `655f5738740569abd45f31afb6c5edbf85aee53e846c95e0a69d8193fe10301d` (identical before and after the probe) |
| Host / load | Linux x86_64, 16 logical CPUs; load average 1.20 / 1.71 / 1.73 at probe start — machine not quiet (parallel round-8 agents) |
| Port | 15019 (own port, throwaway DB/dir per run) |

**Stale-binary caveat (load-bearing):** HEAD `c53685f5…` was
committed 21:36:00 +0400, *after* this binary was built
(21:34:32 +0400), and the worktree was dirty with parallel
round-8 edits throughout the probe. Every number below
describes sha `655f5738…` only, not a build of the current
tree. Main session must rebuild and re-run before quoting
against HEAD.

Startup and RSS, warm cache (3 spawns):

| Run | Spawn → first `/api/info` 200 | Poll attempts | Idle RSS (0.2 s after ready) | RSS after model traffic |
|---|---|---|---|---|
| run1 | 38.683 ms | 14 | 31,460 KiB | 115,876 KiB |
| run2 | 38.232 ms | 14 | 31,276 KiB | 113,844 KiB |
| run3 | 41.052 ms | 14 | 31,316 KiB | 116,076 KiB |

`/api/model`, warm cache (every sample in both phases:
314,208 bytes, 415 models; run1 immediate and after-3s
payloads byte-identical):

| Run | Immediate n=10 avg/min/max | After 3 s n=10 avg/min/max |
|---|---|---|
| run1 | 0.756 / 0.544 / 1.123 ms | 0.756 / 0.497 / 1.050 ms |
| run2 | 0.837 / 0.525 / 1.887 ms | 0.861 / 0.615 / 1.345 ms |
| run3 | 0.907 / 0.744 / 1.182 ms | 0.815 / 0.622 / 1.205 ms |

Cold-cache supplementary probe (1 spawn, empty
`XDG_CACHE_HOME`, tight sequential `/api/model` loop from
ready until the payload size jumped, then a post-transition
burst n=10):

- **Startup 6.149 ms** (2 poll attempts) — no disk-cache parse
  on the pre-bind path (see Interpretation); do not substitute
  this for the primary warm figure above.
- **Fallback phase: requests 1–175, 3 models, 2,276 bytes**,
  from 10.972 ms to 760.893 ms after spawn;
  **latency avg 0.668 ms, min 0.466, max 1.456 (n=175)**.
- **Transition:** first live-catalog response was request 176
  at **764.848 ms after spawn** (0.672 ms, 314,213 bytes,
  415 models).
- **Live phase (post-transition burst): avg 0.660 ms, min
  0.546, max 0.956 (n=10)**, 314,213 bytes each.
- RSS: 19,140 KiB at ready (fallback only) → 101,356 KiB after
  the transition loop → 101,972 KiB after the burst.

### Interpretation

- **Bind-first startup is real in this binary: 38–41 ms warm**
  (6.149 ms cold-cache), versus 552–570 ms for the round-6
  release probe and 591 ms in round 4 — roughly a 14× drop,
  far outside load noise. This matches the current tree's
  structure (`src/main.rs:1195` `tokio::spawn` of
  `catalog::refresh_loop`, bind at `src/main.rs:1250`), but
  per the stale-binary caveat it is evidence about sha
  `655f5738…`, not about HEAD.
- **Warm "immediate" is the disk-cached catalog, not the
  fallback.** Before bind, startup replaces the fallback
  registry with `catalog::load_cached_models()` when the
  cache file (`~/.cache/opencode-rust/models.json`) is
  non-empty (`src/main.rs:1148–1152`); that cache existed on
  this host. So the warm immediate-vs-after-3s rows above are
  two samples of one already-full population (identical
  size/count; run1 byte-identical) — do not quote them as a
  fallback-vs-live comparison.
- **True fallback-vs-live latency is a wash.** Cold-cache
  probe: fallback 0.668 ms (2,276 bytes, 3 models) vs live
  0.660 ms (314,213 bytes, 415 models) — a 138× payload
  difference with no measurable latency difference, because
  both phases serve the pre-serialized `models_json` body
  (`src/main.rs:1171–1173`; updated after refresh at
  `src/catalog.rs:942–946`) and sub-ms loopback curl time is
  fork/exec-dominated. The bind-first win measured here is
  availability (listener answering in ~6–41 ms, full catalog
  at ~765 ms cold), not `/api/model` latency.
- **The ready+0.2 s RSS sample now lands mid-refresh and
  under-reads steady state.** Warm: 31,276–31,460 KiB at
  ready+0.2 s, but 113,844–116,076 KiB after model traffic;
  cold: 19,140 KiB at ready (fallback only), 101,356 KiB
  after the transition. Do not quote ~31 MiB as steady idle
  RSS for this design — post-refresh RSS is ~101–116 MiB in
  debug, same level as round-4 figures from different
  binaries (88 MiB debug cold / 88,652 KiB release). Likely
  mechanism: background refresh fetches, parses, merges,
  clone-replaces and re-serializes the catalog
  (`src/catalog.rs:936–946`) and the allocator retains the
  transient peak — plausible, not proven by this probe.
  Corollary: `scripts/bench.sh` samples idle RSS 0.2 s after
  ready, which under the lazy design no longer means
  "catalog retained"; the main session should re-benchmark
  RSS after refresh settles before quoting idle figures.

### Caveats (round 8 probe)

- **Debug build (`opt-level 0`), stale vs HEAD/worktree** —
  see the caveat table above. No cargo build was run.
- Warm spawns used the host's real disk cache (their
  background refresh rewrote `~/.cache/opencode-rust/models.json`
  during the probe); the cold spawn used a throwaway
  `XDG_CACHE_HOME` and did not touch the user's cache. The
  38–41 ms warm startup includes the pre-bind cache load;
  the 6.149 ms cold figure excludes it.
- Fallback duration (~765 ms to first live response, cold)
  is one sample on one machine with a live models.dev fetch;
  it will vary with network. Warm-cache hosts may never
  expose a fallback phase at all.
- Latencies are sequential-curl `time_total` on loopback,
  new connection per request, including curl process spawn;
  n=10 per warm phase (differences ≤0.1 ms are noise), n=175
  for cold fallback. Machine under parallel-agent load.
- RSS is `ps` resident set at the stated instant only; no
  peak-RSS or growth-over-session measurement here.

## Round 19-6 — 2026-12-13 05:53 UTC (release, rusqlite 0.44 + tokio trim)

Run under the shared build lock, sequential, no source edits:

```
flock -w 1800 /tmp/opencode/cargo-bench.lock \
  env CARGO_BUILD_JOBS=2 nice -n 10 scripts/bench-release.sh
```

Build: `Finished release profile [optimized] target(s) in 1m 10s`
(256 warnings, no errors). Host: AMD Ryzen 7 7840HS, 16 logical CPUs;
load average 3.81 / 1.66 / 0.69 around the run (machine busy).
Warm user catalog cache (`~/.cache/opencode-rust/models.json` was
present; the script does not override `XDG_CACHE_HOME`).

Exact stdout:

```
idle_rss_kb	startup_ms	model_n	model_avg_ms	model_p95_ms	model_min_ms	model_max_ms	info_n	info_avg_ms	info_p95_ms	info_min_ms	info_max_ms	binary_size_bytes	binary_sha256	binary	port	build_jobs	skip_build
26848	57.346	100	0.765	0.994	0.539	1.409	100	0.561	0.728	0.375	0.891	10026488	7f5584e2f1b9b8d4c02fe7a1b05b2aa3a038ae849bc0c3793e4adae296145e70	/home/user/projects/opencode-rust/target/release/opencode-rust	14201	2	0
```

Comparison to prior recorded figures (rusqlite bench: 22.6 MiB idle
RSS, ~59 ms startup, ~3 ms `/api/model` avg, 9,951,864 B binary):

| Metric | Prior recorded | Round 19-6 | Delta |
|---|---|---|---|
| Idle RSS (0.2 s after ready) | 22.6 MiB (23,142 KiB) | 26,848 KiB (26.2 MiB) | +3,706 KiB (+16.0%) |
| Startup (spawn → first `/api/info` 200) | ~59 ms | 57.346 ms | −1.7 ms (−2.8%) |
| `/api/model` avg, n=100 | ~3 ms (r12) | 0.765 ms | −2.235 ms (−74.5%) |
| `/api/model` p95 / min / max | — | 0.994 / 0.539 / 1.409 ms | — |
| `/api/info` avg, n=100 | — | 0.561 ms | — |
| Binary size | 9,951,864 B | 10,026,488 B | +74,624 B (+0.75%) |
| Binary sha256 | — | `7f5584e2…` | — |

Interpretation:

- **Startup is unchanged/noise-level** at ~57 ms vs ~59 ms; both are
  the lazy bind-first path with a warm cache.
- **`/api/model` is sub-millisecond** (0.765 ms avg), well below the
  r12 ~3 ms figure. Both serve the pre-serialized body; the gap is
  large enough to be more than curl noise, but this run was not
  repeated, so treat the size of the improvement as unconfirmed.
- **Binary grew ~75 KB** (+0.75%) with rusqlite 0.44 + tokio trim
  relative to the prior 9,951,864 B build.
- **The 26.8 MiB idle RSS is a pre-refresh sample, not steady state.**
  The benchmark samples 0.2 s after ready, before the background
  catalog refresh lands. Round 8 already warned about this.

Steady-state follow-up probe (same binary, own port 14299, throwaway
DB/dir, and a **copy** of the user catalog cache so the real cache was
not touched):

| Instant | RSS |
|---|---|
| ready | 26,936 KiB |
| +0.2 s | 27,532 KiB |
| +2 s / +5 s / +10 s | 110,976 KiB |
| after settle, `/api/model` | 314,200 B, 415 models, 1.99 ms (single sample) |

So post-refresh steady idle is **110,976 KiB (~108.4 MiB)**, ~4.1×
the benchmark's idle figure and consistent with the round-8
post-refresh observation (~101–116 MiB in debug). Do not quote
26.2 MiB as steady idle RSS for this design. The +3.6 MiB delta vs
the prior 22.6 MiB figure is measured at the same pre-refresh instant,
so it is a like-for-like comparison of the startup phase, not of
steady state.

Caveats:

- Single benchmark run; latencies are n=100 sequential curl
  `time_total` on loopback, new connection and curl process spawn per
  request; differences below ~0.1 ms are noise.
- Machine was under parallel-agent load (load average above); absolute
  ms values carry some noise.
- The bench does not record payload size or model count; the probe's
  314,200 B / 415 models is the only payload evidence here.
- RSS is `ps` instantaneous resident set; no peak-RSS or leak check.
- No source files were modified for this round; this section is the
  only change.

## Round 19 catalog memory fix (2026-12-13)

Streaming typed parse of the models.dev payload (`IgnoredAny` for
non-target providers) replaces the full `serde_json::Value` tree; see
`docs/r19-memory.md`. Measured steady idle with the 415-model cache
(post-refresh, flat over 24 s):

| Build | Before | After |
|---|---|---|
| debug | 118.4 MiB | 44.4 MiB (44,388 KiB) |
| release | 109.3 MiB | 32.7 MiB (32,732 KiB) |

`/api/model` still serves 415 models; equivalence tests pin streaming
vs value parse output.

## Round 20-8 — 2026-12-13 07:04 UTC (release, HEAD `fcaf08a`)

Release binary rebuilt under the shared build lock (existing binary
was stale by mtime: built 10:58:13 +0400, HEAD `fcaf08a` committed
11:00:31 +0400, `src/` files newer). Rebuild output was
byte-identical to the existing binary (sha256 unchanged), so the
measurements below describe that sha, rebuilt 11:04:36 +0400:

```
flock -w 1800 /tmp/opencode/cargo-bench.lock \
  env CARGO_BUILD_JOBS=2 nice -n 10 cargo build --release
# Finished release profile in 2m 45s; 10,381,688 B, sha256 (unchanged)
```

Host: AMD Ryzen 7 7840HS, 16 logical CPUs. **Load average 13–14.4
during measurement** (parallel round-20 agents), versus
3.81 / 1.66 / 0.69 for the round 19-6 run — absolute latencies this
round carry heavy load noise (see Caveats). See `docs/r20-perf.md`
for the summary.

CI benchmark: the `bench` workflow (`.github/workflows/bench.yml`)
runs `scripts/bench-release.sh` (release build, 6 jobs) on every push to
`main` via `scripts/bench-readme.sh` and bot-commits the fresh numbers
into the README "CI release benchmark" section. Runner hardware varies
per run — trend signal only, never comparable to the local tables here.
Local validation of the script (2026-12-15, this host, release binary
from current HEAD): startup 57.5 ms (50 ms poll), idle RSS 29.7 MiB,
`/api/model` 0.357 ms avg, `/api/info` 0.237 ms avg (n=100 sequential
curl each), binary 27.4 MiB.

Canonical bench (`scripts/bench-release.sh --skip-build` under the
same flock, own port `15421`, warm real user cache), two runs:

```tsv
idle_rss_kb	startup_ms	model_n	model_avg_ms	model_p95_ms	model_min_ms	model_max_ms	info_n	info_avg_ms	info_p95_ms	info_min_ms	info_max_ms	binary_size_bytes	binary_sha256	binary	port	build_jobs	skip_build
23776	60.119	100	2.295	4.159	1.677	10.824	100	1.785	1.986	1.582	3.516	10381688	b7df703bbb994840ef159cec7a610cbe81907cf58414c4b7ab44027943d9b644	/home/user/projects/opencode-rust/target/release/opencode-rust	15421	2	1
23716	67.852	100	2.753	3.804	2.270	5.635	100	2.733	4.011	2.130	6.783	10381688	b7df703bbb994840ef159cec7a610cbe81907cf58414c4b7ab44027943d9b644	/home/user/projects/opencode-rust/target/release/opencode-rust	15421	2	1
```

Steady-state probe (same binary, own port `15422`, throwaway DB/dir,
`XDG_CACHE_HOME` pointed at a **temp copy** of the user cache —
314,134 B, 415 models — so the real cache was not touched by this
probe; tight no-sleep poll for startup, then RSS/model samples, then
n=100 latency after settle):

| Instant (from spawn) | RSS | `/api/model` |
|---|---|---|
| First `/api/info` 200 | 23,000 KiB | — |
| +0.2 s sample (300.688 ms elapsed incl. 1 model req) | 24,320 KiB | 314,207 B, 415 models, 2.590 ms (single) |
| 2,303.253 ms | 33,276 KiB | 314,207 B, 415 models |
| 5,364.242 ms | 33,760 KiB | 314,207 B, 415 models |
| 10,446.438 ms → 25,628.400 ms (4 samples) | 34,440 KiB (flat) | 314,207 B, 415 models (every sample) |
| After n=100 bursts (+2 s) | 34,444 KiB | 314,207 B, 415 models, 2.275 ms (single) |

- Startup (tight poll, 5 attempts): **31.653 ms** spawn → first
  `/api/info` 200. Not directly comparable to the bench figure,
  whose 50 ms sleep poll quantizes upward.
- Post-settle latency, n=100 sequential curl each (same probe
  spawn): `/api/model` **avg 2.505 ms**, p95 3.346, min 2.047,
  max 4.356; `/api/info` **avg 2.403 ms**, p95 3.358, min 1.889,
  max 5.038.

Comparison vs the round 19-6 / post-streaming figures:

| Metric | Prior recorded | Round 20-8 | Delta |
|---|---|---|---|
| Startup (`bench-release.sh`, 50 ms poll) | 57.346 ms | 60.119 / 67.852 ms | +2.773 ms (+4.8%) / +10.506 ms (+18.3%) — within one poll quantum + load |
| Startup (tight poll, probe) | — | 31.653 ms | method differs, do not diff against row above |
| Pre-refresh idle RSS (+0.2 s, bench) | 26,848 KiB | 23,776 / 23,716 KiB | −3,072 / −3,132 KiB (−11.4% / −11.7%) |
| Steady idle RSS (post-refresh) | 32,732 KiB ("32.7 MiB"; 31.96 MiB at KiB/1024) | 34,440 KiB (33.63 MiB), flat 10.4–25.6 s | +1,708 KiB (+5.2%) |
| `/api/model` avg, n=100 (bench) | 0.765 ms | 2.295 / 2.753 ms | ×3.00 / ×3.60 — load-confounded, see below |
| `/api/model` avg, n=100 (post-settle probe) | 0.765 ms | 2.505 ms | ×3.27 — same caveat |
| `/api/info` avg, n=100 (bench) | 0.561 ms | 1.785 / 2.733 ms | ×3.18 / ×4.87 — elevated equally, see below |
| Binary size | 10,026,488 B (r19-6) | 10,381,688 B (9.9007 MiB) | +355,200 B (+3.54%) |
| Binary sha256 | `7f5584e2…` (r19-6) | `b7df703b…` (above; identical pre/post rebuild) | — |
| Catalog payload | 314,200 B, 415 models | 314,207 B, 415 models | +7 B, same count |

Interpretation:

- **Steady-state memory held.** Post-refresh RSS is flat at
  34,440 KiB over 15 s of samples (and unchanged after the n=100
  bursts), +5.2% versus the post-streaming-parse 32,732 KiB figure —
  single-spawn probe under load 13+, so treat this as "held, within
  noise" rather than a confirmed +5% regression. The streaming
  parse win (release 109.3 → ~32–34 MiB) is intact; the pre-fix
  ~108 MiB level does not recur.
- **Latency deltas are not attributable to the endpoints.** Both
  `/api/model` and the trivial `/api/info` rose ~3–5× over round
  19-6, and the two bench runs disagree with each other by ~20%.
  With load average 13–14.4 (16 CPUs nearly saturated by parallel
  agents) versus 3.81 under round 19-6, host load is the parsimonious
  explanation; no endpoint-specific regression can be claimed or
  ruled out from this round. Re-measure on a quiet machine before
  quoting latency either way.
- **Startup held.** Bench-method startup (60.119 / 67.852 ms vs
  57.346 ms) moves by less than one 50 ms poll quantum; the
  tight-poll spawn→200 is 31.653 ms. The bind-first lazy path is
  intact (warm cache serves the full 415-model catalog immediately;
  payload never showed a fallback phase in this probe).

Caveats:

- **Machine heavily loaded** (load average above). This is the
  dominant caveat for every latency number in this section.
- Numbers describe binary sha256 `b7df703b…` (mtime 11:04:36 +0400,
  byte-identical to the 10:58:13 +0400 build it replaced). The
  worktree was dirty with parallel round-20 edits by 11:06 +0400
  (`src/catalog.rs` / `src/tools.rs` mtimes after the binary), so
  do not quote these figures against later trees without a rebuild.
- Steady RSS is one probe spawn; bench RSS is two runs at the
  pre-refresh instant only. Latencies are sequential curl
  `time_total` on loopback, new connection + curl process per
  request, n=100 per endpoint per run.
- The probe spawn used a temp `XDG_CACHE_HOME` copy (real cache
  untouched, still 415 models after); the two `bench-release.sh`
  runs used the real warm cache, whose background refresh may have
  rewritten it.
- Port verified free (`000`) after the probe spawn was killed.
  No source files were modified for this round.

## Round 20 Arc interning (2026-12-13)

`ModelInfo` JSON fields (`settings`/`capabilities`/`cost`/`limit` as
`Arc<Value>`, `variants` as `Arc<[Value]>`, `headers` as
`Arc<BTreeMap<..>>`) plus a catalog intern pass sharing identical
values across the 415 models. Quiet-tree release measurement (temp
XDG cache copy, identical method): steady idle **21,940 KiB
(~21.4 MiB)**, flat ready -> +10 s, 415 models. Progression:
109.3 MiB (full Value parse) -> 32.7 MiB (streaming parse) ->
21.9 MiB (Arc interning).

## `/api/info` latency re-run — 2026-12-13 16:56 UTC (release, sha `d7733553…`)

Scope: refresh only the `/api/info`, n=100 sequential `curl` figure
quoted in `README.md` (was "~4 ms avg"). Canonical harness;
release binary rebuilt (existing binary was stale vs `src/`):

```
BENCH_PORT=15431 flock -w 1800 /tmp/opencode/cargo-bench.lock \
  env CARGO_BUILD_JOBS=2 nice -n 10 scripts/bench-release.sh
# Finished release profile in 1m 34s; then repeated with --skip-build
```

Host: AMD Ryzen 7 7840HS, 16 logical CPUs; load average
2.01 / 3.98 / 4.74 at start, 3.09 / 3.57 / 4.50 before run 1,
2.84 / 3.51 / 4.47 after run 2 — machine not quiet (Brave, other
OpenCode servers). Warm catalog cache present (314,139 B).

Raw TSV, both runs (identical binary):

```tsv
idle_rss_kb	startup_ms	model_n	model_avg_ms	model_p95_ms	model_min_ms	model_max_ms	info_n	info_avg_ms	info_p95_ms	info_min_ms	info_max_ms	binary_size_bytes	binary_sha256	binary	port	build_jobs	skip_build
16644	63.935	100	5.904	6.994	4.912	10.069	100	5.521	6.545	4.679	7.137	11725688	d77335536745406618221392615c75e26723eca50c20d6953d6af34c3fbecba2	/home/user/projects/opencode-rust/target/release/opencode-rust	15431	2	0
16636	63.043	100	5.970	6.897	4.916	7.664	100	5.559	6.463	4.258	7.308	11725688	d77335536745406618221392615c75e26723eca50c20d6953d6af34c3fbecba2	/home/user/projects/opencode-rust/target/release/opencode-rust	15431	2	1
```

| `/api/info`, n=100 sequential curl | Run 1 | Run 2 |
|---|---:|---:|
| avg | **5.521 ms** | **5.559 ms** |
| p95 | 6.545 ms | 6.463 ms |
| min / max | 4.679 / 7.137 ms | 4.258 / 7.308 ms |

Runs agree within 0.7% on avg. Model/startup/RSS columns above are
provenance only (pre-refresh RSS sample; not re-quoted in README).

Settled-server probe (same binary, own port `15432`, throwaway
DB/dir, killed after; port verified free): immediate n=100 curl
avg **5.772 ms** (p95 6.769, min 4.600, max 7.371), and after +3 s
settle avg **5.694 ms** (p95 6.456, min 4.714, max 7.352) —
curl `%{time_connect}` avg 0.045–0.047 ms vs
`%{time_starttransfer}` avg 5.675–5.752 ms, so the time is
server/TTFB-side, not connect. Python `http.client` keep-alive
n=100 after settle: avg **4.409 ms** (p95 6.076, min 3.267,
max 6.627). `curl --version` fork proxy: 1.633 ms/run. So the
~5.5 ms figure is not a startup-phase or curl-spawn artifact on
this host at this time.

Caveats:

- **Load-contaminated absolutes.** Load average ~3 (5-min 3.5–4.7)
  during measurement. Quiet-machine rounds recorded 0.15 ms
  (round 4 release) and 0.561 ms (round 19-6) for the same
  endpoint/method; the same-day README measurement recorded
  ~4 ms Rust vs 0.62 ms authenticated TypeScript. This re-run
  supersedes the Rust figure only (~5.5 ms); no regression claim
  either way from load-differing runs.
- Latencies are sequential curl `time_total` on loopback, new
  connection + curl process per request, n=100 per run.
- Binary sha256 `d7733553…` (11,725,688 B) rebuilt from the clean
  tree at HEAD `a8a8651`; this section + README are the only
  changes.

Root cause (follow-up, 2026-12-13 16:59 UTC) — **not load, and not
the `/api/info` handler** (trivial, `src/main.rs:146`; `/api/model`
and the 404/SPA fallback measured the same ~6 ms through the same
middleware). Same binary, same host, load average 1.6–2.2:

| Condition | `/api/info` curl avg, n=100 |
|---|---:|
| Real global config, `TMPDIR` unset | 5.938 ms |
| Real global config, `TMPDIR`=empty dir | **0.147 ms** |
| `OPENCODE_RUST_GLOBAL_CONFIG_DIR=~/.config/opencode`, `TMPDIR` unset | **0.146 ms** |
| Empty global config (earlier probe) | 0.108 ms (keep-alive 0.059 ms) |

TypeScript `opencode serve` on the same host at the same time:
0.287 ms avg (unauthenticated 401). Per-request path:
`cors_and_site_middleware` (`src/main.rs:2256`) calls
`config::cors_origins` on **every** request →
`config_documents` → `resolved_global_config_dir` →
`find_shim_global_dir` (`src/config.rs:170`), which recursively
walks `temp_dir()` (depth ≤6, budget 20,000 dirs, skipping
`node_modules`/`.git`/`target`) hunting the most-recently-touched
`.../global/` shim dir. `/tmp` held 5,945 dirs at depth ≤6
(13,078 top-level entries; `/tmp/opencode` alone 8,523) from
parallel test/bench temp dirs. Shim search landed in `0b4e6c5`
(round-4, 2026-12-12), wired per-request in `ac26806` (round-9);
its cost grows with `/tmp` debris — explaining 0.15 ms (round-4)
→ 0.561 ms (round-19-6) → ~4 ms (README) → 5.52 ms now.
Fix direction (not applied, shim freshness is documented debt —
`docs/r3-config-notes.md`): cache the resolution
(`OnceLock`/TTL) or memoize `cors_origins` in `AppState`.
`scripts/bench-release.sh` sets neither `TMPDIR` nor
`OPENCODE_RUST_GLOBAL_CONFIG_DIR`, so the quoted 5.5 ms is a
dirty-`/tmp` measurement.

Fix applied (2026-12-13 17:06 UTC) — shim resolution cached in
`src/config.rs` (`SHIM_GLOBAL_CACHE`, `Mutex<Option<…>>`):

- Only the *walk* is cached (`find_shim_global_dir_uncached` is the
  former body verbatim); `cors_origins` values are **not** memoized —
  config files are still re-read per request, as before.
- A hit requires: unchanged roots + real-global path (env inputs),
  unchanged mtime on every temp root, and age < 1 s TTL. Upstream
  tests create/dispose `<mkdtemp>/global` directly under a temp root,
  which updates the root mtime, so the next test's discovery rescans
  immediately; root mtimes are sampled before the scan so mid-scan
  changes also rescan next call. The scan runs under the lock (one
  walk shared by concurrent first requests).
- `routes_misc::find_shim_global_config` (duplicate walk, config-PATCH
  only) deleted; `pick_global_config_file` now delegates to
  `config::resolved_global_config_dir` + `config_file_in_dir`
  (identical jsonc-then-json preference).

Verification (same dirty `/tmp`, `TMPDIR` unset throughout):

| Probe | Before | After |
|---|---|---|
| Release `/api/info`, n=100 seq. curl (repro, pre-fix binary) | 6.428 ms (empty-`TMPDIR` control: 0.168 ms) | — |
| Release `scripts/bench-release.sh` (canonical) | 5.521 / 5.559 ms | **0.147 ms avg** (p95 0.232, min 0.094, max 0.317); `/api/model` 0.301 ms avg (p95 0.461) |
| Debug `/api/info`, n=100 | — | 0.476 ms (empty-`TMPDIR` control: 0.532 ms) |
| Release keep-alive, n=300 `http.client` | 3.0 ms (earlier sha) | **0.092 ms avg** (p95 0.102; max 8.017 = first-request scan) |

Release binary: 11,723,512 B, sha256 `d165efdc…`, startup 63.549 ms
(bench poll), pre-refresh idle RSS 16,736 KiB.

Freshness (live probe, debug server started *before* the shim dir
existed): creating `/tmp/shimcase-15442/global/opencode.json` with
`experimental.env_secrets:true` + `cors:["https://shim.example"]`
made the very next `GET /api/experimental/flag` report
`env_secrets:true` and `GET /api/info` with that `Origin` return the
matching `Access-Control-Allow-Origin`; removing the dir restored
`env_secrets:false` on the next request. Tests: new `shim_global`
unit tests (cache-hit predicate + uncached scan), `config::` 70,
`official_config` 18, upstream runners `config` 9/9 + `env-secret`
1/1 (upstream-a), `flag` 5/5 (upstream-b) — all green.

## Round 42 addendum — 2026-12-13 17:35 UTC (release, sha `fa9b964b…`)

Post-r42 tree (link binding/keepalive/worker-files, VT checkpoints,
defect code mapping): `scripts/bench-release.sh` (BENCH_PORT=15451,
dirty `/tmp`, `TMPDIR` unset): startup 62.863 ms, pre-refresh idle RSS
17,080 KiB, `/api/model` 0.341 ms avg (p95 0.437, n=100), `/api/info`
**0.126 ms avg** (p95 0.165, n=100) — shim-cache fix holds.
Binary 12,590,152 B (sha256 `fa9b964b09774390ac09b897c16fc60470106caf3f39c81aa351530ac0818264`).
Delta vs 11,723,512 B pre-r42 includes all r42 features; the
alacritty_terminal VT emulator alone measured +152,128 B isolated
(docs/r42-vt-checkpoint.md §4). Upstream matrix re-run on the settled
pre-r42 tree: A 57/57 · B 42/42 · C 36/36 (docs/r42-matrix.md);
spot re-runs post-r42 (persistent-pty, browser-tunnel, config,
env-secret, flag, space) all PASS.

## Round 43 addendum — 2026-12-13 18:12 UTC (release, sha `fd00aea1…`)

Open decisions implemented: worker spawn leg (S1–S5minus drain),
Iroh transport adopted (MSRV 1.89→1.91, `panic="unwind"`),
permanent-code defect propagation. Canonical bench
(`scripts/bench-release.sh`, BENCH_PORT=15461, dirty `/tmp`):
startup 58.310 ms, pre-refresh idle RSS 27,900 KiB, `/api/model`
0.283 ms avg (p95 0.458, n=100), `/api/info` **0.176 ms avg**
(p95 0.287, n=100). Binary 23,586,976 B, sha256
`fd00aea1b856f66d6eda7672c439c59604ceb278a8d047d71dff3d83cc4800f4`.
Growth vs 12,590,152 B pre-r43 is dominated by Iroh (+~8 MB
isolated, docs/r42-iroh.md) plus unwind tables and all r43
features. Unit suite 1112 pass; official_experimental 50,
official_pty 72, socket 13, security 31, config 18 — 0 fail.
Upstream spots config 9/9, env-secret 1/1, flag 5/5 PASS.

## Round 44 addendum — 2026-12-13 13:28 UTC (release, sha `e3edcdbd…`)

Peer P1 dispatch, S4 drain/options, custom Iroh relays, worker
file-write endpoint, iroh status route/rtt. Bench
(`scripts/bench-release.sh`, BENCH_PORT=15471): startup 57.101 ms,
pre-refresh idle RSS 28,900 KiB, `/api/model` 0.281 ms avg (p95
0.422, n=100), `/api/info` **0.155 ms avg** (p95 0.198, n=100).
Binary 23,663,136 B, sha256
`e3edcdbdefe06821447e9e2264a08071984678375567ce88ae4836b2309f7845`.
Upstream: harness restored after tmpfs wipe (docs/r44-harness-restore.md),
full matrix A 57/57 · B 42/42 · C 36/36; machine-iroh.test.ts ungated
**12/12** (130 expects) against Rust Iroh endpoint — file stays
C-class NOT-RUN in the official ledger (TS-fixture legs), transport
interop proven (docs/r44-iroh-probe.md).

## Round 46 addendum — 2026-12-13 17:47 UTC (release, sha `0d67d8d9…`)

Peer P2 orchestration + P3 `machine.*` tools + spawn HTTP bridge.
Bench (`scripts/bench-release.sh`, BENCH_PORT=15481): startup
57.175 ms, pre-refresh idle RSS 27,892 KiB, `/api/model` 0.312 ms
avg (p95 0.501, n=100), `/api/info` **0.181 ms avg** (p95 0.210,
n=100). Binary 24,009,888 B, sha256
`0d67d8d92caa2ea41dbd1c60342d83c2435df158033f514a23edf08232a8e027`. Unit suite 1155 pass;
official_experimental 55, permissions 8, mcp 36 — 0 fail. Live Go
smoke exit 0 (docs/r45-live-smoke.md).

## Round 47 addendum — 2026-12-13 18:25 UTC (release, sha `22696ad5…`)

E-min plugin-RPC slice (rquickjs) + RPC phase-0 dispatch fix +
windows-share refusals. Bench (`scripts/bench-release.sh`,
BENCH_PORT=15491): startup 56.590 ms, pre-refresh idle RSS
29,300 KiB, `/api/model` 0.321 ms avg (p95 0.482, n=100),
`/api/info` **0.201 ms avg** (p95 0.264, n=100). Binary
25,451,056 B (+1,441,168 B vs r46: QuickJS slice, inside the
+8 MiB gate from docs/r47-rpc-slice.md), sha256
`22696ad5041076603fc837379e47b2b1376ad33d0f3f2af1eaa395cd07592241`.
Unit suite 1171 pass; official_mcp 40 (trio flipped genuine),
official_pty browser 10 — 0 fail.

## R80 — request hot path and catalog-build serializer (2026-12-16)

Applied the bounded low-risk wins from the r80 audit (details
`docs/r80-perf.md`): lazy CORS config scan only for Origin-bearing
requests, `Bytes` zero-copy `/api/model` cache, read-guard model
lookups (`Registry::model`/`first_model`/`filtered_models`), borrowed
sorted-key `models_body` serializer (no startup/refresh `Value` tree
or snapshot clone), cached hostname.

Release bench (`scripts/bench-release.sh --skip-build`, single sample,
sha `fa6d7107…` vs pre-R78 `2fb653e4…`): startup 57.014 ms (was
57.254), idle pre-refresh 29,920 KiB (was 29,864), `/api/model` avg
**0.213 ms** p95 0.290 (was 0.278/0.460), `/api/info` avg **0.111 ms**
p95 0.145 (was 0.200/0.320). `cargo test --locked --tests`: 1842
passed, 0 failed, 5 ignored.

## R81-R84 cumulative addendum (2026-12-16)

Post-R84 release binary (sha `1bba7bb1…`, 29,194,032 B; built with
`CARGO_BUILD_JOBS=1 nice`): `scripts/bench-release.sh --skip-build`
startup **56.379 ms**, idle pre-refresh 30,248 KiB, `/api/model` avg
**0.180 ms** p95 0.294, `/api/info` avg **0.114 ms** p95 0.162 —
versus pre-R80 57.254 ms / 29,864 KiB / 0.278/0.460 / 0.200/0.320
(see `docs/r84-verification.md`). R81-R84 also added config
substitution, client-MCP attach stack, VT query reply forwarding,
modern MCP listen auto-relist, workerd workspace idle alarm wiring,
shared urandom handle and pointer-cached interning. Full parity
evidence: `cargo test` 1856 pass, upstream A 64/64, B 42/42, C 82/82.

## R91 addendum — 2026-12-16 (post commit `27ac4e8` + lazy transcripts/scheduler)

Canonical `scripts/bench-release.sh` on the release binary built with
`CARGO_BUILD_JOBS=2 nice` (sha `a542bc42…`, 29,277,872 B). Host was
non-quiet: load average 4.4–4.8 with a game/Steam compatibility process at
~194% CPU, so latency figures are not comparable to the quiet-host R84
row above and are recorded only as raw evidence:

| Metric | Run 1 (port 14621) | Run 2 (`--skip-build`, 14622) | Run 3 (14623) |
|---|---:|---:|---:|
| Startup → first `/api/info` (50 ms poll) | 129.221 ms | 128.142 ms | 126.749 ms |
| Idle RSS pre-refresh (0.2 s) | 30,568 KiB | 29,912 KiB | 30,660 KiB |
| `/api/model` avg / p95 (n=100) | 0.763 / 1.038 ms | 0.849 / 1.257 ms | 0.689 / 1.130 ms |
| `/api/info` avg / p95 (n=100) | 0.522 / 0.702 ms | 0.427 / 0.599 ms | 0.383 / 0.608 ms |

The changes in R91 target loaded-session hot paths and idle background churn,
not idle `/api/info`/`/api/model`: bounded SQL pagination for
`/api/session/{id}/message`, id-diff prompt context, lazy transcripts for
metadata-only sessions (`update_info` no longer loads/retains messages),
builtin-origin CORS config-scan skip, and automation scheduler lease/sync
throttling (≈0.7 vs 6.7 idle lease commits/s). Pre-refresh idle RSS stayed in
the ~30 MiB band (the live fallback catalog still dominates). Re-run on a
quiet host for comparable startup/latency numbers.
