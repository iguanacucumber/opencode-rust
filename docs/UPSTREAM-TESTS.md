# Upstream tests — master tracker (69 files)

Round-4 subagent 23/24 (docs only). Sources, read-only:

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
  bun run was imported into this column.
- Rust ported suite: `tests/official_*.rs` headers/section citations
  (9 suites). `ignored-only` = the file's cases exist only as
  `#[ignore]`d tests; `context only` = suite header cites the file but
  states no case is ported there.

Status = real-result verdict (`PASS` = file fully passes in its latest
shim run, `FAIL` = any failure, `Not run`) plus port state where it
adds information.

## Master table

| File | Class | Real bun result (latest in `docs/upstream-shim.md`) | Rust ported suite (`tests/official_*.rs`) | Status |
|---|---|---|---|---|
| `artifact.test.ts` | C | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `auth.test.ts` | C | Not run | `official_security.rs` (ignored-only) | Not run · ignored-only port |
| `automation.test.ts` | A | 0 pass / 3 fail — FAIL (r3) | `official_experimental.rs` (active stub + ignored) | FAIL |
| `browser-tunnel.test.ts` | C (+WS/SSE) | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `client-mcp.test.ts` | C (+WS) | Not run | `official_mcp.rs` (ignored-only) | Not run · ignored-only port |
| `codemode-api.test.ts` | C | Not run | `official_mcp.rs` (ignored-only) | Not run · ignored-only port |
| `config.test.ts` | A | 2 pass / 7 fail — FAIL (r4 latest; r3 was 0/9) | `official_config.rs` (active) | FAIL |
| `cors.test.ts` | C | Not run | `official_security.rs` (ignored-only) | Not run · ignored-only port |
| `defect-response.test.ts` | C | Not run | `official_security.rs` (ignored-only) | Not run · ignored-only port |
| `env-secret.test.ts` | A | 0 pass / 1 fail — FAIL (r3) | `official_experimental.rs` (active stub + ignored) | FAIL |
| `event-feed.test.ts` | C | Not run | `official_events.rs` (active + ignored) | Not run |
| `fetch-option.test.ts` | C | Not run | `official_pty.rs` (context only, no case ported) | Not run · no case ported |
| `fetch.test.ts` | C | 3 pass / 11 fail — FAIL (r4 spot-check, after-only) | `official_pty.rs` (ignored-only; PTY ticket checks) | FAIL (partial) |
| `flag-channel.test.ts` | C | Not run | — none | Not run · no Rust port |
| `flag.test.ts` | C | Not run | `official_config.rs` (active, shape only) | Not run |
| `fs.test.ts` | C | Not run | `official_config.rs` (active + ignored) | Not run |
| `generate.test.ts` | C | Not run | `official_events.rs` (active error-shapes + ignored) | Not run |
| `handler-policy.test.ts` | C | Not run | `official_security.rs` (active analogue shapes) | Not run |
| `heap-dump.test.ts` | A | 0 pass / 2 fail — FAIL (r3) | `official_experimental.rs` (active stub + ignored) | FAIL |
| `integration-policy.test.ts` | C | Not run | `official_providers.rs` (ignored-only) | Not run · ignored-only port |
| `job.test.ts` | C | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `machine-iroh.test.ts` | C | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `machine-link.test.ts` | C (+WS) | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `machine-routes.test.ts` | C (+WS) | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `machine-workspace-routes.test.ts` | C | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `mcp-route.test.ts` | A | 0 pass / 2 fail — FAIL (r3) | `official_mcp.rs` (ignored-only for its cases) | FAIL · ignored-only port |
| `media.test.ts` | C | Not run | `official_events.rs` (active + ignored) | Not run |
| `message.test.ts` | A | 0 pass / 2 fail — FAIL (r3) | `official_session2.rs` (active + pending) | FAIL |
| `model.test.ts` | C | 1 pass / 0 fail — PASS (r3, confirmed r4) | `official_providers.rs` (active) | PASS · (C-class file, run for regression) |
| `options.test.ts` | C | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `permission-duplicate-id.test.ts` | A | 1 pass / 0 fail — PASS (r3) | `official_security.rs` (active) | PASS |
| `permission-saved.test.ts` | A | 1 pass / 0 fail — PASS (r3) | `official_security.rs` (active) | PASS |
| `persistent-pty-handoff.test.ts` | C | Not run | `official_pty.rs` (ignored-only) | Not run · ignored-only port |
| `persistent-pty.test.ts` | C (+WS) | Not run | `official_pty.rs` (ignored-only) | Not run · ignored-only port |
| `process.test.ts` | C (+WS/SSE) | Not run | `official_pty.rs` (context only, no case ported) | Not run · no case ported |
| `provider.test.ts` | C | Not run | `official_providers.rs` (active shapes; plugin case omitted) | Not run |
| `pty-socket.property.test.ts` | C | Not run | `official_pty.rs` (ignored-only) | Not run · ignored-only port |
| `pty-socket.test.ts` | C | Not run | `official_pty.rs` (ignored-only) | Not run · ignored-only port |
| `pty-transport.test.ts` | B | Not run | `official_pty.rs` (ignored-only) | Not run · ignored-only port |
| `push-routes.test.ts` | A | 2 pass / 0 fail — PASS (r3) | `official_experimental.rs` (active stub + ignored) | PASS |
| `remote-access.test.ts` | C | Not run | `official_security.rs` (ignored-only) | Not run · ignored-only port |
| `request-site.test.ts` | C | Not run | `official_security.rs` (ignored-only) | Not run · ignored-only port |
| `request-tracing.test.ts` | C | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `rpc-handler-errors.test.ts` | C | Not run | `official_mcp.rs` (ignored-only) | Not run · ignored-only port |
| `schema-error.test.ts` | C | Not run | `official_security.rs` (active request-decoding subset) | Not run |
| `service-status.test.ts` | C | Not run | `official_mcp.rs` (ignored-only) | Not run · ignored-only port |
| `session-admit-location.test.ts` | C | Not run | `official_session2.rs` (ignored-only) | Not run · ignored-only port |
| `session-create.test.ts` | A | 2 pass / 0 fail — PASS (r3, confirmed r4) | `official_session.rs` (active) | PASS |
| `session-delete-interactions.test.ts` | A | 0 pass / 1 fail — FAIL (r3, unchanged r4) | `official_session.rs` (active; also `official_session2.rs` purge test) | FAIL |
| `session-diff.test.ts` | C | Not run | `official_session2.rs` (ignored-only) | Not run · ignored-only port |
| `session-form.test.ts` | A | 0 pass / 1 fail — FAIL (r3) | `official_session2.rs` (active) | FAIL |
| `session-import.test.ts` | A | 0 pass / 7 fail — FAIL (r3) | `official_session2.rs` (ignored-only, pending) | FAIL · ignored-only port |
| `session-instances.test.ts` | C | Not run | `official_session2.rs` (ignored-only skeleton) | Not run · ignored-only port |
| `session-move-interactions.test.ts` | A | 0 pass / 1 fail — FAIL (r3, unchanged r4) | `official_session2.rs` (active + ignored) | FAIL |
| `session-shell.test.ts` | C | Not run | `official_session2.rs` (ignored-only) | Not run · ignored-only port |
| `session-unarchive.test.ts` | A | 3 pass / 0 fail — PASS (r3) | `official_session.rs` (active) | PASS |
| `session-update.test.ts` | A | 2 pass / 0 fail — PASS (r3) | `official_session.rs` (active) | PASS |
| `shell-machine-cwd.test.ts` | A | 0 pass / 2 fail — FAIL (r3) | `official_pty.rs` (active) | FAIL |
| `skill.test.ts` | A | 1 pass / 0 fail — PASS (r4 shim v2; r3 was 0/1) | `official_config.rs` (active) | PASS · (+1 pass in r4) |
| `space-store.test.ts` | C | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `space.test.ts` | B | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `sse-failure.test.ts` | C (+SSE) | Not run | `official_events.rs` (ignored-only) | Not run · ignored-only port |
| `usage.test.ts` | C | Not run | `official_providers.rs` (active, tolerant shape only) | Not run |
| `vcs.test.ts` | C | Not run | `official_pty.rs` (active) | Not run |
| `video-generate.test.ts` | C | Not run | `official_events.rs` (active + ignored) | Not run |
| `voice.test.ts` | C | Not run | `official_events.rs` (active + ignored) | Not run |
| `workerd-machine-link.test.ts` | C (+WS) | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `workerd.test.ts` | C | Not run | `official_experimental.rs` (ignored-only) | Not run · ignored-only port |
| `worktree.test.ts` | C | Not run | `official_pty.rs` (active) | Not run |
| **Total** | **A 18 / B 2 / C 49 = 69** | **A latest: 14 pass / 29 fail (43 tests, 18 files run); incl. C runs (`model` 1/0, `fetch` 3/11): 18 pass / 40 fail (58 tests, 20 files run, 49 not run)** | **66 files with a ported case; +2 context-only (`fetch-option`, `process`); 1 none (`flag-channel`)** | **A fully-pass files 7/18; all fully-pass 8/20 run files** |

## Totals reconciliation (evidence vs brief)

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

## Verification

- Row count checked against `ls …/*.test.ts | wc -l` = 69; class counts
  against `docs/official-classification.md` §Counts (A 18 / B 2 / C 49).
- Every row's Rust suite checked against the cited upstream file name
  in `tests/official_*.rs` headers/section comments; the only files
  with no case port are `flag-channel` (absent) and `fetch-option` /
  `process` (header states context-only in `official_pty.rs`).
- Real-result sums checked by re-adding the Round-3 table and the
  Round-4 overrides listed above. No tests were run for this doc.
