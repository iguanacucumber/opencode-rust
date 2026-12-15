# R47 — formal waiver record (final, for user sign-off)

**Status: Option B slice IMPLEMENTED (r47, per user instruction to implement the scoped slice); remainder AWAITING USER SIGN-OFF.** This document records the
proposed waivers and the JS-runtime decision. The E-min RPC slice
(rquickjs, Promise flavour) landed after this record was drafted:
RPC trio ports are active and genuine. All other plugin surfaces
(Effect plugins, npm, TS, plugin tools/hooks, `rpc.client`, artifact
transform) and workerd remain waived pending sign-off. Signature block: §7.

Scope: this file only (new). No code, script, README, PORTING, or
r45 edits. HEAD **`487a8c8`** (`docs: update official test suite
pass rate [skip ci]`, bot commit on top of `d416742`). This file
**supersedes `docs/r45-waivers.md` as the sign-off record**; r45
remains the historical round-45 classification and was not edited.
Method this round: no cargo. Anchored grep over
`tests/official_*.rs`, `bash scripts/official-full.sh --check`
(run `nice -n 10`), upstream files read in-tree at
`/tmp/opencode/upstream` (`v2.5.1` / `d98c6c1`, shimmed), Rust
anchors grep-verified by name. No secrets read or printed.

Class definitions (carried from r36/r45): **(a)** permanently
structural (absent substrate; sub-leg mirrors do not flip the
class), **(b)** achievable with bounded named work, **(c)**
done-equivalent via active mirrors while the upstream TS harness
itself stays NOT-RUN.

Cost scale used in §3: **S** = bounded sub-leg/mirror (days);
**M** = single-subsystem seam (days–weeks); **L** = invasive seam
across a serve loop (weeks); **XL** = substrate acquisition (new
runtime, embedded Layer graph, or external program). For (c)
files the cost is the cost to *run the upstream file itself*
against Rust — behavior is already covered by mirrors, so an XL
there is a ledger/harness cost, not a missing behavior.

## 1. Tallies verified at HEAD `487a8c8`

### 1.1 Ported official suites: 371 attrs − 10 ignores = 361 active

Method (re-run this round, reproducible):

```sh
grep -E '^[[:space:]]*#\[(test|tokio::test)\b' tests/official_*.rs | wc -l   # 371
grep -E '^[[:space:]]*#\[ignore\b'            tests/official_*.rs | wc -l   # 10
# active = 371 - 10 = 361
```

Per-suite count (attrs / ignores / active), matching the CI bot
block at `487a8c8` (`README.md:82,88-103`: 361/361 active, 10
pending):

| Suite | Attrs | Ignores | Active |
|---|---:|---:|---:|
| `official_config` | 18 | 0 | 18 |
| `official_events` | 60 | 5 | 55 |
| `official_experimental` | 58 | 2 | 56 |
| `official_mcp` | 39 | 3 | 36 |
| `official_permissions` | 8 | 0 | 8 |
| `official_providers` | 8 | 0 | 8 |
| `official_pty` | 72 | 0 | 72 |
| `official_pty_socket` | 13 | 0 | 13 |
| `official_r10` / `r10b` / `r10c` | 3 / 4 / 2 | 0 | 3 / 4 / 2 |
| `official_security` | 31 | 0 | 31 |
| `official_session` | 10 | 0 | 10 |
| `official_session2` | 38 | 0 | 38 |
| `official_session_stream` | 7 | 0 | 7 |
| **Total** | **371** | **10** | **361** |

Note: stale prose outside the bot block still quotes older
figures (`README.md:20` "313/313", `:110` "342/342"). Those are
not counts in dispute — the bot block (361) and the anchored
recount above agree; the prose figures are superseded.

**Delta vs r45's 357 (+4), precisely:** r45 counted at `b46e9be`:
367 attrs − 10 ignores = 357 (`official_experimental` 52 active +
2 pending). At `487a8c8` experimental is 58 attrs − 2 = 56 active;
every other suite is unchanged. The +4 are all in
`tests/official_experimental.rs`, all active (no `#[ignore]`):

| # | Test | Landed in |
|---|---|---|
| 1 | `machine_spawn_via_worker_leg` (`:6197`) | `79058a0` feat(link): peer P2 orchestration, spawn HTTP bridge |
| 2 | `machine_spawn_stdout_view_and_kill_leg` (`:6325`) | `79058a0` |
| 3 | `machine_spawn_error_legs` (`:6409`) | `79058a0` |
| 4 | `machine_tool_list_prompt_loop_leg` (`:6594`) | `4cfe551` feat(machine): machine.* tools over peer driver |

Helper functions added by the same commits
(`machine_spawn_*_async`, `machine_spawn_recv_frame`,
`machine_spawn_poll_output`, `start_scripted_tool_mock_provider`,
…) carry no `#[test]` attr and are excluded by the method above.
`54322a5` (space closed-stream poll) modified the existing
space-SSE test in place (poll-until-400) — +0 attrs. The ignore
set is byte-identical in membership to r45's 10 (same 10 anchors;
only line drift: workerd pair ignore `3084 → 3095` from insertions
above it).

The 10 ignored anchors at HEAD (fn on the next line):

