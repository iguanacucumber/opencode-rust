# R100 — OpenCode 2.6.0 scratch, blob delete, voice discovery

Date: 2026-12-17. Base commit `62122d1` (R99 + bot docs). Upstream source of truth:
`anomalyco/opencode` `v2.6.0` (`9399e28`) in `/tmp/opencode/upstream260`.

## Changes

- **Scratch locations / `no_project` (`src/session.rs`, `src/routes_misc/integrations.rs`, `src/routes_misc.rs`, `src/types.rs`, `src/main.rs`)**:
  - Added `POST /api/experimental/location/scratch`, gated by the request
    location's `no_project` flag (403 `ForbiddenError` `No project is disabled`
    when off, 404 `LocationNotFoundError` for a missing request location).
  - Scratch creation resolves `Global.data/scratch` (`$XDG_DATA_HOME/opencode`
    or `~/.local/share/opencode`), creates a unique RFC 4122 v4 UUID folder
    with owner-only permissions, and returns `{directory}`.
  - Scratch UUID folders resolve to their own persistent project ids
    (`scratch-<uuid>`), including previously created sessions when
    `no_project` is later disabled. Scratch projects are excluded from
    `/api/project` (`visibleProject`), and moving a session recomputes its
    `projectID`, registering the destination project for `/api/project`.
  - Root session creation and project lookup now share the same resolver, so
    scratch and ordinary projects resolve consistently across `/api/location`,
    session create, and session move.
- **Blob delete reference guard (`src/storage.rs`, `src/routes_misc/media.rs`)**:
  - Added transactional `Db::delete_catalog_if_unreferenced` mirroring upstream
    `BlobStore.remove`: a session reference (catalog-id or media hash keying)
    returns `409 ConflictError` `{message: "Blob <id> is still referenced by a session", resource: <id>}`
    and leaves the row, refs, and bytes intact. Missing ids stay 404; unreferenced
    deletes preserve shared-byte semantics.
- **Voice discovery in request location (`src/routes_misc.rs`)**:
  - `GET /api/experimental/voice/models` now resolves `location[directory]` /
    `x-opencode-directory`, maps missing locations to `LocationNotFoundError`,
    merges that location's config into offered realtime models, and echoes the
    request location in the response.
  - Added configured custom realtime models (`realtime.protocol`, transports,
    endpoint/key/auth availability) like upstream `Voice.offered`: available
    custom entries precede built-ins, unavailable custom entries follow them,
    and `default` selects the first available model.

## Tests

- `tests/official_session2.rs`: added upstream `scratch.test.ts` cases —
  disabled flag 403, independent scratch locations/session project ids,
  scratch projects hidden from `/api/project?archived=true`, move to a target
  directory recomputes projectID, and target project listed by canonical path.
- `tests/official_events.rs`: added workspace-location voice discovery test
  covering a configured realtime model under `.opencode/opencode.json`.
- `src/routes_misc/tests.rs`: updated blob delete test for 2.6 409 conflict
  behavior and verified refs/row/bytes survive until release.

## Verification

- Full local parallel suite after changes:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1931 passed, 0 failed, 5 ignored** across all test binaries.
- Targeted suites: `official_session2` scratch cases 2/2, `official_events`
  voice model cases 5/5, `opencode-rust` blob delete unit case 1/1.
