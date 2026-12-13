# R27-7 persistent-pty-handoff.test.ts assessment (docs only)

Scope: this file only (new). No code edits, no builds. Optional baseline
bun runs only (below). Upstream test read in full:
`/tmp/opencode/upstream/packages/server/test/persistent-pty-handoff.test.ts`
(236 lines, 11 tests); factory
`.../src/handlers/persistent-pty-handoff.ts` (77 lines); production wiring
`.../src/handlers/persistent-pty.ts`, `packages/protocol/src/groups/persistent-pty.ts`,
`packages/core/src/codemode/handoff-signal.ts`,
`packages/core/src/persistent-pty/{index,daemon}.ts`; shim
`.../src/{process,fetch}.ts`. Rust substrates re-grepped at HEAD `0b2ecb7`
(r26: persistent-pty upstream 7/7 gated). Prior audits:
`docs/r23-persistent-pty.md`, `docs/r24-pty-daemon.md`, `docs/r26-remaining.md` §2.1.

**Bottom line:** `persistent-pty-handoff.test.ts` stays **NOT-RUN /
STRUCTURAL**. As written it is 0/11 HTTP: a direct unit test of the
`makePersistentPtyHandoff` factory with injectable fake `pty.handoff`,
test-local `ServerHandoff` signals, `prepare`/`discard` closures, and
Effect `Fiber`/`Deferred`/`TestClock`. The R26 shim forwarding
(`process.ts` → `fetch.ts` PTY env) never engages — the file never calls
`ServerProcess.start`. Its real wire counterpart (HTTP prepare →
successor adoption) is already covered gated by `persistent-pty.test.ts`
tests 5–7, and all 11 upstream cases already have **active adapted Rust
mirrors** in `tests/official_pty.rs:2417-2850`. What remains Rust-side is
small (timeout message, true in-flight sharing, invented-env seams);
everything else is structural. Do not add this file to any upstream runner.

## Baseline runs (gated first failure: none — gate inert)

Cwd `/tmp/opencode/upstream/packages/server`, `nice -n 10`, no cargo:

```bash
RUST_SHIM_PROCESS=1 RUST_TEST_URL=http://127.0.0.1:14384 \
  nice -n 10 bun run ../core/script/test.ts test/persistent-pty-handoff.test.ts
# ungated control (both envs unset): identical counts
```

| Run | Pass | Fail | expect() | Wall |
| --- | ---: | ---: | ---: | ---: |
| Gated `RUST_SHIM_PROCESS=1`, `RUST_TEST_URL=:14384` | 11 | 0 | 43 | 303 ms |
| Ungated control | 11 | 0 | 43 | 286 ms |

Logs: `/tmp/opencode/r27-pty-handoff/{gated,baseline}.log`. **There is no
gated first failure because the gate cannot engage:** gate eligibility is
checked only inside `ServerProcess.start` (`src/process.ts:71-79,82-96`),
and this file imports no server, client, or fetch — only
`makePersistentPtyHandoff` (`test:7`), core `PersistentPty` error type
(`test:3,48`), `ServerHandoff` (`test:2`), and `TestClock` (`test:5`).
`RUST_TEST_URL`/port 14384 are never read. The 11/11 is upstream-TS
evidence only. (Runner note: the file is also absent from
`scripts/upstream-a.sh` FILES (`:74-95`, only `persistent-pty` at `:83`),
so the A runner would reject it as unknown before any test ran.)

## What the upstream test drives

Every test builds its own endpoint via the local `make()` helper
(`test:11-24`), injecting:

- `pty.handoff`: a fake returning a fixed `{directory,instanceID,ticket,
  expiresAt}` (`test:9`), `null`, `Effect.fail(UnavailableError)`,
  `Effect.never`, a `TestClock` sleep, or a `Deferred`-gated count.
- `signal`: `ServerHandoff.make({ttl: 10s})` per test (`test:29` ×11) —
  not the production 120 s singleton.
- `prepare` / `discard` / `timeout` options of the factory
  (`handlers/persistent-pty-handoff.ts:21-31`); production defaults are
  `CodeModeTool.suspendAll` / `discardSaved` (`:40,47`), never used here.

Factory semantics under test (`handlers/persistent-pty-handoff.ts:33-76`):
`reset` = clear signal → discard → invalidate cache (`:35-43`);
`run` = `signal.begin()` → `prepare()` → `pty.handoff()` capped by
`timeout` (default: 1 s `PTY_TIMEOUT` `:7` iff `prepare() === true`, else
uncapped; `null` uncaps) (`:44-66`); failures run `onExit`→`reset`
(`:68`); result shared via `cachedInvalidateWithTTL(run, ServerHandoff.TTL)`
(`:70`).

