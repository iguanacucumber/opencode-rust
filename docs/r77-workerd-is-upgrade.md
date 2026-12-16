# R77 — ML7 isUpgrade pair predicate

Date: 2026-12-16. Base commit `a3b2228`.

Upstream ML7 (`workerd-machine-link.test.ts:298`):
`WorkerdMachineLink.isUpgrade` matches only a same-site GET
WebSocket upgrade to exactly the machine-link path
(`workerd-machine-link.ts:390`): method GET, `Upgrade` header
value `websocket` case-insensitive (`Connection` is hop-by-hop
and not checked on workerd), `URL.parse(...).pathname` equal to
`MACHINE_LINK_PATH`, and `!RequestSite.rejected(...)` —
cross-site upgrades from origins `options.cors` does not allow
return false so the router answers them 403.

Rust mirror in `src/workerd.rs`:

- `PAIR_MACHINE_LINK_PATH` — `/api/experimental/machine/link`.
- `pair_is_upgrade(method, url, headers, extra_origins)` —
  plain-data predicate implementing the four conditions; site
  rejection delegates to the binary route's existing
  `is_cross_site_api_request` (one shared `RequestSite` impl,
  host derived from the URL authority as `fromWeb` does).
- `PairLinkMaker::handle` — upstream handler shape: `None`
  (router answers) unless `pair_is_upgrade`, else the r76
  maker gate + prepare.

Mirrors
`pair_is_upgrade_matches_only_same_site_get_link_upgrades`
(the four upstream assertions verbatim, plus direct source
consequences: header-value case, query strings stripped, POST
refused, same-host origin passes, navigate mode refused) and
`pair_maker_handle_leaves_non_upgrades_to_the_router`
(`None` leaves the endpoint untouched and claim-free; a real
upgrade prepares). CR-labelled (pair-level predicate).

Remaining workerd-machine-link legs without mirrors: ML9
cold-boot resume (crypto-structural; ML6/ML15 throwing-socket
faults closed in r78, `docs/r78-workerd-socket-faults.md`).
ML3 (r74), ML16 (r75), ML8 (r76), ML7 (this slice) are closed;
all other ML legs are mirrored CR or BB.

## Verification

- Targeted: **12/12** pair tests pass (incl. 2 new ML7 mirrors,
  r74 ML3, r75 ML16, r76 ML8).
- `cargo test --locked --tests`: **1837 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r77a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **82/82**
  (`/tmp/opencode/r77a-a.log`, `r77a-b.log`, `r77a-c.log`).