| Ignore anchor | Test | Group (§3) |
|---|---|---|
| `tests/official_events.rs:1318` | `event_encode_once_per_publish` | Effect-injection (counter form; semantics done) |
| `tests/official_events.rs:1761` | `event_encoding_failure_disconnects_then_recovers` | Effect-injection |
| `tests/official_events.rs:1844` | `session_log_failure_uses_reserved_failure_event` | Effect-injection |
| `tests/official_events.rs:1874` | `session_log_failure_propagates_to_client` | Effect-injection |
| `tests/official_events.rs:3054` | `voice_grok_session_live_xai_ignored` | live-xAI (non-file row X1) |
| `tests/official_experimental.rs:1371` | `machine_iroh_ignored` | Effect-injection / transport-closed |
| `tests/official_experimental.rs:3095` | `workerd_machine_link_ignored` | workerd |
| `tests/official_mcp.rs:1858` | `rpc_handler_defect_is_500_without_leaking_detail` | JS-plugin (§2 rows) |
| `tests/official_mcp.rs:1880` | `rpc_schema_defect_is_500_without_leaking_detail` | JS-plugin (§2 rows) |
| `tests/official_mcp.rs:1910` | `rpc_unknown_id_or_method_error_shape` | JS-plugin (§2 rows) |

### 1.2 Upstream ledger: A 57/57 · B 42/42 · C 36/36, with provenance

`nice -n 10 bash scripts/official-full.sh --check` at HEAD:

```text
official-full: check OK: embedded 69 files match /tmp/opencode/upstream/packages/server/test (69 on disk)
```

Script table (no-args count mode, runs nothing): classes
A 18 / B 2 / C 49, total 69; runnable unique 49; **NOT-RUN 20**.
Runner mentions: A 22 / B 13 / C 15 / NOT-RUN 20 = 70 (`model`
double-counted in A+B). `FILES=` lists grep-counted this round:
`upstream-a.sh` 22, `upstream-b.sh` 13, `upstream-c.sh` 15 —
unchanged.

Provenance — correction to r45 §1: r45 cited the BLOCKED r44
matrix (`docs/r44-matrix.md`, tmpfs wipe on the `e57e80a` tree)
and said A/B/C were "not re-run on the r43/r44 tree". That was
already superseded the same day by the harness restore committed
in `74fe1b3` (`docs/r44-harness-restore.md`): shim restored (5
files, `/tmp/opencode/r44-shim.diff`), smoke gates config 9/9 +
flag 5/5, then full matrix sequentially, exit 0 each —
**A 57/57 (22 files), B 42/42 (13), C 36/36 (15)**, matching the
r42 ledgers exactly. The run logs still exist today
(`/tmp/opencode/r44-full-a2.log`, `r44-full-b.log`,
`r44-full-c.log`, 2026-12-14 17:21–17:23).

Cache state today (`~/.cache/opencode-rust/upstream-*.json`):
B still holds the full 42/13 summary, C the full 36/15 summary;
A was overwritten by a filtered `config` smoke (pass 9, 1 file —
filtered runs replace baselines by design, per the restore doc),
so the A 57 figure rests on the a2 log + restore doc, not on the
current cache file.

Honest scope of the claim: A 57/57 · B 42/42 · C 36/36 is the
**last completed full run** (r44 restore, on the restore-time
tree/binary). It has **not** been re-run on the `487a8c8` tree
(P2 `79058a0`, P3 `4cfe551`, and the audits/benches after it
postdate the restore). B and C ledgers are shim-assisted in part
(strict C tally remains 4 Yes / 8 Partial / 37 No of 49 per
r36/r45); shim greens are never Rust plugin-execution evidence
(§4).

### 1.3 NOT-RUN ledger: 20 files (unchanged set)

`auth`, `defect-response`, `event-feed`, `fetch-option`,
`flag-channel`, `handler-policy`, `machine-iroh`, `machine-link`,
`machine-routes`, `options`, `persistent-pty-handoff`,
`pty-socket.property`, `pty-socket`, `request-tracing`,
`service-status`, `session-instances`, `space-store`,
`sse-failure`, `workerd-machine-link`, `workerd`.
(Per-file reasons in `scripts/official-full.sh` ROWS; grouping
and waivers in §3.)

Route registration (for §5): **212/212** spec operations
(`docs/route-coverage.md`, registration only — not behavioral
completeness).

### 1.4 Corrections to r45 carried into this record

1. **357 → 361 active** (+4 named in §1.1). Bot block already
   reflects this; r45's figure is historical.
2. **A/B/C provenance corrected** (§1.2): restore re-run
   supersedes the BLOCKED matrix r45 cited.
3. **Peer P2/P3 landed home-side** (r45 §3.8 said pending):
   P2 orchestration + spawn HTTP bridge `79058a0`
   (`record_ended_link`/`ended_links`, `src/machine_driver.rs:2025,2035`;
   `peer_copy`/`peer_forward`/`peer_unforward` `:2301,2357,2448`);
   P3 machine tools `4cfe551` (`machine_list/copy/move/forward/
   unforward` as direct `machine_*` names, gated via
   `machines_enabled` in `visible_tool_defs`, `src/tools.rs:86-91,1990`;
   relay leg 256 KiB chunks + temp-then-move, `:2751`). Residual
   is P4 only: the worker↔worker data plane lives in the external
   `opencode-worker` binary (§3, machine-link row).
4. **`machine-iroh` ignore prose stale** (unchanged from r45,
   still unedited — docs-only rounds): the ignore at
   `tests/official_experimental.rs:1371` still describes a
   pre-r43 tree ("no Iroh binding… invite-store only") and cites
   upstream `:52-60`; transport has existed since r43 (r44 probe
   re-probe 12/12). Removing the ignore without rewriting the
   body would assert nothing; the row stays (c)-transport /
   NOT-RUN ledger (superset legs §3).
