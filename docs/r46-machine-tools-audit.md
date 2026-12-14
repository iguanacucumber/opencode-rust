# R46 machine-tools audit: provider names, gating, permissions, transfer policy

Scope: docs only, no code. Question: how to add upstream's five machine tools
(`packages/core/src/tool/plugin/machine.ts`: `list`/`copy`/`move`/`forward`/
`unforward`, namespace `machine`, gated on `Flag.enabled("machines")` +
local-server environment, `machine.ts:51`) to this Rust port — names, schemas,
catalog gating, dispatch, permissions, path resolution, chunking, result
shaping, test fallout, and the black-box test pattern. This is round45 P3
(`docs/r45-waivers.md` §3.8: peer primitives shipped, no tool consumer).

All upstream line refs are `/tmp/opencode/upstream/packages/...`; Rust refs are
`src/...` at HEAD `2f168a3` (pre-implementation baseline). Note: the P3
implementation landed in the working tree concurrently with this audit
(main session), so post-audit `src/` line numbers have shifted — refs below
describe the baseline the decisions were derived from, not the landed diff.

## 0. Decision summary (implementer checklist)

| # | Decision | Choice |
|---|---|---|
| D1 | Provider-facing names | `machine_list`, `machine_copy`, `machine_move`, `machine_forward`, `machine_unforward` (upstream direct-flattened names; Rust has no Code Mode, §1.4) |
| D2 | Catalog gate | Append the five defs in `visible_tool_defs(directory)` iff `routes_misc::machines_enabled(directory)`; **not** `config::feature_flag_data` (UI keys only, §2.1) |
| D3 | Dispatch | New async branch in `session.rs` prompt loop (attached-MCP precedent), **not** sync `tools::execute` (peer/relay ops are async, no timeout/cancel there, §2.2) |
| D4 | Permissions | Dedicated multi-assert sequence (external_directory → read → edit [+edit]) reusing `decide_tool_policy` + the ask waiter; whole-tool hiding keeps default action = tool name (§2.3) |
| D5 | Paths | Hand-rolled resolver: `local:`/plain → server fs, `<machine>:` → worker via hello home; do **not** reuse `machine_resolve` (confined local alias) (§2.4) |
| D6 | Transfer | Direct peer leg → `machine_driver::peer_copy`; relay leg → chunked `fs_call`/`std::fs` via sibling temp + move; chunk sizes 4 MiB / 256 KiB / 64 KiB by relay state, home-global semaphore gates on relayed legs only (§2.5) |
| D7 | Results | Text-only tool parts (existing shape): JSON string for `machine_list`/`machine_unforward`, upstream content sentences for copy/move/forward; transfer failures as `tool.execution` error parts, permission denies as `permission.rejected` (§3) |

## 1. Provider-facing tool names and schemas (upstream)

### 1.1 Three name surfaces, one tool

| Surface | Form | Evidence |
|---|---|---|
| Registry id / direct definition name | `machine_list`, `machine_copy`, … | `effectiveName` = `` `${namespace.replaceAll(".", "_")}_${normalizedName(tool)}` `` (`core/src/tool/runtime.ts:379-382`); `definition()` emits it as the provider `ToolDefinition.name` (`runtime.ts:49-60`) |
| Code Mode qualified path | `machine.copy`, `machine.list`, … | `qualifiedName` = `` `${options.namespace}.${normalizedName}` `` (`core/src/codemode/tool.ts:1411-1415`); catalog paths join namespace segments with `.` (`codemode/catalog.ts:141-156`) |
| Code Mode JS access | `tools.machine.copy({...})` | Upstream tests only ever call this form: `core/test/tool-machine.test.ts:119,239,318` (`return await tools.machine.list()`, `tools.machine.forward({...})`) |

The model-facing direct call `machine.copy` (dot form at top level) also works
upstream as a fallback: `Tool.snapshot.execute` resolves a non-direct name
through `CodeModeTool.find(inventory, name)` when `execute` was offered
(`core/src/tool.ts:729-741`; `find` at `codemode/tool.ts:1404-1409`, matches by
registry id or qualified name). No upstream test or code uses `machine_copy`
or `machine_list` at the model layer — grep for `machine\.(list|copy|move|
forward|unforward)` hits only the Code Mode JS form and the unrelated HTTP
operation id `experimental.machine.list` (`protocol/src/groups/machine.ts:113`).

### 1.2 Direct vs Code Mode placement

`Tool.snapshot` (`core/src/tool.ts:619-642`): a tool lands in Code Mode iff
Code Mode is available (`execute` action not denied, `tool.ts:912-913`),
`defaultCodeMode(tool)` holds (`options.codemode !== false`,
`runtime.ts:384`), and the per-model policy doesn't keep it direct.
`modelTools` (`tool/model-policy.ts:10-26`) never keeps anything direct
(`direct: new Set()`) and hides only `websearch` (flag off) / `glob|grep|
webfetch` (full codemode) / `edit|write` vs `patch` (model family) — machine
tools are never hidden or pinned by policy.

Machine registrations (`machine.ts:194-252`) set `options: {namespace:
"machine", codemode: true}` (copy/move/forward/unforward) and
`codemode: {idempotent: true}` (list, `:200`). So with Code Mode on they exist
**only** inside the `execute` tool's catalog (never as provider tools); with
Code Mode unavailable they fall back to direct provider tools named
`machine_<tool>` (`tool.ts:622,637-641`). Registration itself is gated:
`if (!(yield* Flag.enabled("machines")) || environment.id !==
Environment.localID) return` (`machine.ts:51`) — flag off ⇒ registry returns
`[]` (`tool-machine.test.ts:184-190`); workspace-sandbox Location ⇒ `[]`
(`:729-741`); bare server Location registers (`:743-754`). Tools register
even with zero machines (`:186` comment, `:192-204` test) so the catalog is
stable when the first machine is added mid-session.

