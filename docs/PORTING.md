# Porting notes

Source: anomalyco/opencode v2.7.0 (TypeScript/Effect). Target: standalone Rust binary.

## Layout

| Area | Implementation |
|---|---|
| HTTP router and main handlers | `src/main.rs` |
| Domain route handlers | `src/routes_misc.rs`, `src/routes_misc/*.rs` |
| Generated route/OpenAPI report | `docs/route-coverage.md` (`scripts/route-coverage.py`) |
| Session engine and prompt loop | `src/session.rs`, `src/session/*.rs` |
| Tools, shell, patches, tool output | `src/tools.rs`, `src/patch_tool.rs`, `src/tool_output.rs`, `src/tool_state.rs` |
| Code Mode runtime | `src/codemode.rs`, `src/codemode_agents.rs`, `src/routes_misc/codemode.rs` |
| Providers and model catalog | `src/providers/*.rs`, `src/catalog.rs` |
| Config, agents, skills, commands | `src/config.rs`, `src/skills_builtin*.rs`, `assets/` |
| Events and SSE | `src/events.rs` |
| Storage (SQLite via rusqlite) | `src/storage.rs` |
| MCP runtime | `src/mcp_runtime.rs`, `src/routes_misc/mcp_routes.rs` |
| Plugin host and RPC | `src/plugin_host.rs`, `src/plugin_rpc.rs`, `src/plugin_host_prelude.js` |
| PTY and WebSocket transport | `src/pty_ws.rs`, `src/routes_misc/pty_routes.rs`, `src/pty_ws.rs` |
| Machine links, workspaces, workers | `src/machine*.rs`, `src/tunnel_ws.rs`, `src/machine_worker.rs`, `src/machine_iroh.rs` |
| Automations | `src/routes_misc/automation.rs`, `src/job.rs` |
| Blobs, media, generation | `src/routes_misc/media.rs`, `src/upload.rs`, `src/session_asset.rs` |
| Space and workerd profile | `src/space.rs`, `src/workerd.rs` |
| Bundled CLI client | `src/cli_client.rs` |

## Behavior summary

- **Sessions:** prompt admission and wake use durable inbox items; synthetic inputs stay pending until delivered. Sessions record model variants (`default`), hashed project IDs, runtime-validated locations, fork provenance, and revert boundaries with snapshots stored outside the worktree.
- **Model requests:** tool schemas and catalog exposure match v2.7.0 (including Code Mode direct-tool filtering, model-specific patch/edit policy, strict tool encoding, and managed `max_completion_tokens`). System prompts include the base instructions, tool/Code Mode guidance, model identity, agent instructions, skills catalog, instruction files, and environment context.
- **Tooling:** The built-in tool surface uses v2.7.0 names and schemas (`shell`, `read`, `write`, `edit`, `patch`, `grep`, `glob`, `websearch`, `question`, `skill`, `subagent`, `todowrite`, `execute`, plus machine/automation tools). Shell/Code Mode captures merge stdout and stderr in order; write/edit/patch snapshots are kept under the global data directory rather than the worktree.
- **Shell and PTY:** Session shell commands create `type:"shell"` transcript messages, publish shell lifecycle events, and enqueue completion notifications. PTY transport supports ordinary WebSockets, persistent sessions, tickets, replay, resize, and the worker-backed daemon.
- **MCP and plugins:** Local stdio and remote Streamable HTTP MCP runtimes support capability negotiation, paginated catalogs, resources/prompts, reconnect/refresh, MCP Events, and MCP Apps routes. Local plugins run in QuickJS with bounded Effect emulation, hooks, tools, commands, GUI bundles, and RPC events.
- **Storage:** SQLite stores sessions, messages, inbox items, events, blobs/catalog/refs, automations, spaces, machine/workspace state, and PTY metadata. Uploads stream to temp files with bounded sizes and incremental hashing.
- **Workerd profile:** `OPENCODE_PROFILE=workerd` boots the Durable Object storage/state substrate, alarms, idle suspension, service registry, and WebSocketPair machine-link handling used by the profile tests.

## Verification

- `cargo test --locked` covers unit tests and the official-derived integration suites.
- `cargo clippy --all-targets --locked` and `cargo fmt --all -- --check` are expected clean.
- `python3 scripts/route-coverage.py --check` verifies all 216 OpenAPI operations remain registered.
- `scripts/official-pass-rate.sh` runs every `tests/official_*.rs` suite and reports pass/fail/pending counts.
