# R24-3 persistent PTY daemon layout (Rust side)

Implements blockers 2–3 of `docs/r23-persistent-pty.md` within the owned
regions (`src/pty_ws.rs` persistent-hub region, `src/routes_misc.rs`
persistent-handlers region, append-only tests in `tests/official_pty.rs`).
Blocker 1 (pre-attach output capture) landed in R23-14 and is not
re-touched here. Upstream files were read, not edited. Env plumbing in
the shim (`fetch.ts`/`process.ts`) is owned by the parallel shim team;
this round defines and documents the env names it must forward.

## Env contract (for the shim team)

| Env | Meaning | Rust behaviour |
| --- | --- | --- |
| `OPENCODE_RUST_PTY_ROOT` | Upstream `options.pty.root` (absolute fixture runtime dir). | First successful persistent create lazily creates `<root>/<uuid36>/service.json` + binds the daemon socket. Never created by list/get/read/handoff. Unset/empty = pre-R24 behaviour (no dir, no socket, legacy response extras). |
| `OPENCODE_RUST_PTY_HANDOFF_DIRECTORY` | Upstream `handoff.directory` for a replacement server. | If `<dir>/service.json` parses, is protocol 9 and names `…_INSTANCE_ID`, adopt that directory (same instance/token, our pid rewritten, same deterministic socket path, inherited ticket seeded). Gone/stale ⇒ boot fresh under `OPENCODE_RUST_PTY_ROOT` (test 7 semantics). |
| `OPENCODE_RUST_PTY_HANDOFF_INSTANCE_ID` | `handoff.instanceID`. | Instance-match check for adoption. |
| `OPENCODE_RUST_PTY_HANDOFF_TICKET` | `handoff.ticket`. | Seeded as the prepared ticket if `…_EXPIRES_AT` is in the future. |
| `OPENCODE_RUST_PTY_HANDOFF_EXPIRES_AT` | `handoff.expiresAt`, epoch ms. | Expiry for the seeded ticket. |
| `OPENCODE_PTY_SOCKET_DIR` | Upstream's own env (`process-daemon/src/daemon/unix.rs`). | Honoured verbatim: socket root is `<base>/opencode-pty-<uid>/`, default base `/tmp`. |

Forwarding recipe for `fetch.ts spawnDedicatedRust` (parallel-owned):
pass `options.pty.root` as `OPENCODE_RUST_PTY_ROOT`, and when
`options.pty.handoff` is present also the four `…_HANDOFF_*` vars. The
shim's `!options.pty?.handoff` exclusion in `process.ts` should stay
until the surviving-daemon blocker below lands (see test 6/7 notes).

## Layout parity (what upstream does, what Rust now does)

Upstream (`packages/process-daemon/src/daemon.rs`, `daemon/unix.rs`,
`protocol.rs`; `packages/core/src/persistent-pty/daemon.ts`,
`index.ts:193`): one daemon process owns all terminals. The server
mints one runtime id (`crypto.randomUUID()`) and spawns the daemon with
`--runtime-dir <root> --name <id>`. The daemon creates
`<root>/<id>/` (0700), binds
`/tmp/opencode-pty-<uid>/<sha256(canonical dir)[..32]>.sock` (0600),
and atomically writes `service.json` (0600, tmp+rename) with exactly
`{instance_id (32 hex, ≠ dir name), pid (daemon pid), protocol: 9,
socket, token (32 hex), features: []}`. The server discovers it by
reading that file and speaking framed JSON (`{token, request}` under a
4-byte BE length, max 8 MiB): `ping→pong`, owner connection
`own→owned` then only `prepare_handoff→{ticket, expires_at}` (120 s
TTL, `ownership.rs HANDOFF_TIMEOUT`) or `shutdown→ok`.

Rust (this round): same shape, in-process. One daemon directory per
server process — `<root>/<uuid36>/` (not per-terminal; upstream test 5
asserts exactly one directory entry) — written lazily on first
successful persistent create, `pid` = **server** pid, socket at the
same hashed short path, listener thread speaking the minimum
protocol-9 surface:

- Implemented ops: `ping`, `own` (instance + ticket check),
  `prepare_handoff` (owner conn only, cached 120 s ticket),
  `shutdown` (removes `service.json`, same-dir restart on next
  create), `list` (pty mode), `get`, `snapshot`, `read_rows`,
  `rename`, `terminate` — the last six via routes_misc daemon hooks
  over the metas/hub handles (snapshot checkpoint is empty: no
  ghostty screen state in this server).
- Unsupported ops answer upstream-style
  `{"type":"error","message":"unsupported request: <op>"}`:
  `subscribe` (streaming attach + tag-0 output frames), `create_pty` /
  `create_pipe` via socket, `write`/`input`/`control`/`resize`/
  `replay`/`wait`/`signal`/`set_metadata`. Client-mode adoption of an
  external (e.g. fakeDaemon) daemon is likewise not implemented.

## Info/handoff shape parity (blocker 2)

