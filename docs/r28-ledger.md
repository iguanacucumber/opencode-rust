# R28-3 — NOT-RUN ledger refresh (docs only)

Scope: this file only (new). No code edits, no builds, no test runs.
Method: `bash scripts/official-full.sh` (classification table mode, runs
nothing) + `--check` (69 embedded = 69 on disk, exit 0); independent parse
of the `ROWS` array in `scripts/official-full.sh` vs the `FILES` lists in
`scripts/upstream-{a,b,c}.sh`; set diff against the 26-file table in
`docs/r26-remaining.md` §2. Snapshot is the **working tree** (HEAD
`0b2ecb7` + the uncommitted `schema-error` → upstream-c hunk in
`official-full.sh`/`upstream-c.sh`, not owned here — see §1.3).
R27 refinements in-tree (`docs/r27-defect.md`, `docs/r27-flag-channel.md`,
`docs/r27-pty-handoff.md`) are folded into §3 where they supersede r26.

**Bottom line:** C-runner 14, NOT-RUN 23, runnable-unique 46 all verify
exactly. The claimed **mentions 75 does not**: recomputed mentions are
**70** (§1.2, discrepancy D1). r26 §2 → now is a clean −3
(`client-mcp`, `persistent-pty`, `schema-error`); the other three
named exits (`machine-workspace-routes`, `rpc-handler-errors`,
`provider`) pre-date r26's 26-count and must not be subtracted again
(§2). No file is double-counted (except the intentional `model`
a+b duplicate) or missing.

## 1. Recomputed counts

### 1.1 Verified

| Claim | Recomputed (ROWS + runner FILES) | Verdict |
|---|---|---|
| Total embedded | 69 (A 18 / B 2 / C 49); `--check` 69 = 69 on disk, exit 0 | ✓ |
| C-runner (upstream-c) | **14**: artifact, client-mcp, codemode-api, job, machine-workspace-routes, provider, remote-access, rpc-handler-errors, schema-error, session-shell, vcs, video-generate, voice, worktree (`upstream-c.sh:95` FILES = ROWS `upstream-c` rows, exact) | ✓ 14 |
| NOT-RUN | **23** ROWS rows; none present in any runner FILES list | ✓ 23 |
| Runnable unique | **46** (69 − 23); every runnable ROWS file is in ≥1 FILES list, every FILES entry is in ROWS | ✓ 46 |
| Runner FILES mentions | upstream-a 20 (18 A + `model` + `persistent-pty`), upstream-b 13 (2 B + 11 C incl. `model`), upstream-c 14 → 47 mentions, 46 unique | ✓ as computed |

### 1.2 Mentions: claimed 75 ≠ recomputed 70 (D1)

`scripts/official-full.sh:28` (working tree) claims “runner mentions
total 75 for 69 files (46 unique runnable + 23 NOT-RUN)”. The script's
own table mode prints upstream-a 20, upstream-b 13, upstream-c 14,
NOT-RUN 23 — which sum to **70**, and independently: 69 unique files +
1 intentional duplicate (`model` in both upstream-a and upstream-b
FILES) = **70 mentions**. There is no configuration of ROWS/FILES that
yields 75; +5 is unexplained. This is the same static-text drift r26
§4 flagged at 72-vs-70 — the computed counts were right then and are
right now; only the header comment moved (72 → 74 at HEAD → 75 in the
working tree, always +4/+5 over the true 70). **Ledger value: 70.**
Not edited here (docs-only brief); flagged for the script owner.

### 1.3 Snapshot caveat + D2

- At committed HEAD `0b2ecb7` the counts were C-runner **13**,
  NOT-RUN **24**, runnable **45** (mentions still 70). The 14/23/46
  figures hold only with the working-tree `schema-error` hunk
  (`upstream-c.sh` FILES + ROWS row, r27 1/1). If that hunk is
  reverted, §2/§3 below revert by exactly that one file.
