# R44 — full upstream matrix re-run (r43 tree): BLOCKED, harness lost

HEAD `e57e80a` (r43 tree, as tasked). **No runner completed a single
test file.** The shimmed upstream harness at `/tmp/opencode/upstream`
did not exist at start (host reboot ~07:44 wiped tmpfs), a pristine
re-clone appeared mid-session but was never shimmed, and a second
restart (~16:24) wiped `/tmp` again. Counts below are therefore
**NOT RUN**, not pass/fail evidence for or against the r43 tree.
No code or script edits made; this file is the only file owned.

## Commands attempted

```sh
nice -n 10 bash -c 'bash scripts/upstream-a.sh'   # 2026-12-14T08:00:09+04:00, exit 2, ~0s
```

Exact runner output (preflight, before any server start or test file):

```text
upstream-a: upstream server dir not found: /tmp/opencode/upstream/packages/server
upstream-a: the harness is local-only: restore it per docs/r19-harness-restore.md,
upstream-a: or set UPSTREAM_DIR (currently /tmp/opencode/upstream) or UPSTREAM_SERVER_DIR
```

(One earlier launch at 08:00:07 died in my wrapper — `/usr/bin/time`
missing, exit 127 — before the runner started; relaunched as above.)

B and C were **not started**: all three scripts share the identical
preflight (`UPSTREAM_DIR` default `/tmp/opencode/upstream`,
`SERVER_DIR=$UPSTREAM_DIR/packages/server`, `err …; exit 2` —
`upstream-a.sh:201-204`, equivalents in b/c), so both would exit 2
the same way. Intended commands, for the integrator's re-run:

```sh
nice -n 10 bash scripts/upstream-a.sh   # expect 57 pass / 22 files, port 14301
nice -n 10 bash scripts/upstream-b.sh   # expect 42 pass / 13 files, port 14311
nice -n 10 bash scripts/upstream-c.sh   # expect 36 pass / 15 files, port 14321
```

## Machine / binary freshness

- Start (07:59+04): load average 1.01 / 0.86 / 0.59, 16 cores,
  27 GiB RAM. Tree clean, HEAD `e57e80a`. Ports 14301/14311/14321
  free, no `__pty-daemon` processes.
- Binary was stale at start: `src/pty_ws.rs` mtime 46 s newer than
  `target/debug/opencode-rust` (22:23:10). Rebuilt per protocol —
  `flock /tmp/opencode/cargo-bench.lock bash -c 'CARGO_BUILD_JOBS=2
  nice -n 5 cargo build'` — exit 0 in 13.01 s (22 pre-existing
  warnings), binary fresh at 08:00:03, no `src/` file newer.
- Re-check after server restart (16:46+04, uptime 22 min, load
  0.79 / 0.87 / 0.68): HEAD still `e57e80a` but tree dirty with a
  concurrent session's uncommitted edits (`src/machine_driver.rs`,
  `src/machine_iroh.rs`, `src/machine_wire.rs`, `src/main.rs`,
  `src/routes_misc.rs`; +1169/−101) plus untracked
  `docs/r44-peer.md`. The 08:00 binary is stale vs those edits.
  Not rebuilt: the cargo flock was held by that session's
  `cargo test --bin opencode-rust machine_iroh`, and the working
  tree no longer matches the tasked `e57e80a` tree anyway.

## Totals vs r42 baseline

| Runner | Port | Files (expected) | Pass | Fail | ERR | r42 baseline | Delta |
|---|---|---:|---:|---:|---:|---|---|
| A | 14301 | 22 | — | — | — | 57/57 PASS | NOT RUN (harness exit 2) |
| B | 14311 | 13 | — | — | — | 42/42 PASS | NOT RUN (not started) |
| C | 14321 | 15 | — | — | — | 36/36 PASS | NOT RUN (not started) |
| **Total** | | **50** | **—** | **—** | **—** | **135/135** | **no evidence** |

No baseline-delta JSON was produced or consumed: the runners only
write `~/.cache/opencode-rust/upstream-{a,b,c}.json` on completed
runs, and none completed. The stale Dec-13 baseline files remain
untouched. Runner logs: only the exit-2 capture at
`/tmp/opencode/r44-a.log` (pre-restart; lost in the second tmpfs
wipe). There are no per-file logs to pull a first failure from.

## Per-file results

All 50 expected files NOT RUN (harness preflight). Expected pass
counts are the r42 baseline; no file — including the watch-list
files `config`, `env-secret`, `flag`, `space`, `persistent-pty`,
`browser-tunnel`, `client-mcp` — was exercised against the r43
tree, so r43-specific risks (worker spawn leg, Iroh endpoint bind
at startup with machines flag on, `panic=unwind`, defect
propagation, shell-over-worker; startup slowdown/timeout or
network-dependent bind) remain **unmeasured** by this round.

### A — `scripts/upstream-a.sh` (expected 57 pass / 22 files)

| File | Expected pass | Result |
|---|---:|---|
| automation.test.ts | 3 | NOT RUN |
| browser-tunnel.test.ts | 2 | NOT RUN |
| config.test.ts | 9 | NOT RUN |
| env-secret.test.ts | 1 | NOT RUN |
| heap-dump.test.ts | 2 | NOT RUN |
| mcp-route.test.ts | 2 | NOT RUN |
| message.test.ts | 2 | NOT RUN |
| permission-duplicate-id.test.ts | 1 | NOT RUN |
| permission-saved.test.ts | 1 | NOT RUN |
| persistent-pty.test.ts | 7 | NOT RUN |
| process.test.ts | 4 | NOT RUN |
| push-routes.test.ts | 2 | NOT RUN |
| session-create.test.ts | 2 | NOT RUN |
| session-delete-interactions.test.ts | 1 | NOT RUN |
| session-form.test.ts | 1 | NOT RUN |
| session-import.test.ts | 7 | NOT RUN |
| session-move-interactions.test.ts | 1 | NOT RUN |
| session-unarchive.test.ts | 3 | NOT RUN |
| session-update.test.ts | 2 | NOT RUN |
| shell-machine-cwd.test.ts | 2 | NOT RUN |
| skill.test.ts | 1 | NOT RUN |
| model.test.ts | 1 | NOT RUN |

