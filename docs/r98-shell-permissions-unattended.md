# R98 — Portable shell permissions + Unattended rulesets

Date: 2026-12-17. Base commit `848031b` (R97).

## Changes

- **Portable shell scanner** (`src/shell_scan.rs`):
  - Faithful Rust port of upstream `packages/core/src/shell/scan.ts` for
    Bash/POSIX/Zsh and PowerShell. Uses a source char-index map so slices
    preserve exact UTF-8 substrings while matching upstream's code-unit
    token boundaries.
  - Preserves per-command resources, decoded/raw words, source-shaped word
    ends, declarations, redirect word counts/prefix ends, statement heads,
    and upstream opaque reason codes (`dynamic-execution`,
    `invalid-structure`, `invalid-redirect`, `unterminated-quote`,
    `unterminated-escape`, `command-substitution`, `heredoc`,
    `compound-command`, `unsupported-escape`, `dynamic-command-name`).
  - Ports nested substitution/parameter/arithmetic scanning, heredoc
    bodies/ownership, Zsh qualifiers and evaluation sinks, PowerShell
    script blocks/method calls/here-strings/comments, and bounded scan
    budgets for adversarial input.
- **Shell parser/requests** (`src/shell_parse.rs`):
  - Port of upstream `shell/parse.ts`: command prefixes (`TWO_WORD`,
    `THREE_WORD`, `THREE_PAIR`), static Bash-word detection, Bash/PowerShell
    save prefixes (including PowerShell method calls, tabs, redirects,
    operators), declarations, `ForEach-Object` blocks, and directory
    extraction (`cd`/`chdir`/`popd`/`pushd`/PowerShell `Set-Location` flags,
    `~` expansion, `~+`/`~-`/user homes, `$PWD`/`$HOME`/`$PSHOME`/`$env:`
    substitution, null-home behavior).
  - `permission_requests` mirrors upstream `shell/permissions.ts`: resolves
    directory operands against the target cwd, emits a deduplicated
    `external_directory` request (resource/save `dir/*`, with project-root save
    when a `.git` project exists) for targets outside the session workspace,
    then the `shell` request with scanner resources/saves (whole command for
    `once`); opaque commands produce `Opaque { reason }` for policy handling.
  - Tool permission derivation (`src/tools.rs`: `shell_tool_permission_requests`)
    emits opaque requests as `external_directory ["*"]` + exact `shell`
    `[command]` with `metadata: {reason}` and no saves; a base
    `has_deny("shell")` rule short-circuits with upstream
    `UnverifiableError` wording instead. Shell `workdir` is resolved into the
    target cwd and participates in the external boundary/dedup.
- **Managed policy opaque-shell arm** (`src/routes_misc.rs`,
  `src/tools.rs`):
  - `opaque_shell_denied` mirrors upstream `ManagedPolicy.opaqueShellDenied`:
    earliest-loaded config document wins, last matching rule inside it;
    allows count only for `*`/`shell:*`, non-allows count for `*`/any
    `shell:`-prefixed rule.
  - `decide_tool_policy` forces `Ask` for an opaque shell request when
    `tool.use` or `experimental.tool.auto` has such a broad shell deny; a later
    broad allow lifts it. Required asks strip `save` candidates and preserve
    scanner `metadata.reason` (merged with `required: true`).
- **Unattended rulesets** (`src/permission_policy.rs`, `src/session.rs`,
  `src/routes_misc/automation.rs`):
  - `evaluate_unattended` ports `Permission.evaluateInput`: managed
    auto-denies force required asks without `Unattended` and deny with the
    unattended-approval message when `Unattended` is set; normal asks settle
    only when `Unattended` explicitly allows them (`override` for pre-hook
    asks, `from_rules` after hook downgrade) with the non-empty-resource
    check; configured/hook denies still win.
  - Prompt-loop asks use the shared decision, keep `save` only for
    non-required/non-save-denied asks, and publish merged request metadata.
  - Automation subagent authorization uses
    `Unattended = [{subagent * deny}]`, preserving configured deny message
    `Cannot start subagent <id>: Permission denied: subagent` and reporting
    asks as `Cannot start subagent <id>: Permission subagent needs approval,
    and nobody is present to give it`.
  - Event-watch runtime authorization uses
    `Unattended = [{opencode_watch_mcp_event, server, allow}]`: asking rules
    settle to allow while configured denies still pause the watch.
  - Automation shell-action creation derives one-time scanner requests
    (`once = true`, no saves), checks external-directory + shell resources
    against agent/session policy, and rejects opaque commands under shell deny
    rules with the unverifiable message.
- **Docs/tests**:
  - `src/shell_parse.rs` unit tests cover resources/saves/redirects/
    declarations, opaque reasons, directory extraction (Bash/Zsh/PowerShell),
    PowerShell prefixes, and permission request derivation.
  - `src/permission_policy.rs` unit tests cover Unattended ask/allow/deny,
    hook downgrade, required asks, and empty-resource edge cases.
  - `src/tools.rs` unit tests cover scanner/external/workdir/opaque shell
    requests and opaque managed-policy broad denies/allows.
  - `tests/official_permissions.rs` adds integration coverage for parsed
    shell resources/saves + `always` replay, opaque metadata.reason/no-save,
    base shell deny `UnverifiableError`, and managed-policy required opaque
    asks.
  - `tests/local_mcp_runtime.rs` updated to upstream required-ask semantics
    (a managed `tool.auto` deny strips save candidates, so "always" persists
    nothing while the versioned skill resources still execute).
  - Upstream parity verified during development against Bun oracle imported
    from `shell/scan.ts` (`compare_scan`: 2,752 cases, 0 mismatches;
    `compare_parse`: 1,791 cases, 0 mismatches; upstream scan tests 179/179;
    parser/redirect/compound/regression tests 1,393/1,393 through the Rust
    probe).

## Remaining

- Prompt-loop sibling permission reply batching (parallel asks for the same
  session/message) remains sequential.
- Full agent discovery global merge/hidden builtin agents remain as noted in
  R97.
