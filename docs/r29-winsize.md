# R29-3 winsize feasibility for hub/persistent terminals (docs only)

Scope: assessment only, no code edits, no builds (one bounded probe, §2).
Question: can hub/persistent terminals (`PtyHub`, stdio pipes today) get a
*real* winsize — the child observing `stty size` / `TIOCGWINSZ` — without
`unsafe` in this crate (`src/main.rs:1` `#![forbid(unsafe_code)]`,
`Cargo.toml:28-29`)? Paths evaluated: (a) same-binary re-exec helper doing
fd hygiene with std only, (b) python3/perl wrapper child that closes fds
then execs `script(1)`, (c) plain `script(1)` child as today on the classic
path. Plus upstream test expectations (§3) and the flock-fd deadlock (§8).

Files read: `src/pty_ws.rs` (module docs :23-64, `spawn_child_env`
:166-179, `PtyHandle` :443-480, `PtyHub::create_with_id_env` :943-971,
`ws_handler` :1208-1272, detached-daemon spawn :4236-4449, `spawn_terminal`
section :5719-5909 + tests :5932-5959), `src/routes_misc.rs` (ordinary
`pty_create`/`pty_update`/`pty_connect` :6043-6147, persistent create
:6662-6887, `persistent_info` :6205-6258, `persistent_update` :6957-7057),
`src/main.rs:1`, `Cargo.toml`, ported tests `tests/official_pty.rs`,
`tests/official_pty_socket.rs`, upstream checkout
`/tmp/opencode/upstream` (`pty-transport.test.ts`,
`persistent-pty.test.ts`, `pty-socket.test.ts`, process-daemon `service.rs`).

## 1. Current state: three spawn shapes, one size truth (recorded)

| Path | Spawn | Size reaching child |
| --- | --- | --- |
| Classic `ws_handler` (per-connection) | `spawn_terminal(cmd, cwd, 80, 24)` (`pty_ws.rs:1211`) → util-linux `script -qec "stty cols C rows R; exec …" /dev/null` when `script` on PATH, else stdio pipes (:5881-5909) | **Initial winsize real** on script path (inner `stty` does `TIOCSWINSZ` on the slave before `exec`, :5848-5858); 80x24 hardcoded. Post-spawn resize: JSON frame only recorded (`last_size`, :1265-1272). |
| Hub (`PtyHub::create_with_id_env`) | `spawn_child_env` stdio pipes, captured ring from spawn (:967, :943-971) | None. `isatty()==false`, no winsize. `handle.size` defaults 80x24 (:463); create size is not threaded in on the local persistent path (`routes_misc.rs:6829` — meta cols/rows stored :6872-6873 but `persistent_info` prefers handle size :6213-6219; daemon path does `set_size` after spawn, `pty_ws.rs:3279`). |
| Detached daemon (`__pty-daemon`, R25-2) | Same hub stdio spawn inside daemon process (`create_own_pty` → `hub.create_with_id_env`, :3276) | None (record via `set_size` :3279). |

Deliberate divergences already documented in-code: module limitations
`pty_ws.rs:32-37` ("no `TIOCSWINSZ`… recorded only"), hub comment
:956-966 (see §8), spawn-terminal section :5740-5744 (no resize after
spawn: no slave fd held), :5760-5763 (hub stays stdio).

Ordinary (non-persistent) resize is doubly unwired today: `pty_update`
(`routes_misc.rs:6081-6085`) is a shape stub that never calls
`PtyHub::resize`, and the hub child it would resize is a *different
process* from the `ws_handler` child anyway (`pty_connect` spawns fresh,
:6143; choice-A incoherence, `docs/r4-pty-notes.md:170-178`).

## 2. Bounded probe (existing binary, classic endpoint)

No build. Binary `target/debug/opencode-rust` (mtime 15:47, predates this
round; newer than `src/pty_ws.rs` 15:47:41 / `main.rs` 15:33). One
sequential `nice -n 10 bun` client script
(`/tmp/opencode/r29-winsize/probe.ts`, outside repo) spawned the server on
127.0.0.1:15429 with temp DB/dir, created an ordinary PTY whose child is
upstream pty-transport's loop (`size` → `stty size`), minted a ticket,
connected over WS, then:

```
create status 200 id pty_9ZoVB5YZoqHgiEPN4ZoVB5
INITIAL stty size = 24 80
pty.update status 200                      (PUT {"size":{"cols":93,"rows":31}})
AFTER-RESIZE stty size = 24 80             (upstream expects '31 93')
raw tail: "ready\r\n24 80\r\n24 80\r\n"
```

