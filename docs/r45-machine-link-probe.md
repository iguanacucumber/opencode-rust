# R45 machine-link T1/T2 shim-wiring probe: files green, spawn argv-blocked

Scope: `/tmp` shim only (`packages/server/src/routes.ts`) + this doc. No repo
`src/` edits, no cargo (binary 17:02 newer than all `src/*.rs`). `bun` always
`nice -n 10`. Shared Rust on owned port 14383 (killed after; curl `000`).

## Premise correction (load-bearing)

Task assumed r44 restore preserved the r41 Machines fake + WS bridge in
`routes.ts`. It did not: r44 restore kept only the r44-iroh probe region
(gated `RUST_SHIM_IROH=1`); no `bridgeMachineLinkWs`/`rustShimIsMachineLink*`
existed (verified by grep + `/tmp/opencode/r45/before.diff`). Ungated
machine-link would have died at `Service not found: @opencode/Machines`
again. This round therefore **restored the r41 bridge/fake from
`docs/r41-machine-link.md` description** and wired files/spawner in the same
pass. r44 probe region verified byte-identical after edits
(295-line extract diff empty); r44 gate untouched.

## Counts (single file, ungated, r41 command pattern)

```bash
timeout 600 env -u RUST_SHIM_PROCESS RUST_TEST_URL=http://127.0.0.1:14383 \
  RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust RUST_SHIM_DEBUG=1 \
  nice -n 10 bun run ../core/script/test.ts test/machine-link.test.ts
# cwd /tmp/opencode/upstream/packages/server; log /tmp/opencode/r45/ungated.log
```

| Run | Pass | Fail | Errors | expect() | Wall |
| --- | ---: | ---: | ---: | ---: | ---: |
| r41 ungated final | 10 | 15 | (+3) | 103 | 355.50s |
| **r45** | **13** | **12** | 3 | **114** | **345.22s** |

New passes vs r41 final: **T2** (reconnect/no-secret, full pass),
**T13** (second connection + spawner-on-second), **T14** (no-socket-left;
r41 logged it flaky pass/fail between runs). Retained: T3, T4
(ServerProcess shape-B), T6 (logs-no-response), T7, T12, T21–T25 (real-socket
units). `Service not found: @opencode/Machines`: 0 occurrences. Regression
smoke: `upstream-a.sh config` 9/9 unchanged. `bun build src/routes.ts` OK.

## Shim diff summary (`routes.ts` only, +598/−2 vs r44-restored state)

Pre-edit snapshot `/tmp/opencode/r45/routes.ts.before`; diff
`/tmp/opencode/r45/routes.diff` (652 lines incl. headers). Only deletions:
2 import lines (replaced). Components:

| Piece | ~Lines | What |
| --- | ---: | --- |
| Imports | +2 | `Watch`, `Environment`, `Redacted`/`Sink`, `ChildProcessSpawner` |
| Watch fake server/stub (`r45Emitter`/`r45Stub`/`r45EnsureWatch`) | 65 | Lazy `clients` Set, `headers` emitted pre-join, `ping`/`pong`/`message` re-emitted from upstream socket, `readyState`/`OPEN`/`CLOSING`/`CLOSED` |
| WS bridge (`bridgeMachineLinkWs`) | 190 | Raw `ws` dial to dedicated Rust **first** (503/404 refusals return as HTTP before downstream upgrade; only 101 upgrades), exact-raw-path gate, close-code propagation (1005/1006→1008 + 5 ms flush), pump ends on upstream close / downstream close / TCP destroy / force-close; inst-release force-closes all pumps |
| Files (`r45Files`) | ~120 | See leg table below |
| Spawner (`r45Spawner`) | ~105 | Shell-route mapping, see below |
| Environment + Machines fake (`r45Machines`) | ~93 | `add`/`invite`/`list`/`remove`/`get`/`ready`/`update` proxy to Rust machine HTTP; `connect`/`join`/`identify`/`copy`/`forward`/`unforward` die (bridge/Rust own those); `transferPolicy` unthrottled |
| Router integration | ~28 | `linkState` + `Watch` capture at layer build, machine-link slot before client-mcp slot, borrowed-path 401/404 gate, `Machines.Service` in `rustShimRoutes` fakes context, inst-release bridge force-close |