5. **`machine-routes` residual narrowed:** the paired-state
   transition pins r45 listed as remaining are in fact active
   since r42 (`machine_routes_status_transitions_http_visible`
   `:4917`, `…_paired_add_conflict_and_replace` `:5034`,
   `…_update_success_leg` `:5110`, `…_delete_with_live_socket`
   `:5324`, `…_list_overlay_and_join_fields` `:5390`, plus
   file/shell/write worker legs `:5516` ff). Located residual:
   the Windows-share/device-path leg (`machine-routes.test.ts:368`,
   first assert `:427`) has no mirror found by grep this round —
   cost **S** to add/verify, not a permanent waiver (§3).

## 2. Non-file waivers (not counted in the 20)

Two waived claims have no upstream test file of their own, and
the JS-plugin RPC trio (§1.1) sits in ported-test ignores while
its upstream file (`rpc-handler-errors.test.ts`) runs in
upstream-c via shim. All three are recorded here so no waiver is
implicit.

| Row | Substrate missing | First unreachable assertion | Close cost | Evidence today |
|---|---|---|---|---|
| **V1 VT byte-identity** | Upstream libghostty (`ghostty-revision ab0b9da…`, Zig ≥0.16 build, `GHOSTTY_FORMATTER_FORMAT_VT` + daemon CUP suffix; `docs/r42-vt-checkpoint.md` §2) | *None upstream* — no test asserts exact VT bytes (`persistent-pty.test.ts` checkpoint legs are shape-only). The waived claim is byte-identity of `checkpoint`/`checkpoint_base64` payloads vs upstream's formatter. | **XL** (Zig substrate or prebuilt static lib, scoped `unsafe_code` exception, vendored FFI at pin) | Segment-equivalent since r42 `a932d85`: `alacritty_terminal = "=0.26.0"` (`Cargo.toml:41`), `VtFeed` `src/pty_ws.rs:473`, `checkpoint_base64` `:517`, `format_vt` `:635`, single mint path `:1200`. Screen/styles/cursor/alt-screen round-trip into ghostty-web replay; documented losses (tabstops, scroll-region, charsets, OSC-7, forwarded query replies). MSRV no longer blocks (1.91, `Cargo.toml:5`). |
| **X1 live-xAI voice** | Real xAI account whose key `https://api.x.ai/v1/realtime/client_secrets` *accepts*, + client WS handshake to the returned live `wss` URL. Not code. | `tests/official_events.rs:3054` ignore (`voice_grok_session_live_xai_ignored`, fn `:3055`; body posts to the live mint) | **Not estimable in code** — account-gated manual smoke, never CI | Hermetic fake-mint mirrors active: `voice_grok_session_websocket_via_fake_xai` (`:2929`), `…_via_stored_xai_credential` (`:2965`) (fake `client_secrets` + WS handshake). Upstream `voice.test.ts` passes upstream-c 1/1 on the fake path only. |
| **J1–J3 RPC trio** (`official_mcp.rs:1858,1880,1910`) | In-binary JS plugin registry (`ctx.rpc.register` closures + Effect Schema input decode) — §4 decision | `rpc-handler-errors.test.ts:68` (`expect(response.status).toBe(500)`) after in-process registration `:41-50`; Rust first failures: 400 ≠ 500 (`:1859`, `:1881` fns), `rpc.unavailable` ≠ `rpc.method_not_found` for `broken/nope` (`:1911` fn) | **XL** — part of §4 (full host); an embedded-engine slice (§4B) is the only intermediate step | Unregistered legs honestly active and correct: `rpc_unknown_id_error_shape` (`:1820`) and empty-registry 400 `rpc.unavailable`. Upstream `rpc-handler-errors` 2/2 upstream-c is shim capture of `rpc.register` in the bun process — never cite as Rust execution. |

Waiver clauses (paste-ready):

- **V1:** *"PTY checkpoints are segment-equivalent, not
  byte-identical: VT byte streams (via `alacritty_terminal`) that
  restore the visible screen, styles, cursor, and alt-screen on
  reconnect, but not the serialized libghostty state upstream
  emits. Byte-exact checkpoint parity is waived pending a
  libghostty/Zig build substrate; no upstream test asserts exact
  bytes."*
- **X1:** *"The live-xAI voice leg requires a real xAI realtime
  entitlement and is account-gated; it is a manual smoke, never
  CI. The hermetic path (fake-mint service, stored credential, WS
  handshake) is implemented and tested; the live mint is waived
  pending an entitlement, not a code change."*
- **J1–J3:** folded into the §4 JS-plugin waiver (§3 group G1).

## 3. The 20 NOT-RUN files, per file

Groups: **G1** JS-plugin-dependent · **G2** workerd ·
**G3** TestClock · **G4** Effect-injection / in-process units ·
**G5** embedder / span-tree / embedded layers. VT (V1) and
live-xAI (X1) are §2 non-file rows. Upstream `file:line` refs are
to `/tmp/opencode/upstream/packages/server/test` at `d98c6c1`;
Rust refs at `487a8c8`.

### G1 — JS-plugin-dependent (1 file + §2 J1–J3)

| File | Substrate | First unreachable assertion | Close | Evidence today | Waiver clause |
|---|---|---|---|---|---|
| `session-instances.test.ts` (345 lines) **(a)** | `createEmbeddedRoutes` + JS `Plugin.define` hooks (`ctx.session.hook` prompt/context/generate, `ctx.permission.hook`, `ctx.tool.transform`, `ctx.command.transform`, installed `:99-146`) + TestAI/`aiClient.replace` substitution | `:215` `expect(admitted.payload.text).toBe(\`run [${config.tool}]\`)` (prompt mutated by plugin hook at `:99-102`; boots-once `:217`) | **XL** (§4) | HTTP half active: `session_instances_http_isolation_active` (`tests/official_session2.rs:1122`). Artifact local-provider lifecycle active (`tests/official_experimental.rs:679`); plugin-provider config alone registers nothing (`src/config.rs:6074`, per r45). Upstream `provider`/`artifact` upstream-c greens are shim pending-plugin evidence only. | *"JS plugin execution is out of scope by design (§4): session hook transforms (prompt/context/generate/permission/tool/command) are divergent. The HTTP isolation surface is implemented and tested; plugin-mutated prompt/tool/command behavior is waived, not failed."* |