i.e. initial winsize is real through `script`+`stty` prefix; neither the
HTTP `pty.update` nor a WS `{"cols":93,"rows":31}` frame changes the
running child's winsize. Server killed after; port 15429 verified free,
no probe children left.

## 3. Upstream test expectations for resize

Searched upstream `packages/server/test/{pty-transport,persistent-pty,pty-socket,persistent-pty-handoff}.test.ts`,
`packages/core/test/{persistent-pty-daemon,persistent-pty-session}.test.ts`,
`packages/client/test/solid-pty{,-protocol}.test.ts`, and process-daemon
Rust tests. Findings:

**Ordinary PTY — child-observed post-spawn resize IS asserted (only place).**
`pty-transport.test.ts:41` child: `size) stty size`; `:98-100`:
`client.pty.update({size:{rows:31,cols:93}})` then send `"size\n"`, expect
output contains `"31 93"`. This is a live-master `TIOCSWINSZ` requirement
(upstream process-daemon `service.rs:1291-1299,1370-1378`:
`master.resize(PtySize{rows,cols,…})` via portable-pty +
ghostty `terminal.resize`). Our ported test
(`tests/official_pty.rs:1847`, divergence documented :1839-1845) asserts
only that a resize frame is not forwarded to stdin and the shell stays
alive (:1868-1875); §2 confirms the upstream leg fails today.

**Persistent PTY — only recorded size / frames asserted, never child winsize.**
`persistent-pty.test.ts:140-195` resize leg: create `{40,10}` (:165) →
rename leaves `{40,10}` (:179) → update `{50,12}` → `toMatchObject`
size `{50,12}` (:190) → title-clear keeps `{50,12}` (:195). No `stty size`
sent to the child. Neighbouring size asserts are likewise record/screen:
snapshot `screen:{cols:40,rows:4}` (:91) is the daemon ghostty emulator's
grid (child is `seq 1 20; exec cat`, :57 — winsize-insensitive); default
`{80,24}` (:382); socket leg counts `resized` frames and final recorded
size `{70,20}` (:788-814, handler :881-888 requires `checkpoint` string —
Rust sends `""`, pinned divergence `tests/official_pty_socket.rs:85-89`).
`pty-socket.test.ts` (89 lines) has no resize content; daemon/session core
tests have no resize/stty asserts (only client protocol parsing of
`resized` frames, `solid-pty-protocol.test.ts:29,39`).

**Rust ported tests pin record-only for hub/persistent.**
`persistent_pty_renames_and_resizes_independently`
(`tests/official_pty.rs:2144-2202`): PUT size → GET/snapshot `cols/rows`.
`control_and_input_resize_records` (`tests/official_pty_socket.rs:1200-1286`):
`resized` broadcasts + fresh-attach `info.size`; header :88-89 pins
"child is a stdio pipe, so no real winsize is applied". Unit
`resize_is_recorded_per_handle` (`pty_ws.rs:1992`). Conversely the classic
primitive's *initial* winsize is already pinned:
`spawn_terminal_script_sets_winsize_before_exec` (:5948-5959, `37 123`
for 123x37) and echo/ONLCR (:5932-5945).

Conclusion: real *initial* winsize (and `isatty`, line discipline) for hub
children is fidelity beyond what upstream persistent tests assert; real
*post-spawn* resize is test-required only for the ordinary transport leg.

## 4. Constraint inventory: what safe std actually offers (verified)

