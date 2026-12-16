# R97 — Prompt-loop permission policy parity (agent/session/saved)

Date: 2026-12-17. Base commit `072227e`.

## Changes

- **Permission policy module** (`src/permission_policy.rs`):
  - Ports upstream `PermissionPolicy` algebra (`from_rules`/`fromRules`,
    `override`, `fallback`, last-match-wins `evaluate`, `evaluateAll` with
    `deny > ask > allow`, `reachableEffects`, `isActionDenied`, `hasDeny`,
    `relevant`, `scopedRules`, universal-pattern detection, explicit
    `artifact_publish` allow semantics).
  - Ports upstream `Wildcard.match`: `*`/`?`, slash normalization,
    trailing `" *"` compiled as an optional `( .*)?` suffix, case handling
    for path actions. Matching uses a two-row O(text) dynamic program to keep
    transient memory low.
  - Adds JSON ruleset parsing and `~`/`$HOME` path-action expansion for
    config-derived rules (upstream `expandPermissions`).
  - Built-in `Agent.Info.default` rules: blanket allow, `.env` / `.env.*`
    reads ask, `.env.example` read allow.
- **Agent discovery defaults** (`src/config.rs`):
  - `build` starts from default rules plus `question` allow; `plan` from
    default rules plus `question` allow, `edit` deny, and an allow for
    `<home>/.opencode/plan/*` (upstream plan plugin rules).
  - Config-defined agents start from default rules, then config-level
    permissions (native `permissions` or legacy V1 `permission`), then the
    agent's own expanded rules; existing builtin ids merge fields/rules
    instead of being replaced. Markdown agents use defaults + config rules.
- **Prompt-loop evaluation** (`src/session.rs`):
  - Evaluates agent ruleset + session ruleset before managed policy; base
    `deny` blocks with `Permission denied: <action>` and never executes or
    triggers the hook.
  - Managed `tool.use` deny still blocks first with its message;
    `experimental.tool.auto` deny forces a required ask (`metadata.required:
    true`) unless an evaluate hook explicitly returns `deny` — hook `allow`
    no longer bypasses it.
  - Saved approvals for the session's project are loaded as `allow` rules
    through `Policy.fallback`, settling base `ask` without overriding
    explicit allow/deny; `experimental.permission.save` deny disables the
    fallback and strips request `save` candidates.
  - `permission.evaluate` hook event includes `source` and the evaluated
    effect; hook denies use hook message or `Permission denied: <action>`;
    hook messages are carried on asked requests.
- **Saved permission project scope** (`src/routes_misc/permissions.rs`):
  - "Always" replies persist rows under the session's `projectID` (global
    fallback), dedupe and PATCH conflict checks are project-scoped, and
    `saved_permission_rules(project_id)` exposes them to the prompt loop.

## Tests

- `src/permission_policy.rs`: wildcard/trailing-` *` matching, explicit
  actions, action-denial soundness, override/fallback laws, ruleset ordering,
  versioned MCP skill approval fallback (resources `[id, id@sha256:…]`),
  `.env` defaults, home expansion and malformed-rule parsing.
- `src/config.rs`: all existing config normalization/migration tests pass
  with the updated agent discovery.
- `tests/official_permissions.rs`:
  - `agent_permissions_default_allow_and_rule_deny_block_tool` — custom
    config agent defaults allow-all, its in-agent resource deny blocks only
    that write and never executes it.
  - `permission_ask_reply_always_saved_approval_replays_without_asking` —
    session ask rule prompts once, `always` persists the project-scoped save
    candidate, and the second matching tool call executes from the saved
    fallback without another prompt.
  - `save_denied_disables_saved_approval_fallback_and_strips_save` —
    pre-seeded saved approval is ignored when `experimental.permission.save`
    denies, the fresh ask has `save: []` and no `required` metadata.
- `tests/local_mcp_runtime.rs`: MCP skill approval still asks with versioned
  resources and saves only the versioned resource.

## Remaining

- No portable shell scanner/opaque-command `metadata.reason` yet; managed
  policy's opaque-shell ask arm is not evaluated by the prompt loop.
- Upstream `Unattended` ruleset handling (automation/background asks) is not
  ported; `OPENCODE_RUST_PERMISSION_TIMEOUT_MS` remains the test/dev timeout.
- Sibling pending request batch behavior on `always`/`reject` (settling or
  rejecting all requests for the same session/message) is not implemented;
  Rust asks are sequential per prompt loop.
- Agent discovery still lacks upstream's full global config document merge,
  hidden builtin agents (`general`/`explore`/`compaction`/`title`/`summary`),
  and legacy markdown agent routes/fields; this slice only aligns
  permission defaults/evaluation.
