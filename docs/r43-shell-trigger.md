# R43 shell-trigger feasibility: wiring `/api/shell` machine-cwd to worker spawn

Scope: docs only, new file `docs/r43-shell-trigger.md`. No code edits, no cargo.
Question (from `docs/r42-worker-protocol.md` §4.1 option C, narrowed): can the
*existing* shell execution surface be the trigger that proves the worker spawn
leg (S1–S3) black-box, by spawning `[hello.shell, "-c", command]` on a machine
when `cwd` is `machine:<name>:/abs/path`?

Sources: Rust HEAD `8c380f3` (`src/routes_misc.rs`, `src/main.rs`, `src/tools.rs`,
`src/machine_driver.rs`, `src/machine_wire.rs`, `src/tunnel_ws.rs` hello/dispatch,
`tests/official_pty.rs`); upstream `/tmp/opencode/upstream`
(`packages/server/src/handlers/shell.ts`, `packages/protocol/src/groups/shell.ts`,
`packages/schema/src/shell.ts`, `packages/core/src/shell.ts`,
`packages/core/src/machine/{wire,driver}.ts`, `packages/core/src/file-access.ts`,
`packages/core/src/tool/plugin/shell.ts`, `packages/server/test/shell-machine-cwd.test.ts`).

**Working-tree caveat:** a parallel session's uncommitted `src/tunnel_ws.rs`
diff landed mid-round (hello gains `shell`/`capabilities`/`processes`,
`driver.set_capabilities`/`on_connected`, process-reply dispatch to
`deliver_process` — symbols not yet in HEAD's `machine_driver.rs`/
`machine_wire.rs`). Citations below are HEAD `8c380f3` unless a row says
"working tree". Spawn core is therefore *in flight*, not landed; §5 sequences
accordingly.

## 0. Live probe (this round, read-only)

Prebuilt `./target/debug/opencode-rust` on owned port 14443
(`OPENCODE_RUST_DB`/`_DIRECTORY` under `/tmp/opencode/r43-shell/`,
`OPENCODE_FLAGS=machines`), killed by pid after; curl to 14443 returns `000`.
Binary mtime is minutes before HEAD; shell code is unchanged since the files
leg, and §1 is code-read primary — probe is corroboration only:

```text
POST /api/shell {"command":"echo hi","cwd":"nope:/tmp"}
  -> 503 {"_tag":"ServiceUnavailableError","message":"Working directory does not exist on nope: /tmp","service":"shell"}
POST /api/shell {"command":"echo hi","cwd":"fakebox:/tmp"}   -> identical 503 (any name, paired or not)
POST /api/shell {"command":"echo hi","cwd":"/tmp/opencode/r43-shell/work"}
  -> 200 {"data":{"id":"sh_…","status":"running","command":"echo hi","cwd":"…/work","shell":"/bin/bash","file":"","metadata":{},"time":{…}}}
GET  /api/shell/{id}/output -> 200 {"data":{"output":"hi\n","cursor":3,"size":3,"truncated":false}}
POST /api/shell/{id}/input|/run|/close -> 404 Unknown API route (no such routes, §1)
```

## 1. Current Rust surface (premise correction first)

### 1.1 There are no run/input/close shell routes — in Rust or upstream

Both surfaces expose exactly five operations: list / create / get / output /
remove (`DELETE`). Upstream: `protocol/src/groups/shell.ts:9-86`
(`shell.list` `:10`, `shell.create` `:24`, `shell.get` `:41`,
`shell.output` `:57`, `shell.remove` `:73`); description at `:35-36`:
"Spawn one non-interactive shell command… Combined stdout/stderr is captured
to a file pageable via output." Rust registration matches 1:1
(`src/routes_misc.rs:15948-15950`). So the design in §3 has **no input/EOF
route to wire**: create is fire-and-forget non-interactive, `stdin` must be
`false`, and "close" is `DELETE` (= upstream `remove`). Any interactive shell
is the PTY surface, out of scope here.

