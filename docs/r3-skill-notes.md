# R3 skill notes: config `skills` sources + experimental skill file route

Round 3 subagent 4/12. Owns **only `src/config.rs`** (+ this doc). No `main.rs`
change made here; §3 is the wiring spec for main. No cargo run (per round
memory); compile/test left to main's rebuild.

Upstream test: `/tmp/opencode/upstream/packages/server/test/skill.test.ts`
(1 test, "lists configured skills and reads their files"). Upstream sources
read: `packages/core/src/config/plugin/skill.ts` (`resolve`/`load`),
`skill-scan.ts`, `skill-file.ts`, `packages/core/src/skill/discovery.ts`
(`isSafeSegment`/`isSafeRelativePath`), `packages/core/src/skill.ts`
(`read`), `packages/server/src/handlers/skill.ts`,
`packages/protocol/src/groups/skill.ts` + `errors.ts`.

## 1. Observed failure (pre-change, shim)

Server: port **14504**, own DB `/tmp/opencode/r3-skill14504.db`,
`OPENCODE_RUST_DIRECTORY=/tmp/opencode/r3-skill14504-dir` (prebuilt
`target/debug/opencode-rust`, unchanged). Log: `/tmp/opencode/r3-skill14504.log`,
test log `/tmp/opencode/r3-skill14504-pre.log`.

```bash
cd /tmp/opencode/upstream/packages/server
RUST_TEST_URL=http://127.0.0.1:14504 nice -n 10 bun run ../core/script/test.ts test/skill.test.ts
```

Result: **0 pass / 1 fail, 2 expect() calls**, at `skill.test.ts:36`:

```
expect(body["data"].some((skill) => isRecord(skill) && skill["name"] === "demo")).toBeTrue()
Received: false
```

`GET /api/skill` itself is 200 with the right `{location, data}` envelope —
`demo` is just absent. Causes, in order:

1. **Config `skills` not scanned (fixed here, §2):** the test writes
   `<tmp>/skills/demo/SKILL.md` and `<tmp>/opencode.json` =
   `{"skills":["<tmp>/skills"]}`, then `serveRoutes({config:{directory: tmp}})`
   + `location[directory]=<tmp>`. Old `discover_skills` only scanned global +
   `<server-dir>/.opencode/skills`, never the config entry.
2. **Shim isolation (not fixable in `config.rs`):** the shim discards
   `serveRoutes` options and forwards to one shared server whose
   `OPENCODE_RUST_DIRECTORY` was fixed before the test's tmpdir existed
   (runner isolates `TMPDIR` per run anyway). Even fixed discovery cannot
   see `<tmp>` unless main honours `location[directory]` (§3.1).
3. **File route missing (main wiring, §3.2):** `GET
   /api/experimental/skill/{skillID}/file/{path}` had no route (fell through
   to the HTML catch-all, 200). Unreached in the test because it fails at
   line 36 first.

## 2. Changes in `src/config.rs`

Signature kept: `pub fn discover_skills(directory: &str) -> Vec<Value>`,
entries still `{id, name, description, path, content}` (body w/o frontmatter).

- **Sources, ascending precedence** (later same-`id` replaces earlier, via
  existing `upsert_skill`; matches upstream `resolve()`: directory sources
  first, then `skills[]` items):
  1. `$XDG_CONFIG_HOME/opencode/{skill,skills}` (global; `skill` singular
     added — upstream adds both per directory entry),
  2. `<directory>/.opencode/{skill,skills}`,
  3. each merged-config `skills` entry at `directory` (string or string
     array via `load(directory).raw["skills"]`, same pattern as
     `config_instruction_patterns`).
- **Config entry resolution** (`resolve_skill_entry` /
  `scan_config_skill_entry`): `http(s)://` entries skipped (upstream pulls a
  remote index — not implemented, documented in code); `~`/`~/...` expanded
  under `$HOME`; absolute as-is; otherwise relative to `directory`. Entries
  with `*`/`?` go through the existing glob engine (new
  `expand_glob_any` = `expand_glob` without the files-only retain;
  `expand_glob` behaviour for instructions unchanged).
- **Entry targets** (`scan_skill_target`): a `*.md` file → that one skill
  (loose-file id rule below); a dir containing `SKILL.md` → that one skill;
  any other dir → skills root. Covers the test's absolute root dir, relative
  roots, `vendor/*`, `**/SKILL.md`, and direct file entries.
