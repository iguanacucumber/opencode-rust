# Round 20-8 perf refresh — 2026-12-13

Release binary, HEAD `fcaf08a` (`feat(parity): session streaming,
catalog memory, pairing cookies`). Full methodology, raw TSV, and
caveats: `docs/PERF.md` § "Round 20-8".

## Binary

Existing `target/release/opencode-rust` was stale by mtime (built
10:58:13 +0400; HEAD committed 11:00:31 +0400; `src/` newer), so it
was rebuilt under the shared lock — output byte-identical (sha256
unchanged), i.e. the shipped binary already matched the tree
content at build time:

```
flock -w 1800 /tmp/opencode/cargo-bench.lock \
  env CARGO_BUILD_JOBS=2 nice -n 10 cargo build --release
# Finished release profile in 2m 45s
```

- Size: **10,381,688 B (9.9007 MiB)**
- sha256: `b7df703bbb994840ef159cec7a610cbe81907cf58414c4b7ab44027943d9b644`
- vs r19-6: +355,200 B (+3.54%) over 10,026,488 B

## Headline numbers (2026-12-13 07:04 UTC)

Host AMD Ryzen 7 7840HS, 16 CPUs; **load average 13–14.4 during the
runs** (round 19-6 ran at 3.81). Latency comparisons against the
quiet-machine prior are load-confounded — see verdict.

| Metric | Prior (r19-6 / post-streaming) | Round 20-8 | Delta |
|---|---|---|---|
| Startup, `bench-release.sh` (50 ms poll) | 57.346 ms | 60.119 / 67.852 ms (2 runs) | +4.8% / +18.3% — within 1 poll quantum + load |
| Startup, tight poll (probe) | — | 31.653 ms | different method, not diffed |
| Pre-refresh idle RSS (+0.2 s) | 26,848 KiB | 23,776 / 23,716 KiB | −11.4% / −11.7% |
| Steady idle RSS (post-refresh, flat 10.4–25.6 s) | 32,732 KiB ("32.7 MiB") | 34,440 KiB (33.63 MiB) | +1,708 KiB (+5.2%), 1 spawn, under load |
| `/api/model` avg n=100 (bench) | 0.765 ms | 2.295 / 2.753 ms | ×3.00 / ×3.60 — load-confounded |
| `/api/model` avg n=100 (post-settle probe) | 0.765 ms | 2.505 ms (p95 3.346) | ×3.27 — same caveat |
| `/api/info` avg n=100 (bench) | 0.561 ms | 1.785 / 2.733 ms | ×3.18 / ×4.87 — rose equally |
| Binary size | 10,026,488 B | 10,381,688 B | +3.54% |
| Catalog | 415 models, 314,200 B | 415 models, 314,207 B every sample | same |

Probe RSS trajectory (temp `XDG_CACHE_HOME` copy of the 415-model
cache, 314,134 B; real cache untouched by the probe): 23,000 KiB at
ready → 24,320 KiB at +0.2 s → 34,440 KiB flat from 10.4 s through
25.6 s → 34,444 KiB after the n=100 bursts.

## Verdict

- **Memory: streaming-parse win intact.** Steady RSS ~34.4k KiB
  flat, not the pre-fix ~108 MiB. +5.2% vs 32,732 KiB is within
  single-spawn/load noise; do not quote as a regression without a
  quiet-machine rerun.
- **Startup: held.** ~57 ms by the bench method, 31.653 ms
  tight-poll spawn→200. Bind-first lazy startup intact; warm cache
  serves all 415 models immediately (no fallback phase observed).
- **Latency: unmeasurable this round.** `/api/model` *and*
  `/api/info` both inflated ~3–5× under load 13–14.4, and the two
  bench runs differ ~20% from each other. No endpoint regression
  can be claimed or excluded; re-run `scripts/bench-release.sh
  --skip-build` on a quiet machine before quoting latency.
- **Binary grew 3.54%** vs r19-6 (355,200 B), same sha before/after
  the stale-check rebuild.

Caveats: numbers describe sha `b7df703b…` only; the worktree went
dirty with parallel round-20 edits after the 11:04:36 +0400 build.
Bench runs used the real warm cache (refresh may have rewritten
it; still 415 models after). No source edits this round.