Upstream `PersistentPty.Info` is exactly Pty.Info +
`sessionID,userTitle,foregroundProcess,size,output`
(`packages/schema/src/persistent-pty.ts`); the handoff handler returns
the bare `{handoff}` object (`handlers/persistent-pty.ts:65,153-156`).
Rust now matches **when a root or handoff directory is configured**
(`pty_ws::persistent_upstream_exact_shapes`):

- Info/snapshot.info: schema fields only. No `data` change (upstream
  already wrappers list/get/create/update/snapshot/read in `data`).
- `POST …/handoff`: exactly `{"handoff":null}` when no daemon owner
  exists (satisfies upstream test:335 `toEqual`, and creates no root
  dir — asserted :339), else exactly
  `{"handoff":{"directory","instanceID","ticket","expiresAt"}}`
  (satisfies test 6/7 decodes at :540-544/:602-607).

With neither env set, legacy local shapes are preserved verbatim
(handoff-signal extras in Info/snapshot/handoff), so the already
ported Rust handoff tests in `tests/official_pty.rs` (round 13, which
assert those extras) pass unchanged. The gate is the documented
contract: shim-forwarded upstream runs always set the root, so they
get exact shapes; direct local runs keep the diagnostics.

Supporting change in the same region: create records the hub child's
`pid`/`created_ms`/handle on the meta and into the DB row
(`pid`, `created`), so an imported meta in a replacement process
reports the original child's pid (upstream test 6 compares `pid`
from list output). Shutdown now also stops the daemon listener.

## What upstream tests 6/7 still need

### Test 6 — restart handoff survival (`persistent-pty.test.ts:490`)

Still blocked, by design of the in-process hub (precise remaining
work, in order):

1. **`pid` survival (:547-548).** `service.json.pid` is our server
   pid; `Scope.close(original)` kills the dedicated Rust process, so
   the pid is dead — and the terminal child `cat` also dies because
   its stdin pipe EOFs on server death (documented in
   `pty_ws.rs create_with_id`). Fix requires the upstream model: PTYs
   owned by a *separate surviving daemon process* (distributable
   `opencode-pty` binary, or this binary spawned in a daemon mode —
   needs `main.rs` entry wiring outside this round's owned regions,
   plus PTY-master/replay ownership moving into that process).
2. **Replacement adoption (:551-558).** The replacement discovers the
   daemon via `service.json` + socket ping/own claim. With the
   original dead the socket is dead, so upstream discards the
   handoff (daemon.ts:459-481) and boots fresh — list is empty.
   Needs (1) plus `subscribe` streaming and socket-side
   `list/get/snapshot` from the surviving daemon. Our listener covers
   hello+list/get/snapshot only while the owner process lives.
3. **Replay text after restart (:558 `waitForText`).** The ring lives
   in the original server's memory. Needs the ring in the surviving
   daemon. (Rust-to-Rust adoption would additionally need boot-time
   meta import — today import happens only on `POST …/handoff`, so a
   replacement's first list is empty even from the shared DB.)

### Test 7 — fresh boot when registration gone (`:571`)

Plausibly unblocked gated, once the shim forwards
`OPENCODE_RUST_PTY_ROOT` (parallel-owned): the original Rust server
creates the daemon dir (this round), `POST …/handoff` now returns a
decodable prepared object pointing at it (:602-604 — previously
`null`), the test deletes `service.json`, and the fresh start (real
TS via the shim's handoff exclusion) discards the handoff exactly as
upstream `discover()` failing does. Test 7 asserts no pid survival.
Remaining gated prerequisites outside this round: pre-attach capture
(done, R23-14) and the root forwarding itself.

### Test 5 — two terminals via client API (`:318`)

This round removes its blockers at :335 (exact handoff-null) and
:383-387 (one uuid36 daemon dir + `service.json`). Remaining gated
prerequisites: root forwarding (shim) and the already-landed
pre-attach capture. Note test 5 creates and deletes two terminals
before the directory listing; the daemon dir is created once and
survives individual deletes, so the count stays 1.

### Test 3 — fakeDaemon injection (`:215`)

Unchanged blocker: needs Rust client-mode protocol-9 against the
injected daemon socket (`daemon.ops` assertions) or TS capture of the
transport. The `…_HANDOFF_*` envs define the forwarding contract for
that future work; `process.ts`'s handoff exclusion remains correct
until client mode exists.

## Verification

- `flock /tmp/opencode/cargo-bench.lock env CARGO_BUILD_JOBS=2 nice -n 10 cargo test --bin opencode-rust pty_ws`
- `flock /tmp/opencode/cargo-bench.lock env CARGO_BUILD_JOBS=2 nice -n 10 cargo test --test official_pty`
- New tests: `pty_ws::daemon_layout_tests` (5: service.json layout +
  0600, socket path, base64, frame round-trip, ping/own/prepare
  handshake) and `persistent_pty_root_writes_service_json_with_server_pid_and_exact_shapes`
  (root absent after handoff-null → create → one uuid dir,
  `pid == server pid`, exact Info/handoff shapes, socket
  ping/own/prepare, shutdown removes `service.json`).