### B — `scripts/upstream-b.sh` (expected 42 pass / 13 files)

| File | Expected pass | Result |
|---|---:|---|
| flag.test.ts | 5 | NOT RUN |
| fs.test.ts | 5 | NOT RUN |
| generate.test.ts | 2 | NOT RUN |
| integration-policy.test.ts | 1 | NOT RUN |
| usage.test.ts | 3 | NOT RUN |
| space.test.ts | 2 | NOT RUN |
| pty-transport.test.ts | 2 | NOT RUN |
| fetch.test.ts | 14 | NOT RUN |
| media.test.ts | 2 | NOT RUN |
| cors.test.ts | 2 | NOT RUN |
| request-site.test.ts | 2 | NOT RUN |
| session-diff.test.ts | 1 | NOT RUN |
| model.test.ts | 1 | NOT RUN |

### C — `scripts/upstream-c.sh` (expected 36 pass / 15 files)

| File | Expected pass | Result |
|---|---:|---|
| artifact.test.ts | 1 | NOT RUN |
| client-mcp.test.ts | 6 | NOT RUN |
| codemode-api.test.ts | 1 | NOT RUN |
| job.test.ts | 1 | NOT RUN |
| machine-workspace-routes.test.ts | 2 | NOT RUN |
| provider.test.ts | 1 | NOT RUN |
| remote-access.test.ts | 3 | NOT RUN |
| rpc-handler-errors.test.ts | 2 | NOT RUN |
| schema-error.test.ts | 1 | NOT RUN |
| session-admit-location.test.ts | 1 | NOT RUN |
| session-shell.test.ts | 2 | NOT RUN |
| vcs.test.ts | 6 | NOT RUN |
| video-generate.test.ts | 2 | NOT RUN |
| voice.test.ts | 1 | NOT RUN |
| worktree.test.ts | 6 | NOT RUN |

## Failures analysis

Classification: **harness breakage (tmpfs loss), not a Rust bug,
not a shim-code bug, not timing.** Evidence:

1. **08:00:09 preflight exit 2** (quoted above) — deterministic,
   fires before server start; identical code path in b/c. A
   single-file rerun cannot change this (preflight precedes file
   selection), so none was attempted.
2. **08:00 concurrent re-clone was pristine, not shimmed.** A
   sibling session cloned `v2.5.1` (`d98c6c18…`) into
   `/tmp/opencode/upstream` (sparse: `packages`, `patches`) and
   ran `bun install` (1383 packages). Verified at 08:00–08:17:
   `git status` clean, and `spawnDedicatedRust`/`RUST_SHIM` marker
   count = 0 in `packages/server/src/fetch.ts`, `src/process.ts`,
   and `test/fixture/server.ts`. Without the v1–v15 shim the
   runners would boot the real TS server and any "pass" would be
   vacuous — running them was correctly refused.
3. **No shim performed the restore in-session.** Polled every 20 s
   from 08:03:04 to 08:06:44 (12 checks) plus at 08:17: git status
   stayed clean, shim markers stayed 0. No other shimmed tree
   existed on the box: `find /tmp` found only the two pristine
   clones (`/tmp/opencode/upstream`, `/tmp/opencode/r44-peer/upstream`),
   and no `packages/server/src/fetch.ts` with shim markers exists
   under `~/projects` or `~/.cache`. (Session-history `.out`
   snapshots under `~/.local/share/opencode/shell/` mention the
   shim but are not a usable patch tree.)
4. **Second restart wiped it again.** At 16:46 (uptime 22 min)
   `/tmp/opencode/` contains only `cargo-bench.lock`; no upstream
   checkout at any depth.

Rebuilding the shim (5 files, v1–v15 per `docs/r19-harness-restore.md`)
is outside this round's ownership ("report breakage instead") and
was not attempted.

## Cleanup verification

- Ports 14301/14311/14321: no listeners at start (07:59), after
  the exit-2 attempt, or at 16:46 re-check (`ss -tlnp` empty).
- No stray `__pty-daemon` processes at either epoch (`ps` bracket
  pattern); nothing needed killing. No test server was ever
  started by this round.

## Required before any r44 matrix claim

1. Restore the shimmed harness per `docs/r19-harness-restore.md`
   (clone `v2.5.1`=`d98c6c1`, sparse `packages`+`patches`,
   `bun install --frozen-lockfile`, apply shim v1–v15 to the 5
   files), then persist the shim diff **outside tmpfs** (r19 §8) —
   two reboots in one day each destroyed it.
2. Acceptance: `grep -c spawnDedicatedRust
   /tmp/opencode/upstream/packages/server/src/fetch.ts` > 0 and
   all 50 FILES entries present (A 22/22, B 13/13, C 15/15).
3. Ensure the tree is at `e57e80a` clean (or commit the concurrent
   `machine_*` edits first), rebuild if binary stale vs `src/`,
   then run the three commands above sequentially and compare to
   A57/B42/C36. Watch-list files and any file taking >2× its r42
   duration (Iroh bind at startup) should be called out explicitly.