| route | Rust handler | shape (verified probe + code) |
| --- | --- | --- |
| `GET /api/shell` | `shell_list` `routes_misc.rs:8441-8449` | `data:[…]` running-only (`status=="running"` filter `:8445`), `located()` envelope |
| `POST /api/shell` | `shell_create` `:8451-8564` | in `{command, cwd\|workdir, timeout?, metadata?}` (`shell_command_string` `tools.rs:624-626`; `shell_workdir_string` workdir-wins-else-cwd `:631-635`); out `Info{id:sh_…,status:"running",command,cwd,shell:"/bin/bash",file:"",metadata,time:{started}}`, no `pid`/`exit` until completion |
| `GET /api/shell/{id}` | `shell_get` `:8566-8575` | same `Info`; unknown id → 404 `ShellNotFoundError{id}` (`shell_not_found` `:8408-8417`) |
| `GET /api/shell/{id}/output?cursor&limit` | `shell_output` `:8602-8634` | `{output,cursor,size,truncated}`, default limit 65536, char-boundary paging over the in-memory `_output` string |
| `DELETE /api/shell/{id}` | `shell_delete` `:8577-8600` | always 204 (unknown id too — retain-noop); running ⇒ local `kill <pid>` (`:8596-8598`, SIGTERM default) |

Local execution facts the machine branch must not silently inherit:

- Spawn is local `/bin/bash -c <command>` (`:8506-8509`), `stdin: Stdio::null()`
  (`run_command_capped_blocking` `:2948-2954`), async via `spawn_blocking`;
  create returns 200 `running` *before* spawn outcome is known.
- Output becomes visible only at completion: the blocking task stores the
  whole text into `_output` in one write at exit (`:8541-8561`). While
  running, `/output` returns empty. (Upstream streams to a file live —
  `shell.ts:1177-1184` pump — but see §3 option B: machine streaming would
  actually beat today's local behavior here.)
- Capture is capped 100 KiB **per stream**, then concatenated stdout-block +
  stderr-block (`CAPTURE_CAP_BYTES` `:2885`, `captured_combined_text`
  `:3040-3044`) — *not* arrival-interleaved. Machine `output{}` chunks carry
  merged-stream offsets (`wire.ts:122`), so offset-ordered append would
  interleave correctly — a deliberate, documented divergence from the local
  path's concatenation.
- Timeout (default 120 s, `:2886,8478-8486`): child `kill()` (SIGKILL) +
  `"(timeout after {ms}ms, killed)"` suffix, `status:"timeout"`, no `exit`
  (`:8527-8534,3016-3029`).
- `shell_delete` kills by stored local `_pid`/`pid` (`:8586-8592`). **This is
  the one place a naive machine branch becomes dangerous**: a worker pid
  signalled via local `kill` hits an unrelated local process. §3 stores the
  worker process id under a `_machine_*` key (`shell_info` strips `_`-prefixed
  keys, `:8400-8406`) and branches delete on it.
- No bus events: `shell.created/exited/deleted` are whitelisted
  (`src/events.rs:269-271`) but neither create nor delete publishes (no
  `s.bus.publish` in `:8400-8634`). Upstream publishes all three
  (`core/src/shell.ts:495,381-385,343`).

### 1.2 Machine-prefix handling today: unconditional 503

`machine_prefix` (`routes_misc.rs:8426-8439`): split at first `:`, prefix
≥2 chars of `[A-Za-z0-9_.-]`, rest must start `/` (single-letter = Windows
drive, excluded). In `shell_create` it is checked *before* local validation
and *before* any machine/flag lookup (`:8460-8464`):

```rust
if let Some((machine, absolute)) = machine_prefix(&cwd_raw) {
    let message = format!("Working directory does not exist on {machine}: {absolute}");
    return shell_unavailable(&message).into_response();   // 503 ServiceUnavailableError{service:"shell"}
}
```

So unknown machine, unpaired machine, and paired-but-offline machine are
indistinguishable — all 503 with the same message, no entry created, nothing
spawned locally (probe §0). This already matches the pinned upstream
expectation for the *unknown* case (`shell-machine-cwd.test.ts:56-63`:
503, `_tag`+`service:"shell"`, message must not contain `"failed to spawn"`).
What it cannot do is the *known/live* case. Note also: the `machines` flag
is not consulted here (upstream cross-environment addressing requires it,
`file-access.ts:174`), and `~` rests are rejected (`rest.starts_with('/')`
only) — the files leg's richer parser (`parse_machine_path` `:13759-13780`,
allows `~/…`) and expander (`machine_worker_path` `:13962-13974`, expands
against live hello `home`) are the reusable pieces, not `machine_prefix`.