- **Root scan** (`scan_skill_files`, was one-level `*/SKILL.md`): now
  upstream `SkillScan`-shaped — BFS depth ≤ 6, dot-entries and
  `node_modules/.git/.venv/venv/__pycache__` skipped, a dir with `SKILL.md`
  is a skill and is not descended into, loose root `*.md` files are skills,
  output sorted by path. Id rule (`skill_value`, upstream `SkillFile.parse`):
  loose root file → file stem; otherwise parent dir name (so a root-level
  `SKILL.md` takes the root's name).
- **`pub fn skill_file(directory: &str, id: &str, rel: &str) -> Option<(PathBuf, Vec<u8>)>`**:
  - `id`: percent-decoded once, must be a safe segment (non-empty, not
    `.`/`..`, no `/` `\` NUL); looked up in `discover_skills(directory)`
    (so all sources above apply, winner-takes-all per id).
  - `rel`: validated upstream-style — non-empty, no `\`, NUL, `?`, `#`,
    not absolute; each `/`-segment percent-decoded once then required to
    be a safe segment (rejects `..`, `%2e%2e`, `..%2Fsecret`, empty
    segments from `//`/trailing `/`, malformed `%ZZ`). Decoding is done
    here so callers may pass the raw percent-encoded tail **or** an
    already-decoded path (a literal `%` in a filename is the only casualty).
  - `SKILL.md` → `(skill file path, body bytes w/o frontmatter)` (upstream
    `Skill.read` manifest behaviour; test expects exactly `"body\n"`).
    Other files → raw bytes of the confined file (deliberately broader
    than upstream's virtual-file map, per brief).
  - Confinement: target and skill dir both canonicalized; target must
    `starts_with` the skill dir and be a file — symlink escapes refused.
    Confinement root is the skill's own directory, not the project dir
    (config skills may live outside it, as in the test).
  - `None` conflates unsafe/unknown-id/missing-file; §3 gives main the
    ordering to split `SkillNotFoundError` vs `FileNotFoundError`.
- Unit tests added (not run — no cargo; main to run): absolute config entry
  mirroring upstream fixture, relative/glob/file/nested config entries +
  URL/missing skipping, loose-`.md`/nested scan + no-descend rule,
  `skill_file` manifest/body, confined file, encoded segment, and the
  traversal/missing/`%ZZ` cases from the test.

Known limits (unchanged/documented): `load()` merges ancestor config files
only (no global config file layer; array values replace, not concat);
URL skill sources skipped; `autoinvoke`/permission fields not emitted;
MCP/virtual skills not listed; frontmatter-invalid files are included
with empty description rather than skipped (pre-existing behaviour).

## 3. Main wiring spec (required, not done here)

### 3.1 `GET /api/skill` — honour `location[directory]`

Route exists (`src/main.rs` `list_skills` → `located(&s.directory,
config::discover_skills(&s.directory))`). Change to:

- Parse raw query (`parse_raw_query`/`query_one` already exist in main);
  `directory = query_one(pairs, "location[directory]")` when present and
  non-empty, else `s.directory`.
- `located(&directory, config::discover_skills(&directory))`.

Without this the upstream shim test fails at line 36 forever (shim server
directory ≠ test tmpdir), even though discovery is now correct — verified
by construction: the test passes the tmp path only via
`location[directory]` + discarded `serveRoutes({config:{directory}})`.
Rust-server-as-standalone use (`OPENCODE_RUST_DIRECTORY`) is unaffected.

### 3.2 `GET /api/experimental/skill/{skillID}/file/{*path}` — new route

Upstream: `experimental.skill.file`, success = raw `Uint8Array`
(`application/octet-stream`), errors 404 `SkillNotFoundError`
`{skill, message}` / `FileNotFoundError` `{path, message}` (protocol
`errors.ts`). Register before the catch-all. Extract from the **raw URI
path**, not axum `Path<String>` (axum decoding turns `%2F` into `/` and may
reject `%ZZ` with 400 before the handler — upstream handler reads
`new URL(...).pathname.split("/").slice(6).join("/")` for exactly this):

```text
raw_path = request.uri().path()                       // still percent-encoded
rest     = raw_path.strip_prefix("/api/experimental/skill/")
skillID  = rest up to next '/'                        // raw, still encoded
tail     = rest after "/file/"                        // raw, still encoded
directory = location[directory] query, else s.directory   // as §3.1
```

Then, in upstream handler order (parse/decode **before** skill lookup):

1. Percent-decode `tail` as a whole; on failure →
   `404 {"_tag":"FileNotFoundError","path":tail,"message":"File not found: {tail}"}`
   (covers `%ZZ`, status-only assertion in test).
2. Else if decoded `skillID` (helper decodes) not in
   `config::discover_skills(directory)` ids →
   `404 {"_tag":"SkillNotFoundError","skill":{skillID},"message":"Skill not found: {skillID}"}`.
3. Else call `config::skill_file(directory, skillID, tail)`:
   `Some((_, bytes))` → `200`, `content-type: application/octet-stream`,
   body = bytes (`SKILL.md` arrives frontmatter-stripped from the helper);
   `None` → `404 FileNotFoundError` with
   `path` = decoded tail when it is a safe relative path, else raw `tail`
   (upstream: parse-failure path is the raw string, read-failure path is
   the decoded file — test only asserts `_tag`/`status`, both satisfied).

Test-matrix this must satisfy: `demo/SKILL.md` → 200 `"body\n"`;
`demo/other.md` → 404 FileNotFound; `demo/..%2Fsecret` → 404 FileNotFound;
`demo/%ZZ` → 404 (any tag); `missing/SKILL.md` → 404 SkillNotFound.

### 3.3 Verification for main (after rebuild)

1. `cargo test config` (new unit tests in `src/config.rs`) + the existing
   `tests/official_config.rs::skill_listing_from_project_skills`.
2. Manual fixture (no shim): start server with
   `OPENCODE_RUST_DIRECTORY=<fixture>` where fixture =
   `opencode.json {"skills":["<fixture>/skills"]}` +
   `skills/demo/SKILL.md` (`---\nname: demo\ndescription: Demo
   skill\n---\nbody\n`) + `skills/demo/references/guide.md`; curl
   `/api/skill`, the §3.2 matrix above.
3. Shim re-run on 14504 (own DB): expect **pass** once §3.1+§3.2 land;
   before §3.1 expect the same line-36 failure (isolation, not discovery);
   before §3.2 expect failure at the `SKILL.md` file assertion (200 HTML
   catch-all → wrong body/status downstream).
