# R6 routes notes — regenerated coverage (189/212)

Owner: this file + `docs/route-coverage.md` only. No `src/` edits by this
subagent. Regenerated last, after waiting for the in-flight R6 route edits
to settle (`src/main.rs` / `src/routes_misc.rs` quiet >2 min), with:

```
python3 scripts/route-coverage.py
# docs/spec/openapi.json: 212 ops | registered 189 (89.2%) | missing 23
# | 150 route registrations (193 bindings) in 2 file(s) -> docs/route-coverage.md
# missing by tag: experimental=3, mcp=2, project=1, pty=1, server=2, session=14
```

Spec: `docs/spec/openapi.json` (212 operations, 171 paths). Scanned sources
(script defaults): `src/main.rs`, `src/routes_misc.rs`. Matching: normalized
path (parameter names ignored) + HTTP method — see generated
`docs/route-coverage.md` header. At regen time no other `src/**/*.rs` file
contained `.route(` registrations (new `src/space.rs` has none), so the
2-file scan scope covers the tree.

**Mid-flight caveat:** working tree is uncommitted Round-6 state on HEAD
`987f744` (Round 5). Other subagents' `src/` changes were present but
untouched; main agent must re-run `python3 scripts/route-coverage.py` again
at integration — totals below are a snapshot of the tree at regen time
(2026-12-12 ~21:23 +04:00), not a committed baseline.

## Totals: delta vs 133 baseline

| | Registered | Missing | Coverage | Registrations / bindings |
|---|---|---|---|---|
| Baseline doc (pre-R6 `route-coverage.md`) | 133/212 | 79 | 62.7% | 105 / 135 |
| HEAD-only rescan (`987f744` sources, same script) | 160/212 | 52 | 75.5% | 126 / 162 |
| **Final regen (this note)** | **189/212** | **23** | **89.2%** | **150 / 193** |

**Delta vs 133 baseline: +56 registered, −56 missing (+26.5 pts).**
No op regressed (lost = 0). Decomposition of the +56:

- **+27 stale-doc catch-up:** HEAD sources already scanned 160/212; the
  committed 133 doc was generated mid-R5 and never regenerated. Proven by
  running the script against `git show HEAD:src/main.rs` +
  `git show HEAD:src/routes_misc.rs` (160 registered, missing:
  experimental=5, integration=10, mcp=2, persistentPty=11, project=1,
  pty=1, server=2, session=20).
- **+29 R6 working-tree additions** on top of HEAD: integration +10
  (all remaining integration ops), persistentPty +11 (all 11),
  session +6 (inbox 3 + revert 3), experimental +2 (space sync/write).

Per-tag coverage (incomplete tags only; all other 27 tags at 100%):

| Tag | Total | Registered | Missing | Coverage |
|---|---|---|---|---|
| `experimental` | 50 | 47 | 3 | 94.0% |
| `mcp` | 10 | 8 | 2 | 80.0% |
| `project` | 2 | 1 | 1 | 50.0% |
| `pty` | 7 | 6 | 1 | 85.7% |
| `server` | 3 | 1 | 2 | 33.3% |
| `session` | 46 | 32 | 14 | 69.6% |
| **Total** | **212** | **189** | **23** | **89.2%** |

Tags newly completed this round: `integration` 1/12 → 12/12,
`persistentPty` 0/11 → 11/11.

## Newly registered vs 133 baseline (+56, grouped by tag)

### `experimental` (+21)