| Primitive | Safe? | Evidence |
| --- | --- | --- |
| `CommandExt::pre_exec` (close fds in forked child) | **No — `unsafe fn`** | std `CommandExt` docs (rust 1.100): `unsafe fn pre_exec<F>(…)`. Also `before_exec` unsafe+deprecated. Using it would need an `unsafe` block → trips `#![forbid(unsafe_code)]`. In-tree precedent already relies on this: detached-daemon comment `pty_ws.rs:4244-4253` ("`pre_exec(setsid)` is unavailable"). |
| `File::from_raw_fd` / `OwnedFd::from_raw_fd` (wrap enumerated fd, drop to close) | **No — `unsafe fn`** | std `FromRawFd` docs: `unsafe fn from_raw_fd(fd: RawFd)`. Requires caller guarantee the fd is owned/open — precisely what an unknown inherited fd lacks. |
| `BorrowedFd::borrow_raw(n)` (then `try_clone_to_owned` + drop clone) | **No** — and useless | `borrow_raw` is `unsafe`; cloning duplicates to a *new* fd whose drop does not close the original. |
| Drop `OwnedFd`/`File` handles the server itself owns | Safe, but **irrelevant to exec inheritance** | std guarantees fds opened by std are close-on-exec (std `CommandExt::exec` docs: "all file descriptors opened by the standard library" are CLOEXEC). Std-owned handles never reach an exec'd child anyway; dropping them pre-spawn buys nothing. |
| `/proc/self/fd` scan + `File::open("/proc/self/fd/N")` + drop | Safe, but **does not close fd N** | Opening via `/proc/self/fd/N` creates a *new* open file description (reopen by path; pipes/sockets fail with ENXIO). Dropping closes the new description. `flock(2)` locks live on the original description → lock untouched (§8). |
| `close_range(2)` / `close(2)` by number | **No std API exists** | std has no close-by-number; `OwnedFd` drop is the only close, reachable only via safe constructors (fresh opens) or unsafe `from_raw_fd`. |
| `rustix` crate as safe-syscall route | **No for raw fds** | docs.rs rustix 1.1.6: `rustix::io::close` is `pub unsafe fn close(raw_fd)`. Its safe APIs operate on `OwnedFd`/`BorrowedFd`, which for unknown numbers still need unsafe construction. A new dep would not dodge the lint for this operation. |
| `process_group(0)`, `current_exe` re-exec, `/bin/sh` trap wrapper | Safe ✓ | Already used in-tree for `__pty-daemon` (`pty_ws.rs:4407-4449`). Not blockers. |

The dangerous fds are exactly the ones with no Rust handle: inherited
non-CLOEXEC fds from the server's ancestors (the harness flock, §8) — and
any C-dependency fd opened without CLOEXEC whose number the Rust code
doesn't retain. Enumeration can *find* their numbers safely
(`std::fs::read_dir("/proc/self/fd")`, already used for the foreground
scan :806-853); safe std cannot *close* them. This asymmetry decides (a).

## 5. Path (a): same-binary re-exec helper with std-only fd hygiene — REJECTED

Design (plumbing is proven in-tree): `PtyHub` spawns
`current_exe __pty-spawn <script> -qec <inner> /dev/null` (stdio piped as
today); the helper closes fds >2, then `CommandExt::exec()` replaces its
image with `script` (same pid through both execs — wrapper disappears,
`PtyHandle.pid` semantics unchanged). `__pty-daemon` mode (:4256-4272,
:4407-4449) is the exact precedent for hidden-mode re-exec + sh wrapper +
`process_group(0)`.

It fails at exactly one step — closing unknown inherited fds — and §4 shows
every std route to that step is either `unsafe` (forbidden), nonexistent
(`close_range`), or a no-op for the original description
(`/proc/self/fd` reopen). Closing only *known* handles (DB, listener,
sockets the server retains) leaves the flock fd — unknown number, no
handle — untouched. A long-lived helper that instead *proxies* a `script`
child (staying alive to forward pipes) also fails §8: the helper itself
would hold the inherited flock copy for the terminal's whole life, which
is the deadlock condition, and on owner death it orphans holding it.

Verdict (a): plumbing feasible, fd hygiene impossible in safe std. The
helper would still be useful as the *spawner* of the path-(b) wrapper
(§6) — i.e. (a) collapses into (b) at the close step.

## 6. Path (b): external wrapper closes fds, execs `script` — FEASIBLE (initial winsize)

Wrapper is a one-shot child: spawn → enumerate & close fds >2 → `execv`
`script` (same pid, wrapper image gone, no proxy process, no per-byte
cost). Server side reuses existing `find_on_path` (:5825-5827) and
`script_command` (:5848-5858) unchanged; chain:

```
PtyHub ──Command──▶ python3 -I -c SRC <abs script> -qec <inner> /dev/null
                    └─ close(fd>2 ∀ open) ─execv─▶ script ─forkpty─▶ sh ─exec─▶ cmd
                        (0,1,2 = pipes to server, preserved)
```

Python3 (primary; present here `/usr/bin/python3` 3.14.11, `os.closerange`
builtin verified):

```python
import os, sys
try:
    fds = [int(x) for x in os.listdir("/proc/self/fd")]   # collect first
except OSError:
    try: fds = [int(x) for x in os.listdir("/dev/fd")]
    except OSError: fds = range(3, min(os.sysconf("SC_OPEN_MAX"), 65536))
for fd in fds:
    if fd > 2:
        try: os.close(fd)
        except OSError: pass
os.execv(sys.argv[1], sys.argv[1:])   # argv[1:] = [script, -qec, inner, /dev/null]
```