Two clocks are in play and neither is Rust's: `TestClock` drives Effect
sleeps/timeouts and the cache TTL, while `ServerHandoff.active()` uses
wall `Date.now()` (`handoff-signal.ts:28-42`). No test advances either
clock to the 10 s test TTL, so TTL expiry itself is never asserted.

## Wire legs (production shape; the test exercises none of them over HTTP)

| Leg | Upstream | Rust today |
|---|---|---|
| HTTP **prepare** | `POST /api/experimental/persistent-pty/handoff` → `endpoint.handoff` (`handlers/persistent-pty.ts:152-157`); schema `{handoff: Handoff\|null}`, errors `[ServiceUnavailableError]` (`protocol/.../persistent-pty.ts:66-76`) | `persistent_handoff` (`src/routes_misc.rs:7685-7839`, route `:14649`): begin/cache signal, env-simulated delay/cap, then exact or legacy shape (below) |
| HTTP **reset/shutdown** (client fallback) | `POST .../persistent-pty/shutdown` → `endpoint.shutdown` then `pty.shutdown()` (`handlers/persistent-pty.ts:144-151`) | `persistent_shutdown` (`routes_misc.rs:7667-7683`, route `:14648`): `handoff_reset_locked` first, then drain/kill + daemon shutdown, 204 |
| Daemon **prepare** (socket) | owner conn `own→owned`, then `prepare_handoff→{type:handoff,ticket,expires_at}`; 5 s transport timeout (`core/.../daemon.ts:421-445,486+`); non-owner `prepare_handoff` rejected | `handle_request` owner branch (`src/pty_ws.rs:3713-3727`); non-owner error `:3762`; ticket cached 120 s (`prepare_handoff` `:3307-3320`, `PERSISTENT_DAEMON_HANDOFF_TTL_MS` `:2661`); client side `daemon_prepare_handoff` (`:4412-4437`: `own`+`prepare_handoff` on one conn) |
| **Complete** / successor adoption | **No HTTP leg.** Successor boots with `options.pty.handoff`, checks `expiresAt`/instance, claims via `own{ticket}` (`daemon.ts:457-481,511`); expired/stale ⇒ discard + `shutdown` op + fresh boot | Env-seeded ticket (`seed_handoff_ticket` `pty_ws.rs:3326-3328`, `claim_ticket_valid` `:3332-3338`); `own` claim validates + consumes ticket (`:3740-3761`); `claim_inherited_handoff` `:4252+`; shim forwards the envs (below) |
| Successor read path | daemon `ping/list/get/snapshot/subscribe` … | same ops implemented (`pty_ws.rs:3729-4003`; streaming `serve_subscribe` `:3446,3473`); unsupported: `create_pipe/signal/wait/replay/set_metadata` (`:3995-4001`) — none used by this file |

So "prepare/complete HTTP" resolves to: **prepare = the one POST handoff;
complete = successor-boot adoption over the daemon socket** (plus the
shutdown POST as the abandon/reset leg). There is no complete endpoint in
either tree (grep: `handoff.*complete` — no hits in `src/`).

### Rust signal substrate (`src/routes_misc.rs:7562-7839`)

`HANDOFF_SIGNAL` static (`:7589`): `active_until_ms` (120 s TTL,
`HANDOFF_TTL_MS :7600`), `cached`, `runs`, `discards`, `saved_scripts`.
`handoff_reset_locked` (`:7639-7644`) preserves upstream order — clear →
discard (counter; no Code Mode store exists) → invalidate.
`handoff_begin_or_cached` (`:7650-7665`) is a *completed-run cache*: it
sets `cached=true` before the daemon/delay step, so a second POST during
a slow step returns the snapshot immediately rather than waiting on the
same run (see Recipe). The timeout matrix is reachable only through
invented test envs — `OPENCODE_RUST_HANDOFF_PREPARE_DELAY_MS`,
`_HANDOFF_TIMEOUT_MS`, `_HANDOFF_PREPARED_SCRIPTS` (`:7766-7800`;
cap = explicit, else 1 s `HANDOFF_DEFAULT_CAP_MS :7605` iff scripts > 0,
else none) — and a cap breach resets + answers 503
`ServiceUnavailableError` `"handoff preparation timed out"` (`:7790-7799`).
Response shape is mode-dependent: upstream-exact (PTY root/handoff env
set) returns bare `{"handoff": …}` (`:7812-7817`, via
`persistent_handoff_value` `pty_ws.rs:4451-4462`) with **no diagnostic
extras**; legacy local mode adds `handoffInFlight/in_flight/savedScripts/
handoffRuns/handoffDiscards` (`:7822-7838`). No Code Mode saved-script
store or `REFUSED` start-gate exists Rust-side (grep: no matches in `src/`
for `discardSaved|suspendAll|REFUSED` text).