The RPC trio (J1–J3, §2) and the artifact-transform provider
surface belong to this same group and the same §4 decision:
unregistered Rust results (400 `rpc.unavailable`) are correct;
registered-closure behavior (handler/schema defects → 500
`RpcInternalError`, S3-style artifact providers) has no in-binary
counterpart. Group clause (full text in §4A):

> *"JavaScript plugin execution is out of scope by design: no JS
> plugin package runs inside this binary. Plugin-backed surfaces
> — `ctx.rpc.register` handler/schema defects, session hook
> transforms, and artifact transform providers (e.g. S3) — are
> divergent. Where upstream tests register JS closures
> in-process, the Rust port returns the correct unregistered
> result (400 `rpc.unavailable`) and those legs are waived, not
> failed."*

### G2 — workerd (2 files)

| File | Substrate | First unreachable assertion | Close | Evidence today | Waiver clause |
|---|---|---|---|---|---|
| `workerd.test.ts` (649) **(a)** | `ServerWorkerd` profile: Durable Object storage (+ alarms/`TestClock`), ~24-service replacement graph | `:44-45` `ServerWorkerd.create({storage: makeDurableObjectStorage(), …})` — no DO storage exists to inject (`/api/info` 401/200 at `:52,61` is reachable *shape*, mirrored below); first behavioral: DO-KV Identity persistence `:151-160`, alarm suspension `:189-197` | **XL** | Profile sub-leg only, *active despite its name*: `workerd_profile_ignored` (fn `tests/official_experimental.rs:3069`) mirrors the 401/200 + `version:"workerd-test"` shape (`:64`). No DO-storage/alarm/replacement counterpart. | *"The workerd profile is not implemented: no Durable Object storage or alarms, no service-replacement graph, no `WebSocketPair`. `workerd.test.ts` is waived in full except the `/api/info` profile sub-leg (401 without / 200 with password), which is mirrored."* |
| `workerd-machine-link.test.ts` (814) **(a)** | `WorkerdMachineLink.serve` over in-memory `WebSocketPair` (`pair.socket`/`pair.carrier` semantics are the SUT) | `:147` `expect(pair.socket.binaryType).toBe("arraybuffer")` after `serve(pair.socket, …)` at `:141-146` | **XL** | Real-WebSocket machine-link behavior is implemented/tested separately (`machine_link_black_box_interop`, `tests/official_experimental.rs:4624`). The pair port itself stays ignored (`:3095`). | *"In-memory `WebSocketPair` machine-link semantics are waived. Machine-link behavior over real WebSockets is implemented and tested separately; pair semantics (binaryType, hangUp, wake/resume) are not claimed."* |

### G3 — TestClock (2 files)

| File | Substrate | First unreachable assertion | Close | Evidence today | Waiver clause |
|---|---|---|---|---|---|
| `machine-link.test.ts` (1307) **(c)\*** behavior / NOT-RUN harness | Effect `TestClock` (`effect/testing`, discipline `:49-56`; home built on test clock `:126-139`) + direct `handlers/machine` imports. Rust link loop runs wall-clock timers. | `:679-684`: `TestClock.adjust("9999 millis")` then `"1 millis"` — the 10 s silent-peer boundary *is* the assertion (`:671` test). Siblings: keepalive `:996-1026` (30 s), close-grace `:826+`, send-stall `:1239+`, shutdown `:930+` | **L** for a clock seam (injectable clock through the link serve loop); **XL** to run the file itself. P4 external worker plane: **XL-external** (different repo) | Keepalive state machine tick-for-tick (`src/tunnel_ws.rs:3319` `LinkKeepalive`, `tick` `:3358`); binding/files/spawn landed r42–r45; black-box interop active (`:4624`); P2/P3 home-side landed (§1.4.3); r45 shim probe (ungated, probe-only) T2+T13 pass, T1 body legs pass with argv/teardown caveats — probe evidence, not a gate. | *"Machine-link timing legs that move a virtual `TestClock` to exact boundaries (10 s silent-peer close, 30 s keepalive, 5 s close grace) are waived in upstream form: this server runs wall-clock timers. The keepalive/close state machines are mirrored tick-for-tick. Peer copy/forward is home-dispatched (P2/P3 landed); the worker↔worker data plane is the external `opencode-worker` program (P4) — no worker-to-worker transfer is claimed from this binary's tests."* |
| `persistent-pty-handoff.test.ts` (236) **(c)** | Direct `makePersistentPtyHandoff` + core `PersistentPty` + `TestClock` (`:5`); no HTTP surface | `:35` `expect(signal.active()).toBe(true)` inside the injected `prepare` callback (endpoint built at `:20-24`) | **XL** to run file; behavior **done** | Mirrors active in `tests/official_pty.rs`: `handoff_marks_in_flight_and_runs_hook_when_no_daemon_answers` (`:2422`), `handoff_caps_slow_daemon_and_clears_signal_on_timeout` (`:2582`), `handoff_single_flights_truly_concurrent_requests` (`:2794`), +8 more handoff legs. Upstream `persistent-pty` 7/7 gated upstream-a. | *"Ledger-only NOT-RUN: handoff behavior (in-flight signal, prepare hook, timeout cap, single-flight, shutdown clearing) is covered by black-box mirrors. No behavioral waiver."* |

