# R83 — shared urandom handle and idempotent catalog interning

Date: 2026-12-16. Base commit `710e87f`.

Low-risk hot-path reductions from the perf audit:

- **One `/dev/urandom` handle per process**
  (`src/types.rs::read_urandom`): `gen_id`, `error_ref`,
  `events::stream_id`, `events::event_id_random_suffix`, and
  `pairing::fill_random` previously opened/read/closed
  `/dev/urandom` on every call (every SSE event id, stream id,
  session/message/credential id, error ref, pairing code). They now
  share a lazily-opened `OnceLock<Mutex<Option<File>>>` and read from
  it under a short lock, keeping the same random bytes, formats and
  splitmix fallback when the device is unavailable.
- **Pointer fast path in `catalog::intern_models`**
  (`src/catalog.rs`): each field's canonical string map now has a
  sibling `Arc` pointer map. Values already shared by an earlier
  intern pass (parse/load/config interning followed by
  `replace_models` interning again) return the canonical `Arc`
  without re-running `serde_json::to_string`; distinct pointers with
  equal content still canonicalize through the string map, so wire
  output and sharing semantics are unchanged.

## Verification

- Targeted: `catalog::tests::intern_models_shares_identical_fields_and_preserves_wire`
  passes; bin test build compiles cleanly with the shared urandom
  change.
- `cargo test --locked --tests`: **1855 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r83a-cargo-tests.log`).
