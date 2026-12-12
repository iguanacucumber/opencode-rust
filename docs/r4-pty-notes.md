# R4 subagent 7 — PTY WebSocket transport (stdio shell slice)

Owner files: **new** `src/pty_ws.rs` only (+ this note). `src/main.rs` and
`src/routes_misc.rs` were **not** edited. No cargo build per brief; verified
by `rustfmt --edition 2024` parse + code audit only (see Verification).

## What landed in `src/pty_ws.rs`

| Item | Shape |
|---|---|
| `PtyHub` | `pub struct PtyHub { pub sessions: Mutex<HashMap<String, PtyHandle>> }` (std `Mutex`) |
| `PtyHub::new` / `Default` | empty registry |
| `PtyHub::create(cmd: Vec<String>, cwd: PathBuf) -> io::Result<String>` | fresh `pty_...` id via `crate::types::gen_id("pty")`; empty `cmd` = `/bin/bash`; spawn failure inserts nothing |
| `PtyHub::create_with_id(id, cmd, cwd) -> io::Result<String>` | empty id → `InvalidInput`; duplicate id → `AlreadyExists` (checked before spawn, lock held across spawn+insert so no child can leak) |
| `PtyHub::get(id) -> Option<PtyHandle>` | clone; clones share child/stdin/size via `Arc<Mutex<..>>` and stay valid after removal |
| `PtyHub::kill(id) -> bool` | removes first, then kills outside the lock; `false` for unknown id |
| `PtyHub::resize(id, TerminalSize) -> bool`, `list()`, `len()`, `is_empty()` | record-only size; sorted listing |
| `PtyHandle` | pub `id`, `pid`, `cmd`, `cwd`; `size()`/`set_size()` (record-only), `is_alive()`, `status()` (`running`/`exited`), `write_input()`, idempotent `kill()` (close stdin → SIGKILL direct child → reap) |
| `TerminalSize` | `{cols: u16, rows: u16}`, default 80×24 |
| `parse_resize(&str) -> Option<TerminalSize>` | recognises `{"cols":..,"rows":..}`, `columns`/`lines` aliases, optional `"type":"resize"`; other JSON falls through to stdin |
| `ws_handler(ws: WebSocket, cmd: Vec<String>, cwd: PathBuf)` | per-connection stdio shell (below) |

`ws_handler` spawns `cmd[0]` + argv (or `/bin/bash` when empty) in `cwd`
with piped stdin/stdout/stderr. Two std threads drain stdout/stderr into a
tokio mpsc (`OUTPUT_CHANNEL_CAPACITY` = 256 chunks) via `blocking_send`;
one std thread feeds stdin from a tokio mpsc (`blocking_recv`). The async
loop `select!`s (biased toward the socket) between `ws.next()` and
`output_rx.recv()`: text/binary input → child stdin (a `parse_resize`
frame is recorded in `last_size` and **not** written); output chunks →
WebSocket text frame if valid UTF-8 else binary frame. Socket
close/error, output EOF (both readers done ⇒ child exited), or a broken
stdin pipe ends the loop; then a close frame is attempted, stdin is
dropped, and the child is killed + reaped via `spawn_blocking`. Spawn
failure sends a diagnostic text frame + close (socket already upgraded —
no HTTP status possible there).

Hub-spawned children deliberately use piped stdin (held open in the
handle) + null stdout/stderr: they are control-plane records carrying a
real pid/status for `POST`/`GET`/`DELETE`, not the data plane.

## Limitations vs upstream PTY (by design in this slice)

Documented in the module header; integrators must not silently "fix" the
stubs into claiming otherwise:

- **Not a PTY.** No `TIOCSWINSZ`/termios: no echo, no line editing, no
  job control, `isatty() == false`, control bytes (`0x03`, `0x1a`) are
  literal input. Cols/rows resize messages are **recorded only**
  (`TerminalSize` on the handle / `last_size` in `ws_handler`); the
  child never sees a window change. Upstream resize arrives via HTTP
  `pty.update` (`PUT /api/pty/{ptyID}`), which the route layer should map
  to `PtyHub::resize` (record-only here).
- stdout+stderr merged in arrival order; frame boundaries are 8 KiB read
  chunks; a UTF-8 sequence split across chunks yields binary frames.
- One socket = one fresh child. **No replay buffer, cursor frame,
  reconnect-attach, persistence, `4404` (exited), or `1012` (location
  reload).** Hub process (from `POST`) and `ws_handler` process (from
  `connect`) are different processes in this slice — see Wiring choice A.