- D2 (also pre-existing, r26 §4): `usage()` at
  `official-full.sh:146-147` still says “C-runner eleven” and lists
  12 names, omitting `client-mcp` and `machine-workspace-routes`.
  Header (`:19`) and table-mode note (`:241`) correctly say fourteen
  with the full list. Computed table output is unaffected.

## 2. Exit accounting vs `docs/r26-remaining.md` §2

r26 §2 listed 26 NOT-RUN. Set diff vs current NOT-RUN (23):
r26 − current = {`client-mcp`, `persistent-pty`, `schema-error`};
current − r26 = ∅; r26 list has 26 unique names, `--check` is green,
no NOT-RUN file appears in any FILES list, no runnable file is
missing from FILES. **No double-count, no missing file.**

| File | In r26 §2 (26)? | Runner now | Exit accounting |
|---|---|---|---|
| `machine-workspace-routes.test.ts` | No — already out (r26 §2 intro: 28 − 2) | upstream-c, r24 2/2 | Pre-r26 exit. Already excluded from the 26; subtracting again would double-count. |
| `rpc-handler-errors.test.ts` | No — already out (same r26 note) | upstream-c, r23 2/2 | Pre-r26 exit. Same. |
| `provider.test.ts` | No — already out | upstream-c, r21 1/1 | Pre-r26 exit (was the 29→28 step in r23 ledger). Same. |
| `client-mcp.test.ts` | **Yes** (§2 row + §2.2 “in flight, not landed”) | upstream-c, r26 6/6 (ROWS caveat: 1 leg TS-boot without process gate) | −1 from 26. Bridge + shim fakes landed post-r26 as §2.2 prescribed. |
| `persistent-pty.test.ts` | **Yes** (§2 row + §2.1 shim-gated) | **upstream-a** (`upstream-a.sh:83`), r26 7/7 gated | −1 from 26. Native-daemon substrate — exits via A runner/process shim, not upstream-c. |
| `schema-error.test.ts` | **Yes** (§2 row, “S unlock still open”) | upstream-c, r27 1/1 (working tree, §1.3) | −1 from 26. Shim now calls captured fake and synthesizes the encoding failure. |

Arithmetic: 26 − 3 = **23**. Subtracting all six named exits from 26
(yielding 20) is the double-count trap — three of the six were never
in r26's 26.

## 3. The 23 NOT-RUN files — substrate, next step, effort

Category = primary blocking substrate (secondary noted where it
matters). Effort = work to make meaningful evidence (mirror or Rust
parity), not to force the upstream file green. “File stays NOT-RUN”
means only an in-crate mirror / Rust-side fix can cover the semantics;
the upstream file itself cannot become Rust evidence for that row.

Category tally: TS-unit 11 · createRoutes-graph 6 ·
ServerProcess-transform 2 · plugin-host 1 · workerd 2 · Iroh 1 ·
native-daemon 0 (the native-daemon file, `persistent-pty`, exited via
upstream-a in §2; `persistent-pty-handoff` below is its TS-unit
mirror, not a daemon file). Total 23.

