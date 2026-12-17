# R108 — OpenCode 2.6 upstream `job`/`kv` video recovery compatibility

Date: 2026-12-17. Base commit `2e7176b` (R107). Upstream source of truth:
`anomalyco/opencode` `v2.6.0` (`9399e28`) in `/tmp/opencode/upstream260`
(`packages/core/src/job.ts`, `job/sql.ts`, `job/recovery.ts`,
`kv.ts`, `kv/sql.ts`, `video-generation.ts`, `blob-store.ts`,
`blob-store/sql.ts`, `session/execution/restart.ts`,
`packages/server/test/video-restart.test.ts`).

Closes the R106 residual for offline TypeScript-seeded recovery records:
the Rust server now reads and writes the upstream `kv`, `job` and
`blob_v2` tables and `<Global.data>/blobs/<hash>` files.

## Changes

- **Upstream-compatible tables (`src/storage.rs`)**:
  - `ensure_schema` creates `kv`, `job` (with `job_session_idx`,
    `job_child_session_idx`, `job_id_idx`) and `blob_v2` (with hash/session
    indexes) matching the v2.6 migrations, on fresh and pre-existing DBs.
  - New helpers: `put_kv`/`get_kv`/`delete_kv`/`list_kv_prefix` (invalid
    JSON skipped/absent like upstream), `put_job_row`/`delete_job_row`/
    `list_job_rows`, and `put_blob_v2`/`get_blob_v2`/`patch_blob_v2`/
    `delete_blob_v2_if_unreferenced`.
- **Boot recovery (`src/routes_misc/media.rs`)**:
  - `resume_video_jobs` first restores Rust `video_jobs` rows (as before),
    then sweeps upstream `job` rows with `recovery.kind == "video"`:
    - terminal `completed`/`error`/`cancelled` rows deliver the restart
      notice with the row's notification id and stored `output`/`error`
      verbatim (fallback bodies match `restart.ts`), without re-copying
      files, then acknowledge the row.
    - running rows with a missing session emit the upstream
      `couldn't be saved after the server restarted: its session no longer
      exists.` cancelled notice; missing kv records emit
      `Video request failed for <path>: Video not found: <id>`.
    - running rows whose `video:<id>` kv record is `completed` resolve blob
      content from either Rust's catalog or upstream `blob_v2` + hash file,
      write each output path (`videoPath` -1/-2 naming), deliver the exact
      `<background-result kind="video" ...>` notice, and delete the row.
    - running kv records are mapped to the Rust runner and OpenRouter
      polling is resumed from `remote` (`<base>/videos/<remote>`) without
      resubmitting; terminal results sync kv back to `completed`/`error`,
      write `blob_v2` + hash file, and delete the acknowledged job row.
  - `resume_upstream_video_kv` also resumes kv-only running records (no job
    row, as created by upstream route `VideoGeneration.start`), honoring the
    upstream 2h deadline + 24h retention expiry and removing expired rows.
  - `GET /api/experimental/generate/video/:id` falls back to the upstream
    `video:<id>` kv record (running/completed/error, expired -> 404);
    error wire status is now upstream's `"error"` shape.
- **Bidirectional persistence (`src/routes_misc/media.rs`)**:
  - Rust route video jobs write `video:<id>` running/completed/error kv
    records (`remote`, `model`, `location`, `created`, `sessionID`, `name`,
    `finished`, `blobs`, `reason`, `error`) and mirror completed blobs into
    `blob_v2` plus `<Global.data>/blobs/<sha256>`.
  - `blob_get`, `blob_patch`, `blob_delete` and `blob_content` fall back to
    the upstream `blob_v2` store + hash files (preserving object `size` and
    `durationMs` in wire `Blob.Info`, unpublishing shared hash files only
    when no row remains, and keeping the `blob_refs` in-use check).
- **Test isolation**: `scripts/test-parallel.sh` now gives every test binary
  a private `XDG_DATA_HOME` as well as `XDG_CACHE_HOME`; spawned server
  harnesses in `official_events`, `job_api` and the new recovery tests point
  `XDG_DATA_HOME` under their temp directories so host global data is never
  touched.

## Tests

New `tests/upstream_video_recovery.rs` (3 tests):
- `ts_seeded_video_records_recover_output_notice_blob_and_rows`: seeds a
  running job row + completed kv + `blob_v2` row/file, a terminal completed
  row and a terminal error row; verifies saved output bytes, exact synthetic
  notices/metadata/message IDs, no re-copy for terminal rows, video GET
  blob wire (`size`, `durationMs`, `name`, `type`), blob GET/content
  fallback, deletion of acknowledged job rows, kv retention, and no
  duplicate notices after another restart.
- `ts_seeded_running_kv_resumes_polling_updates_kv_and_delivers_notice`:
  seeds running kv (`remote`, model, location, sessionID/name) + job row;
  verifies restart polls `GET /videos/<remote>` then downloads without any
  resubmit, writes the output, delivers the exact notice, updates kv to
  completed with the blob id, mirrors `blob_v2`/hash file, and deletes the
  row.
- `rust_video_route_persists_upstream_kv_and_blob_v2`: route job writes
  running/completed upstream kv records, `blob_v2` row + hash file, no `job`
  row, and the three provider calls stay submit -> poll -> download.

Existing video suites updated for upstream wire status `"error"`:
`official_events::video_*`, `job_api`, `routes_misc::tests::video_*`.

## Verification

- Full local parallel suite:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1962 passed, 0 failed, 5 ignored** across all test binaries.

## Remaining v2.6 / upstream gaps

- Non-OpenRouter video providers cannot be resumed by the Rust server from
  kv records (only OpenRouter `GET /videos/<remote>` is wired).
- Upstream `job` rows are acknowledged/deleted on recovery, but Rust route
  jobs still do not create upstream `job` rows (no native `generate_video`
  tool exists yet); shell/subagent/codemode job recovery rows remain
  unported. The 7 upstream file-level NOT-RUN waivers and 3 ignored ported
  tests are unchanged structural entries.