### G4 — Effect-injection / in-process units (12 files)

| File | Substrate | First unreachable assertion | Close | Evidence today | Waiver clause |
|---|---|---|---|---|---|
| `auth.test.ts` (76) **(c)** | Direct `ServerAuth` unit import (`:2`); Effect `Option`/`Redacted` values | `:7` `expect(ServerAuth.authorized(…)).toBe(true)` | **XL** run-file; behavior done | `src/pairing.rs`: `issue_session` `:181`, `verify_session` `:200` + units (`authorized_username_and_password_gates` `:1555`, tamper/expiry/false-expiry legs `:1469-1529` ff) + HTTP session legs. | Ledger-only NOT-RUN; auth behavior mirrored. No behavioral waiver. |
| `defect-response.test.ts` (105) **(c)\*** | `serveRoutes` context `Database.Service` (`:25`) + PRAGMA seeding (`max_page_count=1`, `:55`) against *upstream's own* SQLite connection | `:58` `expect(prompt.status).toBe(500)` (+ storage-reason body `:59+`) — unreachable from a bun harness: it cannot fault-inject the Rust binary's rusqlite connection | **XL/never** via bun (connection-affine); behavior done | Storage codes + typed propagation landed r42–r43: `storage_permanent_error` (`src/session.rs:232`), code map in `src/types.rs`, `panic="unwind"` (`Cargo.toml:68`); `OPENCODE_RUST_MAX_PAGE_COUNT` seam + in-crate legs. | *"Ledger-only NOT-RUN (connection-affine harness): storage-failure codes and 500 propagation are implemented and unit-tested; the upstream file seeds its own connection and can never be Rust evidence. Do not shim it green."* No behavioral waiver. |
| `event-feed.test.ts` (230) **(c)\*** | Direct `EventFeed.make` with injected `encode` (`:51-56`, `:179-184`) + core Bus/Agent services; no HTTP server | `:68` `expect(encodes).toBe(1)` — wire-unobservable (1 vs N encodes serialize identically); throwing-encoder leg `:195-197` (`EncodingError` instance) | **XL/never** (assertion form); semantics done | Encode-once semantics: `encode_once_filtered_subscribers_share_one_frame_arc` (`src/events.rs:2509`, `Arc::ptr_eq`); wire SSE/filter/lag legs active in `official_events.rs`. Ignored forms: `:1318,1761` anchors. | *"Injected-encoder assertion forms are waived as unobservable: no wire trigger exists for a throwing `encode()`, and encode count cannot be counted by any wire client. All wire-observable event behavior (framing, filtering, lag, encode-once) is implemented and mirrored."* |
| `handler-policy.test.ts` (43) **(c)** | Direct `failedMessageDecode`/`missingSession` units from `handlers/session-error` (`:6`) | `:17` `expect(error).toBeInstanceOf(SessionNotFoundError)` | **XL** run-file; behavior done | `SessionNotFoundError` wire shape (`src/types.rs:402`, `:1595` ff) + decode-failure log/ref policy (`src/session.rs:143-160`); HTTP 404 legs active across suites. | Ledger-only NOT-RUN; handler failure policy mirrored. No behavioral waiver. |
| `machine-iroh.test.ts` (618) **(c)\*** transport | TS-fixture legs: carrier unit (`Iroh.carrier` `:37`), direct `Iroh.listen` binding counting (`loads`, `:141-155`), preset call-order, schema unit; `makeWorker` fixture | `:72` `expect(received).toEqual(messages)` (900-message carrier unit, test `:63`) | **XL** promotion (harness policy); transport **done** | Iroh transport r43 `ae793c0` + relays/status r44 `4f7046b` (`Cargo.toml:47` pin, `src/machine_iroh.rs`); rung probe 12/12 ungated (probe evidence, local shim). Ignored placeholder `:1371` body/prose stale (§1.4.4). | *"Iroh transport is implemented (endpoint, relays, status, QUIC serve loop). `machine-iroh.test.ts` stays NOT-RUN: its remaining legs are TS-fixture units (carrier reassembly, binding load counting, preset order) with Rust equivalents tested in-crate/over real QUIC. No transport waiver."* |
| `machine-routes.test.ts` (732) **(b)** residual | `ServerProcess.start` harness entry (`:36`) — unshimmed boots the TS server, never Rust evidence — + `Iroh.Testing` offline binding (`:45`) | `:107` `expect(responses.map(r=>r.status)).toEqual([401,401,401,401])` is wire-reachable *only* through that unshimmed start; windows-share sub-leg first assert `:427` | **XL** run-file; **S** residual mirror (windows-share leg, §1.4.5) | Mirrors active: CRUD `:3583`, transitions `:4917` ff (§1.4.5), file/shell/write worker legs `:5516` ff, spawn legs `:6197` ff. | *"Ledger NOT-RUN (harness start is unshimmed): machine-route behavior is mirrored black-box. One located residual sub-leg — Windows network-share/device-path 400s (`:368` ff) — carries no located mirror this round (S to add); it is not waived as permanent."* |
| `options.test.ts` (42) **(c)\*** | Direct `Schema.decodeUnknownOption(ServerOptions)` (`:5`); embedder fields (`app`/`events`/`cors`/`fetch`, `:16-42`) have no standalone-binary surface | `:8` `expect(Option.isSome(decode({port:0}))).toBe(true)` — **fixed r48**: `src/options.rs::decode_port` accepts `0..=65535`, listener binds ephemeral port, logs it, reserves it, and `/api/info` reports the actual bound port (`docs/r48-ephemeral-port.md`) | **XL** run-file (embedder options API) | `src/options.rs`: `decode_port` 0..=65535, `port_zero_accepted_as_ephemeral`; `tests/official_experimental.rs` `options_schema` parses logged port and asserts `/api/info` URL. | *"Ledger NOT-RUN as a direct TS schema unit; port 0 behavior is now implemented and black-box tested. Embedder-only option fields (`fetch`, `events.persist`) are not represented. No behavioral waiver beyond those embedder fields."* |
| `pty-socket.test.ts` (89) **(c)** | Direct `runPtySocket` handler over in-memory fake Effect `Socket` + `Queue` (`:16-25`) | `:34` `expect(state.opened).toBeTrue()` (inside injected `onMessage`); harness-level `:52-54` | **XL** run-file; behavior done | `tests/official_pty_socket.rs` wire legs active: ordering/detach (`:1514`), close codes (`:1048`), framing validation (`:1137`), replay (`:1756`) ff. Counts: 13 active/0 pending. | Ledger-only NOT-RUN; PTY-socket wire behavior mirrored. No behavioral waiver. |
| `pty-socket.property.test.ts` (242) **(c)** | Same fake-socket substrate, fast-check property harness (`simulate` `:87`, `FastCheck.assert` `:234-240`, 300 runs) | `:183` `expect(result.state.detached).toBe(1)` (first `verify()` assert; ordering `:187`, terminal `:218-231`) | **XL** run-file; behavior done | Property leg mirrored: `property_replay_equals_produced_across_random_attach_points` (`tests/official_pty_socket.rs:1756`) + ordering/detach wire legs above. | Ledger-only NOT-RUN; socket ordering/detach-once invariants mirrored over real sockets. No behavioral waiver. |
| `service-status.test.ts` (34) **(c)** | Direct `Status.make` state-machine unit (`:8`); no HTTP | `:9` `expect(yield* status.current).toEqual({type:"starting"})` | **XL** run-file; behavior done | `src/service_status.rs` `ServiceStatus`/`SharedServiceStatus` (`:57,211`) + 19 unit tests (`:302` ff); HTTP ready-state mirrors `service_status_fresh_server_info_is_ready` (`tests/official_mcp.rs:1976`) + sticky-failure/stopping legs (`:1993,2025`). | Ledger-only NOT-RUN; status state machine mirrored. No behavioral waiver. |
| `space-store.test.ts` (973) **(c)\*** | Direct `SpaceStore` via `LayerNode.compile` (`:21,29`) + `recordedSql` statement counting (`:10,48`) + `hold()`/`Deferred` Fiber gates (`:16-17,43-47`) | `:639` `expect(statements).toHaveLength(4)` — first statement-count assert (also `:657,689`) | **XL/never** (counted statements are an upstream DB artifact); semantics done | Direct-store mirrors r42 `8f73c34`: `src/space.rs:1684,1731,1873,2125` (purge/floor/sync/cadence/persistence) + wire legs (`space_store_paged_sync_wire_leg` etc, `official_experimental`). | *"Ledger-only NOT-RUN with structural-by-design sub-legs: direct-store semantics (purge, floor, cadence, snapshot/delta) are mirrored tick-for-tick; `recordedSql` statement-count and `Deferred`-gate interleaving assertions have no counterpart in direct rusqlite storage. No semantic waiver."* |
| `sse-failure.test.ts` (71) **(a)** | Own fake `HttpApi` app whose handler `Stream.die`s mid-stream (`:25`) + mock `HttpClient` + generated Effect client (`:51-71`); substrate is not the real server routes | `:47` `expect(body).toContain("event: effect/http-api/stream/failure")` | **XL / by-design-never** (inventing a wire-triggerable fault surface would be divergent) | All wire-observable legs mirrored (`official_events` active SSE tests); reserved-failure/injected forms ignored (`:1844,1874` anchors). Encode-once semantics done (`src/events.rs:2509`). | *"Injected-fault SSE legs are waived: they assert through a fake Effect app and a generated Effect client — no wire trigger exists in this server. Wire-observable event behavior is implemented and mirrored."* |

