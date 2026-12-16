# R95 — Native `patch` tool + dynamic subagent catalog

Date: 2026-12-16. Base commit `cc1d800`.

## Changes

- **Patch tool** (`src/patch_tool.rs`, `src/tools.rs`, `src/session.rs`):
  ported upstream v2.5.1 `Patch.parse`/`Patch.derive` and the native
  `patch` tool plugin:
  - lark-style envelope (`*** Begin Patch` / `*** End Patch`), optional
    heredoc stripping, environment-ID header tolerance, CRLF line trim;
  - `*** Add File`, `*** Delete File`, `*** Update File` with optional
    `*** Move to`, `@@` / `@@ context` chunks, context/add/remove lines,
    `*** End of File`, empty-hunk/boundary validation and upstream error
    messages;
  - fuzzy seek tiers (exact, rstrip, trim, typographic-normalized),
    insert-only hunks, BOM split/join preservation, UTF-8 validation,
    sequential in-memory prepare so failed later hunks apply none of the
    earlier ones, global patch lock for concurrent transactions;
  - add/update/delete/move apply with parent-directory creation, move
    overwrite semantics, symlink target preservation, best-effort snapshot
    before writes, upstream success text
    (`Success. Updated the following files:\nA/M/D ...`) and
    metadata `{files:[{file,patch,status,additions,deletions}]}` with
    `Index:` diff patches (whole-file diff for empty-before/after).
  - `patch` is registered in the native tool catalog with upstream
    description and `patchText` input, maps to permission action `edit`,
    and derives permission resources in first-seen order from parsed
    add/delete/update/move targets (save `["*"]`).
- **Dynamic available-subagents description** (`src/session.rs`):
  per prompt step, appends upstream `SubagentTool` context-hook text
  `Available subagents:\n- <id>: <description>` to the `subagent` tool
  description, filtering primary/hidden agents and agents denied by the
  selected agent/session `subagent` permission rules, sorted by id.

## Tests

- `src/patch_tool.rs` unit tests (7): sequential add/update/delete text +
  metadata/diff counts, blank-line add behavior, heredoc/boundary/empty
  patch errors, missing context/directory/delete errors leaving files
  unchanged, self-move + multi-hunk move + move metadata `Index:` source,
  BOM preservation + invalid-UTF-8 update refusal/delete allowance,
  insert-only chunk and replacing a file with a directory.
- `src/tools.rs` permission mapping test now covers `patch` resources/save.
- `tests/native_tools.rs` new end-to-end patch prompt-loop test asserts
  provider offer, applied files, tool metadata/diff text, result replay,
  plus subagent description includes configured available agent.

## Remaining

- MCP-origin skill permission versioning (`id@version` resources/save)
  still uses plain `[id]`.
- Patch tool has no provider `freeform` lark metadata on the wire
  (`ToolDef` carries object schema only); JSON `patchText` calls work.
