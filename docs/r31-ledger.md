# R31-5 — NOT-RUN 22 refresh (docs only)

Scope: this file only (new). No code edits, no builds, no test runs.
Method: `bash scripts/official-full.sh` (table mode, runs nothing) +
`--help` + `--check` (69 embedded = 69 on disk, exit 0); independent
parse of the `ROWS` array (`scripts/official-full.sh:63-133`) vs the
`FILES` lists in `scripts/upstream-{a,b,c}.sh`; set diff against the
23-file table in `docs/r28-ledger.md` §3. Snapshot is committed HEAD
`0ee5eac` (clean tree), i.e. r28's working-tree caveat is resolved:
`ebbecd9` (r27–29: schema-error committed, handler-policy legs,
pty-socket mirror suite, defect storage fixes, flag gating) and
`0ee5eac` (r30: flag precedence, machine carrier codec, defect
remainder, session-admit-location) are both in.

**Bottom line:** 69 = 47 runnable-unique + **22 NOT-RUN**; C-runner
15; delegate FILES lists match ROWS runner assignments exactly (no
NOT-RUN file in any FILES list, no runnable file missing). Computed
runner mentions are **70** (20+13+15+22), but the script header
claims **71** — off by one, the one stale count (§1.2, S1). The only
new exit since r28's computed 23 is `session-admit-location` (r30);
`schema-error` and `persistent-pty` were already counted out in r28
(26 → 23) and must not be subtracted again (§2). r28 top-5:
pty-socket ✓, handler-policy ✓, flag-channel ✓ ported,
pty-handoff assessed (remainder unchanged), defect-response
assessed + partial Rust fixes (§3).

## 1. Recomputed counts

### 1.1 Verified

| Claim | Recomputed (ROWS + runner FILES) | Verdict |
|---|---|---|
| Total embedded | 69 (A 18 / B 2 / C 49); `--check` 69 = 69 on disk, exit 0 | ✓ |
| C-runner (upstream-c) | **15**: artifact, client-mcp, codemode-api, job, machine-workspace-routes, provider, remote-access, rpc-handler-errors, schema-error, session-admit-location, session-shell, vcs, video-generate, voice, worktree (`upstream-c.sh:95-111` FILES = ROWS `upstream-c` rows, exact) | ✓ 15 |
| NOT-RUN | **22** ROWS rows (`\|C\|NOT-RUN\|`); none present in any runner FILES list | ✓ 22 |
| Runnable unique | **47** (69 − 22); every runnable ROWS file is in ≥1 FILES list, every FILES entry is in ROWS | ✓ 47 |
| Runner FILES mentions | upstream-a 20 (18 A + `model` + `persistent-pty`, `upstream-a.sh:74-95`), upstream-b 13 (2 B + 11 C incl. `model`, `upstream-b.sh:80-94`), upstream-c 15 → 48 runnable mentions, 47 unique | ✓ as computed |

Table-mode output agrees on every computed number: A 18 / B 2 /
C 49 (upstream-b 11 C files, upstream-c 15, NOT-RUN 22), total 69,
runnable-unique 47, mentions a 20 / b 13 / c 15 / NOT-RUN 22.

### 1.2 Stale static text in `official-full.sh` (reported, not edited)

- **S1 (numeric, load-bearing) — `:28` “runner mentions total 71 …”**
  Its own parenthetical components sum to 20+13+15+22 = **70**, and
  the table mode prints exactly those components. Independently:
  69 unique files + 1 intentional duplicate (`model` in both
  upstream-a and upstream-b FILES) = **70 mentions** (runnable
  mentions 48 = 47 unique + duplicate). There is no configuration
  yielding 71. Introduced in `0ee5eac`, which correctly updated
  14→15 / 23→22 / 46→47 but wrote the total as 71 instead of 70
  (at `ebbecd9` the same line read 70 for 20+13+14+23 = 70 ✓).
  **Ledger value: 70.** Same drift class r28 D1 flagged at 75-vs-70;
  the computed counts were right then and are right now.