### G5 — embedder / span-tree / embedded layers (3 files)

| File | Substrate | First unreachable assertion | Close | Evidence today | Waiver clause |
|---|---|---|---|---|---|
| `fetch-option.test.ts` (104) **(a)** | Embedder-provided `options.fetch` *is* the SUT: `Layer.build(createRoutes({…, fetch}))` (`:35-47`); fake fetch answers `console.invalid`/`mcp.invalid` hosts that never resolve (`:13-15,24-34`) | `:86` `waitUntil(() => requested.includes(consoleServer + "/api/v2/config"))` — the embedder fetch must have been called (credential/provider 200s at `:79-85` reachable only through that injection) | **XL** (embedder/library API with caller-supplied fetch; product-gated) | None for this file (`official_pty.rs` header: context only). Codemode/fetch *transport* parity is a different covered surface (`codemode-api` upstream-c 1/1) and must not be cited here. | *"`fetch-option.test.ts` is waived: the embedder-supplied `fetch` option is the system under test, and a standalone binary exposes no embedder fetch surface. Console config and remote-MCP routing through an injected fetch are not claimed."* |
| `request-tracing.test.ts` (87) **(a)** span tree / **(c)** wire sub-leg | Effect `Tracer.make`/`NativeSpan` parentage (`:10-16`) + direct `withoutParentSpan` import (`:6,31`); in-process span tree is the SUT | `:43-49` captured-span asserts: distinct traceIds, no ambient parent (`:46-47`), inbound `traceparent` continues trace `1111…` with parent span `2222…` (`:48-49`) | **XL** (span-tree API has no wire counterpart; divergent to invent) | Wire sub-leg active: `request_tracing_propagates_traceparent_active` (`tests/official_experimental.rs:1862`, inbound `traceparent`/`tracestate` forwarded to providers). Startup-vs-request nesting (`:83-86`) has no counterpart. | *"Request-tracing span-tree semantics are waived: upstream asserts in-process Effect span parentage, which no HTTP surface can observe. Inbound `traceparent` propagation to providers is implemented and tested."* |
| `flag-channel.test.ts` (126) **(c)** | `createEmbeddedRoutes` + Global/TestAI/Image layer substitution (`:50-71`); router never used upstream | `:76` `expect(Context.get(context, App.Service)).toEqual({name:"opencode", version:"test", channel})` — reachable only inside the embedded Effect graph | **XL** run-file; behavior **done** (r30 verdict stands) | `flag_channel_endpoint_defaults_dev_latest_unknown_unset_and_all` (`tests/official_config.rs:1420`), `flag_channel_media_blob_prompt_channel_defaults_and_env_overrides` (`:1471`); `flag_channel_from` (`src/config.rs:619`) + units (`:4694`). | *"Ledger-only NOT-RUN (embedded-layer harness): channel defaults and media-blob prompt channel are covered by Rust-native mirrors. No behavioral waiver."* |

