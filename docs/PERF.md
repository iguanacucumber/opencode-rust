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
