# R102 — OpenCode 2.6 session asset index API

Date: 2026-12-17. Base commit `9da1d2d` (R101 + bot docs). Upstream source of
truth: `anomalyco/opencode` `v2.6.0` (`9399e28`) in `/tmp/opencode/upstream260`
(`core/src/session/asset.ts`, `util/src/media.ts`,
`schema/src/session-asset.ts`, `server/test/session-asset.test.ts`).

## Changes

- **Asset route (`src/routes_misc/session_asset.rs`, `src/routes_misc.rs`,
  `src/main.rs`)**:
  - Added `GET /api/experimental/session/{sessionID}/asset` with upstream query
    schema: repeated `type`, `order`, `counts`, `source`, `messageID`,
    `distinct`, positive `limit` (default 100), and `N.N` keyset `cursor`.
  - Returns `{data, cursor:{next?}, counts?}` in exact upstream asset shape
    (`id, sessionID, messageID, callID?, source, type, mime, name?, key,
    blobID?, path?, environmentID?, bytes?, size?, durationMs?, text?,
    time:{created, updated}`).
  - Gated by the `session_asset` feature flag with upstream 503
    `ServiceUnavailableError` (`service: "session_asset"`) text; missing
    sessions return 404 `SessionNotFoundError`, malformed query parameters 400
    `InvalidRequestError`.
  - Staged reverts hide the boundary message and everything after it from list
    results; clearing restores them without asset events, matching upstream.
- **Extraction/indexer (`src/session_asset.rs`)**:
  - Ported upstream media helpers: extension/mime/type tables, document mime
    set, path flavors, lexical resolution/relative/stitched candidates,
    `file:` URL parsing, mention scanner (fenced code, backticks/quotes/links,
    punctuation/emphasis/flag trimming, globs/URLs/hosts/non-asset text
    skipped), reply path mention resolution, generated notice parsing
    (`Saved image(s)/video(s)`), and attachment/path normalization.
  - Extracts user attachments (`file:<i>`, `attachment:<i>`), synthetic
    generated media, completed tool files (`tool:<call>:<i>`, nested Code Mode
    `execute` read/write calls), documents read/written by path
    (`read:<call>`, `written:<call>`), and completed assistant reply mentions
    (`text:<part>:<i>`), deduped per message by file key and ordered by
    message seq + part position.
  - Resolves local files (including symlinks), stored media/blob hashes, and
    lazily materializes deterministic `blob_` catalog rows for hash-keyed
    stored attachments so `blobID` resolves through the blob API.
  - Persists rows in the `session_asset` table with upstream diff semantics:
    unchanged rows preserve `time.updated`, staged unavailability preserves
    existing path rows, and deletions of gone messages are swept on commit.
- **Events and follow state (`src/session.rs`, `src/events.rs`)**:
  - Added `session.asset.added`, `session.asset.updated`, and
    `session.asset.removed` ephemeral events to the public `?types=` allowlist
    (105 literals).
  - Tracks sessions listed by clients; indexes/updates followed sessions on
    message/tool/synthetic/revert-commit events and on session moves, emitting
    visible row diffs (upstream follower semantics).
  - Updates `session_asset_followed` cleanup on delete and removes persisted
    rows during session deletion.
- **Storage compatibility (`src/storage.rs`)**:
  - Added additive `sessions.workspace_id` column, `session_asset` table and
    indexes, and upstream-shaped compatibility views/triggers for `session_v2`
    (`workspace_id`/`directory`/`revert` updates), `session_message` deletes,
    and `session_part` no-op deletes.
  - Session upsert now refreshes `sessions.directory` on moves so asset
    placement sees the new directory.
- **Tests (`tests/official_events.rs`, `src/session_asset.rs`)**:
  - Upstream-derived HTTP tests cover extraction IDs/keys/blob ids/bytes,
    filters, distinct + counts, asc/desc keyset pagination, staged revert
    clearing, flag-off 503, query validation, 404, attachment/file-URL/fenced
    code/missing-directory edges, documents/workflow sources, and live asset
    events across revert commit + move.
  - Unit tests cover media/mime helpers, mention parser upstream cases,
    generated notices, and cold-workspace restart + compat SQL update behavior.

## Verification

- Full local parallel suite after changes:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1943 passed, 0 failed, 5 ignored** across all test binaries.
- Targeted session-asset coverage: unit tests 5/5; official_events
  `session_asset*` 4/4 (index/filter/cursor/revert, events+move, flag/query,
  edges+documents+missing directory).
- Known 2.6 gaps kept out of this slice: workspace/sandbox file checking is
  treated as cold for non-local `workspace_id`; blob `size`/`durationMs` metadata
  and generated OpenAPI/SDK entries are not yet populated.