`machines` flag default (upstream): registry `packages/schema/src/config/
flag.ts:25` (not opt-in-only, not local-only `:56-59`) ⇒ on in `local`/`dev`
builds, off in releases (`flag.ts:7-9`).

### 1.3 Wire schema shapes (Effect Schema → JSON Schema)

`definition()` (`runtime.ts:49-60`) emits `{type:"tool", name, description,
inputSchema, outputSchema?}` via `Schema.toJsonSchemaDocument` with
provider-normalization (`runtime.ts:236-278`: `allOf` flattening, safe-int
bounds dropped, local `$ref`s inlined). The empty struct is special-cased to
`{type:"object", properties:{}, additionalProperties:false}`
(`runtime.ts:243-249`). `settle()` validates results against the declared
output schema and dies on mismatch (`runtime.ts:67-86`).

Input schemas (`machine.ts:15-41`):

| Tool | Input JSON Schema (properties / required) |
|---|---|
| `list` | `Schema.Struct({})` → `{type:"object", properties:{}, additionalProperties:false}`, required: none |
| `copy`, `move` | `{from: string, to: string}`, required `["from","to"]`; descriptions carry the path examples (`machine.ts:18-25`) |
| `forward` | `{from: Port, to: Port}`, required `["from","to"]`; `Port = {machine: Machine.Name, port: int 1..=65535}`, required `["machine","port"]` (`machine.ts:29-36`) |
| `unforward` | `{id: string}`, required `["id"]` (`machine.ts:38-40`) |

`Machine.Name` (`packages/schema/src/machine.ts:16-20`): pattern
`^[a-z][a-z0-9-]{1,62}$` and `!= "local"`. Schema validation runs before the
executor (and before any permission ask — upstream test asserts wildcard/
`local` names rejected with zero assertions, `tool-machine.test.ts:335-348`).

Output schemas (provider never sees these inside Code Mode; they shape the
JS return value, §3):

| Tool | Output | Notes |
|---|---|---|
| `list` | `{machines: Machine.Info[]}` (`machine.ts:15`) | `Info = {id: string, status}` (`schema/machine.ts:84-88`); `status` union (`:66-81`): `{type:"unpaired"}` \| `{type:"offline"}` \| `{type:"online", os, arch, version?, connection?}` \| `{type:"incompatible", reason}`; `connection`: `{type:"websocket"}` \| `{type:"iroh", route?: {path:"direct"\|"relayed", rtt: number}}` (`:51-64`); `reason`: `{type:"protocol-mismatch", worker: int, server: int}` \| `{type:"protocol-error"}` (`:42-48`) |
| `copy`, `move` | `{from: string, to: string}` (`machine.ts:27`) | Values are the resolved `source.resource`/`target.resource` (§2.4), e.g. `gpu:/data/a.bin` |
| `forward` | `{id: string}` (`machine.ts:37`) | Machine-minted forward id |
| `unforward` | `{removed: boolean}` (`machine.ts:41`) | `false` for unknown id, still success |

Namespace/tool descriptions are verbatim in `machine.ts:189-193` (namespace)
and `:196-197,206,215,224,247` (tools). Note `forward`'s description says
`` `machine.unforward` `` (`:224`) — in Rust direct naming this must read
`machine_unforward` (D1).

### 1.4 Consequence for Rust

This port has no Code Mode: `codemode`/`"execute"` do not occur in
`src/tools.rs` or `src/session.rs` (grep: zero hits), and every builtin is a
direct provider tool (`ToolDef {name, description, parameters}`,
`src/types.rs:36-40`). Therefore the only viable provider names are the
flattened `machine_*` forms — the same names upstream models see when Code
Mode is unavailable (§1.2), and the same flattening this port already uses
for attached MCP tools (`attached_mcp_mapped_name`, `session.rs:3592-3595`,
mirroring `runtime.ts:377-382`). There is no namespace-description slot in
`ToolDef`; fold the namespace description into each tool's `description`
(prefix or suffix) or drop it — implementer's choice, listed in §6.

Schema style to mirror: existing defs are hand-written
`json!({"type":"object","properties":{...},"required":[...]})` with no
`additionalProperties` and no `outputSchema` field exists to fill
(`tools.rs:29-77`). Manual validation in the executor replaces upstream's
`decode()` gate (`runtime.ts:88-98`): required-field checks must produce an
error result before any permission ask (parity with the forward test above).

## 2. Rust integration points

### 2.1 Catalog gating: `tool_defs()` / `visible_tool_defs(directory)`

Current shape:

- `pub fn tool_defs() -> Vec<ToolDef>` — unconditional 9 tools
  (`read/write/edit/bash/grep/glob/list/webfetch/websearch`), `tools.rs:29-77`.
- `pub fn visible_tool_defs(directory: &str) -> Vec<ToolDef>` —
  `filter_denied_tool_defs_with(tool_defs(), policy_match_effect)`,
  `tools.rs:1904-1908`. This is the provider-catalog entry: the prompt loop
  clones it once per prompt (`session.rs:3031`) and merges attached-MCP defs
  per step (`:3049-3050`).
- Whole-tool hiding: `filter_denied_tool_defs_with` probes each def with
  `ToolPermissionRequest{action: tool_permission_action(name), resources:
  ["*"]}` and drops it iff `decide_tool_policy_with` decides `Deny`
  (`tool.use`); `experimental.tool.auto` deny (Ask) never hides (`tools.rs:
  1888-1899`, doc `:1875-1887`).

