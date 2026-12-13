# R40-1 machine-link.test.ts gated re-probe (post-r39 fixes)

Scope: docs only. New file this doc; no edits anywhere else. Delta probe
against `docs/r38-machine-link.md` (r38 gated baseline 5 pass / 20 fail /
35 expect). `bun` always `nice -n 10`.

Provenance: HEAD `94d0c4a` + uncommitted r39 tree (`src/main.rs`,
`src/routes_misc.rs`, `src/tunnel_ws.rs`, tests, docs). At probe start the
19:24 binary was stale vs `src/main.rs` (parallel defect-log edit 19:38),
so rebuilt under flock (`flock -w 60 /tmp/opencode/cargo-bench.lock env
CARGO_BUILD_JOBS=2 nice -n 10 cargo build`, 34.19s, binary 19:55:48 > every
`src/*.rs`; no build after runs). Matrix gate: an upstream-a/b/c chain was
running at start (19:29); the bounded 25-min poll expired at 19:54:56 (its
pattern self-matched its own shell, so the bound, not a clean sighting,
ended it), and a self-excluding recheck at 19:55 found no
`upstream-[abc].sh` / `script/test.ts` processes and no 14375 listener
(two pre-existing `__pty-daemon` orphans from that matrix remained,
holding no test port). All runs below are after that recheck.

## Counts

| Run | r38 | r40 |
| --- | --- | --- |
| Ungated (`RUST_SHIM_PROCESS` unset) | 7 / 18 / 52, 3.04s | **7 / 18 / 52, 28.37s** |
| Gated `RUST_SHIM_PROCESS=1`, shared `RUST_TEST_URL=http://127.0.0.1:14375` | 5 / 20 / 35, 42.69s | **5 / 20 / 39, 66.84s** |

Commands identical to r38 (cwd `/tmp/opencode/upstream/packages/server`,
logs `/tmp/opencode/r40-machine-link/{ungated,gated}.log`, per-test logs +
`summary.txt` under `per-test/`, 25 tests x 2 modes, `timeout 75`):

```bash
env -u RUST_SHIM_PROCESS -u RUST_TEST_URL -u RUST_SHIM_CHANNEL \
  RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust RUST_SHIM_DEBUG=1 \
  nice -n 10 bun run ../core/script/test.ts test/machine-link.test.ts
RUST_SHIM_PROCESS=1 RUST_TEST_URL=http://127.0.0.1:14375 \
  RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust RUST_SHIM_DEBUG=1 \
  nice -n 10 bun run ../core/script/test.ts test/machine-link.test.ts
# per-test: same env + `-t '<name substring>'` for all 25 tests, both modes
```

Shared server: fresh pid 1762067 on 14375, temp DB
`/tmp/opencode/r40-machine-link/shared.db`, `/api/info` 200, killed after
runs. As in r38 every spawn succeeded, so the shared server served no leg.

Pass/fail totals are unchanged in both modes; the only count delta is
gated expects 35 -> 39 (full-run). Isolated per-test expect sums match the
full runs exactly this time (ungated 52, gated 39; r38 isolated summed to
34 vs its full 35). Wall growth is §4, not new test work.

## 1. The three r39 legs: all fixed, each test now dies past the fixed leg

### T4 — 401-close fix verified; next failure is the pre-known 404-vs-400 leg

Ungated: PASS, 22 expects, 0 spawns (unchanged). Gated r38: 5 expects,
30s timeout hanging at test:498 (upgrade-shaped 401 to `/api/experimental/job`
kept the socket open, `exchange()` awaits close). Gated r40: **10 expects,
fails at test:502**.

r39 fix: `unauthorized_response` adds `connection: close` when
`request_is_upgrade_shaped` (`src/main.rs:2025` `request_is_upgrade_shaped`,
`:2053-2055`). Legs now passing gated, in order: opened, garbage-peer
closed 1008, 101 x3 (plain / `keep-alive, UPGRADE` / query), then the four
401s at :498 job, :499 persistent-pty, :500 link-no-headers, :501 link/ —
the upgrade-shaped :498/:499/:501 are the fix-critical ones (:500 asks
`Connection: close` itself). Socket probe (`t4probe40.py`, fresh Rust on
14478, password `secret`, channel `unknown`): every T4 leg returns in
<=0.02s closed; :498/:499/:501 are `401` + `connection: close`; :503
borrowed-path would also answer `401` + close.

First failure now (gated, both full and isolated):

