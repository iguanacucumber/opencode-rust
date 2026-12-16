# R71 — ML1 pair file-plane dispatch

Date: 2026-12-16. Base commit `96a6534`.

The CR pair loop captured open-phase `fs` application messages
into `outcome.last_app` without dispatching them (echo stand-in
only). ML1 (`workerd-machine-link.test.ts:133`) carries a 200KB
file both ways through `Machines.files`; the binary WS path
already serves that plane via the machine driver (BB legs in
`official_experimental.rs`), but the pair emulation had no
file plane at all.

Implementation (`src/workerd.rs`): `pair_fs_dispatch` executes
`{type:"fs", req, call, ...}` requests against a loop-owned
in-memory store and answers in the exact `machine_wire` shapes
the driver parses: `ReadResult{info,bytes}`, `FileInfo`,
`DirEntry` lists, unit-null write-class results, tagged
`FsError` replies (`not_found`/`failed`/`wrong_kind`). Ops:
write, append, read (with range), stat, list (immediate
children), remove, mkdir, move. The loop encrypts replies via
`responder.push_app`. `mtimeMs` is 0 (CR store tracks no
mtimes — documented simplification).

Mirror `serve_machine_link_pair_fs_write_read_round_trip`:
200_000 patterned bytes written as multi-piece Frames, read
back byte-identical with correct `info.size`; stat agrees;
list shows the entry; missing-path read answers
`{kind:"not_found"}`. CR-labelled (pair emulation dispatch,
not the binary driver plane) per r66.

Remaining r66-deferred mirror: W8 attached-workspace FS
routing under the profile (L). Cold-boot resume remains
crypto-structural.

## Verification

- Targeted: 7 pair tests pass (fs round-trip new + prior legs).
- `cargo test --locked --tests`: **1831 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r71a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r71a-a.log`, `r71a-b.log`, `r71a-c.log`).