### 1.3 The other two shell surfaces (not this trigger)

- **Session shell** `POST /api/session/{sessionID}/shell` (`src/main.rs:747-821`):
  reads only `command` from the body (`:755`); cwd comes from the session's
  stored location, never the body (`:778-784`); synchronous
  `run_shell_capture` (`tools.rs:868-890`, local `bash -c`, stdin null) →
  synthetic virtual text → 204. A machine cwd here would require parsing a
  body `cwd` upstream's handler doesn't take either — session location is
  the machine addressing upstream (`session/cwd.ts`, session created with
  machine location). Defer (§5).
- **Bash/shell tool** `execute("bash"|"shell")` (`tools.rs:2266-2285`):
  synchronous `fn -> String`; `validate_workdir` (`:608-617`) is local-only
  and *not* machine-aware by design (`:602-607` doc: machine prefixes
  "resolve as relative paths under cwd", pinned by test `:3708-3709`
  `validate_workdir(&dir,"nope:/tmp")` errors). So today a machine workdir
  returns `Working directory does not exist: {cwd}/nope:/tmp` as tool text.
  Wiring this needs async driver access from a sync executor — a separate
  refactor (upstream tool goes through `Shell.create` with
  `environment: target.environment`, `tool/plugin/shell.ts:542-548`, and
  *skips* upfront cwd stat for paired machines because "the worker validates
  cwd on spawn; we stat only on spawn failure" `:412-415`). Defer (§5);
  the HTTP route is the honest first trigger because it is already async.

## 2. Upstream semantics: shell-over-machine is `spawnToFile`, not `shell:true`

The chain for `POST /api/shell {cwd:"<machine>:/abs"}`:

1. **Handler resolves cwd to an environment.**
   `handlers/shell.ts:26-33`: `cwd = payload.cwd || location.directory` →
   `access.resolve({path:cwd, kind:"directory"})` →
   `shell.create({…payload, cwd: target.absolute, environment: target.environment})`;
   *any* error in resolve-or-create maps to
   `ServiceUnavailableError{message, service:"shell"}` (`:32`).
   Resolve parses the machine prefix only when the `machines` flag is on and
   the location is the server's own (`file-access.ts:171-188`); unknown
   machine → `Environment.Failed` at parse/lookup (`:187`); offline paired
   machine → `reachable()` fails `Unavailable` before anything is resolved
   or asked (`:157-162`). Hence upstream's test name: "resolves a cwd on an
   unknown machine instead of spawning it locally".
2. **`Shell.create` picks the machine's shell and argv.**
   Target = explicit `environment` (from resolve) else the working
   directory's (`core/src/shell.ts:966`); invocation shell =
   `target.shell ?? input.shell ?? resolve(config)` (`:975`), where a
   machine target's `shell` is `hello.shell ?? "sh"` (`driver.ts:1057-1059`,
   `rules()` `:153-157` — hello field `wire.ts:87-88`, "A worker that names
   none runs `sh`"). Args are pre-built per shell kind:
   `ShellSelect.args` (`shell/select.ts:173-180`) — `cmd→["/c",…]`,
   PowerShell→`["-NoLogo","-NoProfile","-NonInteractive","-Command",…]`,
   `zsh→["+o","nomatch","-c",…]`, else `["-c", command]`.
   Env: for a remote target the base env is `undefined` (`shell.ts:967-969`),
   so the wire env is just `{TERM:"xterm-256color", OPENCODE_TERMINAL:"1"}`
   plus hooks (`:976`) — the worker's own environment is the base
   (`driver.ts:663-666`, "the server's never crosses").
3. **Remote execution is `spawnToFile`, stdin never.**
   `spawnProcess` (`shell.ts:1197-1206`): non-local target →
   `target.spawnToFile({command: shell, args, cwd, env, outputFile:
   remoteStoragePath, forceKillAfter: 3s})`. Driver `spawnToFile`
   (`driver.ts:852-880`) is `startProcess{stdin:false, outputFile}`; requires
   hello capability `"output-file"` or spawn fails pre-send (`:676-681`).
   The worker writes merged output to `outputFile` *on the machine*; home
   reads it back through `target.files` (`shell.ts:1214-1222`) and takes
   `exit.bytes/lines/outputError` from the worker's `exit` (`:1223-1230`).
   `Info.file` is the machine-prefixed storage path (`:997-1000`);
   `Info.cwd` is the plain absolute (`:1006`).
4. **Why `shell:true` unsupported does not block this.**
   The generic spawner rejects `options.shell` (`driver.ts:722`, among
   piped/extras/cwd-less at `:713-725`) because Effect `ChildProcess`'s
   `shell:true` would ask the *worker* to interpret a command string — the
   wire has no such concept. Upstream never needs it: it builds
   `argv=[shellBinary, …ShellSelect.args]` itself (steps 2–3) and the
   `start` frame is plain argv (`wire.ts:214-223`). Rust's design (§3) does
   the same; no `shell:true` is ever sent.
5. **Lifecycle upstream** (the pool in `shell.ts:282-580`): create returns
   `running` after spawn settles (`:469-499`, `started` awaited inside
   `startProcess`, `driver.ts:698-707` — `started` racing link-loss +
   15 s `START_GRACE` → `Unknown`); stop = SIGTERM then SIGKILL after 3 s
   grace (`:60,392-409`); timeout arms the same stop with reason `timeout`;
   `remove` = forget + signal + delete output file + `shell.deleted`
   (`:328-346`); link/process loss settles `killed` with partial output
   (`:445-455`); exited shells retained (cap 25, files 7 d, `:53-58`).
   Rust keeps none of the retention/file machinery today (`_output` memory
   string, entries never evicted except by DELETE) — §3 keeps that deviation
   explicit rather than growing a file store for this leg.

## 3. Minimal honest wiring (design, no code)

Insert one branch in `shell_create` (`routes_misc.rs:8460-8464`), replacing
the unconditional 503. Everything else (entry shape, get/output/delete
handlers) is reused unchanged.

**Gate & parse.** Parse with the files leg's `parse_machine_path`
(`:13759-13780`) restricted to `MachinePrefix::Machine(name)` + absolute or
`~/…` rest; expand via `machine_worker_path(name, rest)` (`:13962-13974`)
against the live hello. If `parse_machine_path` fails or the rest is
relative/`~`-unexpandable → today's 503 verbatim (unchanged behavior for
malformed prefixes; `machine_prefix`'s POSIX-only shape is preserved by
only accepting what `machine_worker_path` returns `Some` for).
Then `live_driver(name)` (`machine_driver.rs:371-377`, the F3 gate pattern
`routes_misc.rs:14028-14033`): `None` → 503. Message discipline: keep the
current `"Working directory does not exist on {machine}: {absolute}"` for
*unknown* names (pinned upstream: no `"failed to spawn"`); for a *known but
offline* machine that message is false — use the machine-offline wording
already used by the file routes' 503 path (`machine_worker_error` transient
branch, `:13994+`). Never fall through to local spawn (upstream test's
whole point).

