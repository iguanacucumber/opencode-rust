# R23-4 — `machine-workspace-routes.test.ts` assessment: fake `Workspace.Service` + shim translation, Rust legs mostly done

Round 23, subagent 4. **Docs only: this file is the only new file.**
No shim/runner/src edits this round (`routes.ts`/`fetch.ts` owned by a
parallel agent). Line numbers are as read this round from the dirty
upstream checkout at `/tmp/opencode/upstream` (`v2.5.1`/`d98c6c1` +
shim patches — re-grep anchors before implementing) and from this
repo's `src/`. Supersedes the sketch in `docs/r19-notrun.md` §3.2/§4.3
(M-L) with probed detail; verdict below narrows it to **M, no Rust
change strictly required**.

## 0. Verdict

- **Baseline (unchanged shim): 0 pass / 2 fail.** Both tests die in
  `start()` at `test/machine-workspace-routes.test.ts:52`,
  `Context.get(server.context, Workspace.Service)`, with
  `Service not found: @opencode/Workspace`, before any HTTP request
  (§4). `serveRoutes` itself succeeded (dedicated Rust spawn +
  fallback wiring completed); the fake context simply has no
  `Workspace.Service`.
- **The test does not use SdkPlugins at all.** No `ctx.*.transform`
  capture (unlike VCS `ctx.vcs.transform(editor)`). It replaces one
  global service node — `WorkspaceDriver.node.replace(...)` — and
  reads one global service, `Workspace.Service`, whose **only**
  exercised method is `create({provider})` (§2).
- **Rust HTTP legs are mostly done, but not transparently sufficient.**
  Probed live (§3): absolute read, absolute+range read, unknown-id
  404, relative-path 400s and missing-file 404 already match
  upstream byte-for-byte. Three legs need shim translation:
  (1) `~/…` home expansion (Rust registry treats `~` as the
  registered root, upstream expands to provider `home=/workspace`),
  (2) list entry paths (Rust returns host-absolute paths, upstream
  returns `<wrk_id>:/workspace/…` resource paths, asserted with
  exact `toEqual`), (3) the `broken` provider 503 (Rust registry is
  disk-only by design; `provider:"broken"` is rejected at create).
- **Recipe (§5):** lazy-extract the replaced registry in the shim
  (VCS-extract pattern, new helper in `fetch.ts`), fake
  `Workspace.Service.create` in the `serveRoutes` fixture context
  (artifact-fake pattern) backed by a shim-side per-`serveRoutes`
  registry: on first `create(provider)`, probe `connect`, materialize
  the memory tree to a temp dir, register it in Rust via
  `POST /api/experimental/machine/workspace`, return that id;
  `broken` ids are kept shim-side only. Intercept `file/read|list`
  in the fixture handler (VCS-intercept precedent, same function):
  broken → synthesized 503, disk `~/…` → rewritten to
  `:/<home>/…` before forwarding, disk list responses → path-prefix
  rewrite after forwarding. Everything else forwards untouched.
- **Evidence grade if landed: partial / bun-assisted** (like
  `provider`, `docs/r21-provider.md`): file bytes, range slicing,
  list ordering/types, unknown/relative/missing errors are Rust;
  create/materialization, `~` translation, list path strings and the
  broken 503 are shim. Strict Rust evidence already exists separately
  (`tests/official_experimental.rs:1476,1512`, unit tests in
  `src/machine_workspace.rs:400-590`).

## 1. Test anatomy (124 lines, 2 tests)

`start()` (`test/machine-workspace-routes.test.ts:15-63`) builds, per
test:

- a memory environment seeded with `/workspace/a.txt`
  (`"hello workspace"`, 15 bytes), `/workspace/dir/b.txt` (`"b"`) and
  directory `/workspace/dir/sub` (`:18-22`, via
  `Environment.makeMemoryDriver()` + `Environment.makeFiles(driver)`);
- two fake providers via `WorkspaceDriver.make` (`:23-30`), both with
  `options: { home: Effect.succeed("/workspace") }`,
  `create: () => {binding:{}}`, `suspendForIdle`/`destroy` no-ops;
  `disk.connect` returns the memory driver, `broken.connect` fails
  with `WorkspaceDriver.Error("sandbox is down")` (`:46-47`);
