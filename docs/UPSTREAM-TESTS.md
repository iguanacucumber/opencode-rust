# Upstream tests — master tracker (75 files at v2.7.0; historical v2.6.7 and v2.5.1 tables below)

**v2.7.0 update (2026-12-31):** upstream source of truth is now `anomalyco/opencode` @ v2.7.0. Its `packages/server/test` directory still contains the same 75 `*.test.ts` files (several were revised in place), while core gained coverage for Code Mode `file()`/`opencode://`, tool updates, side threads, location reload, permission path aliases, MCP event polling and config/plugin/reference behavior. The Rust suites were updated for the v2.7.0 wire surfaces (flags `side_threads` replacing `no_project`, removed scratch endpoint, `webfetch` removed from the default tool catalog, poll-only MCP events included, side-thread routes, tool-update markers, reload continuation and permission aliases); the historical tables below are retained as history.

**v2.6.7 test-suite update (2026-12-27, previous source of truth):** upstream source was `anomalyco/opencode` @ v2.6.7 (`e78283a`), whose `packages/server/test` has 75 `*.test.ts` files (v2.5.1 had 69; `env-secret.test.ts` was removed). The Rust ported suite now tracks v2.6.7: `tests/official_v267.rs` adds the v2.6.7 ETag middleware, deleted-location session-permission-list and HTTP/1.1 keep-alive tests; v2.6 additions already covered by active Rust suites include session assets, scratch/projectless sessions, video restart recovery, integration OAuth attempts, speech/transcription generation, voice location discovery, v2.6 flags, pairing/auth changes, gzip event streams and quiet job cancel. The dated v2.5.1 tracker sections below are retained as history.

Round-4 subagent 23/24 (docs only); Round-8 subagent 23/24 update
(docs only: totals + B-run rows only, other rows unchanged). Sources,
read-only:

- Upstream inventory: `ls /tmp/opencode/upstream/packages/server/test/*.test.ts`
  → **69** `*.test.ts` files (the 74 `*.ts` count in older briefs includes
  5 fixture files; see `docs/official-classification.md` §count discrepancy).
- Class: `docs/official-classification.md` §1 (A = black-box HTTP,
  B = needs WS/SSE, C = needs TS internals; `(+WS/SSE)` = C plus a
  transport need). Counts: **A 18 / B 2 / C 49**.
- Real bun result: `docs/upstream-shim.md` latest measurements only —
  Round-3 A-class table (19 files incl. C-class `model`), Round-4 shim-v2
  section (skill/config/move/delete/model/session-create re-runs and the
  `fetch` spot-check). `Not run` = absent from those tables; no other
  bun run was imported into this column. Round-8 update adds the r7-end
  B run (`scripts/upstream-b.sh`, 13 files): headline **19 pass / 23 fail,
  42 tests**, per-file fails flag 1, fs 4, fetch 9, usage 2, space 1,
  media 2, request-site 1, session-diff 1, integration-policy 1,
  generate 1 (= 23); per-file denominators unchanged from
  `docs/r5-b-baseline.md` / `docs/r7-b-analysis.md` (42 total), so passes
  below are denominator − fails. A headline is the Round-4 final A-class
  run in `docs/upstream-shim.md` (42/44, 2 shim-structural fails).
- Rust ported suite: `tests/official_*.rs` headers/section citations
  (9 suites). `ignored-only` = the file's cases exist only as
  `#[ignore]`d tests; `context only` = suite header cites the file but
  states no case is ported there.

Status = real-result verdict (`PASS` = file fully passes in its latest
shim run, `FAIL` = any failure, `Not run`) plus port state where it
adds information.

**Latest:** Round 19 re-verification (2026-12-13; harness rebuilt from
upstream `v2.5.1`/`d98c6c1` + `bun install`, shim v15): A **44/44**
(19 files), B **42/42** (13 files), C **24/24** (10 files). This
supersedes the `fce2b00` numbers in "Round 18 final"; the A/B per-file
Real column below is historical (r3/r4/r7-end) and is not re-dated, while
the C rows carry the r19 C-run. See "Round 19 re-verification" at the end.

