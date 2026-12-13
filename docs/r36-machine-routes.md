# R36-3 machine-routes.test.ts gated probe

Scope: docs only. New file this doc; no edits anywhere else. `bun` always
`nice -n 10`; cargo only under flock because binary stale vs HEAD `075696e`
(`target/debug/opencode-rust` 18:03 < HEAD commit 18:08 touching
`src/pairing.rs`/`routes_misc.rs`/`tunnel_ws.rs`; `flock -w 1800
/tmp/opencode/cargo-bench.lock env CARGO_BUILD_JOBS=2 nice -n 10 cargo build`,
9.70s, binary 18:11). Parallel sessions dirtied `src/routes_misc.rs` +
`src/tunnel_ws.rs` during the probe (line shifts observed); runs used the
18:11 flock binary. Rust citations below are by function name.

## Counts

| Run | Pass | Fail | expect() | Wall |
| --- | ---: | ---: | ---: | ---: |
| Ungated baseline (`RUST_SHIM_PROCESS` unset) | 6 | 1 | 120 | 2.26s |
| Gated `RUST_SHIM_PROCESS=1`, shared `RUST_TEST_URL=http://127.0.0.1:14377` | 1 | 6 | 3 | 0.93s |

Commands (cwd `/tmp/opencode/upstream/packages/server`, logs
`/tmp/opencode/r36-machine-routes/{ungated,gated}.log`):

```bash
env -u RUST_SHIM_PROCESS -u RUST_TEST_URL -u RUST_BIN nice -n 10 bun run ../core/script/test.ts test/machine-routes.test.ts
RUST_SHIM_PROCESS=1 RUST_TEST_URL=http://127.0.0.1:14377 \
  RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust RUST_SHIM_DEBUG=1 \
  nice -n 10 bun run ../core/script/test.ts test/machine-routes.test.ts
# per-test: same env + `-t '<name substring>'`
```

Shared server: fresh pid on 14377, temp DB
`/tmp/opencode/r36-machine-routes/shared.db`, `/api/info` 200. As in
r32-process, the process shim does **not** use the shared URL for eligible
starts: `spawnDedicatedRust` spawns per-start Rust on ports 14601+ with temp
DB (`database.path=":memory:"`). Gated full run spawned exactly 7 dedicated
Rust processes (14601–14605, 14607, 14608) — one per test. Dedicated-spawn
failure would fall back to TS boot (`process.ts:97`) — no fallback occurred
(every test logged `[rust-shim] spawning …` + binary `listening` line, and
failures are Rust-shaped, §3).

Diagnostic third run (not the gate): gated + inherited
`OPENCODE_FLAGS=machines` (spawn env spreads `process.env`, so the Rust child
sees it), per-test for T1/T2/T5 — isolates the first gate from deeper legs.

## Eligibility anatomy: gate does not refuse; `Iroh.Testing` substitution dies silently

Tests T1–T6 boot via the `start` helper (test:34-45): `ServerProcess.start`
(password `secret`, loopback, port 0, `:memory:`, `config.content =
{experimental:{machines}}`) piped through
`Effect.provideService(Iroh.Testing, {offline:true, load:loadBinding, watch})`.

Shim eligibility (`process.ts:71-79`) inspects **options only**: gate env,
`!transform`, `!remoteURLs`, loopback host, port `undefined|0`, DB
`undefined|:memory:|absolute`, and a `Scope`. The Effect context — where
`Iroh.Testing` lives — is never inspected. So the gate does **not** refuse
these starts: all six are shim-eligible, all six spawn dedicated Rust, and
the `provideService` substitution is silently inert (no TS routes are ever
built in-process to receive it; the offline Iroh endpoint it binds has no
cross-process meaning). T7 does not use `ServerProcess.start` at all
(`serveRoutes` fixture, test:710-718) — see §3.

Two config drops in the process-shim spawn path then decide everything:

1. `config.content` is never materialized into the dedicated directory
   (contrast the `serveRoutes` fixture, `fixture/routes.ts:269-274`, which
   calls `materializeContentIntoDirectory`). `spawnDedicatedRust` receives
   directory/db/channel/password/flags/version only (`process.ts:82-96`).
2. Channel is `unknown` (test sets `app.version`, no channel;
   `spawnDedicatedRust` defaults `OPENCODE_RUST_CHANNEL=unknown`), and Rust
   `machines_enabled` (`routes_misc.rs`, `machines_gate`) defaults machines
   **off** for non-`dev`/`local` channels when no dir/global config or
   `OPENCODE_FLAGS` says otherwise.

Net effect: every gated T1–T6 dedicated Rust has machines off, regardless of
the per-test `experimental.machines` true/false in `config.content`.
Authenticated machine calls → 403 `ForbiddenError: Machines are disabled;
enable experimental.machines` (Rust `machines_gate` message verbatim in the
gated log). The per-test true/false discriminator is lost — that is the
first death for T1–T4/T6, before any Iroh/Link leg is reached.