| # | File | Substrate | Next feasible step | Effort |
|---|---|---|---|---|
| 1 | `auth.test.ts` | TS-unit (direct `ServerAuth` import) | Coverage audit of exact Rust mirror legs only; file permanent (no HTTP seam mints/forges tokens) | S audit |
| 2 | `browser-tunnel.test.ts` | plugin-host (browser plugin RPC + `StreamWire`; secondary ServerProcess-transform) | Honest Rust plugin-tunnel host only if product wants a browser plugin; else defer | L |
| 3 | `defect-response.test.ts` | createRoutes-graph (`serveRoutes` ctx `Database.Service` + PRAGMA/TEMP seeding) | Rust parity per r27 §5: storage-failure mapping, propagate swallow sites, `err_` ref fix, defect layer + redacted logging, black-box analogue; file stays | L |
| 4 | `event-feed.test.ts` | TS-unit (`EventFeed.make`, core Bus/Agent) | In-crate mirror completion gated on encode-once payload (r26 §1.1); file permanent | M |
| 5 | `fetch-option.test.ts` | createRoutes-graph (embedder `options.fetch` *is* the SUT) | None honest; accept permanent | — |
| 6 | `flag-channel.test.ts` | createRoutes-graph (`createEmbeddedRoutes` + replacements; router never used) | Rust-native port per r27 §5: resolve `experimental_media_blob` through `resolve_feature_flags` + gate blob storage, then channel dev/latest test; file stays (shim graph L rejected as evidence) | M–L |
| 7 | `handler-policy.test.ts` | TS-unit (direct `handlers/session-error` decode/missing-session) | Mirror completion: audit remaining legs vs landed decode helpers (`log_message_decode_failure`, `message_decode_error_body`) + HTTP missing-session half | S–M |
| 8 | `machine-iroh.test.ts` | Iroh (native `iroh-binding` + `Iroh.Testing` + `makeWorker`) | Rust Iroh binding + QUIC carrier; defer | XL |
| 9 | `machine-link.test.ts` | createRoutes-graph (`handlers/machine` Link/Frames over WS, `TestClock`, `makeWorker`; WS carrier in-test — *not* the native Iroh binding) | In-crate `Link`/`Frames`/TestClock mirror; file stays | L |
| 10 | `machine-routes.test.ts` | ServerProcess-transform (unshimmed `ServerProcess.start`; secondary Iroh — `Iroh.Testing` offline `provideService` cannot cross into Rust child) | Split-leg gated probe: HTTP CRUD legs only; pairing legs stay XL | M probe |
| 11 | `options.test.ts` | TS-unit (`Schema.decodeUnknownOption(ServerOptions)`) | Accept/document deliberate port-0 divergence; mirror audit | S |
| 12 | `persistent-pty-handoff.test.ts` | TS-unit (`makePersistentPtyHandoff` + `TestClock` + fake `pty.handoff`) | All 11 mirrors already active (r27); remainder only: timeout-message parity (S), true in-flight single-flight (M); file permanent, wire counterpart covered by `persistent-pty` 7/7 | S–M |
| 13 | `process.test.ts` | ServerProcess-transform (frontend `transform` callback is SUT; + direct `ServerAuth`, raw `node:net` legs) | Partial probe: smuggling/auth legs may ride process gate; transform leg permanent | M probe |
| 14 | `pty-socket.property.test.ts` | TS-unit (`runPtySocket` + fake Effect `Socket` + fast-check) | Rust deterministic-interleaving mirror in `pty_ws` tests (hand-rolled schedules; no proptest dep in tree) | M |
| 15 | `pty-socket.test.ts` | TS-unit (`runPtySocket` + fake `Socket`/`Queue`) | Rust mirror vs `pty_ws` handler/registry semantics (ordered input, close, failure, interrupt, detach) | S–M |
| 16 | `request-tracing.test.ts` | TS-unit (`Tracer.make` span parentage) | None wire-observable; accept permanent | — |
| 17 | `service-status.test.ts` | TS-unit (`Status.make` state machine) | Zero-code audit vs exact Rust transitions + already-wired surface; file permanent | S |
| 18 | `session-admit-location.test.ts` | createRoutes-graph (`createEmbeddedRoutes` + core replacements) | Embedded-graph shim; defer (fakes risk becoming SUT) | L |
| 19 | `session-instances.test.ts` | createRoutes-graph (`createEmbeddedRoutes` + 13 core imports, TestAI substitution) | Embedded-graph shim; defer | L |
| 20 | `space-store.test.ts` | TS-unit (`LayerNode.compile` + `recordedSql` + `Deferred` gates) | In-crate pagination/gate mirror in `src/space.rs` (paged-sync wire leg already active); file stays | M |
| 21 | `sse-failure.test.ts` | TS-unit (own fake `HttpApi` app + mock `HttpClient`; not real routes) | None honest; accept permanent | — |
| 22 | `workerd-machine-link.test.ts` | workerd (`ServerWorkerd` + `WebSocketPair` + `makeWorker` Link) | Workerd runtime; defer | XL |
| 23 | `workerd.test.ts` | workerd (DurableObject storage + ~24-service graph + `TestClock` alarms) | Workerd runtime; defer | XL |