Notes baked into the recipe: `listdir`'s own dir fd is closed by CPython
before the list returns, and closing after collection avoids iterator
invalidation; enumeration is O(open fds), so it avoids any
`closerange(3, SC_OPEN_MAX)` cost (soft limit measured here: 1048576) and
works on kernels without `close_range(2)`; `execv` with the absolute
script path resolved server-side by `find_on_path` (no PATH re-lookup
inside the wrapper). Hardening: `python3 -I` (isolated: ignores
`PYTHONPATH`/`PYTHON*` env, which a daemon `create_pty` caller controls);
strip `PYTHONWARNINGS` anyway via `env_remove` for belt-and-braces on old
pythons. Wrapper stderr traceback on exec failure lands in the hub ring's
stderr reader — acceptable diagnostic; child exit is visible via
`try_wait`.

Perl fallback (core only; present here `/usr/bin/perl` 5.44,
`POSIX::close` verified): same enumeration via `opendir/readdir` on
`/proc/self/fd` (fallback `/dev/fd`, best-effort), `POSIX::close` each
>2, `exec { $script } "script", @args`. Must `env_remove("PERL5OPT")`,
`PERLLIB`, `PERL5LIB` — `PERL5OPT` env injection would otherwise run
attacker-chosen code in the wrapper (same class of concern `-I` solves
for python).

Availability/portability: both interpreters present in this environment;
repo scripts already hard-require python3 for live smokes
(`scripts/live-smoke.sh:105-106` pattern) — a dev-env assumption, not a
runtime guarantee. Mitigate with a fallback chain settled *per spawn*:
script+python3 → script+perl → (hub: stdio as today; classic: direct
script as today). macOS ships both (python3 stub may defer to absent
Xcode CLT — isolated-mode invocation still fails cleanly → perl/stdio
fallback; perl is deprecated-but-present). Windows: util-linux `script`
normally absent, so the chain is never entered and stdio fallback stands.
One-shot startup cost (interpreter boot before exec) is paid once per
terminal, not per byte; no long-lived interpreter.

Sub-variant (b2) *bridge proxy* (python `pty.openpty()` owns the master,
forwards bytes, interprets in-band resize frames from the server): the
only external-wrapper shape that also delivers *post-spawn* resize
without a Rust dep. Costs: long-lived python process per terminal
(~10MB+ RSS class vs ~2MB script; this crate's premise is low memory,
`Cargo.toml:6`), a framed server↔bridge protocol replacing raw
`write_input`, canonical/echo/binary-transparency edge cases, kill/EOF
semantics redesign. Viable, but disproportionate for the persistent
surface where no upstream test asserts post-spawn child winsize (§3).
Defer; revisit only if the ordinary-transport leg (§3) is prioritised
and the dep route (§9) stays excluded.

Sub-variant (b3) `/bin/sh` fd loop (`for d in /proc/self/fd/*; eval
"exec ${d##*/}>&-"`): zero new interpreter deps (`/bin/sh` already assumed,
cf. daemon spawn :4415-4417), but multi-digit fd redirection portability
(dash vs bash) and the shell's own transient glob fd make it spike-only;
python/perl enumeration is predictable. Not recommended as primary.

What (b1) does **not** fix: post-spawn resize (script still owns the
master; server holds only pipes — §7), and orphan-on-owner-death compute
leak (script ignores stdin EOF, :5966-5968 — but with fds closed the
orphan holds no flock, §8).

## 7. Path (c): direct `script` child (today's classic shape) — initial only

Already proven: probe §2 initial `24 80`; unit `37 123` (:5948-5959).
Post-spawn resize is structurally impossible here: the server holds no
master/slave fd to `TIOCSWINSZ`; there is nothing to ioctl. Sending
SIGWINCH to `script` does not help — util-linux `script` forwards window
changes by copying winsize from its own stdin, which is a pipe here
(`TIOCGWINSZ` fails/no-ops). In-band `stty cols …` injection into the
child's stdin is rejected: it corrupts the program's input stream and
only "works" for a shell sitting at a prompt. `COLUMNS`/`LINES` env is
not a winsize (only env-reading programs notice; `TIOCGWINSZ` unchanged).