- `serveRoutes({...}, [WorkspaceDriver.node.replace(
  WorkspaceDriver.registryNode({disk, broken}))])` (`:31-51`) with
  `password:"secret"`, `database:{path:":memory:"}`,
  `config.content = {"experimental":{"machines":true}}`,
  `config.directory = <tmp>/config`;
- `workspaces = Context.get(server.context, Workspace.Service)`
  (`:52`) and a `request(action,file,headers)` helper hitting
  `http://opencode.local/api/experimental/machine/file/{read|list}?
  path=<file>` with `Authorization: Basic opencode:secret`
  (`:11,53-61`).

Assertion inventory → upstream mechanism → Rust status (probed §3):

| Leg (test lines) | Upstream mechanism | Rust today |
|---|---|---|
| `create({provider:"disk"})` → id (`:68,109,116`) | `Workspace.create`: `registry.get` + insert row, **no connect/provision** (`core/src/workspace.ts:652-670`) | n/a in-process; HTTP equivalent `POST …/machine/workspace` exists (§3) |
| read `<id>:/workspace/a.txt` → 200 `"hello workspace"` (`:70-72`) | `handlers/machine.ts:558-608` `fileRead` → `locate` (`:491-515`) → probe read + `serveFile` | **PASS transparent** (probed) |
| read `<id>:~/a.txt`, `Range: bytes=6-14` → 206, `content-range: bytes 6-14/15`, `"workspace"` (`:74-77`) | `resolvePrefixed` home-expands `~` → `/workspace/a.txt` (`environment/path.ts:145-168`) | **FAIL transparent**: Rust `~` = registered root → 404. PASS after shim rewrite to `:/workspace/a.txt`; range slicing itself is Rust (`serve_file`, probed on absolute path) |
| list `<id>:~/dir` → 200 exact `[{path:"<id>:/workspace/dir/sub",type:"directory"},{path:"<id>:/workspace/dir/b.txt",type:"file"}]` (`:79-86`) | `fileList` (`machine.ts:609-655`): dir-first sort (`:653`), `EnvironmentPath.resource` paths (`:647`) | **FAIL transparent** twice: `~` 404, and (absolute form probed) paths are `<id>:/tmp/…/workspace/dir/sub`. PASS after tilde rewrite + list path-prefix rewrite; ordering/types already Rust |
| read `<id>:~/missing.txt` → 404 `{_tag:"FileNotFoundError"}` (`:88-90`) | `fileErrors` maps `Environment.NotFound` (`machine.ts:525-526`) | **PASS** (`_tag` only; probed both spellings → 404 `FileNotFoundError`) |
| read `wrk_nope:/a.txt` → 404 `{_tag:"MachineNotFoundError", machine:"wrk_nope", message:'No workspace named "wrk_nope".'}` (`:104-107`) | `Environments.lookup` → `Workspace.NotFound` (`environments.ts:59-66`, `schema/workspace.ts` `NotFound.message`) → mapped at `machine.ts:487` | **PASS exact** (probed byte-identical body) |
| read `<id>:a.txt`, `<id>:./a.txt`, `<id>:C:\a.txt` → 400 `{_tag:"InvalidRequestError", field:"path"}` (`:110-114`) | `EnvironmentPath.parse` requires rooted rest (`path.ts:82-87,70-75`) → `InvalidRequestError{field:"path"}` (`machine.ts:459-462`) | **PASS exact** (all three probed 400) |
| `create({provider:"broken"})` succeeds; read+list `<broken>:~/a.txt` → 503 `{_tag:"ServiceUnavailableError", service:<brokenId>}`, message contains `"sandbox is down"` (`:116-122`) | first file op lazily connects → `WorkspaceDriver.Error` cause → `unavailable()` (`machine.ts:444-448,529-532`): `` `workspace ${id} is unavailable: ${cause.message}` `` | **FAIL transparent**: id unknown to Rust → 404, not 503. PASS only via shim intercept (§5 step 4a) |

## 2. Exact surface the test fakes (Q1)

### 2.1 What is replaced: a global registry node, not a plugin transform

`WorkspaceDriver.node.replace(WorkspaceDriver.registryNode({...}))`
(`test:44-50`). Chain, top to bottom:

- `WorkspaceDriver.node === WorkspaceProvider.node`
  (`core/src/workspace/driver.ts:101`).