**Round 46 current state (2026-12-15, base `6d8c057`; supersedes
Round-42 runner counts for current work):** `scripts/official-full.sh`
`--check` OK (69 embedded = 69 on disk), computed table **50
runnable-unique, 7 NOT-RUN** (runner mentions A 23 / B 13 / C 27 /
NOT-RUN 7 = 70 because `model` is in both A and B). Latest full runs,
exit 0 each: **A 64/64 (23 files)** with `machine-routes` 7/7 Rust-served
via the process-shim dedicated spawn + real WS link; **B 42/42 (13
files)** with `integration-policy` now Rust-forwarded via `src/routes.ts`;
**C 82/82 (27 files)** with `codemode-api`/`provider`/`remote-access` HTTP
legs Rust-forwarded (`remote-access` third leg upstream TS boot;
`client-mcp` forced onto upstream TS graph); r48 additionally owns the
provider pending window in Rust (config providers omitted/404 while a
seam-reported SDK plugin is pending), forwards `session-admit-location`
through `createEmbeddedRoutes` (Rust routes, Session create/inbox HTTP
proxies, Location keys via Rust `/api/debug/location`), and makes
`artifact` fully Rust-served (Rust plugin host provider, env-gated
transform seam for provider removal, Rust PATCH 404), and moves the
worktree plugin engine into the Rust plugin host (`ctx.worktree`,
`ctx.storage`, plugin strategy create/remove/list, delegate setup creates)
with the Bun-side shim worktree proxy removed; Rust test suites
**1806 passed, 0 failed**. Remaining shim-assisted C/B legs and the 19
NOT-RUN / 3 pending entries (r55); see
`docs/r46-strict-parity-slice.md`, `docs/r48-session-admit-forwarder.md`,
`docs/r48-artifact-transform.md`, `docs/r48-provider-pending.md`,
`docs/r48-worktree-plugin-engine.md`, and `docs/r48-shim.diff`. The Round-42 paragraph below is kept as the
historical record.

**Round 42 current state (2026-12-13, HEAD `a29c5a5`; supersedes the
Round-19 `Latest:` totals above for runner counts — dated sections
below kept as records):** ported official suites **342 active / 0 fail /
10 pending** (CI run 49136948079 on `a8a8651` success, `gh run view`
verified this round; bot block at `0f12f86` 342/342; recomputed here
by anchored grep over `tests/official_*.rs`: 352
`#[test]`/`#[tokio::test]` attrs − 10 `^\s*#\[ignore\b` = 342, breakdown
5 `official_events` + 2 `official_experimental` + 3 `official_mcp`).
Upstream runners (recorded ledgers, not re-run this round): **A 57/57
(22 files)** incl. `persistent-pty` 7 gated (r26), `process` 4 gated
(joined upstream-a r41; T2/T4 Rust-served, T1/T3 vacuous TS-boot) and
`browser-tunnel` 2 gated (r42); **B 42/42 (13 files)**; **C 82/82
(15 files)**. Method: `scripts/official-full.sh --check` OK (69 embedded
= 69 on disk) and its computed table — **49 runnable-unique, 20 NOT-RUN**
(runner mentions A 22 / B 13 / C 15 / NOT-RUN 20 = 70 because `model`
is in both A and B); the `process` (r41) + `browser-tunnel` (r42) exits
move the r36 ledger from 22 NOT-RUN / 47 runnable to 20 / 49. File
counts grep-verified against `FILES=` in `scripts/upstream-{a,b,c}.sh`
(22/13/15); C per-file passes sum to 36 in the cached
`~/.cache/opencode-rust/upstream-c.json`. `machine-link` remains
NOT-RUN: the r41 probe (`docs/r41-machine-link.md`, ungated shim-only
10 pass / 15 fail) is bun-shim evidence, not a runner exit. Master-table
rows for `browser-tunnel`, `flag-channel`, `persistent-pty*`, `process`
and `pty-socket*` updated to this state below; all other rows and the
dated Round-18/19/21-22 sections are unchanged records.