| Method | Path | OperationId |
|---|---|---|
| GET | `/api/experimental/artifacts/{artifactID}` | `experimental.artifacts.get` |
| DELETE | `/api/experimental/artifacts/{artifactID}` | `experimental.artifacts.delete` |
| PATCH | `/api/experimental/artifacts/{artifactID}` | `experimental.artifacts.update` |
| GET | `/api/experimental/artifacts/{artifactID}/view/*` | `experimental.artifacts.view` |
| GET | `/api/experimental/browser/tunnel` | `experimental.browser.tunnel` |
| POST | `/api/experimental/job/{id}/cancel` | `experimental.job.cancel` |
| DELETE | `/api/experimental/machine/{name}` | `experimental.machine.remove` |
| POST | `/api/experimental/machine/{name}/update` | `experimental.machine.update` |
| GET | `/api/experimental/push` | `experimental.push.get` |
| PUT | `/api/experimental/push/device/{deviceID}` | `experimental.push.device.register` |
| DELETE | `/api/experimental/push/device/{deviceID}` | `experimental.push.device.remove` |
| PATCH | `/api/experimental/push/device/{deviceID}` | `experimental.push.device.update` |
| PUT | `/api/experimental/push/device/{deviceID}/session/{sessionID}` | `experimental.push.device.session.set` |
| DELETE | `/api/experimental/push/device/{deviceID}/session/{sessionID}` | `experimental.push.device.session.remove` |
| PUT | `/api/experimental/push/session/{sessionID}` | `experimental.push.session.set` |
| DELETE | `/api/experimental/push/session/{sessionID}` | `experimental.push.session.remove` |
| POST | `/api/experimental/space/reset` | `experimental.space.reset` |
| POST | `/api/experimental/space/subscribe` | `experimental.space.subscribe` |
| POST | `/api/experimental/space/sync` | `experimental.space.sync` |
| POST | `/api/experimental/space/unsubscribe` | `experimental.space.unsubscribe` |
| POST | `/api/experimental/space/write` | `experimental.space.write` |

### `integration` (+11)

| Method | Path | OperationId |
|---|---|---|
| POST | `/api/experimental/integration/wellknown` | `experimental.integration.wellknown.add` |
| GET | `/api/integration/{integrationID}` | `integration.get` |
| POST | `/api/integration/{integrationID}/connect/command` | `integration.command.connect` |
| GET | `/api/integration/{integrationID}/connect/command/{attemptID}` | `integration.command.status` |
| DELETE | `/api/integration/{integrationID}/connect/command/{attemptID}` | `integration.command.cancel` |
| POST | `/api/integration/{integrationID}/connect/external` | `integration.connect.external` |
| POST | `/api/integration/{integrationID}/connect/key` | `integration.connect.key` |
| POST | `/api/integration/{integrationID}/connect/oauth` | `integration.oauth.connect` |
| GET | `/api/integration/{integrationID}/connect/oauth/{attemptID}` | `integration.oauth.status` |
| DELETE | `/api/integration/{integrationID}/connect/oauth/{attemptID}` | `integration.oauth.cancel` |
| POST | `/api/integration/{integrationID}/connect/oauth/{attemptID}/complete` | `integration.oauth.complete` |

### `persistentPty` (+11)

| Method | Path | OperationId |
|---|---|---|
| POST | `/api/experimental/persistent-pty/handoff` | `experimental.persistentPty.handoff` |
| POST | `/api/experimental/persistent-pty/shutdown` | `experimental.persistentPty.shutdown` |
| GET | `/api/experimental/persistent-pty/{ptyID}` | `experimental.persistentPty.get` |
| PUT | `/api/experimental/persistent-pty/{ptyID}` | `experimental.persistentPty.update` |
| DELETE | `/api/experimental/persistent-pty/{ptyID}` | `experimental.persistentPty.remove` |
| GET | `/api/experimental/persistent-pty/{ptyID}/connect` | `experimental.persistentPty.connect` |
| POST | `/api/experimental/persistent-pty/{ptyID}/connect-token` | `experimental.persistentPty.connectToken` |
| GET | `/api/experimental/persistent-pty/{ptyID}/snapshot` | `experimental.persistentPty.snapshot` |
| GET | `/api/experimental/session/{sessionID}/terminal` | `experimental.persistentPty.list` |
| POST | `/api/experimental/session/{sessionID}/terminal` | `experimental.persistentPty.create` |
| GET | `/api/experimental/session/{sessionID}/terminal/read` | `experimental.persistentPty.read` |

### `session` (+13)

| Method | Path | OperationId |
|---|---|---|
| GET | `/api/experimental/session/{sessionID}/context/usage` | `experimental.session.contextUsage` |
| POST | `/api/session/{sessionID}/agent` | `session.switchAgent` |
| POST | `/api/session/{sessionID}/compact` | `session.compact` |
| GET | `/api/session/{sessionID}/context` | `session.context` |
| GET | `/api/session/{sessionID}/diff` | `session.diff` |
| POST | `/api/session/{sessionID}/fork` | `session.fork` |
| GET | `/api/session/{sessionID}/inbox` | `session.inbox.list` |
| DELETE | `/api/session/{sessionID}/inbox/{inboxID}` | `session.inbox.cancel` |
| PATCH | `/api/session/{sessionID}/inbox/{inboxID}` | `session.inbox.update` |
| POST | `/api/session/{sessionID}/model` | `session.switchModel` |
| DELETE | `/api/session/{sessionID}/revert` | `session.revert.clear` |
| POST | `/api/session/{sessionID}/revert/commit` | `session.revert.commit` |
| POST | `/api/session/{sessionID}/revert/stage` | `session.revert.stage` |