- **S2 (incomplete history) — header `:11-14`, duplicated in the
  printed table `sources:` block (`:222-225`).** The narrative stops
  at “provider joined upstream-c in r21” and omits every later join:
  rpc-handler-errors (r23), machine-workspace-routes (r24),
  client-mcp (r26), persistent-pty → upstream-a (r26),
  schema-error (r27), session-admit-location (r30). The numeric
  lists in the same header (`:19-26`) are correct and complete; only
  the history prose lags.
- **S3 (incomplete parenthetical) — `:17`** “upstream-a.sh also runs
  `model`” omits `persistent-pty` (`upstream-a.sh:83`, ROWS `:97`),
  which is why upstream-a is 20 (= 18 A + model + persistent-pty),
  not 19.

Verified-correct static text (no action): `:8` A=18/B=2/C=49,
`:19-21` C-runner fifteen with full list, `:22-25` upstream-b
11-name list, `:26` NOT-RUN 22, `usage()` mapping (`:146-148`,
fifteen — r28 D2 “eleven” was fixed in `ebbecd9`), table note
(`:241-242`, fifteen). Incidental, outside this script:
`docs/UPSTREAM-TESTS.md` still says flag-channel “no Rust port”
(stale since the r30 port, `docs/r30-graph.md:412-413`) and
pty-socket / pty-handoff “ignored-only port” (superseded, §3).

## 2. Exit accounting vs `docs/r28-ledger.md`

r28 §3 listed 23 NOT-RUN (working tree at `ebbecd9`-equivalent).
Set diff vs current NOT-RUN (22): r28 − current =
{`session-admit-location`}; current − r28 = ∅. **No double-count,
no missing file.**