## Round-8 totals (headline)

| Run / surface | Pass | Fail | Denominator | Fully-pass files | Note |
|---|---:|---:|---:|---|---|
| A-class shim run (r4 final, `docs/upstream-shim.md`) | 42 | 2 | 44 tests, 19 files incl. C-class `model` | 17/19 | 2 fails shim-structural, not Rust HTTP parity: `automation` test 3, `heap-dump` test 2 |
| B run (`scripts/upstream-b.sh`, r7-end) | 19 | 23 | 42 tests, 13 files | 3/13 (`cors`, `model`, `pty-transport`) | `model` also in A run — runs overlap, do not add A+B as disjoint |
| HttpApi routes (registration, r8) | 206 | — (6 missing) | 212 ops | — | Registration count only, not behavioural completeness |

File-class counts unchanged: **A 18 / B 2 / C 49 = 69** (`docs/official-classification.md`).
"B run" = the 13-file `upstream-b.sh` set (flag, fs, generate,
integration-policy, usage, space, pty-transport, fetch, media, cors,
request-site, session-diff, model), not the 2-file official B class.
Per brief, only those 13 rows refreshed below; all other per-file rows
unchanged from Round-4 tracker (A headline updated here only).

## Master table

| File | Class | Real bun result (C rows: r19 C-run; A/B rows historical r3/r4/r7-end) | Rust ported suite (`tests/official_*.rs`) | Status |
|---|---|---|---|---|
| `artifact.test.ts` | C | 1 pass / 0 fail — PASS (C-run r48, Rust-served) | `official_experimental.rs` (local/disabled legs active; plugin leg via r48 upstream-c + `src/plugin_host.rs` tests) | PASS · Rust-served end to end |
| `auth.test.ts` | C | 4 pass / 0 fail — PASS (C-run r51 Rust seam) | `official_security.rs` (`auth_seam_cases`) | PASS |
| `automation.test.ts` | A | 0 pass / 3 fail — FAIL (r3) | `official_experimental.rs` (active stub + ignored) | FAIL |
| `browser-tunnel.test.ts` | C (+WS/SSE) | 2 pass / 0 fail — PASS (upstream-a gated r42) | `official_pty.rs` (active ticket-gate legs) + `official_experimental.rs` (active refused-without-plugin) | PASS (gated; shim + Rust RPC/gateway) |
| `client-mcp.test.ts` | C (+WS) | 6 pass / 0 fail — PASS (C-run r48 Rust bridge/seams) | `official_mcp.rs` (active client-MCP host legs + `client_mcp_seam_*`) | PASS |
| `codemode-api.test.ts` | C | 1 pass / 0 fail — PASS (C-run r46 Rust-forwarded createRoutes) | `official_mcp.rs` (active self-router transport port) | PASS |
| `config.test.ts` | A | 2 pass / 7 fail — FAIL (r4 latest; r3 was 0/9) | `official_config.rs` (active) | FAIL |
| `cors.test.ts` | C | 2 pass / 0 fail — PASS (B-run r7-end) | `official_security.rs` (ignored-only) | PASS · ignored-only port |
| `defect-response.test.ts` | C | 3 pass / 0 fail — PASS (C-run r51 Rust seam) | `official_security.rs` (`defect_seam_shadow_and_page_cap`) | PASS |
| `env-secret.test.ts` | A | 0 pass / 1 fail — FAIL (r3) | `official_experimental.rs` (active stub + ignored) | FAIL |
| `event-feed.test.ts` | C | Not run (upstream file, permanent waiver) | `official_events.rs` (active wire legs; encode-once + encoding-failure flipped r53) | Not run · wire legs active |
| `fetch-option.test.ts` | C | 1 pass / 0 fail — PASS (C-run r52 Rust bridge) | `official_mcp.rs` (`fetch_bridge_credential_probes_console_config`) | PASS |
| `fetch.test.ts` | C | 5 pass / 9 fail — FAIL (B-run r7-end; supersedes r4 spot-check 3/11) | `official_pty.rs` (ignored-only; PTY ticket checks) | FAIL (partial) |
| `flag-channel.test.ts` | C | 2 pass / 0 fail — PASS (C-run r49 Rust seam) | `official_config.rs` (flag defaults) + `official_events.rs` (`stored_state_seam_*`) | PASS |
| `flag.test.ts` | C | 4 pass / 1 fail — FAIL (B-run r7-end) | `official_config.rs` (active, shape only) | FAIL |
| `fs.test.ts` | C | 1 pass / 4 fail — FAIL (B-run r7-end) | `official_config.rs` (active + ignored) | FAIL |
| `generate.test.ts` | C | 2 pass / 0 fail — PASS (B-run r48 Rust Generate seam) | `official_events.rs` (active error-shapes + `generate_override_seams_*`) | PASS |
| `handler-policy.test.ts` | C | 2 pass / 0 fail — PASS (C-run r50 Rust seam) | `official_security.rs` (shapes) + `official_events.rs` (`handler_policy_seam_*`) | PASS |
| `heap-dump.test.ts` | A | 0 pass / 2 fail — FAIL (r3) | `official_experimental.rs` (active stub + ignored) | FAIL |
| `integration-policy.test.ts` | C | 1 pass / 0 fail — PASS (B-run r46 Rust-forwarded createRoutes) | `official_providers.rs` (active policy/provider legs) | PASS |
| `job.test.ts` | C | 1 pass / 0 fail — PASS (C-run r19) | `official_experimental.rs` (ignored-only) | PASS · ignored-only port |
| `machine-iroh.test.ts` | C | 12 pass / 0 fail — PASS (C-run r54 Rust QUIC) | `official_experimental.rs` (ignored fixture anchor remains) | PASS · wire legs Rust-served, unit legs TS-fixture |
| `machine-link.test.ts` | C (+WS) | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `machine-routes.test.ts` | C (+WS) | 7 pass / 0 fail — PASS (upstream-a r46, Rust-served via process shim + WS link) | `official_experimental.rs` (active machine-route/file/shell/spawn legs) | PASS (r46 exit) |
| `machine-workspace-routes.test.ts` | C | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `mcp-route.test.ts` | A | 0 pass / 2 fail — FAIL (r3) | `official_mcp.rs` (ignored-only for its cases) | FAIL · ignored-only port |
| `media.test.ts` | C | 0 pass / 2 fail — FAIL (B-run r7-end) | `official_events.rs` (active + ignored) | FAIL |
| `message.test.ts` | A | 0 pass / 2 fail — FAIL (r3) | `official_session2.rs` (active + pending) | FAIL |
| `model.test.ts` | C | 1 pass / 0 fail — PASS (B-run r7-end; r3, confirmed r4) | `official_providers.rs` (active) | PASS · (C-class file, run for regression) |
| `options.test.ts` | C | Not run | `official_experimental.rs` (`options_schema` active: port range + r48 ephemeral port 0 / bound-port `/api/info`; embedder fields N/A) | Not run · black-box port cases active |
| `permission-duplicate-id.test.ts` | A | 1 pass / 0 fail — PASS (r3) | `official_security.rs` (active) | PASS |
| `permission-saved.test.ts` | A | 1 pass / 0 fail — PASS (r3) | `official_security.rs` (active) | PASS |
| `persistent-pty-handoff.test.ts` | C | 11 pass / 0 fail — PASS (C-run r52 Rust seam) | `official_pty.rs` (handoff mirrors + `pty_handoff_seam_decisions`) | PASS |
| `persistent-pty.test.ts` | C (+WS) | 7 pass / 0 fail — PASS (upstream-a gated r26) | `official_pty.rs` (active) | PASS (gated) |
| `process.test.ts` | C (+WS/SSE) | 4 pass / 0 fail — PASS (upstream-a gated; joined r41, gated evidence r33 — T2/T4 Rust-served, T1/T3 vacuous TS-boot) | `official_security.rs` (active raw-target-guard legs; `official_pty.rs` header context only for this file) | PASS (gated, 2 legs vacuous) |
| `provider.test.ts` | C | 1 pass / 0 fail — PASS (C-run r48 Rust pending window) | `official_providers.rs` (active shapes + `provider_pending_window_hides_configured_provider`) | PASS (pending window Rust-owned via seam) |
| `pty-socket.property.test.ts` | C | 1 pass / 0 fail — PASS (C-run r73 Rust pump seam) | `official_pty.rs` + `official_pty_socket.rs` mirrors retained | PASS · Rust-served 300-run property |
| `pty-socket.test.ts` | C | 4 pass / 0 fail — PASS (C-run r73 Rust pump seam) | `official_pty.rs` + `official_pty_socket.rs` mirrors retained | PASS · Rust-served |
| `pty-transport.test.ts` | B | 2 pass / 0 fail — PASS (B-run r7-end) | `official_pty.rs` (ignored-only) | PASS · ignored-only port |
| `push-routes.test.ts` | A | 2 pass / 0 fail — PASS (r3) | `official_experimental.rs` (active stub + ignored) | PASS |
| `remote-access.test.ts` | C | 3 pass / 0 fail — PASS (C-run r48 Rust seam) | `official_security.rs` (pair-policy + `remote_access_denied_seam_*`) | PASS · all 3 legs Rust-served |
| `request-site.test.ts` | C | 1 pass / 1 fail — FAIL (B-run r7-end) | `official_security.rs` (ignored-only) | FAIL · ignored-only port |
| `request-tracing.test.ts` | C | 2 pass / 0 fail — PASS (C-run r51 Rust seam+proxy) | `official_events.rs` (`request_tracing_seam_*`) | PASS |
| `rpc-handler-errors.test.ts` | C | 2 pass / 0 fail — PASS (C-run r48 Rust seam) | `official_events.rs` (`rpc_override_seam_*`) | PASS |
| `schema-error.test.ts` | C | 1 pass / 0 fail — PASS (C-run r48 Rust seam) | `official_security.rs` (decode) + `official_events.rs` (encoding seam) | PASS |
| `service-status.test.ts` | C | 3 pass / 0 fail — PASS (C-run r50 Rust seam) | `official_mcp.rs` (HTTP legs) + `official_events.rs` (`service_status_seam_*`) | PASS |
| `session-admit-location.test.ts` | C | Not run | `official_session2.rs` (ignored-only) | Not run · ignored-only port |
| `session-create.test.ts` | A | 2 pass / 0 fail — PASS (r3, confirmed r4) | `official_session.rs` (active) | PASS |
| `session-delete-interactions.test.ts` | A | 0 pass / 1 fail — FAIL (r3, unchanged r4) | `official_session.rs` (active; also `official_session2.rs` purge test) | FAIL |
| `session-diff.test.ts` | C | 1 pass / 0 fail — PASS (B-run r48 Rust seam) | `official_events.rs` (`session_diff_execution_seam_records_turn`) | PASS |
| `session-form.test.ts` | A | 0 pass / 1 fail — FAIL (r3) | `official_session2.rs` (active) | FAIL |
| `session-import.test.ts` | A | 0 pass / 7 fail — FAIL (r3) | `official_session2.rs` (ignored-only, pending) | FAIL · ignored-only port |
| `session-instances.test.ts` | C | 1 pass / 0 fail — PASS (C-run r49 Rust seam) | `official_events.rs` (`session_instance_override_seam_*`) | PASS |
| `session-move-interactions.test.ts` | A | 0 pass / 1 fail — FAIL (r3, unchanged r4) | `official_session2.rs` (active + ignored) | FAIL |
| `session-shell.test.ts` | C | 2 pass / 0 fail — PASS (C-run, Rust 503s behind shim spawn-env translation) | `official_session2.rs` (active `*_unavailable_host_503_active`) | PASS |
| `session-unarchive.test.ts` | A | 3 pass / 0 fail — PASS (r3) | `official_session.rs` (active) | PASS |
| `session-update.test.ts` | A | 2 pass / 0 fail — PASS (r3) | `official_session.rs` (active) | PASS |
| `shell-machine-cwd.test.ts` | A | 0 pass / 2 fail — FAIL (r3) | `official_pty.rs` (active) | FAIL |
| `skill.test.ts` | A | 1 pass / 0 fail — PASS (r4 shim v2; r3 was 0/1) | `official_config.rs` (active) | PASS · (+1 pass in r4) |
| `space-store.test.ts` | C | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `space.test.ts` | B | 1 pass / 1 fail — FAIL (B-run r7-end) | `official_experimental.rs` (ignored-only) | FAIL · ignored-only port |
| `sse-failure.test.ts` | C (+SSE) | Not run (upstream file, permanent waiver) | `official_events.rs` (success slice active; reserved-failure flipped r53; client-propagation pending) | Not run · 1 leg pending |
| `usage.test.ts` | C | 3 pass / 0 fail — PASS (B-run r48 Rust seam) | `official_providers.rs` (shape) + `official_events.rs` (`usage_override_seams_*`) | PASS |
| `vcs.test.ts` | C | 6 pass / 1 skip / 0 fail — PASS (C-run r48 Rust seam) | `official_pty.rs` (active + `vcs_override_seam_*`) | PASS · 6 cases (hg test adds 1) |
| `video-generate.test.ts` | C | 2 pass / 0 fail — PASS (C-run r19) | `official_events.rs` (active + ignored) | PASS |
| `voice.test.ts` | C | 1 pass / 0 fail — PASS (C-run r19) | `official_events.rs` (active + ignored) | PASS |
| `workerd-machine-link.test.ts` | C (+WS) | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `workerd.test.ts` | C | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `worktree.test.ts` | C | 6 pass / 0 fail — PASS (C-run r48 Rust plugin-host engine) | `official_pty.rs` (active) + `plugin_host.rs` worktree roundtrip | PASS |
| **Total** | **A 18 / B 2 / C 49 = 69** | **A (r42): 57 pass / 0 fail (57 tests, 22 files); B: 42 pass / 0 fail (42 tests, 13 files); C: 82 pass / 0 fail (82 tests, 27 files); routes 212/212 registered** | Port tally superseded — see Round-42 summary above (`flag-channel` and `process` now have active ports; full recount not redone this round) | **A fully-pass 22/22; B fully-pass 13/13; C fully-pass 27/27 (upstream-c FILES)** |