## Per-test verdicts: in-process-only vs HTTP-observable

Classification = assertion as written upstream. Every test has an active
Rust mirror (`tests/official_pty.rs`); mirrors observe **end-states** via
the legacy-mode extras above, never the closure-internal moments.

| # | Upstream test | TestClock / in-process only | HTTP-observable end-state → Rust mirror |
|---|---|---|---|
| 1 | `:27` marks in flight, runs hook, no daemon | `order == ["prepare","pty"]` (`:40`); `signal.active()` inside `prepare` (`:35`) | `{handoff:null}` + signal active → `handoff_marks_in_flight_and_runs_hook_when_no_daemon_answers` (`official_pty.rs:2417`); prepare is a no-op here |
| 2 | `:45` daemon failure clears, retry succeeds | `Exit.isFailure` (`:55`); fake call count `calls==2` (`:58`); non-null retry object | cleared + re-run → `handoff_clears_signal_and_allows_retry_on_daemon_failure` (`:2458`), adapted: shutdown drives the same `reset` (no first-fail daemon injection) |
| 3 | `:63` signal cleared **before** discard | `order == ["prepare","discard"]` (`:82`); `activeWhileDiscarding == [false]` (`:85`) | end-state `handoffDiscards:1`, scripts `[]` → `handoff_clears_signal_before_discarding_failed_scripts` (`:2498`); ordering is code-level (`routes_misc.rs:7639`) |
| 4 | `:90` success keeps scripts | `discarded == false` closure bool (`:93,100`) | `handoffDiscards:0` → `handoff_keeps_scripts_saved_by_successful_handoff` (`:2540`); scripts vacuous (`savedScripts:[]` always) |
| 5 | `:105` explicit 10 ms cap | `TestClock.adjust` 9 ms + `fiber.pollUnsafe()` (`:110-111`); `Cause.pretty` contains text (`:115`) | 503 + message + cleared → `handoff_caps_slow_daemon_and_clears_signal_on_timeout` (`:2576`): env delay 5000 ms / cap 100 ms, real elapsed < 3 s |
| 6 | `:120` `timeout:null` uncapped | two `TestClock` legs (5 ms capped, 20 ms sleep) (`:124-135`) | uncapped success → `handoff_leaves_slow_daemon_uncapped_without_code_mode_budget` (`:2613`, env delay 800 ms, no cap); capped leg covered by #5 mirror |
| 7 | `:138` no scripts ⇒ uncapped (even 10 min) | `prepare ⇒ false` and `prepare ⇒ void` distinction (`:143,150`); `TestClock.adjust("10 minutes")` | collapsed (Rust never has scripts) → `handoff_leaves_slow_daemon_uncapped_when_no_scripts_prepared` (`:2647`) |
| 8 | `:157` default 1 s cap when scripts prepared | `prepare ⇒ true`; `Effect.never` + `TestClock.adjust("1 second")` (`:160-165`) | 503 at ~1 s → `handoff_caps_by_default_when_code_mode_prepared_scripts` (`:2681`, `PREPARED_SCRIPTS=1` + delay 5000) |
| 9 | `:170` single-flight concurrent | `Deferred` started/release gating (`:173-189`); `calls==1` (`:192`) | shared result → `handoff_single_flights_concurrent_requests` (`:2747`), **serial** cache only (`handoffRuns` stays 1); true concurrency not driven |
| 10 | `:197` shutdown clears before cancelling | `endpoint.shutdown` object call (`:207`); `activeWhileDiscarding` (`:208`) | POST shutdown 204 + end-state → `handoff_shutdown_clears_signal_before_cancelling_saved_scripts` (`:2781`) |
| 11 | `:213` shutdown, later request re-prepares | `calls==2` (`:232`) | runs 1→2 → `handoff_shutdown_clears_signal_and_later_request_prepares_new` (`:2818`) |

Tally: **0/11 tests touch HTTP as written.** Purely internal assertions
with no wire analogue: order logs (1,3), `activeWhileDiscarding` (3,10),
discard bool (4), fiber poll / `Exit`/`Cause` shapes (2,5,8,10),
`Deferred` choreography (9), `prepare()` return-value semantics (6,7,8),
and every direct `signal.active()` read. The Rust mirrors already cover
all 11 end-states; their divergences are documented per-test in
`official_pty.rs` and are exactly the structural residue above.

## Recipe: shim forwarding exists — what remains