**Hello shell.** HEAD `LinkHello` (`tunnel_ws.rs:3235-3242`) drops `shell`
and `capabilities` (doc comment `:3231-3233` admits it) — the working-tree
diff adds both. Wiring needs, per live hello:
`shell = hello.shell.unwrap_or("sh")` (mirror `driver.ts:155`), stored on
the driver at register time (same place the diff puts capabilities).
First leg POSIX only: `argv = [shell, "-c", command]`. Port
`ShellSelect.args` mapping (`select.ts:173-180`) when a `win32`/`pwsh`
worker appears — do not fake it: if `hello.os == "win32"` and shell name is
`cmd`/`pwsh`, either map args properly (small pure fn) or 503; silently
sending `-c` to `cmd.exe` is the dishonest option.

**Spawn (option B: streamed `start`, recommended first leg).**
`start{id:<uuid>, argv, cwd:<absolute>, env:{TERM:"xterm-256color",
OPENCODE_TERMINAL:"1"}, stdin:false}` — no `outputFile`. This reuses the
S1 output-queue core (`output{offset,stream,data}` merged stream,
`wire.ts:122-129`; offset dedup/gap→re-attach, r42 §1.4) and needs **no**
`"output-file"` capability gate, no remote path allocation, no fs read-back,
no sweep. Deviations from upstream, all already Rust-local deviations:
`Info.file` stays `""`; no `lines`/`outputError`; output lives in `_output`
memory. Option A (faithful `spawnToFile` + file read-back via the F-leg
`fs_call`, r42 S5) is a later parity upgrade if a test ever pins `file`.