| File | In r28 §3 (23)? | Runner now | Exit accounting |
|---|---|---|---|
| `session-admit-location.test.ts` | **Yes** (#18, createRoutes-graph) | upstream-c, r30 1/1 (ROWS `:110`; fake Session create/inbox proxies + Rust compact inbox enqueue, `0ee5eac`) | **−1 from 23. The only post-r28 exit.** r30-graph §3.1/§5 predicted exactly this implementation. |
| `schema-error.test.ts` | No — already out in r28 §2 | upstream-c, r27 1/1 | Already counted in r28's 23 (its §1.3 working-tree hunk, committed in `ebbecd9`). Subtracting again would double-count. |
| `persistent-pty.test.ts` | No — already out in r28 §2 | upstream-a, r26 7/7 gated | Pre-r28 exit (r26 → r28 §2). Same. |

Arithmetic: 23 − 1 = **22**. Subtracting all three named exits from
23 (yielding 19) is the double-count trap — two of the three were
never in r28's 23.

## 3. Cross-check: r28 top-5 disposition

r28 §4 ranked five mirror/parity items. Disposition at HEAD
`0ee5eac`, with in-tree evidence:

| r28 rank | Work | Disposition | Evidence |
|---:|---|---|---|
| 1 | pty-socket mirrors (both files) | **✓ done** (mirrors landed; upstream files correctly stay NOT-RUN) | `ebbecd9` added `tests/official_pty_socket.rs` (12 active tests, 0 ignored; header leg-mapping documents ported wire legs + excluded in-process residuals); r30-ci records 12/0/0 (`docs/r30-ci.md:90`). |
| 2 | handler-policy mirror completion | **✓ done** (legs ported; residual documented, not faked) | `ebbecd9` header section “handler-policy parity completion (r27-4)” (`tests/official_security.rs:1068`): `missingSession` exact-body HTTP pins + sibling `missingMessage`; `failedMessageDecode` unit mirror in `src/session.rs`/`src/types.rs`. Residual: log-line capture blocked (no tracing subscriber), no production wire seam for the decode body — stated in the test header. |
| 3 | flag-channel honest Rust port | **✓ ported** (upstream file stays NOT-RUN) | `ebbecd9` media-flag gating + `0ee5eac` env-first precedence (`src/config.rs` `experimental_media_blob` via resolve/channel fallbacks); Round 30-2 Rust-native port (`tests/official_config.rs:1252`, endpoint + prompt legs `:1420,1471`); verdict “STRUCTURAL upstream; coverage CLOSED by r30 port” (`docs/r30-graph.md:343,408-413`). Gate must not be lifted (dead-Rust vacuity proof, r30-graph §3.4). |
| 4 | persistent-pty-handoff mirror fidelity | **assessed; remainder unchanged** | Assessed in r27-7 (`docs/r27-pty-handoff.md`, landed `ebbecd9`): all 11 mirrors already active in `tests/official_pty.rs`. Remainder items 1–2 are still open at HEAD: timeout text is still the shortened `"handoff preparation timed out"` (`src/routes_misc.rs:7820`, mirrors assert the short form) vs upstream `"process daemon handoff preparation timed out"`; single-flight is still mark-cached-before-run (`handoff_begin_or_cached`, `src/routes_misc.rs:7675`), mirror serial. No handoff-string change in the `ebbecd9`/`0ee5eac` diffs. |
| 5 | defect-response Rust parity | **assessed + partial Rust fixes landed; file stays STRUCTURAL** | Assessed r27-5 (`docs/r27-defect.md`). Landed: `ebbecd9` typed `SQLITE_FULL` propagation at sync sites + `"Storage is full"` mapping (`src/types.rs:227` `db_error_message`; `src/session.rs:213` `storage_full_error`) + 8-hex `err_` refs; `0ee5eac` defect remainder (import externalize propagates, add_ref cleanup, shell 500 — commit message; `src/main.rs:1200`). Remaining per r30-graph §3.3: no global defect layer (generic “Server failed…” body for legs 2–3), no redacted-route log annotation, no connection-affine injection seam — a `Database` fake would make the shim the SUT (rejected). |

None of the five moved an upstream file out of NOT-RUN — by design
(all are mirror/parity evidence; the files' harnesses are the
in-process SUT). The one runner-row movement since r28 (§2) came
from r30-graph's separate createRoutes-graph assessment, not from
this top-5.

## 4. The 22 NOT-RUN files — substrate, post-r30 status, next step, effort

Category = primary blocking substrate (secondary noted where it
matters), inherited from r28 §3 unless r30-graph re-dispositioned
it. Effort = work to make meaningful evidence (mirror or Rust
parity), not to force the upstream file green. “File stays” means
only an in-crate mirror / Rust-side fix can cover the semantics;
the upstream file itself cannot become Rust evidence for that row.

Category tally: TS-unit 11 · createRoutes-graph 5 ·
ServerProcess-transform 2 · plugin-host 1 · workerd 2 · Iroh 1 ·
native-daemon 0. Total 22. (r28 tally minus `session-admit-location`
from createRoutes-graph, 6 → 5.)

| # | File | Substrate | Post-r30 status (Δ since r28) | Next feasible step | Effort |
|---|---|---|---|---|---|
| 1 | `auth.test.ts` | TS-unit (direct `ServerAuth` import) | Unchanged | Coverage audit of exact Rust mirror legs only; file permanent (no HTTP seam mints/forges tokens) | S audit |
| 2 | `browser-tunnel.test.ts` | plugin-host (browser plugin RPC + `StreamWire`; secondary ServerProcess-transform) | Unchanged | Honest Rust plugin-tunnel host only if product wants a browser plugin; else defer | L |
| 3 | `defect-response.test.ts` | createRoutes-graph (`serveRoutes` ctx `Database.Service` + PRAGMA/TEMP seeding) | **Partial fixes landed** (`ebbecd9` + `0ee5eac`, §3 #5); file STRUCTURAL (r30-graph §3.3), baseline 0/3 pre-HTTP | Global defect layer (generic 500 body) + redacted-route logging + ENOSPC black-box analogue for legs 1–2; file stays | M–L remainder |
| 4 | `event-feed.test.ts` | TS-unit (`EventFeed.make`, core Bus/Agent) | Unchanged (encode-once payload still the gate, r26 §1.1) | Encode-once payload, then in-crate mirror completion; file permanent | M |
| 5 | `fetch-option.test.ts` | createRoutes-graph (embedder `options.fetch` *is* the SUT) | Unchanged; r30-graph §3.2 re-confirms STRUCTURAL (0/1, `waitUntil` timeout `:86`) | None honest; accept permanent | — |
| 6 | `flag-channel.test.ts` | createRoutes-graph (`createEmbeddedRoutes` + replacements; router never used) | **Covered-by-port** (r30, §3 #3); upstream STRUCTURAL, 2/0 vacuous | Docs only: fix `UPSTREAM-TESTS.md` “no Rust port” row; do not lift `:882` gate or add to a runner | S (docs) |
| 7 | `handler-policy.test.ts` | TS-unit (direct `handlers/session-error` decode/missing-session) | **Legs ported** (`ebbecd9` r27-4, §3 #2) | Accept; optional log-capture seam only if a tracing test harness is ever built | — (optional S–M) |
| 8 | `machine-iroh.test.ts` | Iroh (native `iroh-binding` + `Iroh.Testing` + `makeWorker`) | **Carrier codec landed** (`0ee5eac` `src/machine_carrier.rs`: legs 1–2 framing + leg-12 validation, library-only, no route reachable) | Legs 3–8: Iroh transport, Noise XX, Frames reassembler, Link hello — defer | XL |
| 9 | `machine-link.test.ts` | createRoutes-graph (`handlers/machine` Link/Frames over WS, `TestClock`, `makeWorker`; WS carrier in-test — *not* the native Iroh binding, r28 note) | Unchanged (r30-graph deliberately excluded it, `:62-65`) | In-crate `Link`/`Frames`/TestClock mirror; file stays | L |
| 10 | `machine-routes.test.ts` | ServerProcess-transform (unshimmed `ServerProcess.start`; secondary Iroh — `Iroh.Testing` offline `provideService` cannot cross into Rust child) | Unchanged | Split-leg gated probe: HTTP CRUD legs only; pairing legs stay XL; file stays | M probe |
| 11 | `options.test.ts` | TS-unit (`Schema.decodeUnknownOption(ServerOptions)`) | Unchanged | Accept/document deliberate port-0 divergence; mirror audit | S |
| 12 | `persistent-pty-handoff.test.ts` | TS-unit (`makePersistentPtyHandoff` + `TestClock` + fake `pty.handoff`) | **Assessed, remainder unchanged** (r27-7; §3 #4) | Align timeout message to upstream `"process daemon handoff preparation timed out"` (S), then true in-flight single-flight + concurrent mirror (M); file permanent, wire counterpart covered by `persistent-pty` 7/7 | S–M |
| 13 | `process.test.ts` | ServerProcess-transform (frontend `transform` callback is SUT; + direct `ServerAuth`, raw `node:net` legs) | Unchanged | Partial probe: smuggling/auth legs may ride process gate; transform leg permanent; file stays | M probe |
| 14 | `pty-socket.property.test.ts` | TS-unit (`runPtySocket` + fake Effect `Socket` + fast-check) | **Mirror landed** (`ebbecd9`, §3 #1) | Accept residuals: internal latency schedules / frame coalescing are not wire-observable (test-file header); no further step | — |
| 15 | `pty-socket.test.ts` | TS-unit (`runPtySocket` + fake `Socket`/`Queue`) | **Mirror landed** (`ebbecd9`, §3 #1) | Accept residuals: blocked-drain flood precondition excluded (flaky), interrupt mapped to reload-1012 analogue; no further step | — |
| 16 | `request-tracing.test.ts` | TS-unit (`Tracer.make` span parentage) | Unchanged | None wire-observable; accept permanent | — |
| 17 | `service-status.test.ts` | TS-unit (`Status.make` state machine) | Unchanged | Zero-code audit vs exact Rust transitions + already-wired surface; file permanent | S |
| 18 | `session-instances.test.ts` | createRoutes-graph (`createEmbeddedRoutes` + 13 core imports, TestAI substitution) | Unchanged; r30-graph §3.5: STRUCTURAL, deepest of its set (1/0 vacuous, dead-Rust proof; per-session `Instance` selector + plugin hooks + scripted LLM are the SUT) | No bounded seam; a Rust-native per-session-isolation analogue is a new-surface design, not a shim extension | XL (design) |
| 19 | `space-store.test.ts` | TS-unit (`LayerNode.compile` + `recordedSql` + `Deferred` gates) | Unchanged | In-crate pagination/gate mirror in `src/space.rs` (paged-sync wire leg already active); file stays | M |
| 20 | `sse-failure.test.ts` | TS-unit (own fake `HttpApi` app + mock `HttpClient`; not real routes) | Unchanged | None honest; accept permanent | — |
| 21 | `workerd-machine-link.test.ts` | workerd (`ServerWorkerd` + `WebSocketPair` + `makeWorker` Link) | Unchanged | Workerd runtime; defer | XL |
| 22 | `workerd.test.ts` | workerd (DurableObject storage + ~24-service replacement graph; TestClock alarms) | Unchanged | Workerd runtime; defer | XL |

## 5. Next 5 by value × feasibility

Scores 1–5; V×F descending, ties broken by lower effort, then
correctness over perf. r28's top-5 (pty-socket, handler-policy,
flag-channel) are done and removed (§3); handoff and defect
reappear with their remainders repriced. None of the five moves an
upstream file out of NOT-RUN — all are mirror/Rust-parity evidence
work (the two probes are explicitly split-leg; files stay).

| Rank | Work | V | F | V×F | Effort | First step |
|---:|---|---:|---|---:|---|---|
| 1 | **persistent-pty-handoff mirror fidelity** (remainder only): timeout-message parity, then true in-flight single-flight | 2 | 4 | 8 | S then M | One-string align to `"process daemon handoff preparation timed out"` (`src/routes_misc.rs:7820`) + mirror updates; then pending-result single-flight + genuinely concurrent two-POST mirror |
| 2 | **defect-response Rust parity remainder**: global defect layer + redacted logging + ENOSPC analogue | 4 | 2 | 8 | M–L | ENOSPC black-box analogue first (r27 §4 preload recipe, legs 1–2 exact bodies); audit blast radius before the defect layer (r30-graph §3.3) |
| 3 | **machine-routes split-leg probe**: HTTP CRUD legs via process gate | 3 | 2 | 6 | M probe | Gate the HTTP legs only; pairing/`Iroh.Testing` legs stay XL, file stays NOT-RUN |
| 4 | **process split-leg probe**: smuggling/auth legs via process gate | 3 | 2 | 6 | M probe | Same shape; frontend-`transform` leg permanent, file stays NOT-RUN |
| 5 | **space-store mirror**: pagination/gate semantics in `src/space.rs` | 3 | 2 | 6 | M | In-crate mirror vs recordedSql/Deferred-gate legs; paged-sync wire leg is already active |

Deferred honestly priced: encode-once payload + event-feed mirror
(V2×F3=6, M — ties rank 5 on score but perf-only, so ranked below
the correctness work); `machine-link` mirror (L);
`browser-tunnel` honest host (L, product-gated);
`session-instances` analogue (XL design, no bounded seam);
`machine-iroh` legs 3–8 (XL; carrier codec legs 1–2+12 done);
both workerd files (XL each); `fetch-option` / `request-tracing` /
`sse-failure` accept permanent (no honest path); S audits for
`auth` / `options` / `service-status` and the `UPSTREAM-TESTS.md`
flag-channel doc row are worth doing opportunistically but move no
runner rows.

## Bottom line

Committed ledger: 69 files = 47 runnable-unique + **22 NOT-RUN**;
C-runner 15; runner mentions 20+13+15 = 48 runnable (+22 NOT-RUN =
**70 total**; the header's 71 is wrong by +1, S1 — plus the S2/S3
incomplete-history lines, all reported in §1.2, none edited here).
r28's 23 → 22 is exactly {`session-admit-location`}; schema-error
and persistent-pty exits pre-date r28's 23 and are accounted there.
r28 top-5 disposition: pty-socket ✓ landed, handler-policy ✓
ported, flag-channel ✓ ported (covered-by-port, file stays),
pty-handoff assessed with its S–M remainder provably unchanged,
defect-response assessed with partial Rust fixes landed and the
M–L remainder (defect layer, redacted logging, ENOSPC analogue)
still open. Remaining work is mirrors and Rust parity, not runner
rows: the two runtime walls (Iroh transport, workerd), the
plugin-host and per-session-instance graph files, and the
permanent trio stay deferred at L–XL / accepted.