For hub use, direct `script` is the exact shape that deadlocked (§8) —
acceptable for classic per-connection children (killed on socket close,
:1224-1229 + `kill_and_wait`), rejected for long-lived hub children
unless wrapped per §6.

## 8. Flock-fd inheritance deadlock: mechanism and per-path risk

In-code record (`pty_ws.rs:956-966`, repeated :5760-5763): a `script` hub
child "inherits ancestor fds such as a harness flock — observed
deadlocking later flock-wrapped cargo runs"; CI notes corroborate orphan
`script` children needing manual cleanup (`docs/r19-ci.md:109` pid 5183;
`docs/r20-ci.md:142`).

Mechanism: `flock(2)` locks attach to the open file *description*.
Fork/exec dup the fd (same description) for every non-CLOEXEC descendant;
the lock releases only when the last process holding that description
closes/exits. Ancestor chain (flock/cargo/test → server) legitimately
holds its copy while alive. Any *long-lived* descendant holding a copy
past the ancestors' exit keeps the lock alive forever → later
`flock -w …` waits indefinitely (observed; manual kill required).

| Scenario | Holds flock copy? | Releases when |
| --- | --- | --- |
| Hub stdio today (`cat`/`sh` on pipes) | Yes — inherited non-CLOEXEC ancestor fd passes Command spawn too | Server death: stdin pipe EOFs → child exits → copy closes. Safety-by-mortality, not hygiene. (Grandchildren that outlive the shell, :60-62, hold it until they exit — bounded by their life.) |
| Hub direct `script` (c) | Yes, in `script` + command + grandchildren | **Never reliably**: script ignores stdin EOF (:5966), so orphan script+`cat` hold the copy indefinitely → deadlock (the observed incident). |
| Hub wrapped `script` (b1) | **No** — wrapper closes before exec; script/command never receive the copy | Lock tracks only ancestors+server; orphan terminals (compute leak only) cannot block `flock`. |
| Classic `ws_handler` direct `script` today | Yes, for connection lifetime | Socket close kills+reaps (:1208+); server SIGKILL mid-connection orphans one — narrow window, same fix available via (b1) in the shared spawn path. |
| Detached `__pty-daemon` today (adjacent finding, code inspection) | Yes — daemon spawn (:4407-4449) closes nothing, and the daemon is *designed* to outlive the server | Only on daemon `shutdown`/kill. Latent instance of the same bug even with stdio terminals; fix by closing fds at daemon spawn (wrapper or daemon-startup enumeration — daemon is same-binary, so §5 applies: needs the external wrapper, or close at spawn via §6 chain). |

## 9. Excluded path (d), for completeness: `portable-pty` dependency

Upstream's mechanism (process-daemon `Cargo.toml:16` `portable-pty =
"0.9.0"`; `master.resize` TIOCSWINSZ). Its public API is safe-fn
(`openpty(PtySize)`, `MasterPty::resize`/`try_clone_reader`/`take_writer`
per docs.rs 0.9/1.x) and its unsafe (libc `openpty`/`ioctl`/`close`, incl.
its own `/dev/fd`-scan fd closing in `spawn_command`) is contained in the
dependency crate — `#![forbid(unsafe_code)]` binds this crate's code, not
transitive deps, so (d) is *legally* compatible with the lint. It is
excluded here by the brief (paths a–c) and by this crate's minimal-dep
posture (13 direct deps, `Cargo.toml:13-26`); it is also the only route
besides (b2) to true post-spawn resize. If full parity (incl. the
ordinary `pty-transport` stty leg) is ever prioritised over dep posture,
(d) is the upstream-shaped answer — a policy decision, not a feasibility
one.

## 10. Verdict and recipe

**Verdict.** Hub/persistent terminals can get a real *initial* winsize
(and real PTY: `isatty`, line discipline, job-control signals) without
unsafe **only via (b1)**: an external fd-closing wrapper exec'ing
`script(1)`, reusing today's `script_command` stty prefix, gated on
script+wrapper presence with stdio fallback. (a) is impossible in safe
std (§4-5); direct (c) for hub reproduces the flock deadlock (§7-8).
*Post-spawn* resize stays record-only under (b1) — consistent with every
upstream persistent assertion (§3); the one upstream child-observed
post-spawn assert (ordinary transport) needs master ownership — (b2) or
(d) — deferred as a separate decision.

**Recipe (future implementation round; not done here).**