**Sequencing vs the 200.** Upstream create fails synchronously (spawn error
→ 503, `handlers/shell.ts:32`); Rust local create returns 200 before spawn
outcome (`:8507`). For the machine branch, await `started` before
responding (driver `startProcess` semantics: `started` vs `failed{start}`
vs link-loss+START_GRACE→`Unknown`, `driver.ts:698-707`): success → push
entry, 200 `running` with `pid` filled (upstream does set pid at create,
`shell.ts:487-490`); `failed`/offline-race → 503 `shell_unavailable(message)`
and **no entry** (message from `failed.message`, which for a bad cwd is the
worker's own — upstream tool parity does exactly this stat-on-failure
(`tool/plugin/shell.ts:412-415`); HTTP create just surfaces it). This makes
the machine branch *more* upstream-faithful than the local one; note the
asymmetry in the handler comment. HTTP client waits up to START_GRACE only
on the pathological path; normal `started` is one RTT.

**Output/exit streaming task.** One `tokio::spawn` per machine shell (mirror
local `:8507` shape): consume the driver's merged output stream; append each
chunk into the entry's `_output` at its `offset` (driver dedups/gaps before
here — S1 contract), lossy-UTF8 at read time like `shell_output` already
assumes (it pages a `String`; chunk-split UTF-8 handled by storing raw
bytes internally? — `_output` is `Value::String` today: append
`String::from_utf8_lossy(chunk)` per chunk can mangle a split codepoint at
chunk edges. Honest fix within scope: store bytes in a `_output_bytes`
array-value while running and materialize the string at exit, or append
lossy only when the chunk ends on a boundary. Flag as the one shape wart;
upstream pages a file by byte offset avoiding this entirely.)
Cap total retained bytes (local parity: 100 KiB, `:2885`) — beyond cap,
keep counting `size`… but `shell_output` derives size from `_output.len()`
(`:8628`), so capping changes `size` semantics vs upstream (file size).
Decision: cap at 100 KiB *and* stop appending (documented deviation, same
as local `CAPTURE_CAP_BYTES` behavior where `size` is also post-cap).
On `exit`: `code != null` → `status:"exited"`, `exit:<code>`;
`code == null` → upstream `Info.signal` set and status from stop-reason
(`shell.ts:371-376,436-444`): `timeout` if we timed it out, `killed` if we
deleted/stopped it or the link died, else `exited` with `signal`.
Always set `time.completed`. On link loss mid-run: settle `killed`, keep
partial `_output` (upstream `shell.ts:445-455`).