## Totals reconciliation (evidence vs brief)

> Historical Round-4 calc below — superseded by Round-8 totals at top
> (A 42/44 final r4 run, B 19/42 r7-end, routes 206/212).

The task brief framed the totals row as "27/44 at round3 end, skill +1
in round4". That 27 does **not** appear in `docs/upstream-shim.md` and
does not match its Round-3 table, whose own totals line reads
**12 pass / 32 fail over 44 tests (19 files, 7 fully pass)** — of which
the A-class subset is **11 pass / 32 fail over 43 tests** (`model`,
1/0, is the one C-class file in that table). Verified by summing the
Round-3 table.

Applying the Round-4 shim-v2 updates recorded in the same doc:

- `skill` 0/1 → 1/0 (**+1 pass**, the brief's round4 note): A becomes
  12/43, all-files 13/44, fully-pass files 8/19.
- `config` also has a Round-4 measurement (2/7 before *and* after
  shim v2 on a newer binary; Round 3 recorded 0/9): counting the
  latest measurement per file, as the table above does, A becomes
  **14 pass / 29 fail (43 tests)** and all-files **15 pass / 29 fail
  (44 tests)** before the after-only `fetch` spot-check (3/11) is
  added — hence the Total row's 18/40 over 58 tests / 20 files.

So: brief's "27/44" is superseded by the doc's own numbers; the
tracker uses the summed latest-per-file figures (A **14/43**). If a
later full A-class re-run lands in `docs/upstream-shim.md`, regenerate
the Real column and Total row from it — do not carry the 27 forward.

## Round-8 reconciliation (sums checked)

- **A:** 42 pass + 2 fail = **44** tests. The 2 fails are shim-structural
  (`automation` test 3, `heap-dump` test 2; `docs/upstream-shim.md` r4 final).
- **B run (r7-end, 13 files):** fails flag 1 + fs 4 + fetch 9 + usage 2 +
  space 1 + media 2 + request-site 1 + session-diff 1 + integration-policy 1 +
  generate 1 = **23**; cors / model / pty-transport 0 each.
  Passes (denominator − fails; denominators per `docs/r5-b-baseline.md`):
  flag 4/5, fs 1/5, fetch 5/14, usage 1/3, space 1/2, media 0/2,
  request-site 1/2, session-diff 0/1, integration-policy 0/1, generate 1/2,
  cors 2/2, model 1/1, pty-transport 2/2 = **19**.
  19 + 23 = **42** tests; fully-pass files 3/13. ✔
- **Routes:** 206 registered + 6 missing = **212** ops. ✔
- **Files:** class counts unchanged, 18 + 2 + 49 = **69**. ✔ A/B runs overlap
  on `model` (1 test in both) — headline denominators are per-run, not additive.

## Verification

- Row count checked against `ls …/*.test.ts | wc -l` = 69; class counts
  against `docs/official-classification.md` §Counts (A 18 / B 2 / C 49).
- Every row's Rust suite checked against the cited upstream file name
  in `tests/official_*.rs` headers/section comments; the only files
  with no case port are `flag-channel` (absent) and `fetch-option` /
  `process` (header states context-only in `official_pty.rs`).
  (Historical at Round-8 writing: `flag-channel` and `process` gained
  active ports later — see the Round-42 summary and updated master
  rows above.)
- Real-result sums checked by re-adding the Round-3 table and the
  Round-4 overrides listed above. No tests were run for this doc.
- Round-8: B-run per-file pass/fail in the 13 refreshed rows re-summed by
  script (19 pass / 23 fail / 42 tests, 3 fully-pass files); A 42+2=44 and
  routes 206+6=212 checked; non-B rows untouched. No tests were run.


## Round 18 final — all shim runners green

> Historical: superseded by the Round 19 re-verification below
> (2026-12-13). The `fce2b00` counts are kept for provenance only.

Recorded at commit `fce2b00` (rounds 10–18), measured with the local
`/tmp/opencode/upstream` sparse checkout + shim patches:

| runner | files | tests | result |
|---|---:|---:|---|
| `scripts/upstream-a.sh` | 19 | 44 | **44 pass / 0 fail** |
| `scripts/upstream-b.sh` | 13 | 42 | **42 pass / 0 fail** |
| `scripts/upstream-c.sh` | 8 | 20 | **20 pass / 0 fail** |

C-partial runner files: artifact, codemode-api, job, session-shell,
vcs, video-generate, voice, worktree. Remaining NOT-RUN C files: 30
(see `scripts/official-full.sh` rows for per-file structural reasons).

Rust ported suites at `fce2b00`: **244 active tests pass / 14 pending**
(100.0%), routes 212/212 (`docs/route-coverage.md`). Round 19 adds three
active auth regressions in `tests/official_experimental.rs` (machine
file-ticket mint auth, session-cookie HMAC auth, credential activation
scope), taking the current total to **342 active / 10 pending**.

Key unlocks in this window: generic OpenAI-compatible config providers
(`src/providers/config_provider.rs`), push device/bell validation,
rusqlite 0.44 + MSRV 1.89, tokio feature trim; shim-side
`src/routes.ts` createRoutes forwarder (integration-policy,
codemode-api), `src/process.ts` ServerProcess gate (`RUST_SHIM_PROCESS=1`),
Job/voice/artifact provider service intercepts, space proxy
destroy-on-close, fs fd-hold fixture proxy.

**Harness durability:** the upstream checkout and every shim patch live
under `/tmp/opencode/upstream` only (tmpfs). A host restart wiped them;
these results are the last real-suite measurements until the harness is
re-cloned and the documented patches are reapplied. The Rust port and
the ported suite (`tests/official_*.rs`, CI) are unaffected.

## Round 19 re-verification (2026-12-13; supersedes Round 18)

Harness rebuilt after the tmpfs loss: upstream `v2.5.1` (`d98c6c1`)
cloned again, `bun install` completed, and the documented shim patches
reapplied as shim v15. The full matrix was then re-run sequentially on
`target/debug/opencode-rust`:

| runner | files | tests | result |
|---|---:|---:|---|
| `scripts/upstream-a.sh` | 19 | 44 | **44 pass / 0 fail** |
| `scripts/upstream-b.sh` | 13 | 42 | **42 pass / 0 fail** |
| `scripts/upstream-c.sh` | 9 | 23 | **23 pass / 0 fail** |

C files and cases: `artifact` 1, `codemode-api` 1, `job` 1,
`remote-access` 3, `session-shell` 2, `vcs` 6, `video-generate` 2,
`voice` 1, `worktree` 6 = **23**. Remaining NOT-RUN C files: **29**
(49 C files − 11 in the B runner − 9 in the C runner).

`remote-access.test.ts` is the new C entry. The shim's `createRoutes`
forwarder (v15, `RUST_SHIM_TRUST_PEER=1` in `scripts/upstream-c.sh`)
forwards `HttpServerRequest.remoteAddress` as the test-only
`x-opencode-test-peer` header and the original `Host` as
`x-opencode-test-host`; the dedicated Rust child trusts them only with
`OPENCODE_RUST_TRUST_PEER_HEADER=1`. Rust now implements upstream's
HMAC session tokens (`issueSession`/`verifySession`, 400-day cookie,
same-origin check) and the remote-access 403 policy. Two of the three
tests exercise Rust over HTTP; the third checks the upstream
`ServerProcess.start` policy report, because the C runner deliberately
does not set `RUST_SHIM_PROCESS` (the process gate is A-only).

Provenance: the persisted runner summaries
`~/.cache/opencode-rust/upstream-{a,b,c}.json` contain
`{"pass":44,"fail":0,"errors":0,"files":19}`,
`{"pass":42,"fail":0,"errors":0,"files":13}` and
`{"pass":23,"fail":0,"errors":0,"files":9}`. The strict C
classification is not recounted here: bun-assisted intercepts stay
operational, not strict Rust evidence.

Rust ported suites: **342 active / 10 pending**, up from 244 at
`fce2b00`; the three additions are round-19 auth regressions in
`tests/official_experimental.rs` (machine file-ticket mint auth,
session-cookie HMAC auth, credential activation scope). Routes remain
212/212 registered.

## Round 21-22 update (2026-12-13)

C runner gains `provider` (shim §6 pending-plugin registry) and
`rpc-handler-errors` (captured RPC registry): **28/28 across 12 files**. Ported suites reach **342 active /
11 pending** (events 53, permissions 8, session-stream 7; flips:
generate-text hermetic, voice invalid + WebRTC-fake-Go,
voice grok mint via fake xAI, artifact disabled-leg, video
hermetic). CI on `7aa369e` confirmed green (cargo-test +
official 266/266 at that commit; bot recomputes per push).
NOT-RUN C files: 28.
