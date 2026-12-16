# R65 — Space-store restart/multi-space wire legs

Date: 2026-12-16. Base commit `df34adf`.

Two pure-semantics legs from `space-store.test.ts` that had no wire
coverage (the r55 waiver stands for the file — Deferred gates,
statement counts and raw-SQL legs remain structural):

- `space_restart_resumes_revisions_and_sync_leg` (:357): seed →
  snapshot cursor → one more write → `Server.restart()` (same
  DB/dir) → delta from the pre-restart cursor yields exactly the
  intervening write at the same epoch; new writes continue
  revision numbering (no reset); full sync after restart yields
  the whole surviving state.
- `space_sync_several_spaces_one_request_leg` (:662): one sync
  request carrying two spaces returns pages in request order —
  snapshot for the cursor-less space, delta for the
  cursor-carrying one (exactly one of each kind); reversing the
  request reverses page order.

Official attrs: 406 → 408 total, 403 → 405 active, pending still 3.
Next slice (r66, assessed same session): workerd-cluster mirrors —
file waivers stand (JS-object/TestClock-graph SUT form; Rust pair
substrate exists but is not wired into the binary link path), with
cheaper named CR/BB-PROF mirrors to follow.

## Verification

- Targeted: both new legs + paged/purge legs pass.
- `cargo test --locked --tests`: **1823 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r65a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r65a-a.log`, `r65a-b.log`, `r65a-c.log`).