**Timeout.** Arm `timeout_ms` (same derivation `:8478-8486`) in the watcher
task: fire → driver kill SIGTERM, 3 s grace → SIGKILL (upstream
`STOP_GRACE` `shell.ts:60,398-409`; local path SIGKILLs immediately —
machine branch follows upstream because the driver `terminate` repeat-kill
machinery `driver.ts:634-656` is built for it). Mark pending reason
`timeout` so the exit settles `status:"timeout"` + the
`"(timeout after {ms}ms, killed)"` suffix for local-shape parity.

**Delete.** `shell_delete` branch: entry has `_machine_proc` (driver
process id) + `_machine` → driver `kill{SIGTERM}` (repeat-safe upstream
`driver.ts:632-647`; escalate SIGKILL after grace if still tracked — or
fire-and-forget SIGTERM+SIGKILL sequence in a spawned task so DELETE stays
204-immediate like today), then remove entry, 204. **Never** local-`kill`
the worker pid (§1.1). Unknown/already-exited id → 204 unchanged.

**Events.** Publish `shell.created{info}` after entry push,
`shell.exited{id,exit?,status}` at settle, `shell.deleted{id}` at delete —
via `s.bus.publish(s.bus.envelope(...))` (precedent `:765,6753`). Emit for
the machine branch; emitting for the local branch too is a 3-line follow-up
in the same handlers but is pre-existing local gap — do both if touching,
call it out either way. Event payloads per `schema/src/shell.ts:58-61`.

**Error-mapping table (create-time, all → 503 `service:"shell"`):**

| condition | upstream cause | Rust response |
| --- | --- | --- |
| malformed prefix / relative rest | resolve `Failed` → handler map (`handlers/shell.ts:32`) | today's 503, unchanged message |
| unknown machine | parse/lookup fail (`file-access.ts:187`) | today's 503 `"Working directory does not exist on {m}: {abs}"` (no `failed to spawn`) |
| known, offline | `reachable` Unavailable (`:157-162`) | 503 offline wording (file-route precedent) |
| live, cwd missing/bad on worker | `failed{start,message}` → `AppProcessError` → 503 | 503 with worker message verbatim |
| live, link dies before `started` | `Unknown` after START_GRACE (`driver.ts:698-707`) | 503 `"…outcome unknown…"` style message; no entry (may have started remotely — driver reconcile S4 owns it) |
| no-exec-plane env gate | composition-root swap (local only) | unchanged: gate checked before branch (`:8472-8475`) applies to local; machine branch unaffected (execution plane is the worker) — keep gate *after* machine branch or document; simplest: machine branch first, gate stays local-only as today |

## 4. Risks