- Kill is SIGKILL to the direct child only (no process-group kill);
  grandchildren can orphan. Output queued after socket close is dropped.

## Wiring spec (main / routes owner — not done here)

### `src/main.rs`

```rust
mod pty_ws; // alongside the other mods at main.rs:2-10
```

```rust
pub struct AppState {           // main.rs:37-43
    pub registry: Arc<Registry>,
    pub engine: Arc<Engine>,
    pub bus: EventBus,
    pub directory: String,
    pub pty_hub: Arc<pty_ws::PtyHub>,   // ADD
}
```

```rust
let state = AppState {          // main.rs:546-551
    registry,
    engine,
    bus,
    directory,
    pty_hub: Arc::new(pty_ws::PtyHub::new()),  // ADD
};
```

### `src/routes_misc.rs` — current stubs (for orientation)

- `pty_shape` `routes_misc.rs:4484`: synthesizes `{id,title,command,args,
  cwd,status,pid: 0}` — no storage. `pty_create` `:4496` mints a fresh
  `pty_` id and echoes `running`/`pid: 0`; `pty_get` `:4506` always
  `exited`; `pty_update` `:4510` echoes title only, always `exited`;
  `pty_delete` `:4516` is bare 204; `pty_connect_token` `:4520` mints a
  `ticket_...` that is **never stored** (`expires_in: 300`).
- Routes registered at `:5236-5238` (`/api/pty`, `/api/pty/{ptyID}`,
  `/api/pty/{ptyID}/connect-token`). There is no `/connect` route yet.

### Required route changes