Category-choice notes: `machine-link` is filed under
createRoutes-graph, not Iroh, because the test drives the Link/Frames
handlers over a WebSocket with a fake worker — no native Iroh binding
is loaded (contrast `machine-iroh`, and `machine-routes` whose
`Iroh.Testing` injection is the blocker alongside its unshimmed
`ServerProcess.start`). `defect-response` is createRoutes-graph by
its `serveRoutes` boot, even though r27 shows the decisive blocker is
connection-affine SQLite injection into Rust's own connection.

## 4. Next 5 by value × feasibility

Scores 1–5; V×F descending, ties broken by lower effort. None of the
five moves an upstream file out of NOT-RUN — all are mirror/Rust-parity
evidence work, continuing r26 §3's ranking with its top three
(persistent-pty, client-mcp, schema-error) now exited and removed.

| Rank | Work | V | F | V×F | Effort | First step |
|---:|---|---:|---:|---:|---|---|
| 1 | **pty-socket mirrors** (both files, one handler): deterministic Rust mirror of `runPtySocket` ordering/close/failure/interrupt/detach + property schedules | 3 | 4 | 12 | S–M / M | In-crate tests over `pty_ws` semantics; hand-rolled interleavings (no proptest dep) |
| 2 | **handler-policy mirror completion** | 3 | 3 | 9 | S–M | Leg-by-leg diff vs landed decode helpers + HTTP missing-session; fill gaps in-crate |
| 3 | **flag-channel honest Rust port** (r27 §5) | 3 | 3 | 9 | M–L | Route `experimental_media_blob` through `resolve_feature_flags`, gate storage on it, add dev/latest Rust-native test |
| 4 | **persistent-pty-handoff mirror fidelity** (remainder only) | 2 | 4 | 8 | S then M | Align timeout message (S); then true in-flight single-flight + concurrent mirror (M) |
| 5 | **defect-response Rust parity** (r27 §5 recipe — analogue evidence, file stays NOT-RUN) | 4 | 2 | 8 | L | Storage-failure code→message mapping + propagate swallow sites + 8-hex `ref` + defect layer; audit blast radius first |

Deferred honestly priced: encode-once payload + event-feed mirror
(V2×F3=6, M, perf-only); `space-store` mirror (M); `machine-routes` /
`process` split-leg probes (M, files stay NOT-RUN); `browser-tunnel`
honest host (L); embedded-graph files `session-admit-location` /
`session-instances` (L); Iroh + both workerd files (XL each);
`fetch-option` / `request-tracing` / `sse-failure` accept permanent
(no honest path); S audits for `auth` / `options` / `service-status`
worth doing opportunistically but with no runner movement.

## Bottom line

Working-tree ledger: 69 files = 46 runnable-unique + 23 NOT-RUN;
C-runner 14; runner mentions 20+13+14 = 47, total mentions **70**
(claimed 75 is wrong by +5, D1; usage text “eleven” is stale, D2).
r26's 26 → 23 is exactly {client-mcp, persistent-pty, schema-error};
workspace/rpc/provider exits pre-date r26 and are accounted there —
no file double-counted or missing. Remaining work is mirrors and
Rust parity (defect/flag-channel), not runner rows: the two runtime
walls (Iroh, workerd) and the plugin-host/embedded-graph files stay
deferred at L–XL.