**Shim side: done, and irrelevant to this file.** R26 forwarding is live:
`process.ts:93-94` passes `options.pty?.root` / `options.pty?.handoff`
into `spawnDedicatedRust`, which sets `OPENCODE_RUST_PTY_ROOT` +
`…_HANDOFF_DIRECTORY/_INSTANCE_ID/_TICKET/_EXPIRES_AT` (`fetch.ts:276-282,341-349`),
and the `:77` handoff exclusion is gone. That powers
`persistent-pty.test.ts` 7/7 gated — including the real prepare→adopt
chain (HTTP POST returns ticket; successor env → `own` claim). It cannot
engage here: no `ServerProcess.start`, no routes graph, no env read.

### Rust-side remainder (small; only if chasing mirror fidelity)

1. **Timeout message parity (S).** Upstream HTTP-visible text is the
   factory's `"process daemon handoff preparation timed out"`
   (`handlers/persistent-pty-handoff.ts:60`, → 503 via
   `handlers/persistent-pty.ts:308-323`); Rust answers the shortened
   `"handoff preparation timed out"` (`routes_misc.rs:7795`) and its
   mirrors assert the short form. Aligning is a one-string change +
   mirror updates. (The daemon transport's own 5 s text,
   `daemon.ts:433`, is a different layer; Rust's 5 s connect timeout at
   `pty_ws.rs:4415` coincidentally matches it.)
2. **True in-flight single-flight (M).** `handoff_begin_or_cached` marks
   `cached` before the daemon/delay step (`routes_misc.rs:7654-7663`), so
   a concurrent POST during a slow/failing prepare returns early instead
   of sharing the run's outcome (upstream shares the fiber,
   `cachedInvalidateWithTTL` `:70`). Hold a pending result and let
   followers wait; add a genuinely concurrent two-POST mirror (current
   mirror is serial by harness design). The env-delay path is the only
   place this is observable without a real slow daemon.
3. **Failure injection for mirror #2 (S–M, invented surface).** No wire
   way to make call 1 fail and call 2 succeed; mirrors substitute
   shutdown-reset (#2) and timeout (#5). An env `…_HANDOFF_FAIL_ONCE=1`
   would close it but adds test-only surface — or cover it with an
   in-crate unit test over the reset path instead.
4. **TTL fake-clock seam (S–M, low value).** Signal+cache expire together
   at 120 s wall (`handoff_expire_locked` `routes_misc.rs:7611-7617`);
   daemon ticket likewise (`pty_ws.rs:3307-3319`). No upstream test
   asserts expiry, and `TestClock` cannot advance Rust wall time without
   an invented `…_HANDOFF_TTL_MS`/now-offset env.
5. **Code Mode scripts (XL, product — not a handoff-endpoint fix).** No
   saved-script store, no `suspendAll`/`discardSaved`, no `REFUSED`
   start-gate Rust-side; `savedScripts` is honestly always `[]`.
   Tests 3/4/7/8 end-states stay vacuous until that subsystem exists.

### Structural remainder (do not chase)

- **Runner credit:** adding the file to `upstream-a.sh` FILES would pass
  11/11 against upstream TS (gate inert, above) and falsely credit Rust.
  Keep `scripts/official-full.sh:96` NOT-RUN; `docs/UPSTREAM-TESTS.md:92`
  ("ignored-only port") is stale — the 11 mirrors are active, not ignored.
- **Forced shim intercept:** replacing the `makePersistentPtyHandoff`
  import with an HTTP-backed shim endpoint is mechanically possible but
  dishonest as Rust evidence for most assertions: `signal.active()`,
  `prepare`/`discard` closures, order logs, call counts, and `Deferred`
  single-flight would still execute shim-side, and `TestClock.adjust`
  cannot advance Rust `tokio` sleeps or wall-clock TTLs. At best it
  proves the prepare POST + shutdown POST end-states, which
  `persistent-pty.test.ts` (gated, R26) and the `official_pty.rs` mirrors
  already prove. Not recommended.
- **Daemon ops beyond `own`/`prepare_handoff`/`shutdown`** (`list`,
  `subscribe`, …) belong to successor adoption in
  `persistent-pty.test.ts` tests 6/7, already gated green; this file
  adds no requirement on them.

## Verification

- Gated + ungated baseline bun runs: 11/11, 0 fail, 43 expect()
  (`/tmp/opencode/r27-pty-handoff/{gated,baseline}.log`) — upstream TS,
  gate inert (see above).
- No cargo run (per instructions; binary `target/debug/opencode-rust`
  pre-existing, untouched). Rust mirror coverage cited, not re-run:
  `tests/official_pty.rs:2417,2458,2498,2540,2576,2613,2647,2681,2747,2781,2818`;
  daemon ticket unit leg `src/pty_ws.rs:5053-5092`.
- Docs-only: this round adds this file and modifies nothing else.