- **Spawn-core dependency (the big one).** At HEAD there is no process
  table at all: `machine_driver.rs` delivers only `fs|update`
  (`deliver_value` `:191-207`; test `deliver_ignores_non_rpc_types` asserts
  `started` is dropped `:722-736`), `machine_wire.rs:8-12` states spawn is
  "deliberately not typed here yet". The working-tree diff is building
  exactly this (hello processes/capabilities, `deliver_process` dispatch).
  Shell wiring *on top of* S1 is small; shell wiring *instead of* S1 is a
  rewrite. Sequence: land spawn core first, wire shell second (they're
  being written by the parallel session right now — coordinate, don't fork).
- **Output interleaving/gaps.** Merged-stream offset discipline is S1's
  contract (dedup ≤delivered, gap→ignore+re-attach on exit,
  `driver.ts:589-605`). If S1 lands a simpler append-without-gap-handling,
  shell output will silently duplicate/lose bytes at reconnect. Pin with a
  gap/overlap unit leg (§6) before trusting `/output` cursors.
- **UTF-8 chunk edges** (§3): `_output` is a JSON string; streaming append
  must not corrupt split codepoints. Upstream avoids by paging bytes from a
  file and trimming at char boundaries (`shell.ts:788-808,1249-1262`).
- **Input/EOF: none** — by design (§1.1). The risk is inventing an input
  route "while we're here": upstream has none for shell, and driver stdin
  (`stdin{req}` RPC, one-pending-per-process, EOF=null never replayed,
  `driver.ts:746-791`) exists for spawner streams, not HTTP shell. Defer.
- **Kill-on-close/delete races.** DELETE while watcher task holds the
  driver handle; exit arriving after entry removal (watcher must no-op on
  missing entry, local code already does `:8542-8545`); timeout firing
  concurrently with delete (settle-once: first terminal status wins,
  mirroring upstream `stopReason` guard `shell.ts:394`). Driver-side,
  kill must be repeatable across reconnect until exit (`driver.ts:634-647`)
  — do not one-shot it from the route.
- **Reconnect/reconcile (S4).** If the worker reconnects mid-command, the
  shell entry's fate is whatever S1/S4 decide (attach-from-delivered vs
  lost). Until S4, a reconnect may settle the shell `killed` with partial
  output — acceptable first-leg deviation, must be a pinned test, not a
  surprise. Hello `processes[]` reconcile (unknown→kill+release,
  `driver.ts:462-466`) also needs the hello extension (in flight).
- **Windows workers.** `machine_prefix` requires `/`-rest; win32 machine
  cwd is `C:\…`/`C:/…` (`wire.ts:82-86`). First leg: POSIX workers only —
  a `win32` hello with machine cwd gets the honest 503 until
  `ShellSelect.args` mapping + win path parse land. Don't half-support.
- **Flag gating.** Upstream requires `experimental.machines`
  (`file-access.ts:174`); Rust shell prefix handling ignores the flag today
  (503 either way — externally identical while offline). Once live spawn
  exists, flag-off + live worker would spawn in Rust but resolve-locally in
  upstream. Gate the branch on the same machines flag the file routes use
  (`machines_gate`, `:13736` precedent) to stay honest.
- **Retention/memory.** Entries never evict (local deviation kept). Machine
  shells add unbounded-count risk only via the 100 KiB/output cap; count
  cap (upstream 25 exited, `shell.ts:56`) is a cheap add if desired, not
  required for the trigger proof.

## 5. Effort + recommendation

| piece | size | notes |
| --- | --- | --- |
| Prereq: spawn core S1 (process table, started/output/exit, offset queues) + S2 stdin n/a here + kill repeat | M (in flight) | parallel working-tree diff; shell adds no stdin need |
| Prereq: hello `shell`/`capabilities` stored on driver | S (in same diff) | `rules()` mirror `driver.ts:153-157` |
| Shell branch in `shell_create` + watcher task + delete branch + events | S–M | §3; ~200 lines handlers + driver `spawn_handle` API surface |
| UTF-8-safe streaming append | S | bytes-backed buffer or boundary-aware lossy |
| Tests (§6) | S–M | fake-worker black-box is the bulk |
| **Shell wiring total, after spawn core lands** | **≈1.5–3 d, one agent** | incl. tests |
| Defer: `spawnToFile` fidelity (option A), bash-tool + session-shell machine cwd, Windows argv/paths, retention cap | M–L each | separate rounds |