- `registryNode(drivers)` maps each legacy driver through
  `toProvider` (injects a restricted `Identity.Signer`: public key +
  sign only, never the seed — `driver.ts:55-74`) and delegates to
  `WorkspaceProvider.registryNode({...})` (`driver.ts:96-99`).
- That is a global node for the single service
  `WorkspaceProvider.RegistryService`
  (`"@opencode/WorkspaceProviderRegistry"`,
  `core/src/workspace/provider.ts:73-75,84-89`) whose layer is just
  `Layer.succeed(registry(providers))`, `deps: []`.
- **Registry interface = one method:** `get(provider) =>
  Effect<Interface, ProviderNotFound>` (`provider.ts:69-71,77-82`).
  There is no `list`/`register` mutation API — "registration" is the
  plain `Record<string, Interface>` handed to `registryNode`. The
  shim therefore cannot enumerate `disk`/`broken`; it must discover
  providers lazily from `Workspace.Service.create({provider})`
  calls, which is exactly the test's only entry point. This is
  sufficient.
- **Provider `Interface`** (`provider.ts:22-65`): `options?`
  (`home`/`path`/`shell`/`rg` static `Effect`s), `create`,
  `connect`, `suspendForIdle`, `destroy`. The test's fakes stub all
  five (`test:24-30`); the shim path needs only **`options.home`**
  (resolve the `Effect` → `"/workspace"`) and **`connect`** (probe +
  obtain the `EnvironmentDriver.Driver` to materialize). `create`
  may be called for fidelity (binding `{}`) but the test's closures
  ignore inputs; `suspendForIdle`/`destroy` are never called.

**Contrast with VCS/SdkPlugins (the brief's hypothesis):** no
`SdkPlugins.Service`, no `plugin.effect(ctx)`, no
`ctx.vcs.transform(editor)` / `ctx.worktree` capture shape exists in
this file. The VCS pattern (`extractSdkPluginsVcs`,
`packages/server/src/fetch.ts:1399-1439`: build the replacement,
`Context.get(SdkPlugins.Service)`, run each plugin `effect(ctx)`
against a fake editor) is the extraction *mechanism* precedent, but
the captured object here is a compiled `RegistryService`, not
editor mutations. Likewise `rustShimRoutes`' fake
`pluginContext` (`src/routes.ts:406-425`) is irrelevant — this test
never goes through `createRoutes`/`ServerFetch.make`; it imports
`serveRoutes` from `test/fixture/routes.ts:106` directly.

### 2.2 What is read from `server.context`: `Workspace.Service.create` only

`Context.get(server.context, Workspace.Service)` (`test:52`). The
full interface (`core/src/workspace.ts:112-149`) is `create`,
`attach`, `provision`, `connect`, `exists`, `connected`,
`suspendIdle`, `destroy`. The test calls **only**
`create({provider})` (`:68,109,116`), never supplies `id`, and uses
the returned `wrk_…` id opaquely (path prefix; `service` field
equality for `broken`). Upstream semantics relied on: create does
not connect (`workspace.ts:652-670`), so `broken` create succeeds
and failure surfaces at first file op — the shim fake must preserve
that split (§5 step 2) or test 2 fails at `:116`.

Current shim context: `fakeContext()` in
`test/fixture/routes.ts:83-102` returns only
`Context.make(LocationServiceMap.Service, locations)`; per-location
contexts carry only the fake `Artifact.Service` (`:26-80`). Hence
the baseline death. Fix shape: compose the top-level context with
`Context.add(Workspace.Service, fakeWorkspace)` — precedent
`Context.make(...).pipe(Context.add(SdkPlugins.Service, ...))` in
`src/routes.ts:448-452` (`Context.add` composition at `routes.ts:371`
too). `Workspace.Service` is a global node (`workspace.ts:186-191`,
deps `[Database, KV, Identity, WorkspaceProvider]`), so one instance
per `serveRoutes` call, not per location directory.

### 2.3 The memory driver being faked

`Environment.makeMemoryDriver()` (`environment/memory.ts:26-194`):
in-process POSIX tree rooted at `/`; the `FilesImpl` overrides
(`stat/read/write/list/remove/move/mkdir/append`, `:68-165`) are
what `Environment.makeFiles(driver)` exposes (`environment/index.ts:50,104-114`;
API `environment/files.ts:24-32`). Seeded before `serveRoutes`
(`test:20-22`) and never mutated afterwards — a snapshot
materialization at first `create` is therefore complete **for this
test** (limitation noted §6). `read` follows a final symlink,
`stat` does not (`memory.ts:51,69-85`) — relevant only to the
materializer walk (§5 step 2).

## 3. Rust surface already done (Q2) + live probe

Inventory (this repo):

- Registry core: `src/machine_workspace.rs` (whole file) —
  process-global `wrk_… → PathBuf` map (`:179-198`), `create`
  (`:218-283`, `{name|id?, directory, provider?}`, provider must be
  `"disk"` `:252-260`, generated `wrk_…` id when omitted),
  `list` (`:287-293`), `get` (`:297-302`, unknown → the exact
  upstream workspace 404 via `types::machine_not_found(name, Some)`,
  `src/types.rs:1054-1060`), `resolve` (`:333-349`: unknown 404 →
  relative/`//`/NUL 400 `field:"path"` → confined, escapes 404),
  `read_workspace_file` (`:357-386`). Header `:1-10` already flags
  this file's test as class-C/ignored upstream.
- HTTP routes: registration `src/routes_misc.rs:13549-13553`;
  handlers `machine_workspace_list/create/get` (`:11513-11551`,
  `data`-wrapped, `machines_auth_gate` + `machines_gate` first);
  `machine_file_read` (`:11749-11795`, ticket/basic auth →
  `parse_machine_path` `:11569-11590` → `machine_resolve`
  `:11603-11639` workspace branch delegates to the registry);
  `machine_file_list` (`:11797-11888`, dir-first sort `:11875-11881`);
  range/conditional serving in shared `serve_file`
  (`:1292-1401`, byte-range `:1332-1383` → 206 + `content-range`).
- Startup seed (alternative registration path, §3.1):
  `src/main.rs:2096-2114` reads `machine.workspaces[]` from the
  served directory's config at boot (relative `directory` resolved
  against it) into the same global registry.