Flag resolution — the trap: `config::feature_flag_data(directory) ->
FeatureFlagData` (`config.rs:826-829`) only models the three upstream **UI**
keys (`full_codemode/mcp_apps/env_secrets`, `config.rs:589,734-748`); its
`get("machines")` falls through to `false`. The full resolver
`resolve_feature_flags` (`config.rs:699-724`) is private and covers
`machines` (`FLAG_REGISTRY_KEYS`, `config.rs:572`), but the only public
wrapper, `feature_flags()` (`config.rs:819-822`, `#[allow(dead_code)]`),
filters back down to UI keys (`config.rs:789-796`). **Do not gate on either.**

Use the existing machine gate instead: `pub(crate) fn
machines_enabled(directory: &str) -> bool` (`routes_misc.rs:13801-13844`) —
`OPENCODE_FLAGS` explicit/`all`, then config `experimental.machines`/
`all_flags` (dir chain, then global file), then channel default (unset ⇒
on; `local`/`dev` on, else off — same rule as `flag_channel_from`,
`config.rs:619-638`). It already gates the HTTP machine routes
(`machines_gate`, `routes_misc.rs:13846-13855`) and the Iroh serve loop
(`main.rs:3071`), so tool visibility will match link/route availability
exactly. (Its precedence sampling differs slightly from
`resolve_feature_flags` — merged raw config vs highest-priority
`experimental` block; accepted existing deviation, consistent for all
machine surfaces.)

Recommended wiring (keeps unit-test catalogs relative, §4):

```rust
// tools.rs — new helper beside tool_defs()
fn machine_tool_defs() -> Vec<ToolDef> { /* the five defs, D1 names/descriptions */ }

pub fn visible_tool_defs(directory: &str) -> Vec<ToolDef> {
    let mut defs = tool_defs();
    if crate::routes_misc::machines_enabled(directory) {
        defs.extend(machine_tool_defs());
    }
    filter_denied_tool_defs_with(defs, |a, r| crate::routes_misc::policy_match_effect(directory, a, r))
}
```

Caveat (fix or waive explicitly): three call sites read the **unconditional**
catalog for token accounting — `Engine::context_usage`
(`session.rs:1277`), `context_raw` tools slot (`session.rs:5002`), and
`session_context_raw` (`routes_misc.rs:16591`). If gating lives only in
`visible_tool_defs`, those overcount when machines are off (and undercount
nothing — estimates only). Cleanest: point all three at
`visible_tool_defs(session_dir)` (they already resolve a session directory).
The second upstream gate (`environment.id === localID`, `machine.ts:51`) has
no Rust counterpart to implement: prompt-loop sessions always run on the
server location (`cwd = PathBuf::from(&self.directory)`, `session.rs:2919`);
there is no workspace-sandbox session location in this port.

### 2.2 Execute dispatch: sync `tools::execute` cannot carry these tools

- `pub fn execute(name: &str, args: &Value, cwd: &Path) -> String`
  (`tools.rs:1910-2446`): synchronous, blocking (bash spawns a thread +
  `recv_timeout`, `tools.rs:794-820`), no `Result` — errors are strings
  (`"Error: unknown tool {other}"`, `tools.rs:2444`) and the session loop
  records every return as a **completed** tool part (`session.rs:3469-3471`).
  No timeout or cancellation is observed during a call; the cancelled set is
  only polled between calls/steps (`session.rs:3071,3292,3410`).
- Machine operations are inherently async: `peer_copy`/`peer_forward`/
  `peer_unforward` (`machine_driver.rs:2301,2357,2448`, all
  `pub async fn ... -> Result<_, MachinesPeerError>`, explicitly marked
  `#[allow(dead_code)] // P3 consumer lands separately`, `:2300,2356,2447`)
  and relay legs over `MachineDriver::fs_call` (`machine_driver.rs:989`).
  Blocking the prompt-loop thread on them (e.g. `block_on` inside
  `tools::execute`) would stall the async runtime and defeat cancellation.

Recommended dispatch, mirroring the attached-MCP branch
(`session.rs:3424-3467`, checked before the local `tools::execute` else-arm
at `:3468`): intercept `machine_*` names there, run the permission sequence
(§2.3), then `.await` the transfer, then `lock_unpoisoned(&self.cancelled)`
re-check → aborted part, exactly like the relay branch (`:3442-3453`).
Attached-MCP relay also shows the error mapping to copy: failures become
`tool_error_part(..., "tool.execution", ..., ran=true)` (`:3459,3465`),
successes become `completed_tool_part` (`:3462`; helper at
`session.rs:3999-4011`).

Proposed new module `src/machine_tools.rs` (async; `tools.rs` stays
sync-only):

```rust
pub struct MachineTarget { pub machine: Option<String>, pub absolute: String, pub resource: String }
pub fn resolve_target(text: &str, cwd: &Path) -> Result<MachineTarget, String> // §2.4
pub async fn execute_machine_tool(name: &str, args: &Value, cwd: &Path) -> Result<String, String>
pub async fn transfer(source: &MachineTarget, target: &MachineTarget, r#move: bool, cwd: &Path) -> Result<String, String>
```

Timeout context: upstream has none at this layer (Code Mode jobs/cancel
signal only). In Rust, wrap the await in `tokio::time::timeout` only if a
bound is wanted — none exists upstream; the honest parity choice is
no-timeout + post-await cancel check (a drop of the future mid-transfer is
the known Rust deviation already documented in `peer_forward_with_wait`,
`machine_driver.rs:2385-2386`). Flag this in the implementation PR.