**Recommendation: do it now — immediately after the in-flight spawn core
lands; it is the right trigger and the cheap one.** Rationale vs r42 §4.1
options: this is option C narrowed to its honest core. Unlike option B
(invented shim endpoints), `/api/shell` machine-cwd is a *real* upstream
route with a *real* upstream test (`shell-machine-cwd.test.ts`); unlike
option A (internal-only), it gives the spawn leg a black-box proof through
the public surface with zero new routes (route coverage stays spec-matched).
It does **not** turn any upstream shim test green by itself (that test has
no live worker — both legs stay green via the preserved 503s), and it does
not need a waiver. Internal-only driver API remains the substrate; the
shell route is the organic caller. Defer the tool/session surfaces (§1.3):
they need an async-execution refactor upstream solves via the `Environment`
abstraction Rust doesn't have yet — honest sequencing, not scope fear.

## 6. Test plan

Unit (in `machine_driver.rs` tests, existing `fake_driver` channel pattern
`:405-410`): scripted worker asserts `start` frame exact
(`argv:[shell,"-c",cmd]`, cwd absolute, `env` only the two TERM keys,
`stdin:false`, no `outputFile`); `started`→pid; `output` overlap/gap
dedup; `exit{code}` / `exit{code:null,signal}` settle; `failed{start}`
surfaces message; kill repeat sends `SIGTERM` again on reconnect.

Black-box (`tests/official_pty.rs`, extend `shell_routes_shapes` `:1171-1219`
— it already pins local create/get/output/delete shapes and polls to
`exited`): new machine variant reusing the snow-initiator fake worker from
`tests/official_experimental.rs` (`machine_link_bb_dial` `:4501`, interop
leg `:4613-4705`, machine-routes legs `:4715+`):

1. Join fake worker as machine `r43box` with hello
   `{shell:"/bin/sh", capabilities:[]}` (proves option B needs no
   output-file capability); answer `start` with `started{pid:4242}`,
   two `output` chunks (`stdout` "hi\n", `stderr` "warn\n" interleaved by
   offset), `exit{code:3}`.
2. `POST /api/shell {command:"echo hi", cwd:"r43box:/tmp/work"}` → 200
   `running`, `shell:"/bin/sh"`, `pid:4242`; poll get → `exited`, `exit:3`;
   `/output` → `"hi\nwarn\n"`, cursor/size/truncated paging across two
   pages (cursor-resume, UTF-8 split edge included).
3. `DELETE` a still-running machine shell → fake worker receives
   `kill{SIGTERM}` (assert frame; assert *no* local signal relevance by
   using an absurd pid); entry then 404s on get.
4. Timeout: `timeout:200` with worker never exiting → kill frame(s) seen,
   status `timeout`, suffix text present.
5. Negative legs (existing behavior preserved): unknown machine
   (`nope:/tmp`) → 503 exact current body; known machine after worker
   disconnect → 503 offline; worker replies `failed{start}` → 503 with
   worker message, no entry created (list empty).
6. `~/…` cwd expands to hello `home` (assert argv cwd).

Regression: `shell_routes_shapes` local legs unchanged; `validate_workdir`
machine-prefix unit (`tools.rs:3708`) unchanged (tool surface deferred);
`shell-machine-cwd` upstream classification stays PASS-via-503s (r42-matrix
row: 2/0 PASS) — wiring must not break the unknown-machine leg.

Ports/processes per repo rule: any live probe on owned ports under
`/tmp/opencode/r43*`, killed + verified free (pattern §0); cargo only via
the flock rule (this round needed none).

## 7. Bottom line

The shell surface is a nearly ideal spawn trigger: real route, real upstream
test, async handler, existing entry/output/delete shapes to reuse, and an
already-correct 503 for every non-live case. The only honest blockers are
upstream of it — spawn core S1 and hello `shell` storage, both visibly in
flight in the working tree — plus three flagged warts (UTF-8 streaming
append, delete-never-local-kill, flag gating). Wiring cost after spawn core:
**≈1.5–3 days**. Recommendation: land spawn core, then wire
`/api/shell` machine-cwd (option B streaming first leg), defer
`spawnToFile` fidelity and the tool/session surfaces to later rounds.
