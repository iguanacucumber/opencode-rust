# R49 — Flag-channel embedded seam in Rust

Date: 2026-12-16. Base commit `0dc1a54`.

## Change

`flag-channel.test.ts` (previously NOT-RUN) builds `createEmbeddedRoutes`
with `Global`/`AI`(TestAI)/`SessionRunnerModel`/`Image` replacements and
`Flag.Overrides=undefined`, creates a session, prompts with a `data:` PNG,
and reads the blob table + stored user message directly from the in-process
`Database.Service`: dev channel externalizes to a `media:` blob ref, latest
keeps inline data. It now runs Rust-served in upstream-c (NOT-RUN 19→18,
C runner 36→38):

- Gate (`routes.ts`): exact-shape `flagChannelReplacements` predicate
  ({Global, AI, SessionRunnerModel, Image} all present, nothing else)
  forwards to `rustShimRoutes` with a `flagChannel` hint. Session-instances
  (adds Instance) explicitly stays unforwarded.
- Shim fakes (flagChannel only): `App.Service` boot-opt echo (root +
  per-location), `Session.create` (location synthesis + id tracking),
  `Session.prompt` (normalizes `data:` URIs to
  `{data,mime,source:{type:"inline"},name}` exactly as upstream admission,
  then POSTs to Rust), `Session.wait` (polls Rust messages until an
  assistant row settles), `Database.Service` fake whose
  `select().from(table).all()` reads the `stored_state` seam by table
  identity. Spawn hardening: fresh empty global-config dir per build (no
  host config leak into flag resolution) and dedicated-spawn-required
  (no shared-server fallback with wrong channel/DB).
- Rust seam `POST /__rust_shim/stored_state {sessionIDs}` →
  `{"blobs":[{"hash"}], "messages":[{"id","data"}]}` (stored rows verbatim).
- Storage fix (`session.rs`): stored top-level `files[]` no longer keeps
  the `bytes` key (upstream FileRef shape `{uri,mime,name,source?}`);
  `bytes` remains a wire projection re-added on read with the media-uri
  capability. Content parts unchanged.

Accepted divergences (unasserted by this file): TestAI/TestLLM queue and
`SessionRunnerModel.resolve` are inert — Rust settles the turn with its
provider-error assistant (the test asserts only blob/stored-file state);
`Image` passthrough ≡ Rust decode-store-as-is (hash identical).

Test: `official_events.rs::stored_state_seam_reports_blob_and_stored_files`.

## Verification

- `scripts/upstream-c.sh flag-channel`: **2 pass / 0 fail** (6 expects).
- `cargo test --locked --tests`: **1798 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r49a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **38/38**
  (`/tmp/opencode/r49a-a.log`, `r49a-b.log`, `r49a-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69).