## Per-test verdicts

| # | Test | Ungated | Gated (spawn) | Classification |
| --- | --- | --- | --- | --- |
| 1 | adds/invites/lists/protects/removes machines | PASS (22 exp, 0 spawns) | FAIL 14601 | Rust-served; dies at gate, then iroh-reach append (§3) |
| 2 | updates a connected machine's worker… | PASS (20 exp, 0 spawns) | FAIL 14602 | Rust-served; dies at gate, then online-poll hang (§3) |
| 3 | refuses Windows network shares… | PASS (39 exp, 0 spawns) | FAIL 14603 | Rust-served; dies at first add (gate) |
| 4 | maps a machine's refusals… symlinks | PASS (8 exp, 0 spawns) | FAIL 14604 | Rust-served; dies at first add (gate) |
| 5 | rejects every route 403 while machines off | PASS (1 exp, 0 spawns) | **PASS** 14605 | Rust-served 403s — but coincidental (§3) |
| 6 | a file ticket reads its one path… | PASS (29 exp, 0 spawns) | FAIL 14607 | Rust-served; dies at first add (gate) |
| 7 | without a password a file ticket is the plain read URL | FAIL (1 spawn) | FAIL 14608 | Rust-served **in both runs**; dies on URL encoding (§3) |

Per-test isolated runs confirm attribution: gated spawns=1 for all 7 tests;
ungated (debug on, gate off) spawns=0 for T1–T6 (genuine TS boot with the
`Iroh.Testing` substitution live in-process) and spawns=1 for T7.

## 3. Per-test first failures

**T1 (gate → iroh append).** Gated: the four unauthenticated 401 legs pass
(the run's 1st expect), then authenticated `machine.list()` (test:109)
throws the Rust `ForbiddenError` above — SDK surfaces it, test dies.
`OPENCODE_FLAGS=machines` probe: gate bypassed, 10 expects pass (401s,
empty list, invalid-name 400, `join_too_long` 400, add 200, expiry match),
then dies at test:137 — `decoded.reach` lacks the appended `{type:"iroh"}`.
Rust `machine_add` returns the caller's reach verbatim in both the reply
and the `ocjoin_` payload; upstream appends `{type:"iroh"}` because the
home's (Testing) Iroh endpoint is bound in-process. That append is exactly
what the dead `Iroh.Testing` substitution used to provide.

**T2 (gate → online hang).** Gated: first `machine.add` (test:216) throws
`ForbiddenError`. FLAGS probe: add/invite decode fine, WS `Link.connect` +
hello exchange proceeds, then the poll-list-until-online loop (test:292-298)
never observes `online` — bun's 30s per-test timeout kills it (2 expects,
30.0s). Rust `machine_list` reads only the invite store and always reports
`unpaired` (no link session ever binds status there), so every
online-dependent test (T2, and structurally T3/T4/T6 poll loops at
test:396-402/500-506/606-612) hangs the same way once past the gate. This
is a 30s-per-test wall-time hazard for any runner that includes this file.

**T3/T4/T6 (gate).** All die at their first authenticated `machine.add`
(test:373/440/566) with the same Rust `ForbiddenError`; no further legs
reached gated. Downstream they all need an `online` machine over the WS
link with a fake in-process worker answering `update`/`fs` messages
(T2/T3/T4) or ticket reads against that worker (T6) — the T2 online blocker
applies structurally; not FLAGS-probed past the gate (each would burn the
30s timeout like T2).

**T5 (coincidental PASS — read carefully).** `start(false)` wants machines
off → all four management calls 403. Gated Rust happens to have machines
off anyway (dropped config + `unknown` channel), so the 403×4 expectation
passes genuinely against Rust responses. FLAGS probe inverts it: with
`OPENCODE_FLAGS=machines` inherited, T5 fails at test:557
(`isForbiddenError` ×4 expected, got successes). The gated PASS is luck of
the dropped discriminator, not faithful per-test config forwarding — a
shim-side `config.content` materialization fix would keep T5 passing for
the right reason, but FLAGS-style global fixes break it.

**T7 (Rust-served in both runs; encoding parity).** `serveRoutes` fixture
dedicated-spawns whenever directory+Scope exist — it never checks
`RUST_SHIM_PROCESS` (`fixture/routes.ts:275-290`) — and it *does* materialize
`config.content` (`machines:true`). No password is configured, so the mint
returns the plain read URL on both runs. Sole expect (test:730) fails
identically gated and ungated:

```
Expected: /api/experimental/machine/file/read?path=gpu%3A%7E%2Fa+b.png
Received: /api/experimental/machine/file/read?path=gpu%3A~%2Fa%20b.png
```

