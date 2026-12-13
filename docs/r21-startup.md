# Round 21-11: startup fallback-phase measurement (2026-12-13)

Follow-up to `docs/STARTUP.md` §9–§10: the fallback phase (empty cache,
bind-first, background refresh) and post-refresh steady state on the
release binary were previously unmeasured (§8.1 acceptance still
un-remeasured as of §10). This report measures them directly. No
`src/` edits; only this file and the dated §11 appendix in
`docs/STARTUP.md` are owned by this round.

## Binary provenance

- HEAD at measurement: `7aa369e0cc5e54434f8b028381f295a76b85ee71`.
- Pre-existing `target/release/opencode-rust` was **stale**: built
  2026-12-13 11:31:43 +0400, older than the HEAD sources (mtime
  11:35:33). Rebuilt exactly once under flock:
  `flock -w 1800 /tmp/opencode/cargo-bench.lock cargo build --release`
  (3m 42s, finished 11:40:37 +0400).
- Measured binary: 10,515,832 bytes,
  sha256 `00f0a47e9b4070acc8846c41ba025e5f200986475ba81fdf164882d030b8606a`.
- Caveat: the tree was concurrently modified by parallel Round-21
  agents during the build/measurement window (e.g. `src/main.rs`
  mtime 11:38:08, diff confined to event-stream filtering around
  `src/main.rs:1477`, outside the startup path; `src/catalog.rs` and
  `src/providers/mod.rs` were unmodified). Numbers below describe
  the binary above, not a clean checkout of `7aa369e` alone. The
  host was also shared with parallel agents (cargo test/build
  activity under the same flock during some runs).

## Method

Per run (fresh `mkdtemp` under `/tmp/opencode`):

- Env: `XDG_CACHE_HOME=<tmp>/cache`,
  `OPENCODE_RUST_PORT` (15431–15433 empty / 15441–15443 warm),
  `OPENCODE_RUST_HOST=127.0.0.1`, `OPENCODE_RUST_DB=<tmp>/db`,
  `OPENCODE_RUST_DIRECTORY=<tmp>/proj` (empty dir, no config files).
  Password/cwd-registration env cleared.
- Empty cache: no `opencode-rust/models.json` in the fresh cache home.
- Warm cache: `~/.cache/opencode-rust/models.json` copied in before
  spawn (314,134 bytes, 415 models: 366 `openrouter` + 49
  `opencode-go`, sha256
  `95605903adbe5eb2e69e8bbb25366297bbb8f45c44ad4987146c72ab58d08928`).
- Spawn → poll `GET /api/info` every 10 ms (fresh connection,
  `http.client`); first 200 = ready time.
- From ready, poll `GET /api/model` every 100 ms until ready+11 s;
  record count/body bytes at first poll, first (count,bytes)
  change, and the polls nearest +2 s/+10 s.
- RSS = `VmRSS` from `/proc/<pid>/status` at ready, +2 s, +10 s.
- Disk-cache file state (bytes/count/sha256/mtime) read after
  the +10 s sample; server log retained per run.
- Script + raw JSON left in `/tmp/opencode/r21_measure.py`,
  `/tmp/opencode/r21_results.json`, logs in `/tmp/opencode/r21-logs/`.

Network was available on this host: one direct
`curl https://models.dev/api.json` sample during setup returned
200, 6,948,768 bytes, total 436 ms (DNS 1 ms, connect 40 ms,
TLS 89 ms, TTFB 163 ms). Refresh times below are consistent with
that fetch cost.

Poll granularity: ready times are quantized by the 10 ms info poll;
model-transition times by the 100 ms model poll (true install is
somewhere in the preceding interval). Cache-file mtime vs the
"listening" log line is used as an independent install timestamp.

## Empty cache (3 runs, network available)

At ready, `/api/model` already serves the non-empty fallback:
3 models, 2,279 bytes, ids `muse-ember-1.1-free`,
`deepseek-v4.1-flash`, `meta/muse-ember-1.1:free` (all runs).

| Run | Ready (spawn→`/api/info` 200) | First change after ready | First change from spawn | Cache mtime after "listening" log | RSS ready / +2s / +10s (KiB) |
|---|---|---|---|---|---|
| 1 | 18.6 ms | +626.8 ms | 645.4 ms | +600 ms | 10,944 / 19,676 / 19,676 |
| 2 | 16.5 ms | +527.2 ms | 543.7 ms | +532 ms | 10,912 / 19,716 / 19,780 |
| 3 | 16.4 ms | +635.5 ms | 651.9 ms | +572 ms | 11,020 / 19,192 / 19,192 |
| **Median** | **16.5 ms** (range 16.4–18.6) | **+626.8 ms** (527.2–635.5) | **645.4 ms** (543.7–651.9) | **+572 ms** (532–600) | **10,944 / 19,676 / 19,676** |

Model count: 3 at ready → 415 at +2 s and +10 s (all runs). Body
2,279 → 314,210 bytes (the extra byte vs warm runs is the longer
`r21-empty-…` temp path in `location.directory`). Cache file at
+10 s: 314,134 bytes / 415 models / sha256 prefix `95605903adbe5eb2`
— byte-identical to the warm source cache, i.e. the live catalog
fetched during the window serializes exactly to the cached file.
Post-refresh RSS step ≈ +8,732 KiB over ready (median), flat
between +2 s and +10 s.

## Warm cache (3 runs, network available)

At ready, `/api/model` serves the cached catalog from the first
response: 415 models, 314,209 bytes (all runs, all stages).

