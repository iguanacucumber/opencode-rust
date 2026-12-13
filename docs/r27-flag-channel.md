# R27-6 — `flag-channel.test.ts` assessment: wire legs vs in-process graph

Docs only; no code edits, no builds (existing `target/debug/opencode-rust`
only). Upstream file read at
`/tmp/opencode/upstream/packages/server/test/flag-channel.test.ts`
(126 lines, 2 tests). Prior assessments this refines, not replaces:
`docs/r5-flag-notes.md:117-119`, `docs/r10-cclass.md:143`,
`docs/r18-createroutes.md:166,179-188,205`, `docs/r26-remaining.md:137`.

## 0. Verdict

- **The file makes zero HTTP requests.** It builds
  `createEmbeddedRoutes` (`:50-71`) only to obtain the Effect service
  graph, then drives `Session.Service` / `Database.Service` directly
  (`:73-105`). There is no `GET /api/experimental/flag` leg to port.
- **Keep NOT-RUN** (`scripts/official-full.sh:77`). The current shim
  already refuses it honestly: `createEmbeddedRoutes` forwards to Rust
  only with no replacements (`routes.ts:882`,
  `overrides.length === 0 && !instances`); this file passes four, so the
  upstream graph runs. No runner change wanted.
- Two of its substitutions **are** translatable to spawn env, exactly
  like `flag.test.ts` (`docs/r10-cclass.md:144`): `app.channel` →
  `OPENCODE_RUST_CHANNEL`, and `Flag.Overrides` → `OPENCODE_FLAGS`.
  Both are already implemented in the shim for the no-replacements path
  and are blocked here solely by the four Layer replacements.
- The actual subject — channel-default `media_blob` changing *stored
  bytes* (blob row + `media:<hash>` ref vs inline `data`) — has a Rust
  divergence underneath: Rust prompt ingestion externalizes
  attachments **unconditionally**, and the Rust `media_blob` read gate
  is config-only (no channel default). A wire analogue therefore needs
  a Rust evidence test plus a gating fix, not a shim translation (§5).

## 1. What the upstream test asserts

`runChannel(channel)` (`:32-108`) runs one scenario per test:

| Leg | Lines | Kind |
|---|---|---|
| `App.Service == {name:"opencode", version:"test", channel}` from built context, and again via `locations.get(session.location)` | `:76,85-89` | in-process service read |
| `sessions.create({agent:"build", model, location})` | `:78-83` | in-process |
| `llm.push(TestLLM.text("done","text_1"))`, `sessions.prompt({text:"store image", files:[{uri:"data:image/png;base64,…", name:"shot.png"}]})`, `sessions.wait` | `:91-98` | in-process, scripted LLM |
| `db.select({hash}).from(BlobTable)` → dev `[{hash: pngHash}]`, latest `[]` | `:100,112-124` | direct DB rows |
| `SessionMessageTable` row `files` → dev `{uri: SessionStored.ref(pngHash), mime, name, source:{type:"inline"}}`, latest `{data: pngBase64, mime, name, source:{type:"inline"}}` | `:101-107,114,123` | direct DB rows |

`pngHash = SessionBlob.hashBytes(decoded png)` (`:29-30`).
`Flag.Overrides` is provided as **`undefined`** for both runs (`:108`) —
i.e. "no env override, isolate the channel default", not a per-test
variation. Upstream mechanism: `session/blob.ts:326-335`
(`externalizePayload` returns input unchanged when the flag is off;
when on, inserts blob rows and rewrites files to refs), flag read via
`Flag.enabled("media_blob")` resolved for the session's location
(`blob.ts:260-281`).

## 2. Baseline (measured this round, no build)

Existing binary on shared port 14385, temp DB/dir under
`/tmp/opencode/r27-flag-channel/`, then one bun run of the single file
(`bun run ../core/script/test.ts test/flag-channel.test.ts`, cwd
`packages/server`, `RUST_TEST_URL=http://127.0.0.1:14385`):

