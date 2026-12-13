# R23 live provider smoke (post-aeb1b5d) — 2026-12-13 12:20 +0400

## Result

**PASS(opencode-go/deepseek-v4.1-flash), rc=0**

`scripts/live-smoke.sh` (keys inherited from the environment;
`secrets.env` sourced in-shell only, values never printed) exited 0
on the 2nd of 11 catalog candidates:

1. `opencode-go/glm-5.2` — blocked (access-denied class): provider
   stream failed, HTTP 400 "Model glm-5.2 isn't included in
   OpenCode Go…" — script classified it blocked and tried the next
   candidate.
2. `opencode-go/deepseek-v4.1-flash` — **PASS**: fresh session,
   persisted assistant reply containing `smoke-ok` (port 15281,
   temp DB).

Remaining candidates (catalog attempt list, not reached after PASS):
`opencode-go/minimax-m2.7`, `kimi-k3`, `qwen3.7-plus`,
`deepseek-v4-pro`, `claude-haiku-5-5`,
`openrouter/meta/muse-ember-1.1:free`,
`openrouter/google/gemma-4-26b-a4b-it:free`,
`openrouter/google/gemma-4-31b-it:free`, `openrouter/openrouter/free`.

Not ACCOUNT-BLOCKED (rc=3): a candidate passed. Not a setup/key
failure (rc=2): both required keys passed the script's key gate.

## Run

```
bash -c 'set -a; . ./secrets.env; set +a; scripts/live-smoke.sh'
# LIVE_SMOKE_RC=0
```

## Binary / build

- HEAD: `aeb1b5de4fd02fc09311adccad1dff54a5d6edfe`
  (`feat(parity): storage durability, permission waiter, voice grok`,
  2026-12-13 12:18:58 +0400)
- Pre-build `target/debug/opencode-rust` mtime 2026-12-13 12:15:48
  +0400 predated HEAD/src mtimes (12:18:58 +0400) — stale.
- Rebuilt under flock before the smoke (only cargo invocation):
  `flock -w 1800 /tmp/opencode/cargo-bench.lock env
  CARGO_BUILD_JOBS=2 nice -n 10 cargo build` — finished dev profile
  in 10.27s (2 dead-code warnings); binary mtime 2026-12-13
  12:20:09 +0400. The PASS above ran this fresh HEAD build.

## Bundled CLI check

Skipped, per instruction: `scripts/live-smoke.sh` manages the
server lifecycle — its `cleanup` EXIT trap kills the server PID and
`fuser -k 15281/tcp`, so it does not leave the smoke server up.
Verified after the run: `http://127.0.0.1:15281/api/info` refused
connection. With no smoke server left listening, there was no port
for `target/debug/opencode-rust models` to run against, so that
check was skipped rather than starting a separate lifecycle.
