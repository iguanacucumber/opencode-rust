# R104 — OpenCode 2.6 automation handoff/lifecycle and server-info URLs

Date: 2026-12-17. Base commit `7e89652` (R103 + bot docs). Upstream source of
truth: `anomalyco/opencode` `v2.6.0` (`9399e28`) in `/tmp/opencode/upstream260`
(`core/src/automation.ts`, `core/src/automation/{event,lifecycle}.ts`,
`server/src/{server-info,process}.ts`, `server/test/server-info.test.ts`).

## Changes

- **Event prompt format (`src/routes_misc/automation.rs`)**:
  - `AutomationEvent.prompt` now emits the v2.6 fenced JSON block
    (` ```json ... ``` `) instead of an indented single line.
  - Escapes backticks (`\u0060`), U+0085, U+2028 and U+2029 inside the JSON
    without changing the decoded event, while preserving `{id, timestamp,
    data}` ordering.
  - Added upstream `AutomationEvent.description` preview semantics:
    `Automation "<name>"`, event source `· server/event`, and the first
    nonempty top-level `description` / `summary` / `title` string in event
    data, with whitespace/control/format sanitization and per-field limits.
- **Automation synthetic handoffs (`src/routes_misc/automation.rs`)**:
  - Prompt actions (scheduled, manual, event, and subagent children) and code
    `send` handoffs now admit a durable synthetic message (`type: synthetic`,
    stable `msg_<automation>_<run>[_send]` id, description, metadata) plus a
    synthetic inbox item before waking the target session over its transcript.
  - Handoff metadata matches v2.6: `source: "automation"` and
    `automation: {id, name, run, dueAt, late, trigger}` with `manual` /
    `schedule` / event server+event trigger details.
  - Subagent prompt targets use the deterministic child id
    `ses_<automation>_<run>` (same as code send handoffs), and handoff
    admission failure prevents run count/state/done commits.
- **Automation lifecycle updates (`src/routes_misc/automation.rs`)**:
  - Run settlement now evaluates expiry against the *current* stored expiry,
    so extending or shortening an expiry while a run is in flight takes effect
    on that run's next-slot decision.
  - Clearing/setting `expires` on a finished repeating timer restarts it at its
    next slot, with expiry-before-first-slot validation applied to the
    restarted slot; finished event watches reset to an active watch from now.
  - Tool updates carry the invoking call identity: ownership checks reject
    another session trying to approve code/shell/subagent actions; kept
    code/shell actions and changed non-prompt actions verify the session's
    current agent (`Use the session's current agent for the automation`).
    Event watches can have their action updated through the owning tool call.
- **Server info connection URLs (`src/server_info.rs`, `src/main.rs`,
  `Cargo.toml`)**:
  - Ported upstream `ServerInfo.connectionURLs`: wildcard binds
    (`0.0.0.0` / `::`) report loopback first, then best-effort non-internal
    interface addresses of the bound family, deduplicated; interface
    enumeration failure (e.g. getifaddrs error) falls back to loopback only.
  - Added `listen_host` to `AppState`; `GET /api/info` now derives `urls` from
    the configured listen host instead of hardcoding IPv4 loopback.
  - Uses `nix`'s safe `getifaddrs` wrapper (`net` feature; nix was already in
    the dependency graph via `portable-pty`).

## Tests

- `src/server_info.rs`: ported upstream `server-info.test.ts` cases (loopback +
  non-internal interface ordering, getifaddrs failure fallback IPv4/IPv6,
  explicit hostname unchanged, IPv6 wildcard interface list).
- `src/routes_misc/automation.rs`: fenced prompt/escaping unit test, event
  description/metadata unit tests, current-expiry settlement unit test, and
  clearing-expiry restarting a done repeating timer.
- `tests/automation_events.rs`: event prompt integration now also asserts the
  stored synthetic message id, description, and automation metadata.

## Verification

- Full local parallel suite after changes:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1952 passed, 0 failed, 5 ignored** across all test binaries.
- Targeted checks: `server_info::tests` 3/3, automation prompt/description/
  metadata unit tests 4/4, `automation_events` 6/6,
  `official_experimental automation_` 4/4, `automation_scheduler` 3/3,
  current-expiry and done-reactivation unit tests 2/2.

## Remaining automation gaps

- Tool-driven event trigger creation/update/reconcile (timer<->event) and
  event-watch authorization; pause notices/backoff and unconsumed-prompt
  coalescing are still follow-up work.
