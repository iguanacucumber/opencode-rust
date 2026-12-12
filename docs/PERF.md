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