```text
2 pass / 0 fail, 6 expect() calls, Ran 2 tests across 1 file
```

**Vacuous for Rust.** The `routes.ts:882` gate sends this file to the
real upstream graph; the Rust server is never contacted (an accidental
first launch with a bad binary path — nothing listening on 14385 —
passed identically, confirming Rust is not in the loop). Do not credit
this as Rust evidence; it only reproduces upstream's own green.

Predicted first failure if the gate were bypassed without adding
services: `runChannel:73`, `Context.get(context, Session.Service)`
throws (service not found) — the shim context (`routes.ts:839-847`)
provides only `HttpRouter`, `CodeModeApi`, `LocationServiceMap`,
`SdkPlugins`, `Mcp`, `Tool`, `McpTool`, `LocationLifecycle`. Not
measured (forcing it needs a harness edit outside this doc's scope);
`App.Service` at `:76` would be the next wall.

## 3. Wire legs that exist

### 3.1 `GET /api/experimental/flag` — real, but cannot see `media_blob`

Rust serves it via `feature_flags_response` (`src/routes_misc.rs:61-69`
→ `src/config.rs:692-699`), channel from `OPENCODE_RUST_CHANNEL` else
`RUST_SHIM_CHANNEL` else `dev` (`config.rs:474-488`), resolution in
`resolve_feature_flags` (`:554-579`). Measured on 14385 (temp DB,
`OPENCODE_FLAGS=`):

```text
unset channel:        {"location":{"directory":"…"},"data":{"full_codemode":true,"mcp_apps":true,"env_secrets":false}}
OPENCODE_RUST_CHANNEL=latest:
                      {"location":{"directory":"…"},"data":{"full_codemode":false,"mcp_apps":false,"env_secrets":false}}
```

Exact upstream UI key order preserved by the typed response
(`FeatureFlagData`, `config.rs:589-614`). **Limit:** `media_blob` is a
registry key (`config.rs:419`) but not a UI key (`FLAG_UI_KEYS`,
`:444` — only `full_codemode`, `mcp_apps`, `env_secrets`, matching
upstream `ConfigFlag.ui`). The endpoint therefore proves the *channel
translation* (dev defaults on, latest off, via the UI proxies) but is
blind to `media_blob` itself: identical shape either way. This is the
same leg `flag.test.ts` already covers green; it adds nothing about
blob storage.

### 3.2 HTTP session-prompt leg — closest behavioural analogue, with divergences

A rewritten black-box scenario (create session in a temp location,
prompt with the png file, poll messages, `GET
/api/experimental/media/{sha256}`) is the only wire shape that touches
the asserted behaviour. Rust pieces exist: prompt externalization
(`src/main.rs:970`, `src/session.rs:2163-2253` — decodes `data:` URIs,
sha256, `put_blob`, emits `media:<hash>` parts), capability-gated ref
reads (`X-OpenCode-Capabilities: experimental-media-uri` +
`wants_media_refs`, `main.rs:824`; covered by
`tests/official_events.rs:2551,2632`), referenced-only media serving.
But three divergences block parity with the upstream asserts:

1. **Storage is unconditional in Rust.** `session_prompt` always calls
   `externalize_attachments` (`main.rs:968-971`); no flag check in
   `externalize_attachments` itself. Upstream latest stores *no* blob
   row and keeps `{data}` inline (`blob.ts:329`). Rust flag-off still
   writes the blob + ref; only read-side hydration hides it. So
   "latest ⇒ `blobs == []`" has no Rust wire equivalent today, and
   `GET /api/experimental/media/{hash}` serves 200 in both Rust modes
   once a prompt referenced it (`official_events.rs:2627-2630` notes
   this explicitly).
2. **The Rust read gate ignores channel and env.** `experimental_media_blob`
   (`config.rs:5097-5110`) = `OPENCODE_RUST_MEDIA_BLOB` override, else
   merged raw config only; its own doc (`:5090-5096`) states it does
   not apply `OPENCODE_FLAGS`, `all_flags`, or the channel default.
   Upstream dev ⇒ on by default (`media_blob` is not opt-in-only,
   `config.rs:449`); Rust dev with no config ⇒ gate off — while the
   blob is stored anyway (point 1). Full resolution already exists in
   `resolve_feature_flags` but `experimental_media_blob` does not use it.
3. **`App.Service` has no wire analogue.** Rust `GET /api/info`
   (`main.rs:143-161`) returns `{version, pid, hostname, urls, paths,
   capabilities}` — no `name`, no `channel` (`version` rides
   `OPENCODE_RUST_VERSION`, shim `fetch.ts:337`). The `:76/:85-89`
   asserts are in-process only; adding `channel` to `/api/info` would
   be divergent surface for no product need.

## 4. Substitution map — env/config vs structural

| Upstream substitution | Translation in shim | Verdict |
|---|---|---|
| `app: {channel, version:"test"}` option (`:53`) | `routes.ts:281` passes `options.app?.channel` to `spawnDedicatedRust` → `OPENCODE_RUST_CHANNEL` (`fetch.ts:334`); `version` → `OPENCODE_RUST_VERSION` (`fetch.ts:337`). Rust: `flag_channel()` `config.rs:484-488`. | **Env — done.** Same as `flag.test.ts`. Blocked here only by the `:882` overrides gate. |
| `Flag.Overrides` = `undefined` (`:108`) | `serviceOption` → Some(undefined) → `""` (`routes.ts:274-275`; identical in `fetch.ts:2049-2054`) → `OPENCODE_FLAGS=""` on the dedicated spawn (`fetch.ts:336`), clearing inherited harness env — upstream resolve semantics. | **Env — done.** String channel already proven by `flag.test.ts` overrides cases. Caveat: shared-server fallback (no dedicated spawn) inherits process env instead; not this file's path (shim always mkdtemps a directory, `routes.ts:241-248`). |
| `Global.node.replace(tempGlobalLayer)` (`:60`) | Partially: dedicated spawn dir is mkdtemp (`routes.ts:247`), harness isolates `HOME`/`XDG_*` (`core/script/test.ts:26-38`); Rust global config follows `resolved_global_config_dir()` heuristic. Session location itself is a separate `tmpdirScoped` (`:34`). | **Spawn-dir/env — incidental.** Nothing asserts `Global` directly; no service fake needed if a wire rewrite keeps locations in temp dirs. |
| `aiClient.replace(TestAI.layer(llm))` (`:61`) + `llm.push(text)` (`:91`) | None. Scripted in-process LLM that completes the turn (`sessions.wait`, `:98`). | **Structural.** Rust `session_prompt` spawns real provider execution (`main.rs:983-989`); a shim fake answering the turn would be the SUT. (`resume:false` defers execution but changes stored-message timing vs upstream `wait`.) |
| `SessionRunnerModel.node.replace({select: fail, resolve: succeed(model)})` (`:62-67`), model built `:37-48` | None. | **Structural.** Model selection/resolution is replaced wholesale; no env equivalent. Wire rewrite would need a real configured provider/model, losing determinism. |
| `Image.node.replace(imagePassthrough)` (`:68`; `core/test/lib/image.ts:5-7` mock `normalize = identity`) | No env knob — but none needed: Rust ingestion does no resize/re-encode at all (decode → sha256 → store as-is, `session.rs:2196-2219`), so passthrough is already Rust's behaviour for this png. | **Vacuous/no-op on the wire path.** Cannot be "translated"; simply unnecessary. (Diverges from upstream only if a future Rust normalize step lands.) |
| `database:{path:":memory:"}` (`:54`), `config:{project:false,claude:false}`, `models/fs` off (`:55-57`) | `:memory:` → no path → dedicated temp DB file (`routes.ts:269-273`); the boolean flags have no spawn env and are dropped. | **Partial.** Temp-DB isolation yes; the rest is upstream-boot config with no wire meaning. Note: `:memory:` DB asserts (`db.select` on `BlobTable`) have no HTTP equivalent at all — only a Rust-native test reading its own temp DB file could check rows. |

Summary: **2 env-translatable channels** (`app.channel`,
`Flag.Overrides`) — both already implemented for `flag.test.ts` —
**1 vacuous** (`Image`), **1 incidental** (`Global`), **2 structural**
(`TestAI`/`aiClient`, `SessionRunnerModel`), plus DB-row asserts with
no wire shape.

## 5. Recipe

1. **Leave the upstream file NOT-RUN.** Do not add it to
   `upstream-b.sh`/`upstream-c.sh` FILES, and do not lift the
   `routes.ts:882` gate for it. A service-graph shim (fake
   `Session`/`Database`/`App` proxying to Rust HTTP) is priced L and
   rejected as evidence: the fakes would *be* the SUT
   (`docs/r18-createroutes.md:205,215-219`; `docs/r26-remaining.md:137,248`).
2. **Cheapest honest Rust evidence = a Rust-native ported test**
   (in `tests/official_events.rs` style, which already covers the
   config-driven media legs at `:2551,2632`), *not* the upstream file:
   two servers (`OPENCODE_RUST_CHANNEL=dev` / `=latest`,
   `OPENCODE_FLAGS=`, temp DBs), assert (a) the §3.1 flag-endpoint
   defaults, and (b) the prompt→media leg below. This covers the
   channel-default semantics this file exists to pin.
3. **Rust prerequisite (structural, owned separately):** make
   `experimental_media_blob` (`config.rs:5097`) resolve through
   `resolve_feature_flags` (channel + `OPENCODE_FLAGS` + config +
   `all_flags`), keeping `OPENCODE_RUST_MEDIA_BLOB` authoritative
   above on-disk config — it exists for `media.test.ts` config-content
   materialization (`fetch.ts:339,2070-2075`) and its precedence vs
   `OPENCODE_FLAGS` must be decided explicitly. Then gate blob storage
   in the prompt path on the resolved flag (upstream
   `blob.ts:329` shape), auditing the existing flag-off expectations
   that currently assume unconditional externalization
   (`official_events.rs:2627-2630`, `session.rs:2163` tests) — that
   audit is the real cost, not the flag call.
4. **Wire asserts for the ported test:** create session in a temp
   location with no `experimental` config; prompt
   `files:[{uri:"data:image/png;base64,…", name:"shot.png"}]` (Rust
   accepts `data:` in `uri`, `session.rs:2196-2199`); poll messages.
   Dev: capability-header read shows `media:<sha256(png)>` ref (or
   stored-row check in the Rust-native harness), `GET
   /api/experimental/media/{hash}` 200 with exact png bytes.
   Latest: inline `data` form, media GET 404. Compute the expected
   hash via `storage::sha256_hex` in-test rather than trusting the
   upstream literal.
5. **Skip:** the `App.Service` `{name,version,channel}` asserts (no
   wire analogue, §3.2.3) and any `Image`/`Global` translation (§4).
   Note both as intentional non-coverage in the ported test header.

## 6. Ledger agreement

Consistent with `r5-flag-notes.md:117-119` (C, direct-graph asserts),
`r10-cclass.md:143` (No) vs `:144` (`flag.test.ts` Yes† via the same
two env channels), `r18-createroutes.md:166,179-188,205` (rank 7,
untranslatable; "never uses HttpRouter"), and
`r26-remaining.md:137` (defer, L). New this round: the measured §3.1
responses, the unconditional-externalization + config-only-gate Rust
divergences (§3.2), and the per-substitution verdicts (§4) — in
particular that `Image` passthrough needs no translation because Rust
never normalizes on this path.