## 4. JS runtime decision — OPTION B SLICE IMPLEMENTED; REMAINDER AWAITING SIGN-OFF

This section is the decision the sign-off in §7 is about. **No
option below is approved by this document.** Signing §7 for
Option A waives plugin execution permanently; Options B/C
authorize new substrate work and must not be read as approved
until the user signs for them.

### 4.1 Founding constraint (evidence)

- `README.md:3`: "one native binary serving the OpenCode V2 HTTP
  API — no Bun/Node runtime."
- `README.md:15`: "Single native binary, 22.9 MiB, no JS runtime"
  (vs 262 MiB Bun-compiled upstream) — the footprint objective.
- `README.md:71`: 22.9 MiB single file (24,009,888 B, release,
  incl. Iroh); `:17` idle RSS 26.4 MiB steady; `:16` cold
  startup 23 ms tight-poll. The low-memory/footprint positioning
  is the project's stated reason to exist as a rewrite.
- `README.md:134` (Limitations): plugin routes and config shapes
  exist, but no JS plugin package is executed —
  `ctx.experimental.artifact.transform`/S3 providers,
  `Plugin.define` hooks, plugin tools, arbitrary
  `ctx.rpc.register` closures are absent. `docs/PORTING.md:105`:
  "there is still no JS runtime in the process."
- Every other structural exit since r36 was achieved *without* a
  JS engine (Iroh transport, machine-link binding/keepalive/
  files/spawn, peer P2/P3, defect propagation, space direct
  semantics, browser built-in RPC). The upstream-c greens that
  touch plugins (`rpc-handler-errors`, `provider`, `artifact`)
  are bun-shim captures — recorded as shim evidence, never Rust
  execution (§1.2, J1–J3).

### 4.2 Options and consequences

| | **A. Waive plugin execution permanently** (this record) | **B. Approve embedded engine slice** | **C. Approve full plugin host** |
|---|---|---|---|
| What it buys | Closes the waiver question: G1 + J1–J3 become permanent, documented divergences. No substrate work. | A bounded JS engine in-binary (runtime + module loader + host shims for `ctx.rpc.register`, session hooks, artifact transform, Effect Schema codec evaluation) for plugin packages. | Upstream-compatible plugin host: package resolution/loading, lifecycle, all `ctx.*` domains, tool/command transforms, codemode interop. |
| Cost class | **S** (sign-off + paste §5) | **L–XL** slice (engine embedding + security sandboxing + host-shim surface; still not full upstream compat — npm/Effect-Layer semantics remain) | **XL+** (reintroduces a JS runtime; effectively a second runtime to maintain) |
| Effect on founding objective | Preserves it intact: 22.9 MiB / no-JS-runtime / RSS / startup claims stand. | **Breaks the objective as stated**: binary size, idle RSS, cold start, and attack surface (arbitrary JS execution by design) all regress by an unmeasured amount; `README.md:3,15` claims must be rewritten. Any slice must be re-benched before quoting numbers. | **Reverses it**: footprint/RSS class approaches the Bun-compiled upstream the rewrite exists to avoid. |
| What stays waived anyway | workerd (G2), VT byte-identity (V1), live-xAI entitlement (X1), TestClock form (G3), injected-fault forms (G4), embedder/span-tree (G5), P4 external plane. | Same list — an engine slice closes none of G2/G3/G5/V1/X1. `fetch-option` embedder fetch (§3 G5) is a *different* API (library embedding), not solved by an engine slice. | Same list except plugin execution itself. workerd/VT/TestClock/embedder still need their own substrates. |
| Risks carried | Permanent capability gap vs upstream for JS-plugin users; must never cite shim greens as Rust plugin support (§5 wording guards this). | Partial-compat trap: packages that load but fail on unsupported host APIs present as *supported plugin breaks on upgrade*; security review burden for in-process JS; engine version pinning. | Largest surface: full compat maintenance tail (upstream plugin API churn), supply-chain risk of loading arbitrary packages, loss of the single-binary simplicity that is the product claim. |
| Parity wording after | §5 paragraph as-is. | §5 must be rewritten per-surface as each host domain lands; no blanket plugin claim until measured. | §5 rewritten only after host measures green on upstream files *without* shim capture. |