### 2.3 Permission gate mapping

Upstream asserts **sequentially, inside the executor** (`machine.ts:73-81`,
`file-access.ts:379-419`, `file-write.ts:68-80`):

| Step | Upstream call | Action | Resources | Save |
|---|---|---|---|---|
| 1 | `access.authorizeExternal([source, target], ctx)` | `external_directory` | Deduped external dirs of both targets: parent dir + `/*` for files (the dir itself for directories; narrowed to the path itself for cold sandboxes, `file-access.ts:300-336`). Absent for paths inside the session cwd on that machine (`:354-361`) or inside cwd/worktree locally (`:264-281`) | Project-root glob when inside a project, else the contents glob (`:330-335`) |
| 2 | `permission.assert` (read source) | `read` | `[source.resource]` | `[FileAccess.always(source)]` = `"<machine>:*"` or `"*"` local (`file-access.ts:75`) |
| 3 | `fileWrite.authorize(target, ctx)` | `edit` | `[target.resource]` | `[always(target)]`; no diff preview |
| 4 (move only) | `fileWrite.authorize(source, ctx)` | `edit` | `[source.resource]` | `[always(source)]` |

`forward` asserts once: `action: "machine_forward"`, resources =
`` [`${from} ${to}`] `` (e.g. `"pro:3000 gpu:8000"`), save = same
(`machine.ts:230-237`). `list` and `unforward` assert nothing.

Pinned order (upstream test, `tool-machine.test.ts:241-246,372-377`):
`external_directory gpu:/data/*`, `external_directory pro:/srv/*` (one batched
ask, first-seen order), `read gpu:/data/a.bin`, `edit pro:/srv/a.bin`.

Rust equivalent machinery — one ask per `ToolPermissionRequest`:

- `tools::tool_permission_request(name, args, cwd)` (`tools.rs:1747-1797`)
  derives a **single** `{action, resources, save}` (`tools.rs:1682-1686`);
  `tools::tool_permission_action(name)` maps `bash→shell`, `write|edit→edit`,
  `list→read`, else own name (`tools.rs:1696-1703`).
- `tools::decide_tool_policy[_with](directory, request)` (`tools.rs:
  1838-1873`) evaluates managed policy via
  `routes_misc::policy_match_effect` on `"{action}:{resource}"` strings
  (`tools.rs:1842`): `tool.use` deny ⇒ `Deny`; `experimental.tool.auto`
  deny ⇒ `Ask`; `experimental.permission.save` deny ⇒ `save_denied`
  (`tools.rs:1799-1814` doc).
- The prompt loop turns `Ask` into a blocking ask exactly once per call:
  register (`routes_misc::register_permission_request`,
  `routes_misc.rs:1595`) → publish `permission.asked` → `wait_permission_reply`
  (`session.rs:4424 ff`), with `save` stripped when `save_denied`
  (`session.rs:3298-3353`); `Deny` ⇒ `permission.rejected` part, never executes
  (`:3307-3308`).

Mapping decision (D4): the single-request derivation cannot express steps
1–4 (different actions/resources/saves, up to three asks). Therefore:

