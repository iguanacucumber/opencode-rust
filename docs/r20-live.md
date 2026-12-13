# R20 live provider smoke — 2026-12-13 11:05 +0400

## Result

**PASS(opencode-go/deepseek-v4.1-flash), rc=0**

`scripts/live-smoke.sh` (secrets sourced in-shell only, values never
printed) exited 0 on the 2nd of 11 catalog candidates:

1. `opencode-go/glm-5.2` — blocked: HTTP 400, "Model glm-5.2 isn't
   included in OpenCode Go…"
2. `opencode-go/deepseek-v4.1-flash` — **PASS**: fresh session,
   persisted assistant reply containing `smoke-ok` (port 15281,
   temp DB)

Remaining candidates (attempted list, not reached after PASS):
`opencode-go/minimax-m2.7`, `kimi-k3`, `qwen3.7-plus`,
`deepseek-v4-pro`, `claude-haiku-5-5`, `openrouter/meta/muse-ember-1.1:free`,
`openrouter/google/gemma-4-26b-a4b-it:free`,
`openrouter/google/gemma-4-31b-it:free`, `openrouter/openrouter/free`.

Not ACCOUNT-BLOCKED (rc=3): a candidate passed. Not missing-key
(rc=2): `secrets.env` present and both required keys passed the
script's key gate.

## Run

```
bash -c 'set -a; . ./secrets.env; set +a; scripts/live-smoke.sh'
# LIVE_SMOKE_RC=0
```

## Binary / build caveat

- HEAD: `fcaf08a9309adc60f22c67f7faa8f77855f6bfb0`
- `target/debug/opencode-rust` mtime 2026-12-13 10:53 +0400 —
  predates the 11:00 HEAD commit timestamp, but binary strings
  contain HEAD-only content (`src/pairing.rs`,
  `/api/pair/auth/connect/{code}`), i.e. built from the pre-commit
  working tree that became HEAD.
- A flock rebuild was attempted
  (`flock -w 1800 /tmp/opencode/cargo-bench.lock env
  CARGO_BUILD_JOBS=2 nice -n 10 cargo build`) but failed on an
  uncommitted parallel-agent edit in `src/catalog.rs`
  (`effort_variant`: `(*canonical).clone()` — `Arc<Value>` vs
  `Value`, E0308). HEAD's own `catalog.rs` uses direct `json!(…)`
  in `effort_variants` and is not the broken code. The smoke above
  therefore ran the existing HEAD-content binary, not a fresh
  build of the dirty tree. Re-run after the parallel edits land
  and compile.

## Video / voice blockers — unchanged (not probed live)

No live video/voice endpoints were called in this round; only the
chat candidates above. Blockers per current HEAD test annotations:

- Video (`video_generate_lifecycle_and_blob_range`): ignored,
  "needs-live-provider: video job lifecycle absent (create never
  completes/attaches blob; no fake test provider)".
- Voice (`voice_session_transports_and_errors`): ignored,
  "needs-live-provider: gpt-live-1 403 workspace entitlement, org
  header no-op and id absent from live catalog (docs/r17-voice.md);
  grok WS + fake unavailable 503 absent".

Both unchanged from r17 (`docs/r17-remaining.md` §3.6).
