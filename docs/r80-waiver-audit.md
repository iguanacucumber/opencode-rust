# R80 audit — remaining waivers, documented residuals, bounded gaps

Date: 2026-12-16. Second read-only waiver audit of the parity matrix
at base `7764367`.

## Corrected ledger counts

`scripts/official-full.sh` currently has **7** `NOT-RUN` rows
(`event-feed`, `sse-failure`, `space-store`, `machine-link`,
`options`, `workerd-machine-link`, `workerd.test.ts`), not 9:
`pty-socket.test.ts` and `pty-socket.property.test.ts` moved to
`upstream-c` in r73. Older prose in `docs/r56-options-waiver.md` and
`docs/PORTING.md` still says 9 and is historical.

The 3 remaining `#[ignore]` ported tests are structural:

- `tests/official_events.rs:2457` (`sse-failure.test.ts:51-71`) —
  generated TS Effect client defect propagation; the server wire
  half is already active (`session_log_failure_uses_reserved_failure_event`,
  `tests/official_events.rs:2408`).
- `tests/official_events.rs:3637` (`voice.test.ts:59-67`) — needs a
  live xAI entitlement / real `XAI_API_KEY`; hermetic fake-mint
  legs are active.
- `tests/official_experimental.rs:3319`
  (`workerd-machine-link.test.ts:36-42,133-150`) — in-memory JS
  `WebSocketPair` SUT; Rust pair emulation CR mirrors live in
  `src/workerd.rs`, and ML9 key-carry cold-boot resume is closed in
  R87 (`docs/r87-workerd-cold-boot-resume.md`).

The 7 NOT-RUN files are permanent file-level waivers for direct
JS/Effect service-graph, TestClock, injected encoder or raw SQL
SUT forms (see the reason column in `scripts/official-full.sh`).
Semantics they cover are active in the wire/unit suites.

## Residual product gaps found by audit

- **Client-MCP stacked same-name attaches** (`src/pty_ws.rs`): map
  stores one `Arc<ClientMcpAttach>` per `(dir,name)`, so a second
  attach overwrites instead of stacking; closing the top leaves no
  fallback and a shadowed attach still relists on `list_changed`.
  Bounded fix: store `Vec<Arc<_>>`, top = last live, refresh tools
  on promotion, ignore list_changed for non-top. Test with two fake
  hosts. **Closed in r81** (`docs/r81-config-and-client-mcp.md`).
- **VT emulator query replies** (`src/pty_ws.rs` `VtFeed`): uses
  `Term<VoidListener>` so DA/DSR replies from the parser were
  discarded instead of forwarded to child stdin. **Closed in r82**
  (`docs/r82-vt-replies-mcp-listen.md`): custom `EventListener`
  collects `Event::PtyWrite`, forwarded to child stdin outside the
  output lock with a bounded queue.
- **Modern MCP `subscriptions/listen` auto-relist**
  (`src/mcp_runtime.rs`): modern handshake does `server/discover`
  and initial lists but never opens the listen stream, so
  `list_changed` notifications from modern stdio/HTTP servers do
  not trigger relist. **Closed in r82**
  (`docs/r82-vt-replies-mcp-listen.md`): local + remote SSE listen
  stream, ack relist, changed relist, bounded backoff, cancellation.
- **Test-only stale exclusions**: `push_device_crud`
  (`tests/official_experimental.rs:1735-1744`) omitted
  assertions that Rust now implements (non-https callback, bad
  device id, past `until`, child-session bells). Re-added in r81
  (`docs/r81-config-and-client-mcp.md`).

## Structural / documented residuals

Service/closure seams in r48-r54 (generate/usage/schema-error,
video/voice/job probes, VCS, provider pending, fetch-option bridge,
PTY-handoff closures, machine-iroh `KV.scan` empty emulation,
artifact/worktree plugin host, client-MCP fake in-location
services), r73 PTY socket adapter: TS closures/test services cannot
serialize. Log emission stays TS-side (r50/r51); fetch-option uses
a buffered bridge (r52); auth/defect sync curl seams and
request-tracing span tree; TestClock legs; VT byte-exact checkpoint
(libghostty/Zig/MSRV blockers); workerd V8/DO hibernation (binary profile still lacks DO socket hibernation; ML9 pair cold-boot resume closed in R87);
external `opencode-worker` data plane.

Real residuals: voice
native static catalog vs credential-derived availability, revert
staging boundary/diffs-from-tool-inputs. Machine-link send-stall
bufferedAmount progress **closed in R88**
(`docs/r88-link-stall-progress.md`); daemon PTY pre-phase
blocked-send residual **closed in R86**
(`docs/r86-pty-daemon-prephase-split.md`).

Stale narrative sections remain in `docs/PORTING.md` (old B-class
residual list, old 19 NOT-RUN/7 pending prose, old workerd/space/
inbox status); the current summary tables at the top and recent
round docs are authoritative.