Upstream builds the URL with WHATWG `URLSearchParams` form-encoding (space
`+`, `~` → `%7E`); Rust `machine_file_ticket` uses
`percent_encode_component` (`encodeURIComponent` semantics: `~` unreserved,
space `%20`). Recipe for Rust owner (record only): ticket-mint URL `path=`
value needs form-urlencoding (space→`+`, `~`→`%7E`), distinct from the
content-header encoder that helper was written for.

## 4. What is Rust-served under gate, in one line

All 7 tests boot Rust gated (7 spawns); T5 passes; T1 passes its 401 legs
then dies at the machines gate; T7 reaches its sole expect and dies on
encoding. Gated 1/7 "pass" understates Rust execution (7/7 Rust-booted) and
overstates Rust evidence (the one pass is coincidental-off). Ungated is
6/7 TS-boot passes + T7 Rust-boot fail — the fixture's ungated spawn means
there is no all-TS baseline for T7 in this harness.

## 5. Leg-level coverage already active in ported tests (r23)

| Upstream leg (this file) | Active in-crate evidence |
| --- | --- |
| T1 unauth 401×4, auth add, list `unpaired` | `machine_routes_ignored` (`official_experimental.rs:1410`, active despite name) |
| T1 unauth-add 401, add 200 name/join/reach, list `unpaired`, remove 204 + 404s, update-offline 503/`MachineNotFoundError` 404 | `machine_routes_http_crud_leg` (`:3438`, r23 FLIP) |
| T1 invalid-name / `join_too_long` / empty-list legs | **no in-crate assert** — FLAGS-probe T1 above is current sole Rust evidence (10 expects walked) |
| T6 ticket mint auth gate (401 unauth, mint→ticket-alone read, tamper 401) | `machine_file_ticket_mint_requires_password_auth` (`:3204`) |
| T6 ticket-mint/read leg inside CRUD flow | `machine_routes_http_crud_leg` (`:3438`) |
| Link WS upgrade 101 / handshake frames | `machine_link_upgrade_101_leg` (`:3560`), `machine_link_black_box_interop` (`:4058`) |
| T2 update-over-link error mapping, T3 Windows-path 400s, T4 fs refusal/symlink mapping, T1 online/conflict/replace, T6 range/tamper/smuggle legs | **none** — all need list-`online` + Link-served worker messages upstream of Rust; no in-crate mirror |

So the HTTP CRUD/pairing-envelope/file-ticket legs this file shares with
r23 ports are already active evidence; what remains uncovered is precisely
the in-process-fake-worker Link surface, which the gated file cannot reach
either (gate + online blockers above).

## 6. Recommendation: stay NOT-RUN (do not add to A runner)

1. **File-level pass required; gated is 1/7.** Adding it today yields file
   FAIL in <1s (honest), but the single pass is coincidental (§3 T5) and T7
   fails even ungated. A-runner inclusion now buys a red file plus a 30s
   timeout hazard the moment the gate is bypassed (T2 FLAGS probe).
2. **Shim fix first (if ever):** materialize `config.content` into the
   dedicated directory in the `process.ts` spawn path, mirroring
   `fixture/routes.ts:269-274` — restores the per-test machines
   discriminator (T5 stays off, T1–T4/T6 on). Do **not** instead loosen
   eligibility: the gate is not refusing (context-blind by design), and
   excluding `Iroh.Testing`-provided starts would only convert gated Rust
   boots back to vacuous TS boots.
3. **Rust fixes before any re-probe:** (a) ticket URL form-encoding (T7,
   S); (b) decide the `iroh` reach-append condition for `machine_add`
   (T1:137 — append when a local Iroh endpoint is actually bound; the
   Testing-substitution case has no Rust analogue yet) (M); (c) bind
   link-session `online` status into `machine_list` + serve worker
   `update`/`fs` request/response over the link (T2–T4, T6; L — the
   black-box interop test covers handshake frames only).
4. **Only then** re-probe; expected remaining risk is T3/T4/T6 fake-worker
   legs, unmeasured past the gate in this round.

## Verification

- Ungated 6/1/120 (`ungated.log`), T7 sole failure the :730 encoding diff;
  per-test ungated isolated runs: T1–T6 pass with 0 spawns (22/20/39/8/1/29
  expects), T7 fails with 1 spawn.
- Gated 1/6/3 (`gated.log`): 7 `[rust-shim] spawning` lines (14601–14605,
  14607, 14608) each followed by the binary's `listening` line; T1–T4/T6
  die on Rust `ForbiddenError: Machines are disabled; enable
  experimental.machines`; T5 passes; T7 fails :730. Per-test gated isolated
  runs reproduced attribution (spawns=1 ×7).
- FLAGS probes: T1 dies test:137 iroh-append (10 expects, 0.64s); T2 dies
  30s bun timeout in online-poll (2 expects); T5 fails test:557 (inversion).
- No leaks: shared 14377 + all 146xx listeners gone after runs. Own changes:
  only this new doc (parallel sessions edited `src/` concurrently; probes
  used the 18:11 flock-built binary).
