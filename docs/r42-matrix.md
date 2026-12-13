# R42 — full upstream matrix re-run (settled tree)

HEAD `a29c5a5` (`docs(machine-link): record r41 shim bridge probe`).
All three runners full, sequential, exit 0. Counts match ledger
baseline exactly: **A 57/57, B 42/42, C 36/36 (135/135 total)**.

## Commands

```sh
nice -n 10 bash scripts/upstream-a.sh   # 2026-12-13 21:08:43+04:00, ~30.2s, exit 0
nice -n 10 bash scripts/upstream-b.sh   # 2026-12-13 21:09:17+04:00, ~18.2s, exit 0
nice -n 10 bash scripts/upstream-c.sh   # 2026-12-13 21:09:38+04:00, ~20.7s, exit 0
```

Runners internally `nice -n 10` the Rust server and each `bun` run.
Logs retained: A `/tmp/tmp.bdB4hytnDO/logs`, B `/tmp/tmp.5U2sdiMtTm/logs`,
C `/tmp/tmp.aHtTPfGcPX/logs` (server logs beside them in each tmp dir).

## Machine / binary freshness

- Start (21:08:33+04): load average 0.69 / 1.79 / 3.06, 16 cores,
  27 GiB RAM (18 Gi used, 8.9 Gi available). End (21:10:08): 1.89 / 2.04 / 3.03.
- Tree clean at start, HEAD `a29c5a5`.
- Binary `target/debug/opencode-rust` mtime 2026-12-13 21:04:10+04,
  newer than newest `src/` file (`src/routes_misc.rs` 21:03:32) —
  fresh, no rebuild needed/performed.
- Post-run note: concurrent agent edits appeared after the runs
  (`src/types.rs` mtime 21:10:08, after C finished 21:09:59, plus
  `docs/PORTING.md`). Not rebuilt, not touched here; results above
  are for the 21:04 binary built from the `a29c5a5` tree.

## Totals vs baseline

| Runner | Port | Files (expected) | Pass | Fail | ERR | Baseline | Delta |
|---|---|---:|---:|---:|---:|---|---|
| A | 14301 | 22 | 57 | 0 | 0 | 57/57 | match |
| B | 14311 | 13 | 42 | 0 | 0 | 42/42 | match |
| C | 14321 | 15 | 36 | 0 | 0 | 36/36 | match |
| **Total** | | **50** | **135** | **0** | **0** | **135/135** | **match** |

C `vcs.test.ts`: 6 pass + 1 skip (7 ran) — runner counts pass only,
same as baseline. No FAIL/ERR lines in any runner output.

Runner baseline-delta files (`~/.cache/opencode-rust/upstream-{a,b,c}.json`,
overwritten each completed run): A/B pre-run baselines were stale
filtered runs (A 2 files/10 pass, B 1 file/5 pass), so their printed
deltas show the other files as "new"; C pre-run baseline was the full
36/15 run (delta all-zero, 15 unchanged). This run's full summaries
are now saved as the new A/B baselines.

## Per-file results

### A — `scripts/upstream-a.sh` (57 pass / 0 fail, 22 files)

| File | Pass | Fail | Result |
|---|---:|---:|---|
| automation.test.ts | 3 | 0 | PASS |
| browser-tunnel.test.ts | 2 | 0 | PASS |
| config.test.ts | 9 | 0 | PASS |
| env-secret.test.ts | 1 | 0 | PASS |
| heap-dump.test.ts | 2 | 0 | PASS |
| mcp-route.test.ts | 2 | 0 | PASS |
| message.test.ts | 2 | 0 | PASS |
| permission-duplicate-id.test.ts | 1 | 0 | PASS |
| permission-saved.test.ts | 1 | 0 | PASS |
| persistent-pty.test.ts | 7 | 0 | PASS |
| process.test.ts | 4 | 0 | PASS |
| push-routes.test.ts | 2 | 0 | PASS |
| session-create.test.ts | 2 | 0 | PASS |
| session-delete-interactions.test.ts | 1 | 0 | PASS |
| session-form.test.ts | 1 | 0 | PASS |
| session-import.test.ts | 7 | 0 | PASS |
| session-move-interactions.test.ts | 1 | 0 | PASS |
| session-unarchive.test.ts | 3 | 0 | PASS |
| session-update.test.ts | 2 | 0 | PASS |
| shell-machine-cwd.test.ts | 2 | 0 | PASS |
| skill.test.ts | 1 | 0 | PASS |
| model.test.ts | 1 | 0 | PASS |