Bridge notes: borrowed/impostor paths (normalized == link path, raw != link
path) answered in-router (401 with password, else 404); missing
`sec-websocket-key` → 400; non-upgradeable downstream (T6 `upgrades:false`)
→ 404 with no Watch server made. Rust's own list now reports `online` from
the hello overlay, so no list overlay is needed (r41 needed one).

## Files leg table (T1/T2-relevant ops first)

Paths map as `<machine>:<path>`; auth = inst password Basic. HTTP errors map
to typed `Environment.NotFound` (404) / `Failed` (503→transient, else plain).

| Op | Rust leg | Shim mapping | Honest? |
| --- | --- | --- | --- |
| `write` | `POST …/machine/file/write?path=` (r44, ticket-gated, base64 JSON) | Direct | Yes — T2 `:420` now passes; T1 1 MiB write passes (probe below) |
| `read` | `GET …/machine/file/read` | Direct; range sliced locally from whole-file body; `info` from Rust etag (`size`/`mtimeMs` hex) | Bytes honest; ranged streaming not (whole file fetched). Rust read ignores `Range` |
| `list` | `GET …/machine/file/list` | Direct; entry `name` derived from listed prefix | Yes for file/directory; Rust drops symlink/other entries (driver F3 first-leg choice) |
| `stat` | none | Composition: `list` parent → entry type; file → `read` info; directory → `{directory, size:0, mtimeMs:0}` | Partial: directory size/mtime unknown-as-0; symlinks read as missing (list drops them) |
| `append` | none | Composition: `read` (404→empty) + concat + `write` | Semantics ok absent concurrency; non-atomic race documented |
| `remove` | none | `Failed` ("no Rust HTTP leg") | Honest refusal; T1/T2 do not use it |
| `move` | none | `Failed` (no read+write+remove trick — remove impossible) | Honest refusal |
| `mkdir` | none | `Failed` | Honest refusal |

## Spawner leg (shell-over-worker only)

`spawner.spawn(command)` → extract `argv`/`cwd`/`env` from the Effect
`Command` → shell-quote-join to a command string (env as `K='v'` prefixes) →
`POST /api/shell {command, cwd:"<machine>:<abs>"}` (Rust awaits worker
`started`, spawns `[hello.shell||"sh","-c",command]` via driver) → poll
`GET /api/shell/{id}` + `/output?cursor=` (25 ms) for `all`/`exitCode`;
`kill` = `DELETE /api/shell/{id}` (Rust driver kill); `ChildProcessSpawner.make`
derives the rest. Divergences (all documented in code comments):

- **argv is not preserved** (see T1). Worker sees
  `["sh","-c","/bin/echo 'over the link'"]`, never `["/bin/echo","over the link"]`.
- `stdout` = merged stream, `stderr` = empty (Rust shell `_output` is merged;
  separation lost). `stdin` sink dies (shell create is `stdin:false`).
  `killSignal`/`forceKillAfter` ignored (Rust DELETE = SIGTERM + 3 s SIGKILL).
  Signal exits die in `exitCode` (no numeric code). Piped commands,
  `shell:true`, stdin streams, relative/missing `cwd` die. `spawnToFile` dies.

## T1/T2 per-leg verdicts

| Leg | r41 | r45 |
| --- | --- | --- |
| T2 `:418` online after no-secret reconnect | transient pass (overlay) | Pass (Rust paired-key store) |
| T2 `:420` `files.write` | **died in shim** | **Pass** — Rust `file/write` → driver `fs` → fake worker memory fs |
| T2 `:421` second worker reads note | unreached | Pass |
| T2 `:424–431` spent secret refused + closed | unreached | Pass (Rust spends invite) |
| **T2 total** | fail | **PASS (4 expects, targeted 1.86 s)** |
| T1 `:388` `spawner.spawn` | **died in shim** | **Pass** — shell create 200, `started` awaited by Rust (log: `shell create … -> 200`) |
| T1 `:390` argv/cwd identity | unreached | **Fail**: worker argv `["sh","-c","/bin/echo 'over the link'"]`, cwd `/work` ✓. Assertion throw is masked as 30 s timeout by teardown hang (below) |
| T1 `:393–394` `handle.all` + `exitCode` | unreached | Pass (probe-verified, see below) |
| T1 `:398–400` 1 MiB write + both-side read | died at `:388` first | Pass (probe-verified) |
| T1 `:401` list `[[id,"online"]]` | unreached | Pass (probe-verified) |
| T1 teardown | 30 s timeout | **Still 30 s timeout** in unpatched test (see probe note) |
| T13 `:785–791` spawn lands on second worker only | timeout | **Pass** in full run (shell route; this test asserts no argv) |

