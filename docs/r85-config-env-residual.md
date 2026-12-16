# R85 — env substitution in raw config fallbacks (workerd W14 env leg)

Date: 2026-12-16. Base commit `47068c3`.

Bounded residual from `docs/r80-waiver-audit.md`: the workerd W14
inline `{env:NAME}` config leg and global config fallbacks.

- `config::parse_config_text(text, config_dir)` (`src/config.rs`):
  applies the R81 `{env:}/{file:}` substitution (relative file refs
  against the config file's directory) then JSONC-strips and parses
  to `Value`, empty object on malformed input.
- `machines_enabled` global fallback (`src/routes_misc/machines.rs`)
  and `automations_enabled` global fallback
  (`src/routes_misc/automation.rs`) now parse the global config file
  through `parse_config_text`, so `{env:KEY}`/`{file:...}` values work
  in `experimental.machines`, `experimental.all_flags`, and
  `automations` there too. Directory configs already used
  `config::load`, which substitutes via R81.
- Mirror `workerd_profile_machines_flag_substitutes_env_in_config`
  (BB-PROF, `tests/workerd_profile.rs`): spawns the workerd profile
  with directory `opencode.json` containing
  `{"experimental":{"machines":{env:OPENCODE_WORKERD_MACHINES_TEST}}}`
  and the child env set true/false; `GET /api/experimental/machine`
  returns `200` vs `403 ForbiddenError`, respectively. This closes
  the file-config env leg of `workerd.test.ts:449/531`; binary
  hibernated-wake `configLocation` skipping remains a structural
  binary-state difference (no DO socket hibernation in Rust).

## Verification

- Targeted: `workerd_profile_machines_flag_substitutes_env_in_config`
  **pass**.
- `cargo test --locked --tests`: **1857 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r85a-cargo-tests.log`).
- Upstream runners after the change: A **64/64**
  (`/tmp/opencode/r85a-upstream-a.log`), B **42/42**
  (`/tmp/opencode/r85a-upstream-b.log`), C **82/82**
  (`/tmp/opencode/r85a-upstream-c.log`); no harness errors.