21 + 11 + 11 + 13 = **56**. ✔

## Remaining missing (23, grouped)

### Session — core param routes (6)

| Method | Path | OperationId |
|---|---|---|
| POST | `/api/session/{sessionID}/background` | `session.background` |
| POST | `/api/session/{sessionID}/command` | `session.command` |
| PUT | `/api/session/{sessionID}/environment` | `session.environment` |
| POST | `/api/session/{sessionID}/generate` | `session.generate` |
| GET | `/api/session/{sessionID}/message/{messageID}` | `session.message.get` |
| POST | `/api/session/{sessionID}/view` | `session.view` |

### Session — experimental extras (8)

| Method | Path | OperationId |
|---|---|---|
| GET | `/api/experimental/session/stats` | `experimental.session.stats` |
| GET | `/api/experimental/session/{sessionID}/context/raw` | `experimental.session.contextRaw` |
| GET | `/api/experimental/session/{sessionID}/instructions/entries` | `experimental.session.instructions.entry.list` |
| PUT | `/api/experimental/session/{sessionID}/instructions/entries/{key}` | `experimental.session.instructions.entry.put` |
| DELETE | `/api/experimental/session/{sessionID}/instructions/entries/{key}` | `experimental.session.instructions.entry.remove` |
| GET | `/api/experimental/session/{sessionID}/log` | `experimental.session.log` |
| POST | `/api/experimental/session/{sessionID}/skill` | `experimental.session.skill` |
| POST | `/api/experimental/session/{sessionID}/wait` | `experimental.session.wait` |

### Experimental — machine files (3)

| Method | Path | OperationId |
|---|---|---|
| GET | `/api/experimental/machine/file/list` | `experimental.machine.file.list` |
| GET | `/api/experimental/machine/file/read` | `experimental.machine.file.read` |
| POST | `/api/experimental/machine/file/ticket` | `experimental.machine.file.ticket` |

### Misc — client MCP (2)

| Method | Path | OperationId |
|---|---|---|
| GET | `/api/experimental/client-mcp` | `experimental.mcp.client` |
| POST | `/api/experimental/client-mcp/token` | `experimental.mcp.client.token` |

### Misc — server pairing (2)

| Method | Path | OperationId |
|---|---|---|
| POST | `/api/pair` | `server.pair` |
| GET | `/auth/connect/{code}` | `server.connect` |

### Misc — project (1) / PTY connect (1)

| Method | Path | OperationId |
|---|---|---|
| PATCH | `/api/project/{projectID}` | `project.update` |
| GET | `/api/pty/{ptyID}/connect` | `pty.connect` |

6 + 8 + 3 + 2 + 2 + 1 + 1 = **23**. ✔ Cross-checks `route-coverage.md`
missing-by-tag: session 14 (= 6 + 8), experimental 3, mcp 2, server 2,
project 1, pty 1. ✔

## Registered routes not in spec (4)

| Method | Axum pattern | Source |
|---|---|---|
| GET | `/api/experimental/persistent-pty` | `src/routes_misc.rs:6807` |
| POST | `/api/experimental/persistent-pty` | `src/routes_misc.rs:6807` |
| POST | `/api/fs/list` | `src/routes_misc.rs:6723` |
| HEAD | `/api/fs/read/{*path}` | `src/routes_misc.rs:6725` |

## Verification

- Final regen run last, plain `python3 scripts/route-coverage.py` (no
  `--output`/`--src` overrides); output identical to a `--output /tmp/...`
  preview taken ~1 min earlier on the same quiet tree.
- This subagent changed only `docs/route-coverage.md` (generated) and this
  file. All `src/` modifications in `git status` belong to other R6
  subagents / pre-existing tree state.
- Re-run at integration: `python3 scripts/route-coverage.py` — if any
  late route lands after this snapshot, counts above move; update this
  file's totals from the new run rather than editing the generated doc.