Probe note (evidence, reverted): to separate `:390` from the legs behind it,
the test file was temporarily patched (argv expect → log; stage logs), run,
then restored with `git checkout` (test file clean in `git status`; not part
of the shim). Result (`/tmp/opencode/r45/t1-probe{2,4}.log`): argv mismatch
as above, then `all`=`"over the link\n"`, exit 0, 1 MiB write/read both
sides, list online — **all body legs pass**; hang is purely scope teardown
(worker socket close vs bridge pump/http-serve close ordering). With an
explicit worker `cut` at body end the same probe passes in 2.35 s. Fixing
teardown belongs with the bridge (close downstream first on routes-scope
close, as upstream endpoint does); r41's T1/T2 timeouts had the same masking.

## Remaining failures (12) by class

- **TestClock structural (unchanged from r41):** T10 silent-peer, T15
  five-seconds, T16 hello-refused-grace, T17 stop-closes-links, T19/T20
  ping-keepalive — Rust timers are wall-clock; fake `Watch` clients also
  deregister on upstream close (T18-adjacent race: T18-equivalent
  "stops a second" reads `clients.size` 3 vs 6).
- **Embedded-password/framing divergence (r41 class, unchanged):** T5 dies
  at `:547` (open embedded home: OTHER forwarded to passworded dedicated
  Rust → 401 vs expected 404); T8 now dies at `:607` (link-path 404 from
  bridge refusal is chunked-empty vs OTHER's Rust `content-length: 0` —
  same divergence, earlier line).
- **T1** argv identity (`:390`, above) + teardown timeout.
- **T9** garbage peer: 30 s timeout (empty-frame batch class, as r41).
- **T11** strangers cap: `:724` asking dials opened 0 (as r41; bridge→Rust
  dial latency). Exact-503 leg before it passes.

## Missing Rust HTTP legs for follow-up agent (in priority order)

1. **Generic spawn preserving argv** — e.g.
   `POST /api/experimental/machine/{name}/spawn {argv,cwd,env,stdin}` +
   output/exit polling (or stream), returning pid/handle. Without it T1
   `:390` cannot pass through any shim. Driver `spawn` already preserves
   argv internally (`machine_driver.rs:1103`); only the HTTP surface is
   missing. (Shim-owned workaround rejected as dishonest: intercepting the
   fake worker in-process would bypass Rust entirely.)
2. `files.stat` HTTP leg (type/size/mtime incl. symlink + directory sizes).
3. `files.remove` / `files.move` / `files.mkdir` / `files.append` HTTP legs
   (driver `fs_call` covers all internally; HTTP file surface has
   read/list/write only).
4. Ranged `file/read` (Rust currently whole-file 200).
5. Spawner stdin + stdout/stderr separation + `spawnToFile`/`outputFile`
   over HTTP (shell route is merged-output, stdin-less by design).

## Verdict

**Runner candidacy: still NOT-RUN row for `machine-link`.** T1 is not green
(argv fidelity + teardown), so the file cannot join `official-full.sh` yet.
What is proven: the Rust worker protocol is complete enough over the real
bridge for the files leg end-to-end (T2 fully green incl. paired reconnect
and spent-secret refusal, both decided by Rust) and for the spawn lifecycle
except argv representation (T13 green; T1 `:393–400` probe-green). One Rust
leg (generic spawn HTTP, item 1) plus the bridge teardown-close ordering
would put T1 within reach; T5/T8/T9/T11/TestClock classes remain as r41.

Ownership/cleanup: only `routes.ts` in `/tmp/opencode/upstream` changed
(+ this doc). Test-file probe edits reverted (`git status` shows only the
5 pre-existing shim files; `routes.ts` is the sole r45 delta). Shared Rust
14383 killed by pid, curl `000`; no 14383/146xx listeners, no test/Rust
processes remain. No cargo run (binary fresh). Logs:
`/tmp/opencode/r45/ungated.log`, `t1-probe*.log`, `t2-recheck.log`.
