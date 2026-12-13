# R30-4 post-spawn winsize: evaluation + implementation (options b2/d)

Scope owned this round: `Cargo.toml` (dep only, with evidence below),
`src/pty_ws.rs` spawn/resize regions, `tests/official_pty.rs` resize legs,
`tests/official_pty_socket.rs` resize pin. Question (from
`docs/r29-winsize.md` §9–§10): can hub/persistent terminals — and the
classic per-connection terminal behind the upstream pty-transport leg
("resize to 93x31, then `stty size` reports `31 93`") — get a *real*
post-spawn winsize, the child observing it via `TIOCGWINSZ`/`SIGWINCH`?

**Decision: adopt option (d), the `portable-pty` dependency (0.9.0, the
same major version upstream's process-daemon pins), implemented as a
master-backed spawn preferred over the existing `script`+fd-scrub chain.
Option (b2) (long-lived python PTY bridge) was evaluated and rejected.
Document-only was unnecessary: the dep passed every gate below.**

All cargo commands in this round ran ONLY via
`flock /tmp/opencode/cargo-bench.lock env CARGO_BUILD_JOBS=2 nice -n 10 …`.

## 1. Gate evidence measured before adopting the dep

### 1.1 Availability (honest cache/network state)

- `CARGO_HOME` here is `/home/user/.local/share/cargo` (there is no
  `~/.cargo`). Its registry cache (3,568 crates) contained
  `filedescriptor-0.8.3`, `libc`, `rustix`, `downcast-rs-1.2.1`,
  `shell-words-1.1.1` — but **not** `portable-pty`, `nix 0.28`, or
  `serial2`. The vendored-cache route alone would have answered "not
  present".
- Network WAS available: docs.rs + crates.io API fetches succeeded, and
  a scratch crate under `/tmp/opencode/pty-size-probe` fetched
  `portable-pty 0.9.0` (+ `nix 0.28.0`, `serial2 0.2.40` and the rest of
  its closure) from crates.io without issue. Adoption therefore depends
  on crates.io reachability at build time, like every other dep.

### 1.2 MSRV vs this crate's `rust-version = "1.89"`

- crates.io metadata for `portable-pty 0.9.0` (2025-02-11):
  `rust_version: null` (no declared MSRV), edition 2018, ~29 KB crate,
  8 source files / ~1,909 LOC. Deps (unix-relevant): `anyhow`,
  `downcast-rs`, `filedescriptor ^0.8.3`, `libc`, `log`, `nix ^0.28`,
  `serial2`, `shell-words` (windows-only: `bitflags`/`lazy_static`/
  `winapi`/`winreg`).
- `cargo metadata` on the fetched closure: every dep that declares an
  MSRV declares ≤ 1.71 (`log`/`proc-macro2`/`quote`/`syn` 1.71, `nix`
  1.69, `anyhow` 1.68, `libc` 1.65, `serial2` 1.63, `thiserror` 1.61,
  `bitflags 2` 1.56, `cfg-if` 1.32). The undeclared ones
  (`downcast-rs`, `filedescriptor`, `shell-words`, `bitflags 1`) are
  edition-2018-era crates predating MSRV declarations.
- **Decisive check, not inference:** no 1.89 toolchain existed on this
  host (only rustc/cargo 1.100.0, no rustup), so a minimal 1.89.0
  toolchain was installed into `/tmp/opencode/rustup189-home` and the
  scratch probe (exercising `openpty`/`spawn_command`/`resize`/
  reader/writer) was built with it: **compiles and links clean on
  rustc 1.89.0**. After implementation, the whole repo also passes
  `cargo check` under 1.89.0 (separate `CARGO_TARGET_DIR`, 2026-12-13).

### 1.3 Binary size delta (release, this repo's profile)

Same profile as `Cargo.toml` (`opt-level 3`, fat LTO, `codegen-units 1`,
`panic=abort`, `strip`) in the scratch crate:

| Build | Bytes |
| --- | --- |
| empty `main` | 290,800 |
| + `portable-pty 0.9.0` exercised | 452,200 (Δ **161,400**) |
| refined baseline (already links `anyhow`+`log`+`libc`, as the real binary does) | 304,568 |
| refined baseline + `portable-pty` | 450,888 (Δ **146,320**) |

Repo release build: 11,127,416 → **11,231,736** (Δ 104,320 vs the
immediately preceding release binary; the tree carried concurrent
parent-session changes, so the isolated scratch Δ is the clean gate
number). Either way **< 300 KB gate passed** by a wide margin; the
windows-only deps contribute nothing on linux.

## 2. The fd-scrub question (brief's premise was wrong — evidence)

The round brief assumed "portable-pty child inherit fds — must still
scrub … `pre_exec` forbidden". Reading the fetched **0.9.0** source
(`registry/src/…/portable-pty-0.9.0/src/unix.rs`) shows the opposite:

- `SlavePty::spawn_command` builds a std `Command` and registers a
  `pre_exec` **inside the dependency** (its `unsafe`, not ours —
  `#![forbid(unsafe_code)]` binds this crate's code only): reset
  signal dispositions, clear signal mask, `setsid()`, `TIOCSCTTY` on
  fd 0 (controlling terminal → real `SIGWINCH` delivery), then
  **`close_random_fds()`** (unix.rs:152, called at :276): enumerate
  `/dev/fd` (→ `/proc/self/fd` on linux), `close(2)` every fd > 2.
- Master/slave fds get `FD_CLOEXEC` in the parent (`cloexec()`), and
  the parent's slave copy is dropped after spawn; the child keeps
  only the dup'd slave on 0/1/2.

So fd-scrub and master ownership **coexist** through `spawn_command` —
no python wrapper around the master spawn is needed, and the
long-lived hub child provably holds no ancestor flock copy (the
pre-existing integration assert `…holds no harness flock copy` passes
on the new path under flock-wrapped cargo). Caveats, honestly:

- `close_random_fds` silently does nothing if `/dev/fd` cannot be
  listed (dep swallows errors). Linux/macOS both provide it; a
  `/dev/fd`-less unix would fall back to CLOEXEC-only hygiene.
- Closing fds in `pre_exec` runs before `exec`; std's spawn-error
  pipe could in principle be closed if the later `exec` then fails,
  masking the error. The hub path preflights the program
  (`program_spawn_error`, preserved from R29-4) so missing-program
  still returns `Err(NotFound)` with nothing inserted; the classic
  `ws_handler` command was already spawned once successfully by its
  hub registration.

## 3. Decision matrix

| Option | Post-spawn resize | Fd hygiene | Runtime cost | Verdict |
| --- | --- | --- | --- | --- |
| **(d) `portable-pty` master (adopted)** | Real `TIOCSWINSZ` + `SIGWINCH` (ctty set by dep) | Dep `pre_exec` closes fd>2; CLOEXEC pair | +146 KB binary (isolated Δ), zero extra processes, upstream-shaped (process-daemon uses the same crate) | **Adopted.** Passed MSRV/size gates; hub resize already funnels through `PtyHandle::set_size`, so one choke point |
| (b2) python `pty.openpty()` bridge proxy | Real (bridge ioctls its master) | Bridge closes inherited fds at startup | Long-lived python per terminal (~10 MB-class RSS vs this crate's low-memory premise, `Cargo.toml:6`), framed server↔bridge protocol replacing raw `write_input`/stdin-writer, bridge kill/EOF semantics redesign, python3 becomes a hard runtime dep for every terminal | Rejected: python itself is <150 lines, but the Rust framing/lifecycle plumbing + permanent per-terminal interpreter cost > (d), for zero fidelity gain over (d) |
| (b1) `script`+wrapper (R29-4, kept as fallback) | Record-only | Wrapper closes fd>2 pre-exec | ~2 MB `script` per terminal, no dep | Kept as fallback when master spawn unavailable |
| Document-only | — | — | — | Rejected: (d) viable and cheap; persistent HTTP resize was already wired to `set_size` (`routes_misc.rs:7056`), so the ioctl is a small, contained change |

## 4. Implementation (all in `src/pty_ws.rs` unless noted)

- `Cargo.toml`: `portable-pty = "0.9"` (lock resolves 0.9.0). MSRV/size
  evidence: §1.
- New `spawn_terminal_master` (unix; non-unix stub returns
  `Unsupported`): `native_pty_system().openpty(PtySize)` at the
  effective create size, `CommandBuilder` (args, cwd, env
  override-on-inherit — same semantics as `spawn_child_env`),
  `slave.spawn_command`, then `try_clone_reader` + `take_writer`
  (one merged stream, like the `script` path). Errors after spawn
  kill+reap the child before returning.
- `TerminalChild` reshaped: `child: Box<dyn portable_pty::Child +
  Send + Sync>` (std `Child` implements the trait, so `script`/stdio
  spawns box in unchanged), plus `stdin`/`stdout`/`stderr` trait
  objects and `master: Option<Arc<Mutex<Box<dyn MasterPty + Send>>>>`
  (`MasterPty` is `Send`-only — `RefCell` writer flag — hence the
  `Mutex`). Manual `Debug` impl.
- `PtyHandle` unified on the same boxes (`new_with_size` kept for the
  unsized stdio path; new `new_with_terminal` + shared `from_parts`).
  `master` retained on the handle; `set_size` now records **and**
  ioctls through it (best-effort, logged on failure; zero dims fall
  back to 80x24 for the ioctl only). Every existing resize caller —
  `PtyHub::resize`, attach `control`/`resize`, daemon resize ops —
  gets real resize for free. `exit_code` maps portable
  `ExitStatus` (signal → `None`, else `i32::try_from(exit_code)`),
  identical outcomes to the old std `status.code()`.
- Kill semantics change (documented at `PtyHandle::kill`): termination
  now goes through portable-pty's `Child::kill` for a std child —
  `SIGHUP`, ~250 ms grace poll, then `SIGKILL` — instead of immediate
  `SIGKILL`. Dropping the master writer on stdin-close sends the
  slave `\n`+`VEOF` (dep `UnixMasterWriter` drop), the PTY analogue
  of the old pipe EOF.
- Preference order, both surfaces: **master → `script`+wrapper →
  stdio**. `spawn_terminal_clean` (hub, sized) preflights the program
  then tries master; `ws_handler` (classic) tries master then the
  unchanged `spawn_terminal` script/stdio spawn. Fallback failure
  keeps the old diagnostic-frame behavior.
- **Collateral fix (regression caused by the kill grace):**
  `PersistentDaemon::shutdown` flipped `running=false` *before*
  killing terminals; the detached daemon's main thread parks on that
  flag (100 ms poll in `run_pty_daemon`) and exits the process when
  it flips — truncating shutdown before `service.json` removal once
  kills took ~50–250 ms instead of ~1 ms. Deterministic pre-fix
  failure of `persistent_pty_root_writes_service_json_…` (3/3 runs,
  daemon zombie, `service.json` + socket left behind; reproduced
  manually outside the test harness). Fix: flip `running` **last** in
  `shutdown()`. Test passes again; this is the only daemon-region
  touch and it is load-bearing for the new kill path.

### Remaining gap (not this round's files)

The ordinary HTTP `pty.update` route is still a shape stub in
`routes_misc.rs` (never calls the hub), and `ws_handler` receives
only `cmd`/`cwd` — no pty id to key a live-master registry by. So
upstream's exact leg (`client.pty.update(...)` → `stty size`) still
needs route→registry wiring outside this round's ownership. What is
real now: the same child-observed resize via the WS JSON frame
(ordinary) and via HTTP persistent update → `hub.resize` →
`set_size` (persistent). Also untouched, pre-existing: the
`__pty-daemon` self-spawn still does no fd scrubbing (r29 §8 latent
instance; daemon-region, not owned here).

## 5. Tests

New/updated (`flock … CARGO_BUILD_JOBS=2 nice -n 10 cargo test …`):

- Unit `spawn_terminal_master_resize_is_observed_by_child`: loop
  child prints `24 80`, master resize to 93x31, next line prints
  `31 93`. Pass.
- Unit `hub_set_size_resize_is_observed_by_child`: sized hub create,
  `set_size(93,31)`, ring shows `31 93`. Pass.
- Integration `ordinary_pty_resize_frame_changes_child_winsize`:
  WS `{"cols":93,"rows":31}` frame → child `stty size` = `31 93`;
  frame not forwarded to stdin. Pass.
- Integration `persistent_pty_update_resize_changes_child_winsize`:
  HTTP PUT size 93x31 → attached loop child prints `31 93`. Pass.
- Existing pins updated for direct-child pid semantics (master path
  pid = the command, not `script`):
  `persistent_pty_create_size_is_real_initial_winsize_and_fds_scrubbed`
  (gate relaxed to `stty` presence; fd assertions unchanged). Pass.
- `tests/official_pty_socket.rs` resize pin (header divergence #2)
  rewritten: broadcasts/recorded size unchanged; child-observed
  resize called out as master-path-real / fallback-record-only.
  `control_and_input_resize_records` passes unchanged.

Full results: `pty_ws` unit 64/64; `official_pty` 64/64;
`official_pty_socket` 12/12. Whole-repo `cargo check` clean on
rustc 1.89.0; clippy (1.89, `--tests`) shows only the file's
pre-existing pedantic noise on our lines (`similar_names` cmd/cwd
throughout) plus three new warnings in new code, all fixed
(`from_parts` arg count allow, two cast fixes). Release build +
size: §1.3.

## 6. Verification performed

- Read `docs/r29-winsize.md`, `src/pty_ws.rs` spawn/resize regions,
  `routes_misc.rs` resize wiring, upstream expectations via r29.
- Fetched `portable-pty 0.9.0` source + crates.io metadata; read
  `unix.rs` `close_random_fds`/`pre_exec` and `lib.rs` trait surface
  in the extracted crate (not just docs.rs).
- Scratch size measurements (§1.3) and 1.89.0 scratch build (§1.2),
  both under the flock discipline; toolchain installed only under
  `/tmp/opencode/rustup189-home`.
- Manual root-mode daemon probe under `/tmp/opencode/r30probe/`
  reproduced the shutdown race pre-fix and confirmed the fix path;
  probe server killed, port 15431 verified free.
- No other files touched; probe/scratch artifacts live only under
  `/tmp/opencode/` (pty-size-probe, rustup189-home, target189,
  r30probe).