1. **Catalog hiding keeps upstream semantics for free.** Upstream snapshot
   filtering probes `tool.options?.permission ?? effectiveName` (`tool.ts:
   636`); machine tools set no `options.permission`, so the hiding action is
   the effective name. In Rust, `tool_permission_action`'s default arm
   already returns the tool's own name, so `machine_copy` probes
   `machine_copy:*` — a `tool.use` rule `machine_copy:*` hides it,
   `read:*`/`edit:*` do not. Do not add `machine_copy → read` style remaps.
   (Coincidence worth noting: default arm makes `machine_forward`'s probe
   action identical to upstream's execution assert action.)
2. **Execution-time asserts run as a dedicated sequence** in the new
   `session.rs` machine branch (§2.2), factoring the ask block
   (`session.rs:3310-3351`) into a helper, e.g.
   `async fn machine_assert(&self, session_id, assistant_id, call_id, req:
   ToolPermissionRequest) -> Result<(), (String,String)>` returning the
   `permission.rejected` (type,message) on Deny/reject/timeout, `Ok` on
   Allow/Allowed. Sequence per call:

   | Tool | Sequence (each via `decide_tool_policy(&self.directory, &req)`) |
   |---|---|
   | `machine_list` | none |
   | `machine_unforward` | none |
   | `machine_forward` | one: action `machine_forward`, resources/save `["<fromMachine>:<fromPort> <toMachine>:<toPort>"]` (build only after input validation passes, §1.3) |
   | `machine_copy` | external_directory (one batched request, resources = external dirs of source+target that have any, save per §2.4 table) → `read`/source.resource/save `[always(source)]` → `edit`/target.resource/save `[always(target)]` |
   | `machine_move` | same + final `edit`/source.resource/save `[always(source)]` |

   Skip the external_directory ask entirely when neither target is external
   (upstream `externalDirectoryRequest` returns `undefined`,
   `file-access.ts:54-65`); skip individual read/edit asks never — upstream
   asks even for inside-cwd paths.
3. **Resource strings** must be upstream-shaped or policy rules/saved
   approvals won't interoperate: machine resources are
   `EnvironmentPath.resource(id, absolute, rules)` = `"<id>:<absolute>"`
   (Windows drive paths backslash→slash, `environment/path.ts:93-97,119`);
   `always(target)` = `"<machine>:*"` / `"*"` (`file-access.ts:75`).
   External-directory resources are the glob forms above (`gpu:/data/*`).

Note the Rust ask wire already supports arbitrary action/resource/save
(`types::permission_request_wire`, `src/types.rs:927`), so no wire change is
needed — only the loop structure.

### 2.4 `FileAccess.resolve` equivalents and Rust machine-path formats

Upstream `resolve({path, kind:"file"})` (`file-access.ts:248-298`) is lexical
(no disk touched) and yields `Target {absolute, resource, externalDirectory?,
environment, machine?}` (`:39-48`). Parsing rules
(`environment/path.ts:82-116` `parse`/`typed`):

- `<name>:<rest>` splits at the first `:` (prefix ≥2 chars, so `C:` drives
  never split); `rest` must not start with `//`; prefix must be `local`,
  a `wrk_...` workspace id, or a valid machine name (`:50-52,84`).
- Rooted rests: `/…`, `~…`, or (machine names) `[A-Za-z]:[\\/]` / `\…`
  Windows forms (`:70-76`). Machine-like typos (`GPU:/x`, `a_b:/x`) are
  **refused**, never silently resolved locally (`:105-116`).
- `~`/`~/…` (+`~\` on Windows) expand against the **target environment's**
  home (live hello), then absoluteness is re-checked under that machine's
  path rules (`path.ts:145-168` `resolvePrefixed`); unexpandable `~x` ⇒
  `NotAbsolute`. Relative plain paths resolve against the session cwd
  (local branch, `file-access.ts:195-203,120-130`).
- Transfer-level guards (`machine.ts:58-72`): at least one side must be a
  machine; both environments must be available (server-local only here);
  source and target environments must differ (same-machine ⇒ use shell).

Rust pieces that exist — and the one that must **not** be reused:

| Need | Rust today | Verdict |
|---|---|---|
| Split `<machine>:<rest>` | `parse_machine_path(text) -> Result<(MachinePrefix, String), Response>` (`routes_misc.rs:14420-14441`): rejects NUL, prefix <2, `rest` starting `//`; prefix via `valid_workspace_prefix` (`wrk_…`, `:13904-13908`) or `valid_machine_name` (`[a-z][a-z0-9-]{1,62}`, `!= "local"`, `:13896-13902`); rest must start `/` or `~`. **Gap:** Windows-drive rests (`win:C:\…`) rejected here (rest starts `C`), accepted upstream | Reuse the validators; extend rest-rootedness for Windows-drive rests if Windows machines are in scope, else document the gap |
| `~` expansion on a machine | `machine_worker_path(name, rest) -> Option<String>` (`routes_misc.rs:14623-14635`): `~`→hello home, `~/…`→join, `/…` passthrough, else `None`; home from `tunnel_ws::live_machine_hello(name)?.home` (`tunnel_ws.rs:3082-3089`; `LinkHello {os, arch, home, …}`, `:3473-3484`) | Reuse (make `pub(crate)`); `None` ⇒ offline/unknown ⇒ error string before any ask (upstream: resolve fails first, `file-access.ts:157-162`) |
| Server-local alias resolve | `machine_resolve(s, kind, rest, text)` (`routes_misc.rs:14454-14490`) expands `~` against the **server directory** and `confine()`s the result inside it (`:885`) | **Do not reuse for tools** — it is the HTTP local-alias behavior. Tool local legs are unconfined server paths: absolute as-is, relative vs session `cwd`, `~` vs server `$HOME` (precedent: `tools::resolve(cwd, p)`, `tools.rs:79-91`, plus a `~` arm upstream `resolvePath` has) |
| `local:` prefix | `parse_machine_path` rejects it (`valid_machine_name` excludes `"local"`) | Handle in `resolve_target` **before** `parse_machine_path`: strip `local:`, treat rest as server-local (upstream `Environment.localID`, `environment/path.ts:74-76`) |
| `wrk_…:` workspace prefix | `MachinePrefix::Workspace` → `machine_workspace::global().resolve()` → local disk target (`routes_misc.rs:14461-14468`) | Treat as relay leg through this server (upstream: workspace targets never peer-direct, `machine.ts:91-92`); environment id = the `wrk_…` string |
| Registered check | `machine_registered(name)` (`routes_misc.rs:13446`) / live driver `live_driver(name)` (`machine_driver.rs:1852-1858`) | Unknown ⇒ `No machine named "…".` error string; registered-but-offline ⇒ resolve error (upstream parity) |

Resource string formation for the new resolver (mirrors
`file-access.ts:259-297,352-353`):

- Machine target: `resource = "<machine>:<absolute>"` (slash-normalized).
- Local target inside session cwd: resource = path relative to cwd
  (upstream keeps it relative; a leading `./` escapes names that look like
  env paths, `path.ts:171-176`).
- Local target outside cwd/worktree: resource = absolute; external-directory
  boundary = parent dir + `/*` (save = project-root `/*` if confined by a
  project root, else same glob).

`resolve_target` should return `{machine: Option<String>, absolute: String,
resource: String, external: Option<(Vec<String> /*resources*/, Vec<String>
/*save*/)>}` to feed §2.3 step 1 and §2.5 legs. This is new code — there is
no `FileAccess` equivalent type in the port today.

### 2.5 `transferPolicy`: chunk sizes and gate semantics

Upstream (`machine/machines.ts:98-109,137-143,266-294,539-556`):

- `relayed()` = source **or** target machine's live connection is Iroh with
  `route.path === "relayed"`, re-evaluated on every call (mid-transfer route
  changes take effect).
- `chunkBytes()`: not relayed ⇒ **4 MiB**; relayed + custom relays ⇒
  **256 KiB**; relayed + n0 public relays ⇒ **64 KiB**.
- `gateRead`/`gateWrite`: **home-global concurrency semaphores, not
  per-transfer backpressure.** If that side's machine is relayed, the chunk
  read/write acquires 1 permit (public) or 4 permits (custom) from a
  per-direction, per-mode global semaphore (`:269-280,540-548`); otherwise
  (direct Iroh, WebSocket, or the server-local side) it is a pass-through.
  Separate read/write gates so a relayed→relayed copy cannot self-contend.
  Rationale (`:99-103`): cap bufferbloat on the shared relay connection;
  64 KiB ≈ 0.9 s at n0's ~95 KB/s so control messages stay interleavable.
- Policy is used **only on the relay leg**. Machine→machine direct copies
  bypass it entirely (`machines.copy`, `machine.ts:88-100`).
- Relay leg read pacing (`machine.ts:137-140`): non-relayed **remote**
  sources use `readAhead` (first read 256 KiB alone, then doubling up to a
  1 MiB cap — 4 MiB halved until 3 in flight fit the 3 MiB budget — 3 reads
  in flight, ordered emission; `environment/files.ts:118-156`); relayed or
  server-local sources use sequential `paginate` at `chunkBytes()`
  re-evaluated per chunk (`files.ts:88-105`; note: advance by
  `bytes.length`, stop on short read, `:99-103`).
- Relay leg write (`machine.ts:141-183`): sibling temp
  `.opencode-copy-<uuid>.tmp`, first chunk `write`, rest `append`, atomic
  `move` into place, temp removed on failure, every write/move
  uninterruptible; empty source still creates the empty temp. Pre-checks
  (`:116-129`): source must be a file, destination directory must exist,
  destination must not be a directory.

Rust equivalents:

| Upstream | Rust today |
|---|---|
| `machines.copy` (peer-direct) | `machine_driver::peer_copy(from_machine, from_path, to_machine, to_path)` (`machine_driver.rs:2301`) — paths are worker-absolute (post-`~`-expansion, §2.4) |
| `machines.forward/unforward` | `peer_forward` (`:2357`), `peer_unforward` (`:2448`) |
| Worker file ops for relay legs | `live_driver(name).fs_call(FileCall::{Stat,Read{range},Write,Append,Remove,Move})` (`machine_driver.rs:989`, `machine_wire.rs:176-185`); local legs `std::fs` (+ `tools::resolve`) |
| `isRelayed(id)` | **No existing helper.** Building blocks: `tunnel_ws::iroh_conn_paths(socket_id) -> Option<(&str,u64)>` (`tunnel_ws.rs:2884-2887`, live selected-path snapshot) + `MachineRecord.live_socket` (`routes_misc.rs:13371`, read pattern at `:13994`). Add `pub(crate) fn machine_is_relayed(name:&str)->bool` in `routes_misc.rs` (live socket → `iroh_conn_paths == Some(("relayed",_))`); fall back to stored `online_status.connection.route` only if live paths are unavailable — upstream reads live `describe()` (`machines.ts:287-294`) |
| Relay mode custom/public | `machine_iroh::configured_relays() -> RelaysConfig` (`machine_iroh.rs:192-198`): `Custom(urls)` ⇒ custom (4 permits, 256 KiB); `Unset/Disabled/Invalid` ⇒ public treatment (1 permit, 64 KiB) — moot when relay proves impossible |
| Gates | **New:** two `tokio::sync::Semaphore`s per mode (public 1, custom 4; read+write ⇒ 4 total), acquire around each chunk RPC **iff that side's machine is relayed at that moment** (re-evaluate per chunk, like upstream) |

Relay-loop recipe for the implementer (sequential `paginate` for all relay
sources — `readAhead` is a throughput optimization only; dropping it is a
documented waiver, not a behavior change):

```
loop {
  len = policy.chunk_bytes()          // re-evaluated per chunk
  gate_read(side).acquire_if_relayed().await
  chunk = read(source, offset, len)   // fs_call Read{range} or std::fs pread
  if chunk.empty { break }
  gate_write(side).acquire_if_relayed().await   // server-local side: no-op
  write/append(temp, chunk)           // first: write (even if empty overall)
  offset += chunk.len(); if chunk.len() < len { break }
}
move(temp, target)                    // uninterruptible-equivalent: no cancel poll mid-move
if move { remove(source) }            // only after successful place (machine.ts:183)
```

Pre-checks before the loop: source `Stat` type == file; target dirname
exists (worker `Stat` / local metadata); target not a directory. Direct-leg
failures surface from `peer_copy` (`MachinesPeerError`) — map to upstream
texts: transfer `"Unable to copy/move {from} to {to}"` (`machine.ts:107`),
forward `"Unable to forward the port"` (`:243`); validation texts for
both-local (`:61-63`), same-environment (`:68-72`) reuse verbatim.

One Rust-specific bound to respect: `fs_call` rejects frames over
`MAX_MESSAGE = 160 MiB` (`machine_wire.rs:28`, checked
`machine_driver.rs:1001-1006`) — irrelevant at ≤4 MiB chunks, but a
whole-file shortcut would break; chunking is load-bearing.

## 3. Result shaping

Upstream (`tool/runtime.ts:362-375` `normalizeContent`/`stringify`, `:67-86`
`settle`): executor returns `{output, content?}`; model-visible content is
the explicit `content` if given, else `JSON.stringify(output)`. Inside Code
Mode the JS return value is `output` itself (`codemode/tool.ts:1334-1335`) —
hence upstream tests `JSON.parse(...)` list/unforward results and destructure
`{id}` from forward (`tool-machine.test.ts:315-329`). Per-tool returns
(`machine.ts:82-85,201,242,251`): list `{output:{machines}}` (no content);
copy/move output `{from,to}` **and** content `"Copied|Moved {src} to {tgt}."`;
forward output `{id}` and content `"Forwarding {from} to {to} ({id})."`;
unforward output `{removed}` (no content).

Rust has no structured-output channel: `tools::execute(...) -> String` and
`completed_tool_part` (`session.rs:3999-4011`) emit exactly
`state.content = [{"type":"text","text":result}]` with no `output` field —
every builtin tool (read/write/edit/list/grep/…) is precedent for text-only
results. The one structured→text precedent is attached-MCP:
`attached_mcp_call_result` falls back to `structuredContent.to_string()`
when no text parts survive (`session.rs:3747-3749`).

Decision (D7), per tool:

| Tool | Rust result text | Rationale |
|---|---|---|
| `machine_list` | `json!({"machines": [...] }).to_string()` | Identical to upstream's JS return value; the model can parse it. List source is **not** `machine.rs::MachineStore::list` (standalone store, `machine.rs:349-350`, only used in its own tests) — reuse the HTTP list logic in `machine_list` handler (`routes_misc.rs:13973-14008`: sort, online overlay + live route freshness, incompatible/offline/unpaired) by extracting `pub(crate) fn machine_infos() -> Vec<Value>` |
| `machine_copy` / `machine_move` | `"Copied {source.resource} to {target.resource}."` / `"Moved …"` verbatim | Loses structured `{from,to}`; upstream models in Code Mode get both — accepted port-wide loss |
| `machine_forward` | `"Forwarding {from} to {to} ({id})."` verbatim | `id` recoverable from the parenthetical; upstream text already carries it |
| `machine_unforward` | `json!({"removed": bool}).to_string()` | Mirrors upstream output-as-content fallback |

Error shaping: transfer/forward failures ⇒ `tool_error_part` with type
`"tool.execution"` (attached-MCP branch precedent, `session.rs:3459,3465`),
**not** a completed part containing `Error: …` (the sync-tools precedent,
`tools.rs:2444`). Permission Deny/reject/timeout ⇒ `"permission.rejected"`
part (§2.3), matching the existing single-ask settlements
(`session.rs:3308,3331-3342`). Validation failures (missing `from`/`to`,
bad port, bad machine name, both-local, same-environment) ⇒
`"tool.execution"` with upstream's exact messages (§2.5) — upstream surfaces
these as `ToolFailure` model text (`machine.ts:61-72,107`), and `settleError`
preserves permission settlements beneath leaf wrappers
(`runtime.ts:100-129`); Rust equivalent is the explicit part-type split above.

## 4. Existing tests pinning the tool catalog

### 4.1 Catalog assertions

Grep for `tool_defs`/`visible_tool_defs` in `tests/`: **zero hits**. In
`src/` unit tests the assertions are relative, not exact-list:

- `tools.rs:2907-2950` (`catalog_filtering_hides_only_tool_use_denied_tools`)
  and `:2952-2983` (`visible_tool_defs_from_directory_documents`): lengths are
  `all.len() - 1`, equality against `all = names(tool_defs())`, empty under
  deny-all, and two exact `vec!["bash"]` expectations (`:2946-2949`,
  `:2980-2981`). The `["bash"]` cases hold under D4 either way: the
  allow-shell matcher denies every `"{action}:*"` probe except
  `shell:*`, so `machine_*` probes (action = own name) are denied too.
  They break only if machine tools are added to `tool_defs()` **and** given
  a probe action that the matcher allows — don't.
- `session.rs:6051`: `prompt.tools.len() == tool_defs().len()` — relative,
  passes under any design; but see the §2.1 caveat: it compares against
  `tool_defs()`, so it cannot catch gating mismatches in `context_usage`.
- `tests/official_permissions.rs:641-650`: contains-only (`bash` absent;
  `read/write/edit/grep/glob/list/webfetch/websearch` present). Extra
  `machine_*` entries do not break it.

No test pins the exact 9-name catalog or a hardcoded count anywhere
(searched `tests/*.rs` + `src/` for exact arrays/counts).

### 4.2 Flag default in test servers (the real risk)

`machines_enabled` defaults **on** when the channel env vars are unset
(`routes_misc.rs:13836-13843`; `flag_channel_from` ⇒ `"dev"`,
`config.rs:619-627`). Test-server env hygiene is uneven:

- `tests/official_permissions.rs:99-116` — clears only
  `OPENCODE_RUST_PERMISSION_TIMEOUT_MS`; inherits `OPENCODE_FLAGS` +
  channels from the runner, global config isolated to an empty dir → machines
  **on by default** in those servers.
- `tests/official_mcp.rs:134-135` — removes both channel vars (machines on
  via dev default), `OPENCODE_FLAGS` inherited.
- `tests/official_config.rs:1293-1295` — removes flags + channels
  (machines on via dev default) unless a case opts into `latest`.
- `tests/official_experimental.rs` — machine tests write
  `{"experimental":{"machines":true}}` explicitly (dozens of cases) and
  `machines:false` for gate-off cases.

Consequence of D2: in **every** prompt-loop test server without an explicit
`experimental.machines:false`, the provider catalog grows 9 → 14 tools
(5 machine tools). Per §4.1 no existing assertion breaks, but:

1. Mock providers that assert on request bodies (capturing variant,
   `official_permissions.rs:364`) see five more tool defs (~4 KB of JSON) —
   snapshot-style assertions anywhere would drift; none found today.
2. `context_usage`/`context_raw` tool-token estimates change (they read
   `tool_defs()`; if §2.1's fix lands they read the gated catalog and now
   legitimately include machine tools when on).
3. Servers spawned by other test files inherit the *runner's*
   `OPENCODE_FLAGS`/channel env — a stray `-machines` or `latest` in CI env
   would flip visibility. New machine-tool tests must pin the flag
   explicitly in server config (`experimental.machines:true/false`), never
   rely on the dev default.

## 5. Black-box test pattern (official tests)

Canonical file: `tests/official_permissions.rs`. The pattern, end to end:

1. **Mock provider** — `start_mock_provider[_capturing](responses:
   Vec<Vec<String>>)` (`:358-390`): binds `127.0.0.1:0`, spawns a thread
   serving one scripted SSE response per request index (falling back to a
   stop response), optionally capturing raw request bodies (`:362-363` doc).
2. **Scripted tool call** — `tool_call_response(calls: &[(&str,&str,Value)])`
   (`:443-457`): OpenAI-compatible SSE deltas
   (`delta.tool_calls[{index,id,type:"function",function:{name,arguments}}]`,
   `finish_reason:"tool_calls"`, `data: [DONE]`); pair with
   `stop_response(text)` (`:435-441`) for the following turn.
3. **Real server** — `start_server(mock_base_url, policies)` (`:65-132`):
   spawns `env!("CARGO_BIN_EXE_opencode-rust")` on a fixed port with a temp
   project dir whose `opencode.json` carries the mock provider config +
   `policies`, isolated global/system config dirs; `wait_until_ready()`
   polls `/api/info`.
4. **Drive + assert** — `create_session` (`:280-286`) →
   `POST /api/session/{id}/prompt` via raw-TCP `http_request` (`:156-158`)
   → `wait_for_finish` polls `GET .../message` until an assistant
   `finish=="stop"` (`:300-313`) → assert on `tool_parts()` (`:315-322`)
   filtered from the `finish=="tool-calls"` assistant message, plus
   filesystem effects in `server.directory` (canonical example:
   `tool_use_deny_blocks_only_matching_resource_and_never_executes`,
   `:464-510`).

For machine tools the same skeleton applies with two additions: (a) pin
`experimental.machines` in the server config (§4.2.3) — `start_server`
currently writes only `providers`+`policies`, so a variant taking extra
config fields (or a `write_dir_config` follow-up write, the
`official_experimental.rs` pattern) is needed; (b) a fake machine — reuse
the loopback link fixtures already in `tests/official_experimental.rs`
(hello-accept/list cases around `:1392` ff., `machine_link_accepted`
seeding via `seed_machine_record_for_test`, `routes_misc.rs:13608-13622`)
or drive `machine_driver` peer fakes in-process (`machine_driver.rs` tests,
e.g. `peer_copy_happy_revoke_on_send_failure_and_lost_answer`, `:4163`).
A pure-`machine_list` black-box case needs only (a): script
`("call_1","machine_list",json!({}))`, assert provider catalog contains
`machine_list`, assert completed part text parses to `{"machines":[]}`.

## 6. Implementation checklist (in order)

1. `tools.rs`: add `machine_tool_defs()` (D1 names; descriptions from
   `machine.ts:189-193,196-197,206,215,224,247` with `machine.unforward` →
   `machine_unforward`; input schemas per §1.3 table, existing
   `json!({"type":"object",…})` style). Wire into `visible_tool_defs` behind
   `routes_misc::machines_enabled(directory)` (§2.1). Fix the three
   `tool_defs()` accounting call sites (§2.1 caveat) or waive in the PR.
2. `routes_misc.rs`: extract `pub(crate) fn machine_infos() -> Vec<Value>`
   from `machine_list` (`:13980-14006`); add
   `pub(crate) fn machine_is_relayed(name: &str) -> bool` (§2.5); make
   `machine_worker_path` `pub(crate)` (or move it).
3. New `src/machine_tools.rs`: `resolve_target` (§2.4: `local:` strip,
   `parse_machine_path` validators, Windows-drive rest decision, hello-home
   `~` expansion via `live_machine_hello`, plain/relative local via cwd,
   resource/external computation, `always()`), transfer guards (§2.5
   verbatim texts), `peer_copy` direct leg, chunked relay leg with temp+move
   and remove-on-move, `peer_forward`/`peer_unforward` legs.
   Register the module in `main.rs`/`lib.rs` mod list.
4. `machine_iroh.rs`/`machine_tools.rs`: relay-mode + semaphore gates
   (§2.5 table; `configured_relays()` at `machine_iroh.rs:192`).
5. `session.rs`: factor the ask block (`:3310-3351`) into a reusable helper;
   add the `machine_*` dispatch branch before `tools::execute` (`:3468`)
   implementing §2.3's sequence and §3's part shaping; skipped single-request
   derivation for `machine_*` names in the `:3298-3305` match.
6. Input validation before any ask (§1.3): required fields, `Machine.Name`
   pattern + `!= "local"` for forward ports, port `1..=65535` (`u16` parse
   still admits `0` — reject), both-local and same-environment guards.
7. Tests: unit tests beside `tools.rs` catalog tests (gate on/off via
   `visible_tool_defs` with temp config dirs); black-box
   `machine_list` + deny + ask cases per §5; chunk-size/gate tests mirroring
   upstream `tool-machine.test.ts:817-948` expectations (64 KiB public /
   256 KiB custom / 4 MiB direct) at the `machine_tools` level with fake
   drivers.
8. Waivers to record if taken: no `readAhead` pipelining (§2.5), no
   structured output on copy/move/forward (§3), Windows-drive machine rests
   unsupported (§2.4), `machine_resolve` local-alias semantics untouched.
