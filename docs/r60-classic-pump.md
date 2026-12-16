# R60 — Classic PTY handler two-task pump + OAuth bound-port flake fix

Date: 2026-12-16. Base commit `07fea3f`.

## Classic handler (`ws_handler`) ported to the shared pump

The fourth and last PTY websocket handler now uses the r57–r59
two-task split (`PumpTerminal`, `send_unless_stopped`,
`send_input_unless_stopped`, supervisor grace + drop-handles).
Classic semantics preserved verbatim where they differ from the hub
handlers: binary input is **not** UTF-8 gated, a client Close ends
via the former `Close(None)` attempt (tungstenite refuses
send-after-closing, same as before — no flush branch was added),
registry-close peer drain retained, resize goes to
`master_resize` / `script_fallback_resize` from the input task
(`last_size` shared via `Arc<Mutex<>>` for the closing debug log),
and the post-loop `spawn_blocking` kill+reap is unchanged.

First direct socket-level coverage for the (still unwired) classic
handler: `classic_handler_echoes_and_cleans_up` in
`src/pty_ws.rs` drives it over loopback raw WS — text echo, resize
acceptance, invalid-UTF-8 binary echoed ungated, registry count
+1 while connected and back to baseline after client close. A
shared `PTY_REGISTRY_TEST_SERIAL` lock keeps exact-count asserts in
the pre-existing registry test race-free against the new test.

With this, every PTY websocket handler in the crate runs the
upstream `raceFirst` pump shape; no handler remains single-task.

## OAuth callback fixed-port flake hardened

`wait_for_callback_times_out_and_frees_port` dropped an ephemeral
listener then rebound by port number; under full parallel runs the
just-freed port could be reassigned to another binder first
(observed once in the r59 full run: `Address already in use`).
The test now retries with a fresh ephemeral port on that specific
collision (any other error still fails immediately). Production
bind-error behavior unchanged.

## Verification

- `cargo test --locked --bin opencode-rust -- classic_handler_tests pty_socket_registry_tests oauth_callback`:
  all pass.
- `cargo test --locked --tests`: **1814 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r60a-cargo-tests.log`, zero FAILED lines — the
  hardened OAuth test included).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r60a-a.log`, `r60a-b.log`, `r60a-c.log`).