1. `pty_ws.rs`: add `FD_CLOSING_WRAPPER` python source (§6 verbatim,
   `python3 -I -c`) + perl fallback source; `find_on_path("python3")` →
   `find_on_path("perl")` chain. New spawn helper used by hub:
   `spawn_terminal_clean(cmd, cwd, cols, rows, env)` → tries
   script+wrapper, else falls through to existing `spawn_child_env`
   stdio. Keep `spawn_terminal` (classic) semantics; optionally route it
   through the wrapper when present (hardens classic flock window, §8)
   and update the `is_real_pty == script_present` unit assert
   (:5937-5940) to the wrapper-chain condition. `env_remove`:
   `PERL5OPT/PERLLIB/PERL5LIB` (perl), `PYTHONWARNINGS` (defence in
   depth under `-I`).
2. Thread create size into hub spawns (fixes the §1 local-path drop):
   `create_with_id_env` gains a size parameter (or new
   `create_with_id_env_size`); local `persistent_create_impl` passes its
   parsed `(cols, rows)` (`routes_misc.rs:6698-6702`); daemon
   `create_own_pty` passes at spawn instead of post-hoc `set_size`
   (:3279 — keep the record in sync). Do **not** switch the ordinary
   `pty_create` registration child (`routes_misc.rs:6073`, pid-0 stub,
   no output consumer) — persistent + daemon-owned hubs only; classic
   `ws_handler` already spawns its own script child.
3. Accept/document contract deltas of script-backed hub children:
   (i) *spawn-failure*: `script` spawns even for a missing program —
   inner shell reports 127 into the ring and the entry exists as
   exited, where stdio spawn returns `Err` (→ 503) and inserts nothing
   (:947-955 contract; unit test `create_with_id_rejects_…` uses sleep
   cmds, unaffected). Invalid-cwd rejection happens pre-spawn and is
   unchanged (`routes_misc.rs:6714-6724`). (ii) *pid*: direct child is
   `script` (wrapper execs into it, same pid); `foreground_process`
   deepest-descendant `/proc` walk (:806-853) already resolves
   script→sh→cmd. (iii) *kill*: SIGKILL to `script` closes the master →
   slave child gets SIGHUP; grandchildren ignoring HUP survive (existing
   caveat :60-62). (iv) *echo/canonical/CRLF*: real PTY echoes input and
   ONLCR-translates — ported hub tests written against stdio exactness
   (e.g. `printf …; exec cat` children in `official_pty_socket.rs`)
   will need upstream-style adjustments (children already `stty -echo`
   upstream; contains-style asserts mostly survive). Do **not** paper
   over this with a `stty -echo` prefix: upstream PTYs default echo on
   and interactive shells manage their own termios.
4. Adjacent flock hardening (independent of winsize): spawn
   `__pty-daemon` through the same fd-closing wrapper (§8 last row);
   classic `ws_handler` via step 1's optional routing.
5. Docs: update module limitations (`pty_ws.rs:23-64`: initial winsize
   real when script+wrapper chain active; post-spawn still record-only),
   hub comment :956-966, resize docstrings (:470-480, :994-1004), and
   `docs/PORTING.md` PTY caveats. Keep record-only wording for
   `resize()`/`attach_resize` broadcasts (frames unchanged).
6. Tests for the impl round: unit `stty size` through hub spawn with
   wrapper present (`37 123` pattern :5948-5959); fd-hygiene integration
   probe in harness style — server started under `flock`, persistent
   `cat` terminal created, server killed, assert `flock -n` succeeds
   immediately (fails deterministically under direct-script hub).
   Re-run `pty_ws` unit + `official_pty` + `official_pty_socket` suites
   under the usual flock+nice discipline.

## 11. Verification performed

- Code/doc reads listed in header; upstream grep/sed over
  `pty-transport.test.ts`, `persistent-pty.test.ts` (incl. :780-889
  socket leg), `pty-socket.test.ts`, process-daemon `service.rs`/
  `Cargo.toml`.
- §2 probe executed once, bounded, `nice -n 10`, existing binary only;
  output quoted verbatim; server/port/children cleaned up.
- std safety claims verified against current docs.rs (`CommandExt`
  `pre_exec`/`exec` CLOEXEC note, `FromRawFd`, rustix `io::close`) and
  the in-tree `pre_exec` precedent (:4244-4253); interpreter facts
  checked locally (`which`, versions, `os.closerange` builtin,
  `SC_OPEN_MAX`=1048576, perl `POSIX` load, `/proc/self/fd` present).
- No cargo/build/test run, no source edits (this doc is the only new
  file; probe script lives under `/tmp/opencode/r29-winsize/`).
