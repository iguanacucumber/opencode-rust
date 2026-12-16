# R64 — Link total handshake deadline + 5s close grace

Date: 2026-12-16. Base commit `73eb7f6`.

Closes the last two r62-deferred machine-link product gaps:

**Total handshake deadline** (upstream `link.ts` `DEADLINE` 10s
wrapping handshake + first Frames read). Rust previously used a
per-wait 10s timeout recreated each iteration, so a trickling
peer could extend the handshake indefinitely. Now
`handshake_deadline = start + handshake_timeout` (param threaded
like ping/stall; prod `LINK_HANDSHAKE_TIMEOUT_SECS` = 10) bounds
the whole pre-open phase via `timeout_at`; expiry closes bare
1008. Mirror `link_total_handshake_deadline_refuses_trickled_peer_on_wire`:
two 350ms gaps (each sub-deadline) against a 600ms total still
refuse — admitted under the old per-read timer.

**Close grace** (upstream `handlers/machine.ts` `CLOSING` 5s:
`socket.close(CLOSE)`, wait for the peer's close up to the
window, then `terminate()`). `close_machine_link_grace` sends
1008 then drains for the peer reply up to `close_grace_timeout`
(prod `LINK_CLOSE_GRACE_SECS` = 5), applied at post-admission
close sites (relay failure, outbound error, decoder errors and
text-after-open via admission-conditional grace, signalled
shutdown/supersede drain replacing the fixed 500ms). Refused
(stranger) closes stay immediate (zero grace), matching the
upstream 5s-machine/0s-stranger split. Mirror
`link_close_grace_waits_for_peer_close_reply_on_wire`: supersede
close withheld past the former 500ms drain (grace param 1.5s)
finds the socket still open; replying completes it promptly.

**Flake root-caused en route:** the r60 `PTY_REGISTRY_TEST_SERIAL`
lock landing had hit the identically named client-MCP registry
test (first textual match) instead of the PTY registry test, so
classic-handler and PTY-registry tests raced on global socket
counts (~1/3 of full bin runs). Lock moved to the correct test;
client-MCP test reverted; 3 consecutive clean bin runs.

## Verification

- Targeted: total-deadline + close-grace + keepalive + replace +
  stall wire tests pass.
- `cargo test --locked --tests`: **1821 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r64b-cargo-tests.log`); bin suite 3× clean
  (`1354 passed` each) after the lock fix.
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r64a-a.log`, `r64a-b.log`, `r64a-c.log`).
