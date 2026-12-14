# R45 live-provider smoke re-verification

Date: 2026-12-14. Repo HEAD: `b46e9be`.
Binary: `target/release/opencode-rust` (via `OPENCODE_RUST_BIN` override;
script default is `target/debug/opencode-rust`).

## Result

**Exit code: 0 (PASS)** — `opencode-go/deepseek-v4.1-flash` persisted
`smoke-ok`. Wall clock 3s total (2026-12-14T20:40:42+04:00 →
20:40:45+04:00), including server start and both attempts.

| Leg | Model | Outcome |
| --- | --- | --- |
| OpenCode Go | `glm-5.2` | FAIL — access-denied (entitlement) |
| OpenCode Go | `deepseek-v4.1-flash` | **PASS — `smoke-ok` persisted** |
| OpenRouter | `meta/muse-ember-1.1:free`, gemma free, `openrouter/free` | NOT ATTEMPTED (listed, script exits 0 on first PASS) |

Failure class for `glm-5.2`: auth/entitlement (HTTP 400, "isn't included
in OpenCode Go", see quoted line below). Not quota, network, or code.

## Exit-code contract (verified in script header, lines 51–52)

0 = PASS, 1 = smoke failure, 2 = setup error or key absent,
3 = account-blocked (all attempted candidates access-denied).

## Method (no secret values printed anywhere)

- Script sources nothing and reads no key file (header lines 36–39), so
  `secrets.env` was sourced in the caller shell only. Variable names
  confirmed SET (values never read into reports/logs):
  `OPENCODE_GO_API_KEY`, `OPENROUTER_API_KEY`. Both were unset in the
  agent env before sourcing; present after.
- Build freshness: `flock /tmp/opencode/cargo-bench.lock bash -c
  'CARGO_BUILD_JOBS=2 nice -n 5 cargo build --release'` → `Finished
  release profile in 0.15s` (no-op; release binary already current at
  HEAD `b46e9be`, no source file newer than the binary).
- Local sanity: release server on port 15281 with temp DB answered
  `/api/info` (version `0.1.0`) before the smoke run.
- Smoke run: `nice -n 10 scripts/live-smoke.sh` with
  `OPENCODE_RUST_BIN=$PWD/target/release/opencode-rust` (script port
  15281, temp DB, fresh session + prompt per candidate).

## Stages reached (non-secret output lines, quoted)

```text
live-smoke: server ready at http://127.0.0.1:15281 (pid 67948)
live-smoke: candidates (fresh session + prompt each, in order):
live-smoke:   opencode-go/glm-5.2
live-smoke:   opencode-go/deepseek-v4.1-flash
live-smoke:   opencode-go/minimax-m2.7
live-smoke:   opencode-go/kimi-k3
live-smoke:   opencode-go/qwen3.7-plus
live-smoke:   opencode-go/deepseek-v4-pro
live-smoke:   opencode-go/claude-haiku-5-5
live-smoke:   openrouter/meta/muse-ember-1.1:free
live-smoke:   openrouter/google/gemma-4-26b-a4b-it:free
live-smoke:   openrouter/google/gemma-4-31b-it:free
live-smoke:   openrouter/openrouter/free
live-smoke: trying opencode-go/glm-5.2 (attempt 1; fresh session + prompt)...
live-smoke: opencode-go/glm-5.2 access-denied (… status 400 Bad Request: … "Model glm-5.2 isn't included in OpenCode Go. …"); trying next candidate
live-smoke: trying opencode-go/deepseek-v4.1-flash (attempt 2; fresh session + prompt)...
live-smoke: PASS(opencode-go/deepseek-v4.1-flash) session=ses_Zh3Cx8N5rIiuTswKoh3Cx8 reply=smoke-ok persisted (port 15281)
```

Persistence evidence: script polls `GET /api/session/<id>/message`
until an assistant reply containing `smoke-ok` is persisted (temp DB,
removed by the script's EXIT trap). PASS line above is that persisted
state, in a fresh session created for attempt 2.

## Notes / cleanup

- OpenRouter leg untested by design of this run: script stops at first
  persisted `smoke-ok` (attempt 2, Go leg). Exit 0 therefore evidences
  the Go provider path only, not OpenRouter.
- Post-run: port 15281 free (connection refused), no stray
  `opencode-rust` / `__pty-daemon` processes for this user.
- Secret-pattern scan of the captured smoke log: 0 matches
  (`sk-…` / `Bearer …` / `api-key:` patterns). No secret values were
  read, printed, or copied during this verification.