- Gates: `machines_gate` (`routes_misc.rs:11211-11220`) over
  `machines_enabled` (`:11197-11219`: `OPENCODE_FLAGS` → config
  `experimental.machines` → channel default, unset channel = on);
  password from `OPENCODE_RUST_PASSWORD` etc. (`:11224-11231`).
- Tests: unit `src/machine_workspace.rs:400-590`; integration
  `machine_workspace_routes_active` (`tests/official_experimental.rs:1476-1501`,
  config-seeded read of `/workspace/a.txt`) and
  `machine_workspace_crud` (`:1512-1581`, POST/GET workspace +
  file read + gate-off 403s). Neither asserts `~`, list paths,
  range, or broken-provider legs.

**Live probe this round** (shared server `:14395`, temp DB/dir,
`{"experimental":{"machines":true}}`, tree
`<root>/workspace/{a.txt,dir/b.txt,dir/sub/}` mirroring the test,
registered as `wrk_probe1` → `<root>`):

```
POST /api/experimental/machine/workspace {name:wrk_probe1,directory:<root>,provider:"disk"}
  -> 200 {"data":{"directory":"<root>","id":"wrk_probe1","name":"wrk_probe1"}}
POST … {provider:"broken"} -> 400 {"_tag":"InvalidRequestError","field":"provider",…}
GET  file/read path=wrk_probe1:/workspace/a.txt            -> 200 "hello workspace"
GET  file/read path=wrk_probe1:/workspace/a.txt Range:bytes=6-14
  -> 206, content-range: bytes 6-14/15, "workspace"
GET  file/read path=wrk_probe1:~/a.txt Range:bytes=6-14    -> 404 FileNotFoundError   ✗
GET  file/list path=wrk_probe1:~/dir                       -> 404 FileNotFoundError   ✗
GET  file/list path=wrk_probe1:/workspace/dir
  -> 200 [{"path":"wrk_probe1:/tmp/…/workspace/dir/sub","type":"directory"},
          {"path":"wrk_probe1:/tmp/…/workspace/dir/b.txt","type":"file"}]           ✗ path shape
GET  file/read path=wrk_nope:/a.txt
  -> 404 {"_tag":"MachineNotFoundError","machine":"wrk_nope",
          "message":"No workspace named \"wrk_nope\"."}                              ✓ exact
GET  … path=wrk_probe1:a.txt | ./a.txt | C:\a.txt (×3)      -> 400 InvalidRequestError field:path ✓
GET  … path=wrk_probe1:~/missing.txt ,
     path=wrk_probe1:/workspace/missing.txt                -> 404 FileNotFoundError      ✓ (_tag)
```