1. **Connect-token store (new, prerequisite for any connect auth).**
   Follow the existing `SHELL_RUNS` static pattern (`routes_misc.rs:90`,
   `lock_store!` at `:117`):
   `static PTY_TICKETS: Mutex<HashMap<String, (String, Instant)>>`.
   `pty_connect_token` inserts `(ticket -> (ptyID, now + 300s))` and
   keeps today's response shape (`{"ticket": "ticket_...", "expires_in":
   300}` in the located wrapper — pinned by
   `tests/official_pty.rs::pty_crud_shape_stubs`). Prune expired entries
   opportunistically on issue/validate.
2. **Create/get/list/delete/update on the hub.** `pty_create`: build
   `cmd = [command, ...args]` (args from the JSON array; default command
   `""` → hub default `/bin/bash` when the array is empty), validate
   `cwd` is an existing directory before `create_with_id` (upstream
   persistent-pty rejects missing/non-directory cwd without starting a
   shell — map to the chosen error shape and confirm status/tag against
   upstream, unverified in this slice), then answer with the real
   `handle.pid` / `handle.status()` instead of `0`/`"running"`.
   `pty_get`: `hub.get` → shape with real pid/status. `list_pty`: replace
   the `stub_get!` (`:53`) with `hub.list()` shapes (decide: all
   registered vs running-only, mirroring `shell_list` `:4568`).
   `pty_delete`: `hub.kill(id)` then 204 as today. `pty_update`: accept
   `cols`/`rows` → `hub.resize(id, TerminalSize::new(cols, rows))`
   (record-only); title has no field on `PtyHandle` yet — echo-only as
   today, or add a title field in `pty_ws.rs` if the routes owner needs
   persisted titles (flagged gap, not invented here).
   **Note:** hub entries are never auto-reaped; an exited child stays
   registered (`status()` computed live via `try_wait`) until
   `DELETE`/`kill`. Decide list/get semantics for exited entries (this
   is also what blocks the upstream `4404` reconnect behaviour).
3. **Connect route — auth check first, before upgrade.**
   Register `.route("/api/pty/{ptyID}/connect", get(pty_connect))` next
   to `:5236-5238`. Handler shape (axum 0.8 `WebSocketUpgrade`):

   ```rust
   async fn pty_connect(
       State(s): State<crate::AppState>,
       Path(id): Path<String>,
       ws: axum::extract::ws::WebSocketUpgrade,
       axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
   ) -> impl axum::response::IntoResponse {
       // 1. AUTH FIRST (before any upgrade): consume the connect-token.
       //    Param name (`?ticket=`) and any header form
       //    (`x-opencode-ticket`) are UNVERIFIED against the upstream
       //    client — characterise live before shipping; spec-matrix
       //    flags the transport as hidden (docs/spec-matrix.md §16).
       let presented = q.get("ticket").cloned();
       if !consume_pty_ticket(presented.as_deref(), &id) {
           return /* 403 err_body(...) — do NOT call ws.on_upgrade */;
       }
       // 2. THEN existence: issued ticket consumed by connect, then
       //    404 after delete; replay of a consumed ticket -> 403 above.
       //    (fetch.test.ts:275 ordering, per official_pty.rs:527-533.)
       let Some(handle) = s.pty_hub.get(&id) else {
           return /* 404 ... */;
       };
       let cmd = handle.cmd.clone();
       let cwd = handle.cwd.clone();
       ws.on_upgrade(move |socket| crate::pty_ws::ws_handler(socket, cmd, cwd))
           .into_response()
   }
   ```

   Ticket validation: present + known + unexpired + ticket's ptyID ==
   path id, else 403. A valid matching ticket is **removed on the first
   connect attempt** (single-use), before the hub lookup, so replay →
   403 and connect-after-delete → 404. Returning the error response
   before `.on_upgrade(...)` keeps failures as plain HTTP errors.
4. **Wiring choice A (this slice's explicit incoherence):** connect
   spawns a *fresh* process via `ws_handler(socket, handle.cmd,
   handle.cwd)`; the hub child from `POST` (null output) is a second
   process whose pid/status `GET` reports. Input/output over the socket
   works, but `GET` pid ≠ socket shell pid, and socket close does not
   exit the hub entry. Unifying them (reader threads + replay buffer on
   the handle, `ws_handler` variant taking a `PtyHandle`, cursor frame,
   reconnect) is the follow-up that `pty-transport` tests need — out of
   scope here, recorded so nobody mistakes A for upstream semantics.

## Effect on the 26 ignored tests in `tests/official_pty.rs`

This slice alone un-ignores **none** of them; wiring items 1–3 above are
required before the transport ones can even be attempted:

- `pty_socket_*` (5): `ws_handler` provides in-order stdin delivery (one
  FIFO stdin thread) and kill-on-close, but detach-exactly-once, outbox
  drain semantics, interrupt, and the property harness need a real WS
  test client — still ignored.
- `pty_transport_preserves_...` (1): needs ticket store + replay +
  cursor frame + resize ioctl + `4404` — all absent (choice A).
- `pty_transport_closes_1012_when_location_reloads` (1): `location_reload`
  (`main.rs:76`) does not close sockets — absent.
- `fetch_pty_ticket_checks_and_consumption` (1): needs wiring item 1+3
  with upstream-confirmed ticket transport/ordering.
- `persistent_pty_*` (7) + `handoff_*` (11): need the persistent daemon /
  fake-daemon injection / handoff machinery — class C, untouched.

Existing active `pty_crud_shape_stubs` expectations (`pid: 0`, get →
`exited`, ticket mint shape) will need updating once wiring item 2 lands
(real pid, live status); the ticket response shape itself is preserved.

## Unit tests (in `pty_ws.rs`, hub bookkeeping only — no WS)

Seven tests, no sockets: create/get/kill lifecycle with a real
`bash -c 'exec sleep 30'` child (real pid, `running` → `exited` observed
through a clone); `create_with_id` empty/duplicate rejection without
spawning; kill-unknown = `false`, double-kill = `false`; spawn failure
(`NotFound`) inserts nothing; resize recorded per handle (default
80×24, shared across clones, previous size returned); empty cmd defaults
to `/bin/bash`; sorted `list()` + `len()` tracking. `parse_resize` and
`output_frame` are pure helpers left untested per the brief's
hub-only test scope.

## Verification

No cargo build/run per round memory. Executed locally:

- `rustfmt --edition 2024 src/pty_ws.rs` (parse + format clean).
- Grep/audit against the brief's exact surface: `pub struct PtyHub`
  with `sessions: Mutex<HashMap<String, PtyHandle>>`, `create`/`get`/
  `kill`, and `pub async fn ws_handler(ws: WebSocket, cmd: Vec<String>,
  cwd: PathBuf)`; no edits by this subagent to `main.rs`/`routes_misc.rs` (only the two new files above).

Compile risks the integrator must confirm on first build (module is not
yet declared, so `cargo` ignores the file until `mod pty_ws;` lands):
axum 0.8 `Message::Text(Utf8Bytes)`/`Message::Binary(Bytes)`
constructions and `to_string()` extraction in `ws_handler`;
tokio `Sender::blocking_send` / `Receiver::blocking_recv` from std
threads; `futures_util::SinkExt` availability for `WebSocket::send`
(feature unification with axum's `ws` feature — `futures-sink` is
already in `Cargo.lock` for `futures-util 0.3.34`).