### B — `scripts/upstream-b.sh` (42 pass / 0 fail, 13 files)

| File | Pass | Fail | Result |
|---|---:|---:|---|
| flag.test.ts | 5 | 0 | PASS |
| fs.test.ts | 5 | 0 | PASS |
| generate.test.ts | 2 | 0 | PASS |
| integration-policy.test.ts | 1 | 0 | PASS |
| usage.test.ts | 3 | 0 | PASS |
| space.test.ts | 2 | 0 | PASS |
| pty-transport.test.ts | 2 | 0 | PASS |
| fetch.test.ts | 14 | 0 | PASS |
| media.test.ts | 2 | 0 | PASS |
| cors.test.ts | 2 | 0 | PASS |
| request-site.test.ts | 2 | 0 | PASS |
| session-diff.test.ts | 1 | 0 | PASS |
| model.test.ts | 1 | 0 | PASS |

### C — `scripts/upstream-c.sh` (36 pass / 0 fail, 15 files)

| File | Pass | Fail | Result |
|---|---:|---:|---|
| artifact.test.ts | 1 | 0 | PASS |
| client-mcp.test.ts | 6 | 0 | PASS |
| codemode-api.test.ts | 1 | 0 | PASS |
| job.test.ts | 1 | 0 | PASS |
| machine-workspace-routes.test.ts | 2 | 0 | PASS |
| provider.test.ts | 1 | 0 | PASS |
| remote-access.test.ts | 3 | 0 | PASS |
| rpc-handler-errors.test.ts | 2 | 0 | PASS |
| schema-error.test.ts | 1 | 0 | PASS |
| session-admit-location.test.ts | 1 | 0 | PASS |
| session-shell.test.ts | 2 | 0 | PASS |
| vcs.test.ts | 6 | 0 | PASS |
| video-generate.test.ts | 2 | 0 | PASS |
| voice.test.ts | 1 | 0 | PASS |
| worktree.test.ts | 6 | 0 | PASS |

## Failures analysis

None. Zero failures, zero harness ERRs across all 50 files, so no
failure extraction, classification (Rust bug / shim flake / timing),
or single-file reruns were needed.

## Cleanup verification

- 3 stray `opencode-rust __pty-daemon` processes left by A
  `persistent-pty` (PIDs 1863978, 1864217, 1864263, started 21:08)
  killed; verified none remain (`ps` with bracket pattern).
  Note: first kill `pgrep -f` also matched the invoking shell's own
  command string (SIGTERM to that shell, exit 143) — daemons were
  killed and absence re-verified with a self-excluding pattern.
- No listeners on 14301/14311/14321 afterwards (`ss -ltnp` empty;
  `curl /api/info` to each port not answering).
- Pre-existing `opencode-rust` processes from 20:35 (before these
  runs, none on the test ports) left untouched.

## Freshness caveat

The upstream harness is local-only at `/tmp/opencode/upstream`
(`packages/server` + `packages/core/script/test.ts`, test tree
mtime 2026-12-13 09:50+04). All FILES entries in the three runner
scripts exist there (verified pre-run: A 22/22 incl. browser-tunnel
and process, B 13/13, C 15/15, no missing files). Results are only
as fresh as that checkout — if it is restored/updated per
`docs/r19-harness-restore.md`, test counts may move. This doc was
written against that harness as-is; no harness or script edits made.