| Run | Ready | (Count,bytes) change by +10 s | Cache mtime after "listening" log | RSS ready / +2s / +10s (KiB) |
|---|---|---|---|---|
| 1 | 36.7 ms | none | +572 ms | 15,008 / 23,408 / 23,408 |
| 2 | 48.4 ms | none | +535 ms | 14,952 / 23,440 / 23,444 |
| 3 | 49.0 ms | none | +558 ms | 15,120 / 24,040 / 24,044 |
| **Median** | **48.4 ms** (range 36.7–49.0) | none in 3/3 | **+558 ms** (535–572) | **15,008 / 23,440 / 23,444** |

Findings:

- Warm ready costs a median **+31.9 ms** over empty (48.4 vs
  16.5 ms): the synchronous disk-cache load/parse and
  `models_json` prebuild before bind (`src/main.rs:2121-2127`,
  `2163-2165`). Against that, the full 415-model catalog is
  servable from the first response instead of after ~0.6 s.
- No `/api/model` change is observable in warm runs — not because
  refresh did not run, but because the fetched catalog is
  byte-identical to the cache (end-of-run cache sha256 equals the
  source warm sha256 in 3/3). Refresh completion is nonetheless
  proven two ways: the cache file is rewritten at
  +535…+572 ms after the listening log (mtime strictly after the
  pre-spawn copy), and RSS steps up by +8,432 KiB (median) between
  ready and +2 s. **A `/api/model` diff alone cannot detect a warm
  refresh install when the live catalog is unchanged.**
- Steady (+10 s) warm RSS exceeds steady empty RSS by
  3,768 KiB (median 23,444 vs 19,676 KiB). Cause not isolated
  here (both paths parse the 6.9 MB live payload once; warm
  additionally parses the disk cache at startup — allocator arena
  retention after the extra parse churn is a plausible but
  unproven explanation). Flagged for the §2/§3 retention concern,
  not pursued in this docs-only round.

## Offline fallback (supplementary, n=1 per condition)

Network failure simulated with a dead proxy
(`HTTPS_PROXY=http://127.0.0.1:9`, both cases; reqwest honors it):

| Condition | Ready | Count ready → +2s → +10s | RSS ready / +2s / +10s (KiB) | Cache file at +10 s |
|---|---|---|---|---|
| Empty | 20.4 ms | 3 → 3 → 3 | 10,808 / 11,024 / 11,044 | **Written**: 2,203 bytes / 3 models |
| Warm | 46.9 ms | 415 → 415 → 415 | 15,020 / 15,892 / 15,908 | **Not rewritten** (mtime == copy time, sha unchanged) |

- Empty offline: log shows `WARN models.dev refresh failed (…);
  using fallback catalog` essentially immediately (dead-proxy
  refusal). The fallback is installed and persisted to the disk
  cache (content = the same 3-model fallback; body 2,281 bytes —
  temp-path length differs from the online runs). No RSS step:
  no payload is fetched/parsed.
- Warm offline: log shows the same fetch-failure WARN plus
  `WARN catalog refresh returned no models; keeping existing
  catalog`. The 415-model cached catalog stays in memory and on
  disk untouched.

This resolves the §10.4 priority inversion for the
existing-catalog case: `refresh_loop` now gates the install on
`models.len() > 3 || existing_len <= 3` (`src/catalog.rs:1665`),
so a fallback-on-error result cannot clobber a larger live/disk
catalog in memory or on disk, and the failure arm backs off
(15 s base, `src/catalog.rs:1574,1694-1701`) instead of sleeping
the 900 s success interval. Two remnants, by code reading (not
observed within the 11 s window):

- Empty-cache offline still takes the install arm (existing ≤ 3):
  fallback is re-installed, saved over the cache file, failure
  count resets to 0, and the loop sleeps the 900 s success
  interval (`src/catalog.rs:1666,1703`). Harmless to content, but
  a boot-time outage with an empty cache still defers the first
  retry by ~15 min.
- The `try_refresh` split (§5.2/§10.4) is still absent —
  `catalog::refresh` (`src/catalog.rs:1001-1010`) still conflates
  live success with fallback-on-error; the length guard above
  substitutes for it. That couples correctness to the magic
  constant 3: a future fallback catalog with >3 models, or a
  live catalog filtered down to ≤3, would flip the discrimination.

## Conclusions

1. **Fallback phase (empty cache):** `/api/info` ready at
   median 16.5 ms from spawn; `/api/model` serves the 3-model
   fallback immediately at ready; the refreshed 415-model catalog
   replaces it at median +626.8 ms after ready (527.2–635.5 ms,
   100 ms poll quantization; cache-mtime corroboration
   +532…+600 ms after the listening log). The fallback window is
   real but sub-second on this host/network; offline it is
   permanent by design (above).
2. **Post-refresh steady state:** RSS +10 s median 19,676 KiB
   (empty) / 23,444 KiB (warm), flat +2 s → +10 s in all runs.
   The refresh step itself adds ≈ +8.4–8.7 MiB over ready RSS in
   both conditions.
3. **Warm-cache cost/benefit:** +31.9 ms median ready time buys
   the full catalog from the first response; steady RSS is
   +3,768 KiB vs empty-start steady state (unexplained, flagged).
4. **§10.4 destructive overwrite: fixed for warm/existing
   catalogs** (offline probe + code at `src/catalog.rs:1665`);
   empty-cache offline fallback-save + 900 s sleep remains.
5. These supersede the §2-era 591 ms startup figure for the
   current bind-first design (different binary, different poll
   method: 10 ms in-process HTTP poll vs 50 ms curl poll; the
   orders of magnitude are not comparable beyond "ready is now
   local-work-only").
