# R70 — ML11 per-state socket claims in the pair loop

Date: 2026-12-16. Base commit `f90d20c`.

Upstream `make` keeps a per-`State` claim set
(`WeakMap<State, WeakSet<socket>>`, `workerd-machine-link.ts`):
a second `make` over the same state (a DO that boots twice)
leaves sockets a live link holds alone, since two owners would
encrypt under one cipher state. Twin message/error delivery for
the first's socket is a no-op; the first link keeps carrying
frames (`workerd-machine-link.test.ts:601`, ML11).

Rust CR implementation (`src/workerd.rs`):

- `PairClaims`: endpoint-identity → owner socket_id registry
  with `claim` (false when another owner holds it), `owner_of`,
  `release`, `routes(socket, owner)`.
- `prepare_machine_link_pair_claimed(config, endpoint, claims)`
  claims at prepare time (the Rust accept point);
  `prepare_machine_link_pair` delegates with a fresh set.
- `run_pair_link_loop` refuses to serve a socket it does not own
  (twin inert: returns `Finished` untouched — never served,
  never closed). Claims carry across park/resume via the parked
  struct; release happens only on `Finished` **and** only by the
  owning server (an inert twin's finish must not release the
  first's claim — caught by the mirror leg).

Mirror `serve_machine_link_pair_twin_claims_leave_first_link_alone`:
first link admitted and echoing; twin over the same claims owns
a different socket and `routes(first_socket, twin) == false`;
twin prepare over the *same* socket is inert (`run()` Finished,
socket still OPEN, claim unchanged); first still echoes; claim
releases when the first link ends. CR-labelled (pair emulation,
not binary-served) per r66.

Remaining r66-deferred mirrors: ML1 pair file-plane dispatch,
W8 attached-workspace FS routing.

## Verification

- Targeted: ML11 new + all pair/park/resume tests pass.
- `cargo test --locked --tests`: **1830 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r70a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r70a-a.log`, `r70a-b.log`, `r70a-c.log`).