So: **translating fake drivers into the Rust registry is necessary
but not sufficient** — with a naive materialization (`<root>` =
mirror of env `/`), 5 of 8 leg groups pass and the `~`, list-path
and broken legs fail. The three gaps are all shim-translatable
without Rust changes (§5); the cleaner long-term Rust fixes are
listed in §6 but are **not** required for this test to pass.

### 3.1 Materialized-config seeding vs `POST` registration

The brief's alternative — write `machine.workspaces` into the
dedicated server's config so `main.rs:2099-2112` seeds at startup —
is viable but strictly worse here:

1. `serveRoutes` spawns the dedicated Rust **before** anything else
   (`test/fixture/routes.ts:116-131`); config seeding is read once
   at boot. It would require reordering extract+materialize+
   config-write ahead of `spawnDedicatedRust` and merging into the
   snapshot logic of `materializeContentIntoDirectory`
   (`fetch.ts:141-182`) — noting the fixture path currently does
   not materialize `config.content` at all (no call in
   `fixture/routes.ts`; the `experimental.machines:true` leg
   currently passes only via Rust's channel-default-on).
2. The shim must pre-generate the `wrk_…` id either way (seed
   entries carry `name`), so nothing is saved vs `POST {name}`.
3. `broken` cannot be seeded or POSTed (provider≠`"disk"` → 400,
   `machine_workspace.rs:256`) — it needs the shim intercept
   regardless.
4. `POST` at `create()` time works for both the dedicated spawn
   and the shared-`RUST_TEST_URL` fallback, needs only the
   `options.password` already in the `serveRoutes` closure for
   the auth gate (`routes_misc.rs:11525-11529`), and mirrors
   upstream `create` timing (registration happens at create, file
   ops later).

**Recommendation: register via `POST`, not config seeding.**

## 4. Baseline run (Q3)

Single-file run against a shared Rust server on the brief's port
14395 with a temp DB, mirroring `scripts/upstream-c.sh`'s per-file
pattern (fresh DB, `nice -n 10 bun`, `RUST_TEST_URL`/`RUST_BIN`
env) — the file is not yet in the runner's `FILES` list, so the
runner itself rejects it (`upstream-c.sh` unknown-file exit 2):

```
TMP=$(mktemp -d /tmp/opencode/r23-workspace-XXXXXX)
OPENCODE_RUST_PORT=14395 OPENCODE_RUST_HOST=127.0.0.1 \
OPENCODE_RUST_DIRECTORY=$TMP OPENCODE_RUST_DB=$TMP/opencode-rust.db \
  nice -n 10 target/debug/opencode-rust &
cd /tmp/opencode/upstream/packages/server
RUST_TEST_URL=http://127.0.0.1:14395 \
RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust \
RUST_SHIM_TRUST_PEER=1 \
  nice -n 10 bun run ../core/script/test.ts test/machine-workspace-routes.test.ts
```

Result: `0 pass / 2 fail`, `Ran 2 tests across 1 file [788ms]`,
exit 1. **First failure line** (both tests, identical):

```
(fail) reads and lists a workspace's files through the machine file routes
error: Service not found: @opencode/Workspace
(fail) refuses unknown workspaces, relative paths and a provider that cannot connect with declared errors
error: Service not found: @opencode/Workspace
```

i.e. `test:52` inside `start()`, reached via `it.live` →
`start()` (`test:65-67,94-96`); no HTTP assertion on either leg
executes. Shared-server log shows only the startup line — the
dedicated spawn inside `serveRoutes` either succeeded or fell back
silently, but the test never gets far enough to depend on it.
Binary note: no cargo was run this round; `target/debug/
opencode-rust` was rebuilt by a parallel agent at 12:23 under flock
during assessment, and the workspace-relevant sources
(`machine_workspace.rs` 09:55, `main.rs` seed block 12:18) predate
it — the only post-binary source delta is an unrelated voice hunk
in `routes_misc.rs`. Logs retained at
`/tmp/opencode/r23-workspace-RC90oz/{bun,server}.log`; probe logs at
`/tmp/opencode/r23-wsprobe-SH6EQO/`.

## 5. Implementation recipe (for the routes.ts/fetch.ts owner)

Placement decision: helpers in `fetch.ts`, fake service + handler
intercepts in `test/fixture/routes.ts` (`serveRoutes`), because
that is this test's entry point and the closure already owns
`base`, `directory`, `options.password`, and the VCS-intercept
precedent (`fixture/routes.ts:132-151`). Do **not** also hook
`rustShimRoutes` (`src/routes.ts:207`)/`createRoutes`
(`src/routes.ts:456-463`) for this file — unexercised here.

### Step 1 — `fetch.ts`: extract the replaced workspace registry

Mirror `sdkPluginsReplacement`/`extractSdkPluginsVcs`
(`fetch.ts:1392-1439`) and the `findReplacement` helper:

```ts
import { WorkspaceDriver } from "@opencode/core/workspace/driver"
import { WorkspaceProvider } from "@opencode/core/workspace/provider"
// in an `extractWorkspaceDrivers(overrides)` helper:
const replacement = findReplacement(overrides,
  (view) => view.source === WorkspaceDriver.node) // === WorkspaceProvider.node
if (!replacement) return undefined
return Effect.runPromise(Effect.scoped(Effect.gen(function* () {
  const context = yield* Layer.build(LayerNode.compile(replacement.target))
  return Context.get(context, WorkspaceProvider.RegistryService)
})))
```

The registry layer is `Layer.succeed` with no deps
(`provider.ts:84-89`), so the built `Registry` (`{get}`, plain
functions) safely outlives the scope — same as the VCS providers map
returned after `Effect.scoped` (`fetch.ts:1405-1438`). Export also a
`jsonResponse`-equivalent if the fixture needs one (the existing
`jsonResponse` at `fetch.ts:505-506` is module-private; the fixture
can construct `new Response(JSON.stringify(...), {status, headers})`
per `src/routes.ts:331-334`).

### Step 2 — `fixture/routes.ts`: shim-side registry state + fake `Workspace.Service`

Create the state **inside `serveRoutes` before `fakeContext()`**
(currently `:110`), and pass it into the context builder (the
artifact fake resolves its live map per call for the same
not-yet-loaded reason, `fixture/routes.ts:28-32`; here closure
sharing makes that unnecessary, but keep resolution lazy anyway):

```ts
interface ShimWorkspace {
  readonly provider: string
  readonly home: string               // resolved options.home, default "/"
  readonly kind: "disk" | "broken"
  readonly root?: string              // materialized temp dir (disk only)
  readonly error?: string             // connect failure message (broken only)
}
const workspaceState = {
  registryPromise: undefined as Promise<Registry> | undefined, // lazy extract
  byProvider: new Map<string, string>(),   // provider -> wrk id (upstream create cache)
  byID: new Map<string, ShimWorkspace>(),
}
```

Fake service (`Workspace.Service.of({...})`, interface
`core/src/workspace.ts:112-149`); only `create` is real, the rest
die with the artifact fake's `unavailable` (`fixture/routes.ts:42,63-70`):

```ts
create: (input) => Effect.promise(() => ensureWorkspace(input))
```

`ensureWorkspace({id?, provider})` (test never passes `id`; if
present, mirror upstream same-id/same-provider cache,
`workspace.ts:657-667`):

1. Cache hit on `byProvider` → return existing id.
2. `registry = await (workspaceState.registryPromise ??= extract…())`;
   `provider = await Effect.runPromise(registry.get(name))`
   (`ProviderNotFound` propagates — matches upstream `create`).
3. `home`: `provider.options?.home` run via
   `Effect.runPromise(...pipe(Effect.option))`, default `"/"`.
   (Upstream fallback chain: provider options → live environment
   options → cached, `workspace.ts:702-726`; test always sets it.)
4. Generate `id = input.id ?? "wrk_" + token` (any
   `wrk_[A-Za-z0-9_-]+` satisfies Rust `is_valid_workspace_id`,
   `machine_workspace.rs:51-54`; reuse the `randomToken` shape at
   `fetch.ts:797-805`).
5. Dummy `Signer` for the provider calls (test closures ignore it;
   shape `core/src/machine/identity.ts:30-33`):
   `{ publicKey: () => Effect.succeed(new Uint8Array(32)),
      sign: () => Effect.succeed(new Uint8Array(64)) }`.
6. Probe connect under a scope:
   `await Effect.runPromise(Effect.scoped(provider.connect({
     workspaceID: id, binding: {}, saveBinding: () => Effect.void,
     hostIdentity: dummy })))`
   (optionally `provider.create({workspaceID:id, hostIdentity:dummy})`
   first for its `binding`; test `create` ignores input,
   `test:26`). Capture the outcome with `Effect.result`/`exit` —
   do **not** throw on failure here (see 7).
7. **Connect failed** → store
   `{kind:"broken", home, error: causeMessage}` where
   `causeMessage` is the `WorkspaceDriver.Error.message`
   (`schema/workspace.ts` `ProviderError.message?`) if present.
   Return `id` (upstream create never connects). Do not register
   in Rust.
8. **Connect succeeded** → materialize: `files =
   Environment.makeFiles(driver)`; walk `/` recursively
   (`files.list`/`stat`/`read`, `files.ts:24-32`) into
   `root = await fs.mkdtemp(join(os.tmpdir(),
   "opencode-rust-shim-workspace-"))` (precedent
   `fetch.ts:195`, `src/routes.ts:218`). Mirror directories/files
   byte-for-byte (test tree has no symlinks; `stat` reports symlink
   type without following — note §6). Then register:
   `POST ${base}/api/experimental/machine/workspace`
   `{name:id, directory:root, provider:"disk"}` with
   `authorization` iff `options.password` (construction precedent
   `fetch.ts:405-407`); expect 200, use returned `data.id`.
   Store `{kind:"disk", home, root}`; return id.

Attach it at the top level of `fakeContext`:
`Context.make(LocationServiceMap.Service, locations)
.pipe(Context.add(Workspace.Service, fakeWorkspace) as …)`
(`src/routes.ts:448-452` precedent), threaded the shared
`workspaceState`. Other methods
(`attach/provision/connect/exists/connected/suspendIdle/destroy`)
= `Effect.die(new Error("Workspace is not available in the Rust shim"))`
per the artifact fake — none are exercised by this test.

### Step 3 — `fixture/routes.ts` handler: tilde rewrite + broken 503 + list rewrite

In the `handler` closure (`fixture/routes.ts:136-151`), before
`rustForwardTo(base, request)`, for
`GET /api/experimental/machine/file/{read,list}` only:

1. Parse `path` query param; split at the first `:`; look the
   prefix up in `workspaceState.byID`.
   - **Not found** (incl. `wrk_nope`) → forward untouched. Rust
     answers the exact 404 / 400s (§3).
   - **Rest not rooted** (does not start with `/`, and is not `~`
     or `~/…` — mirroring upstream `parse` rooted check,
     `path.ts:70-87` + handler `machine.ts:451-464`) → forward
     untouched; Rust `parse_machine_path` returns the exact 400.
     This ordering matters: relative-on-broken must stay 400, not
     503 (untested, but free to get right).
2. **`broken` + rooted rest** → synthesize, status 503:
   `{_tag:"ServiceUnavailableError", service:id,
     message:`workspace ${id} is unavailable: ${error}`}`
   (template `machine.ts:444-448`; test asserts `_tag`, `service`,
   and message *contains* `"sandbox is down"`). Do not forward.
3. **`disk` + `~`/`~/…` rest** → rewrite the query param to
   `${id}:${home}${rest.slice(1)}` (`~/a.txt`→`:/workspace/a.txt`,
   bare `~`→`:${home}`) and forward the rebuilt `Request`
   preserving method/headers (incl. `Range` and `authorization`).
   Absolute rests forward as-is. (Side effect: a missing-file
   error body will name the rewritten path; test asserts only
   `_tag` there — acceptable, §6.)
4. **`disk` list + Rust 200** → post-process the forwarded
   response: parse JSON, map each `data[].path` by stripping the
   `${id}:${root}` prefix to `${id}:` (entry
   `<id>:<root>/workspace/dir/sub` → `<id>:/workspace/dir/sub`),
   rebuild the `Response` without `content-length` (precedent
   `src/routes.ts:309-319`). Rust's dir-first ordering is already
   upstream-equal (`routes_misc.rs:11875-11881` vs
   `machine.ts:653`) and survives the common-prefix rewrite.

Alternative placement (not both): a `handleWorkspaceRequest`
inside `rustForwardTo` next to the artifact hook
(`fetch.ts:481-500,497`), which would need a **global id-keyed**
`Map<wrkId, ShimWorkspace>` (file requests carry no
`location[directory]`/directory header to key by, unlike artifacts
`fetch.ts:1153-1163`). The fixture placement is preferred: state,
`base` and password are already in closure scope, and it follows
the in-function VCS intercept precedent exactly.

### Step 4 — Runner acceptance (separate change, owner: runner)

Add `machine-workspace-routes` to `FILES` in
`scripts/upstream-c.sh` (currently 10 files; the filter rejects
unknown names with exit 2). Acceptance:
`scripts/upstream-c.sh machine-workspace-routes` → expected
**2 pass / 0 fail**. Note the runner's shared port is 14321; the
test spawns a dedicated Rust per `start()` anyway (`directory` +
scope, `fixture/routes.ts:113-131`), so 14395 was baseline-only.
No `RUST_SHIM_PROCESS` involvement (C runner clears it).

## 6. Limitations, risks, optional Rust follow-ups

- **Snapshot, not live:** materialization copies the memory tree
  once at first `create`. Upstream's lazy connect would observe
  later mutations of the memory driver; this test mutates nothing
  after seeding (`test:20-22` precedes `serveRoutes`). Any future
  write-leg test needs re-materialization or a live proxy — out of
  scope, and the reason this stays "partial".
- **Symlinks/hard metadata:** materializer handles file/dir only;
  memory `stat` does not follow the final symlink and the Files API
  has no readlink — symlink entries (absent here) would be
  skipped/mirrored wrongly. mtimes are fresh-copy times, so Rust
  etag/`last-modified`/`If-Range` behavior differs from upstream;
  assertions here cover only status, `content-range`, body and
  list JSON — all safe.
- **Gate fragility (pre-existing, not this shim's doing):** the
  fixture path never materializes `config.content`, so
  `experimental.machines:true` reaches the dedicated Rust only via
  the channel-default-on (`routes_misc.rs:11205-11208`). If a
  future runner exports `OPENCODE_FLAGS=-machines`, every leg
  403s. Optional hardening by the owner: materialize content in
  `serveRoutes` like `src/routes.ts:220-223` — flag, don't assume.
- **Rewritten error text:** missing-file bodies after a tilde
  rewrite carry the expanded path (`:/workspace/missing.txt`)
  instead of the typed `~/missing.txt`. Only `_tag` is asserted;
  a strict grader would want the Rust-side home-aware fix below.
- **Optional Rust parity fixes** (would let the shim drop steps
  3.3/3.4; not required, not this round): (a) home-aware `~` in
  `machine_workspace::resolve` (`machine_workspace.rs:342-344`
  currently strips `~` to the root) by storing a home subpath per
  workspace; (b) env-relative list paths for the workspace prefix
  in `machine_file_list` (`routes_misc.rs:11869-11871` formats the
  host path). The `broken` 503 has no Rust form by design
  (disk-only registry, `machine_workspace.rs:1-10`) and stays
  shim-synthesized under any variant.

## 7. Verification checklist for the implementer

1. `scripts/upstream-c.sh machine-workspace-routes` → 2/0
   (after Step 4; before it, expect the exit-2 unknown-file).
2. Test 1 legs: absolute read 200 exact bytes; tilde range read
   206 + `content-range: bytes 6-14/15` + `"workspace"`; tilde
   list 200 exact two-entry array (dir first, `<id>:/workspace/…`
   paths); tilde missing read 404 `FileNotFoundError`.
3. Test 2 legs: `wrk_nope` 404 exact body; three relative forms
   400 `field:"path"`; broken read **and** list 503 with
   `service` = created broken id and message containing
   `"sandbox is down"`.
4. Regression: `scripts/upstream-c.sh` full set still green
   (fixture `fakeContext` change is additive; ensure the
   `Context.add` cast doesn't disturb the Artifact location fake,
   `fixture/routes.ts:83-102`), and
   `machine_workspace_routes_active`/`machine_workspace_crud`
   in `tests/official_experimental.rs` unchanged.
5. Record the evidence grade as partial/bun-assisted in
   `docs/UPSTREAM-TESTS.md` when the runner row flips — the
   `broken` and tilde/list-path legs are shim-served (§0).