```
test:502  expect(status(MACHINE_LINK_PATH, { authorization })).toBe("HTTP/1.1 404 Not Found")
Expected: "HTTP/1.1 404 Not Found"
Received: "HTTP/1.1 400 Bad Request"
```

Auth-only link GET (no upgrade) hits the `WebSocketUpgrade` extractor
rejection (400 + `connection: close`, probe-confirmed instant) where
upstream answers 404. This is r38 §6 item (d), deliberately not changed by
r39 (it would break the pinned 400 in `machine_link_upgrade_101_leg`).
Behind :502, still unreached in bun: :503 borrowed 401 (probe says it
would pass), :505 impostor-equality, and the impostors loop (:507-513).
Test time 11.26s (isolated wall 13.18s) vs r38's 30s timeout — it now
terminates at :502, but a bun-level ~10s residue remains unattributed:
the socket probe shows all legs instant, so it is not wire latency of
:498-:502.

### T6 — 503 cap fix verified; next failure is the structural TS-logger leg

Ungated: PASS, 4 expects, 0 spawns (unchanged). Gated r38: 3 expects,
fail at test:582 (expected 503, got 101), 10.13s. Gated r40: **3 expects,
30.00s bun timeout** — same count, but now all three recorded expects
pass: garbage-peer closed 1008 (:577), 32 dial-only peers opened (:581),
33rd upgrade answered `503 Service Unavailable` (:582-584).

r39 fix: 32-place semaphore (`LINK_MAX_HANDSHAKES`, `src/tunnel_ws.rs:2746`;
`try_acquire_link_handshake` `:2778`, permit released at hello-accept or
drop) taken pre-upgrade in `machine_link_upgrade`
(`src/routes_misc.rs:13018`), answering empty 503 + `connection: close`.
Probe (`r39_probe.py` rerun post-fix, port 14477): 32 holders opened, 33rd
gets `HTTP/1.1 503`, `content-length: 0`, `connection: close`, closed.

Next failure: hang at test:585 `until(() => logged.length > 0)` — the
test asserts on an Effect `Logger.layer` annotation stream
(`expect(logged).toEqual([503])`, :586) that only the TS server in the bun
process can emit. A Rust child cannot produce it (r38 §3 masked-leg note,
unchanged). So T6 still cannot pass gated, and still burns the full 30s
bun timeout doing so.

### T17 — SIGTERM 1008 fix verified; test now dies in its shape-A half (unchanged)

Gated r38: 2 expects, fail at test:944 (`peer.closed` 1006 TCP drop !=
1008), 1 spawn (shape-B only; `home()` never reached). Gated r40: **2
expects, fails at `home()` test:145, 2 spawns** — i.e. the shape-B half
now completes and the routes-shim spawn for the second half happens.

r39 fix: `shutdown_signal` on SIGTERM (`src/main.rs:2730`) drives
`with_graceful_shutdown` (`:2983`) calling `close_all_machine_links(1008)`
(`src/tunnel_ws.rs:2826`; registry + biased select / 500ms drain in the socket task, `:3676-3694`),
then a 1s grace sleep (`src/main.rs:2992-2993`). `peer.opened` (:942) and
`peer.closed == {code:1008, reason:""}` (:944, `CLOSED`) both pass gated.
Probe corroboration: SIGTERM to a Rust holding one upgraded link socket
yields frame `88 02 03f0` (opcode 8, len 2, code 1008) and exit rc=0.

Ungated T17 is unchanged: shape-B passes on TS boot (2 expects), then dies
at the same shape-A `home()` (1 spawn). Gated and ungated now die in the
*same* half, at the same line, with the same expect count — the r38
"opposite halves" asymmetry is gone.

## 2. Everything else: unchanged vs r38

Shape A (18 tests incl. T17 second half) still dies pre-dial in both modes
at `home()`'s return, `machines: Context.get(context, Machines.Service)`
(test:145): `Service not found: @opencode/Machines`, 0 expects reached,
exactly 36 log occurrences per mode (cause printing included). The routes
shim still provides no `Machines.Service`; r39 touched none of §1's
injection points (r38 §1 items 1-4 all stand, TestClock legs included).

Shape C (T21-T25 direct `handlers/machine` units): PASS both modes,
24 expects total, 0 spawns — unchanged, still vacuous for Rust.

Spawn totals corroborate the split: ungated 18 (14601-14618, shape-A
`home()` only); gated **21** (14601-14621 = 18 shape-A incl. T17's second
`home()` — r38 had 17 there — plus T4/T6/T17a process spawns). Per-test
spawn sum gated is also 21, with t17-gated = 2 the single changed cell.