Recommendation recorded for the signer (not a decision):
the evidence in §4.1 is why every non-plugin exit was taken
without an engine, and Option A is the only option consistent
with the current README claims. If plugin execution is a product
requirement, sign B or C explicitly — do not let shim greens
drift into an implied claim.

### 4.3 What signing does *not* decide

VT byte-identity (V1, XL), workerd (G2, XL), live-xAI (X1,
account), TestClock seam (G3, L), and the `machine-routes`
windows-share mirror (S) are independent of the JS decision and
remain waived/open exactly as §2–§3 state, under any of A/B/C.

## 5. Paste-ready parity paragraph (README / PORTING)

Consistent with the bot block at `487a8c8` (361/361 active, 10
pending, `README.md:82,88-103`) and the §1.2 provenance. Do not
paste the stale 313/342 prose figures that sit elsewhere in
`README.md` (`:20,110`).

> **Parity claim, scoped.** Registered-route parity is 212/212
> (`docs/route-coverage.md`, registration only). Behavioral
> parity is claimed for: the 361 active ported official tests
> (10 pending, all waived below), and the upstream runner
> ledgers A 57/57 · B 42/42 · C 36/36 — restored and fully
> re-run in r44 after the tmpfs harness loss
> (`docs/r44-harness-restore.md`); that run predates the
> `487a8c8` tree (peer P2 / machine tools), so the ledgers are
> the last completed full matrix, not a current-HEAD upstream
> re-verification, and B/C are shim-assisted in part (strict C
> tally remains 4 Yes / 8 Partial / 37 No of 49). Machine
> transport parity includes Iroh (r43–r44), machine-link
> binding/keepalive/files/spawn (r42–r45), peer home dispatch
> P2 and the `machine.*` tools P3 (r45–r46); the
> worker-to-worker data plane (P4) is the external
> `opencode-worker` binary and is not claimed.
> **Waived:** (1) JavaScript plugin execution in-binary —
> plugin RPC handler/schema defects, session hook transforms,
> and artifact transform providers are divergent by design
> (single-binary/no-JS-runtime objective,
> `docs/r47-waivers-final.md` §4 pending user sign-off);
> upstream greens for these are shim evidence, not Rust
> execution. (2) workerd — Durable Objects/alarms, replacement
> graph, `WebSocketPair` (except the `/api/info` profile
> sub-leg). (3) VT checkpoint byte-identity — checkpoints are
> segment-equivalent VT streams, not serialized libghostty
> state; no upstream test asserts exact bytes. (4) Live-xAI
> voice entitlement — account-gated manual smoke; fake-mint
> path is tested. (5) Injected-fault SSE/event legs (throwing
> encoder, `Stream.die`, generated Effect client) — no wire
> trigger; wire-observable event behavior is covered. (6)
> `fetch-option` embedder-fetch SUT and `request-tracing`
> span-tree parentage — in-process TS substrates;
> `flag-channel` behavior is covered by mirrors and needs no
> waiver. (7) Machine-link `TestClock` boundary legs —
> wall-clock timers by design; state machines are mirrored
> tick-for-tick. (8) One located residual mirror gap:
> `machine-routes` Windows-share/device-path 400 leg (S to
> close). NOT-RUN rows that are done-equivalent (c) rather
> than waived behaviors: `auth`, `defect-response`,
> `flag-channel`, `handler-policy`, `options` (port-0
> rejection deliberate), `persistent-pty-handoff`, both
> `pty-socket` files, `service-status`, plus the
> behavior-covered remainders of `event-feed`,
> `machine-iroh`, `machine-link`, and `space-store`
> (per-file record: `docs/r47-waivers-final.md` §3). No
> unqualified 1:1 claim is made.

## 6. Bottom line

Of the 20-file NOT-RUN ledger at `487a8c8`: **permanently waived
behavior** — JS plugin execution (G1/J1–J3, §4 decision pending),
workerd (G2), injected-fault forms in `sse-failure` +
`event-feed` (G4a), `fetch-option` + span-tree (G5), TestClock
assertion form (G3 `machine-link`), VT byte-identity (V1,
non-file), live-xAI live mint (X1, non-file, account). **Done
under a permanently NOT-RUN harness (c)** — `auth`,
`defect-response`, `flag-channel`, `handler-policy`,
`persistent-pty-handoff`, both `pty-socket` files,
`service-status`, `options` (deliberate port-0 divergence),
`space-store` semantics, `event-feed`/`machine-iroh`/
`machine-link` behavior remainders. **One open S residual** —
`machine-routes` windows-share mirror. **Closed since r45** —
peer P2/P3 home-side; tallies 357 → 361 (+4 named spawn/tool
legs); A/B/C provenance corrected to the r44 restore run.

## 7. Sign-off

**Status: AWAITING USER SIGN-OFF** — no option below is approved
by this document. The signer picks exactly one JS-runtime option
(§4.2) and signs + dates. Waivers in §2–§3 and the §5 paragraph
take effect as the public parity record only on sign-off.

- [ ] **Option A** — waive JS plugin execution permanently
      (G1 + J1–J3 closed as permanent divergences; §5 as-is).
- [ ] **Option B** — approve embedded engine slice (L–XL;
      README founding claims to be re-benched/rewritten; §5 to
      be revised per landed host domain).
- [ ] **Option C** — approve full plugin host (XL+; founding
      objective reversed; §5 to be revised after unshimmed
      upstream greens).

Signed: ______________________  Date: ____________

