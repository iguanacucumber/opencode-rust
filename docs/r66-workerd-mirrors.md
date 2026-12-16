# R66 — Workerd cluster re-assessment: substrate exists, mirrors added

Date: 2026-12-16. Base commit `2c6af94`.

Fresh leg-by-leg assessment of `workerd.test.ts` (14 legs) and
`workerd-machine-link.test.ts` (17 legs). The r47 premise ("no DO
storage, no WebSocketPair") is **stale**: `src/workerd.rs` now has a
bounded pair emulation (binaryType, accept/hibernation, attachment,
Noise link over pair), DO KV storage with alarms/DO-SQL, a
replacement-graph registry, and the binary boots a workerd profile
(`OPENCODE_RUST_PROFILE=workerd`: DO identity, DO-SQL DB, idle-alarm
loop, FS/PTY/shell/vcs/worktree/npm gates → 503). The pair
serve/hibernation path is **not wired into the binary's HTTP
machine-link route** (real WS `tunnel_ws` serves it), and cold-boot
resume is crypto-structural (snow transport keys are not
exportable into attachments; parked-object resume is simulation).

File-level NOT-RUN stands for both files. Structural legs:
JS-object fault injection (throwing send/serialize), scope/Pair-class
forms, embedder callbacks, Effect `Clock.sleep` counting
(zero-idle-timers), TestClock service-graph legs. This slice adds
the cheap honest mirrors (labels mandatory):

**CR-labelled** (`src/workerd.rs` tests — Rust pair emulation, not
binary-served): ML2 garbage codes, ML5 8MiB overflow count, ML12/13
wake reconciliation (pre-existing); new ML14 peer-close answer
table (12 codes) with the **CLOSING guard fix** in
`answer_peer_close` (previously answered OPEN sockets too; no
production callers), ML4 pair protocol-2 hello hint, and W7
workspace idle touch→alarm→suspend→cleared via explicit `now_ms`.

**BB-labelled** (`tests/official_experimental.rs`): the old
`workerd_profile_ignored` anchor (which spawned the *default*
profile and asserted only 401/200) now spawns the real workerd
profile and asserts version echo, `persistentPty:false`, and the
bare-FS typed 503 (`workerd_profile_boot_wire_leg`). ML1/ML4/ML8-404
wire halves were already covered by default-profile BB legs
(r62 mirrors + interop).

Deferred engineering mirrors (recorded, not done): ML10 busy
keeper, ML11 claims/routing, ML17 attachment dedup, ML1 pair
file-plane dispatch, W8 attached-workspace FS routing, W9
degrade-shape alignment. Cold-boot resume: no-go without a
key-export design. (r67 update: ML17 attachment dedup done via
`AttachmentKeeper` — `docs/r67-workerd-keeper.md`. r68 update:
W9 degrade shapes aligned under the profile —
`docs/r68-workerd-degrade.md`. r69 update: ML10 busy keeper
done — `docs/r69-workerd-busy.md`. r70 update: ML11 claims/routing
done — `docs/r70-workerd-claims.md`. r71 update: ML1 pair file-plane
dispatch done — `docs/r71-workerd-fileplane.md`. r72 update:
W8 attached-workspace FS routing done —
`docs/r72-workerd-attached-fs.md`. All r66-deferred mirrors
are now closed. r74 update: ML3 scope-close mid-handshake
1008+release done — `docs/r74-workerd-scope-close.md`. r75
update: ML16 fallible-accept permit release done —
`docs/r75-workerd-accept-permit.md`. r76 update: ML8 maker
gate (404 off / 503 scope-closed) done —
`docs/r76-workerd-maker-gate.md`. r77 update: ML7 `isUpgrade`
pair predicate done — `docs/r77-workerd-is-upgrade.md`. r78
update: ML6/ML15 throwing-socket fault mirrors landed —
`docs/r78-workerd-socket-faults.md`; only ML9 cold-boot resume
remains structural. r79 update: workerd profile startup parity
(bundled models snapshot ignores host cache/config discovery, no
automation idle timer, PTY create message, plugin-update npm
shapes) — `docs/r79-workerd-startup-parity.md`. r84 update: W7
workspace-create idle alarm wired — `docs/r84-workerd-workspace-idle-wire.md`.
r87 update: ML9 cold-boot resume closed with exportable transport keys
and key-carry attachment restore — `docs/r87-workerd-cold-boot-resume.md`.)

Ledger rows in `scripts/official-full.sh` updated from "no
substrate" to the substrate-exists/unwired reason. Official attrs
unchanged (408 total / 405 active / 3 pending); cargo +3 CR tests.

## Verification

- Targeted: 3 new CR tests + `workerd_profile_boot_wire_leg` pass.
- `cargo test --locked --tests`: **1826 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r66a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r66a-a.log`, `r66a-b.log`, `r66a-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69).