| # | Test (short) | Shape | Ungated r40 | Gated r40 (spawn, exp) | Delta vs r38 gated |
| --- | --- | --- | --- | --- | --- |
| 4 | takes no server password… | B | PASS 0, 22 | FAIL 1, **10** | hang@498/5exp -> fail@:502 404-vs-400 |
| 6 | logs no response… | B | PASS 0, 4 | FAIL 1, 3 | fail@:582 503-vs-101 -> timeout@:585 logger |
| 17 | closes every link as server stops… | B+A | FAIL 1, 2 | FAIL **2**, 2 | fail@:944 1006 -> dies@145 Machines |
| 1,2,3,5,7-16,18,19,20 | (17 shape-A tests) | A | FAIL 1, 0 | FAIL 1, 0 | unchanged: Machines test:145 |
| 21-25 | carrier/keepalive units | C | PASS 0 | PASS 0 | unchanged (24 exp) |

## 3. Remaining blockers (precise)

1. **T4 :502 404-vs-400 decision** (r38 §6d, untouched by r39). Blocks
   bun-verification of :503/:505/impostors; socket probe predicts :503
   passes (401+close), equality legs unverified.
2. **T6 :585-586 TS Effect logger** — structural, unfixable from Rust;
   the test times out at 30s gated regardless of wire correctness.
3. **Shape A, incl. T17 second half** — routes-shim `Machines.Service`
   missing at test:145, both modes, pre-dial; plus the r38 §1
   bridge/Watch/TestClock structural set. Unchanged.
4. **`machine_link_upgrade` machines-gate** (r38 §6e) still absent: the
   upgrade route is not behind `machines_enabled`/unknown-channel
   dispatch, so T4's 101 legs still pass with machines off for the
   coincidental reason r38 recorded. Not a r40 failure line; parity debt.
5. **Wall cost of the SIGTERM grace**: every dedicated-spawn stop now
   SIGTERMs Rust, whose graceful shutdown sleeps 1s unconditionally
   (`src/main.rs:2993`) even with zero link sockets; shim `stop()` awaits
   exit (`fetch.ts:413-414`). Shape-A tests cost ~1.23s each in the full
   run (r38: instant fail), ungated wall 3.04s -> 28.37s, gated
   42.69s -> 66.84s (T6's 30s timeout alone is ~45% of gated wall).

## 4. Verdict

r39 closed r38 §6 items (a) 401-close, (b) 32-cap 503, (c) SIGTERM 1008 —
each verified above by next-failure-line movement plus socket probes.
But gated is still 5/20 with **zero Rust-served full passes** (T4 stops
at the 404 decision, T6 at the TS logger, T17 at shape A; the 5 passes
are shape-C TS units), and T6 still burns 30s. Recommendation unchanged:
**stay NOT-RUN** (do not add to the A runner). Re-probe shape-B isolated
only after (d) is decided; shape A/C remain structural NOT-RUN per r38.

## Verification

- Ungated 7/18/52 (Ran 28.37s): T4/T6 pass on TS boot (22/4 exp, 0
  spawns); 18 shape-A fails Machines test:145 (36 occurrences, 1 spawn
  each, 14601-14618); T21-T25 pass (24 exp). Identical attributions to r38.
- Gated 5/20/39 (Ran 66.84s): 21 spawns 14601-14621; T4 fails test:502
  404-vs-400 (10 exp, 11.26s), T6 times out 30000ms at test:585 (3 exp,
  all passing incl. :582 503), T17 fails Machines test:145 (2 exp, 2
  spawns); shape-A/C identical to ungated.
- Per-test isolated runs (25x2, `per-test/summary.txt`) reproduce every
  attribution; expect sums: ungated 52, gated 39 = full-run totals.
- Post-fix socket probes: `r39_probe.py` rerun (14477) — job/link-slash/
  POST-link 401s closed with `connection: close`; 32 holders then empty
  503 closed; SIGTERM -> `880203f0` code 1008, rc=0. `t4probe40.py`
  (14478) — all nine T4 status legs <=0.02s with expected status lines
  (:502 auth-only = `400` + close, the one remaining mismatch).
- No leaks: shared 14375 killed (curl fails after), probe ports
  14477/14478 down, no non-pty-daemon `opencode-rust` processes remain.
  Own changes: only this new doc (parallel sessions' pre-existing tree
  edits untouched; probes used the flock-built 19:55 binary).
