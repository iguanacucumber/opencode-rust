# R99 — OpenCode 2.6.0 server contract slice

Date: 2026-12-17. Base commit `27363eb` (R98 + bot docs). Upstream source of
truth: `anomalyco/opencode` `v2.6.0` (`9399e28`), diffed against `v2.5.1`
(`d98c6c1`) in `/tmp/opencode/upstream251` and `/tmp/opencode/upstream260`.

## Changes

- **Pairing/auth 2.6 (`src/main.rs`, `src/pairing.rs`, `src/routes_misc/*`)**:
  - Browser navigations (`Accept` containing `text/html`) to
    `GET /auth/connect/{code}` now return `302` with
    `Location: /#pair=<encodeURIComponent(code)>`, `Cache-Control: no-store`,
    and no `Set-Cookie`; the code is not consumed.
  - Non-browser/API redemption consumes the code and returns the bare
    `{"token": ...}` signed `ServerAuth.issueSession` token. Unknown,
    expired, reused, or no-password servers return JSON `401 UnauthorizedError`
    `{message: "Pairing link expired or already used"}`.
  - Legacy `opencode_session_<port>` cookies are no longer issued or accepted
    anywhere: request auth/raw-target guards, remote-access paired-session
    policy checks, machine-management auth gate, client MCP attach, and the
    pairing helpers/tests were updated. Session tokens remain accepted as the
    Basic password (`opencode:<token>`).
  - `PairingStore` now only stores/consumes codes (`consume`/`consume_at`);
    the old random pairing-token store and cookie serialization helpers are
    removed. Remote-access paired detection now mirrors upstream
    `pairedRequest` (fixed `opencode` username + `verifySession` credential).
- **Feature flags 2.6 (`src/config.rs`, `src/mcp_runtime.rs`)**:
  - Registry keys/order match upstream `ConfigFlag.registry`: added
    `session_asset`, `codemode_wait`, `subagent_join`, `codemode_shell_timeout`,
    `idle_compaction`, `portkey`, `bifrost`, `identity_status`, `no_project`,
    `sidebar_multi_select`; removed `mcp_skills`, `litellm`, `identities`.
  - UI allowlist is now
    `["full_codemode","mcp_apps","env_secrets","sidebar_multi_select","no_project"]`
    (typed response preserves order). Opt-in-only includes `codemode_wait` and
    `idle_compaction`. Config normalization accepts the new keys plus
    deprecated `session_tools`.
  - MCP prompt skills are always enabled (upstream removed the `mcp_skills`
    flag gate); local/remote MCP fixtures no longer rely on that flag.
- **Automation update 2.6 (`src/routes_misc/automation.rs`, `src/routes_misc.rs`)**:
  - Added `PATCH /api/experimental/automation/{automationID}`.
  - Supports partial `name`, `trigger`, `action`, `expires` (string/false),
    `timeout` (string/false for code/shell), and `state` updates. Preserves
    id/session/runCount/created time, validates trigger values and expiry
    ordering, requires owner tool invocation to add/change event watches or
    their actions, authorizes changed actions using create rules, re-schedules
    changed triggers (reactivating a done timer, preserving paused status,
    resetting failure counters), removes false/null fields, persists the
    result, and reconciles event watches.
- **Integration OAuth attempt survival (`src/routes_misc/integrations.rs`)**:
  - OAuth status/complete/cancel and command status/cancel no longer require
    the integration registration to still exist (upstream
    `integration-oauth.test.ts`); command connect/begin still require the
    integration.
- **Persistent PTY keepalive (`src/pty_ws.rs`)**:
  - Persistent PTY WebSocket attach streams send the upstream 20-second JSON
    text frame `{"type":"keepalive"}` when no other frame was written for the
    interval, in both in-process hub-attached and daemon-bridge paths. Writes
    reset the interval; writes/close outcomes keep upstream ordering.
- **Tests**:
  - Updated upstream-derived tests for 2.6 behavior: `official_config`
    flag payload keys/values, `official_security` pairing/OAuth/remote-access
    legacy-cookie cases, `official_mcp` pairing fragment redirect/JSON redeem
    flow and no-password connect, `official_experimental` cookie rejection and
    automation update assertions, and local/remote MCP flag fixtures.
  - Added PTY keepalive frame/interval unit test, integration OAuth
    attempt-not-found test, and automation PATCH integration coverage.

## Verification

- Full local parallel suite after changes:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1928 passed, 0 failed, 5 ignored** across all test binaries.
- Unit suite: `cargo test --bin opencode-rust` -> **1430 passed, 2 ignored**.
- Targeted suites during the round: `official_config` 18, `official_experimental`
  65 (1 ignored), `official_security`, `official_mcp` all green.

## Remaining 2.6.0 parity gaps (not in this slice)

- `POST /api/experimental/location/scratch` and projectless scratch sessions
  (`no_project`), scratch project IDs/moves/listing.
- `GET /api/experimental/session/{sessionID}/asset` server-side asset index,
  schema/events, staging/blob keys, and query pagination/filtering.
- `POST /api/experimental/generate/speech` and
  `POST /api/experimental/generate/transcription` plus Generate service/schema
  additions (`warnings`, `TranscriptionRequest/Result`, `SpeechRequest`).
- Automation `timeout` execution/cancellation semantics (field validation and
  storage landed; legacy fixed action caps still run), create-time `state`/
  `timeout` fields, and broader lifecycle edit semantics; upstream
  `openapi.json`/SDK spec not yet regenerated for 2.6 routes.
- Media/blob v2 store transition, session attachment error mapping, voice
  realtime config discovery, server-info interface fallback, and remaining
  2.6 core/provider/Code Mode changes.
