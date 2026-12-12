# Round 6 subagent 22/24 — machine ops: honest local semantics (docs only)

Scope: design only, no `src/` edits. Question: ops under `/api/experimental/machine*`
describe **remote workers** reached over Iroh/WebSocket links. This server has no
workers, no Iroh binding, no link handshake. What subset can be implemented
locally with truthful semantics, and what must stay shape-only / unimplemented?

## 0. Decision in one paragraph

Implement the store + self-serving subset (all in `src/routes_misc.rs`, mirroring
existing in-file patterns):

- `MACHINES` in-memory store (name → record). Boot state: empty, so `list`
  returns `{data: []}` and every machine-scoped op 404s until a client adds one.
- `machine.add` validates and upserts a record, mints a pending invite, returns
  the spec `Machine.Invite` shape whose `join` is **unusable** (no link route
  redeems it — documented deviation, §5).
- `machine.remove` deletes the record (204) or 404s.
- `machine.update` on a known local machine returns the spec offline shape
  (503 `ServiceUnavailableError{service:name}`) — there is no worker to ask.
  Unknown → 404. The success shape is never produced locally.
- `machine.file.ticket` mints a credential-free read URL for one exact machine
  path: **multi-use, 1 h TTL, store-based** `ticket_…` id (upstream is stateless
  HMAC — §4.6 for the deviation and why store-based is the minimal local form).
  Minting does **not** require the machine to exist or a file to exist.
- `machine.file.read` / `machine.file.list` serve **only** when the path prefix
  is a locally registered machine name, and then only the server's own directory
  (`AppState.directory`, existing `confine()`), i.e. a registered name is an
  alias environment for this server. Unknown machine/workspace prefixes → 404
  `MachineNotFoundError`; this is a deliberate local extension (upstream would
  503 a registered-but-unpaired machine and 400 the literal prefix `local`).

Everything else — the WebSocket `machine.link`, Iroh dialing, real remote file
serving, worker self-update — is **needs-remote-transport** and stays stubbed.

Alternatives considered and rejected are in §6.

## 1. Evidence base

### 1.1 Spec (`docs/spec/openapi.json`, 8 machine ops)

| Op | Request | Success | Declared errors |
|---|---|---|---|
| GET `/api/experimental/machine` (`machine.list`) | — | `{data: Machine.Info[]}` | 400, 401, 403 |
| POST `/api/experimental/machine` (`machine.add`) | `Machine.AddPayload{name, reach[], replace?}` | `{data: Machine.Invite}` | 400, 401, 403, 404, 409 |
| GET `/api/experimental/machine/link` (`machine.link`) | WS upgrade | `boolean` (protocol) | 400, 401 |
| DELETE `/api/experimental/machine/{name}` (`machine.remove`) | path `name` | 204 | 400, 401, 403, 404 |
| POST `/api/experimental/machine/{name}/update` (`machine.update`) | `Machine.UpdatePayload{version?, mode?: drain\|force}` | `{data: Machine.UpdateResult}` | 400, 401, 403, 404, 409, 503 |
| POST `/api/experimental/machine/file/ticket` (`machine.file.ticket`) | `?path=` (required!) | `{data: Machine.FileTicket{url, expires?}}` | 400, 401, 403 — **no 404** |
| GET `/api/experimental/machine/file/read` (`machine.file.read`) | `?path=` required, `?ticket=` optional | `application/octet-stream` | 400, 401, 403, 404 (`MachineNotFoundError\|FileNotFoundError`), 409, 503 |
| GET `/api/experimental/machine/file/list` (`machine.file.list`) | `?path=` required | `{data: Machine.FileEntry{path,type}[]}` | 400, 401, 403, 404 (same `anyOf`), 409, 503 |

Schemas that matter:

- `Machine.AddPayload`: `name` + `reach` **required**; `reach[]` items are
  `Machine.Reach{type:"url", url}` only; `replace` optional `boolean|null`.
- `Machine.Invite{name, join, expires, reach[]}` — all required. `reach` items
  may also be `{type:"iroh", relays?[]}` (server-appended upstream).
- `Machine.Info{id, status}`; `status` discriminated:
  `unpaired` | `offline` | `online{os, arch, version?, connection?}` |
  `incompatible{reason}`. `connection` and `version` are optional on `online`.
- `MachineNotFoundErrorEncoded{_tag, machine, message}` (exact, no extras).
- `Machine.FileTicket{url, expires?}` — `expires` ms epoch, omittable.
- `Machine.FileEntry{path, type: file|directory}` — `path` is the full
  machine-prefixed resource path.

Op descriptions (load-bearing): every op is "Behind the machines flag";
ticket: *"A path that is not a machine path is a 400; the machine need not be
online… valid for an hour, across any number of range requests, for that exact
path only"*; read: *"a ticket that is invalid, expired or for another path a
401; a file the machine may not open a 403; an unknown machine or workspace or
a missing file a 404; any other refusal a 409; an offline machine a 503"*
(`service` = machine/workspace id).

### 1.2 Upstream handler (`packages/server/src/handlers/machine.ts`, skimmed in full)

- **Flag gate** (`requireEnabled`, :403): flag off → every HTTP machine op 403
  `ForbiddenError{"Machines are disabled; enable experimental.machines"}`.
  The link route separately returns an **empty 404** when flag off or the
  request is not a WS upgrade (:341-347).
- **Path parse** (:451-464): `<prefix>:<rest>` where prefix must satisfy
  `Workspace.isID` (`^wrk_[A-Za-z0-9_-]+$`, `schema/workspace-id.ts:5`) **or**
  `Machines.Name` (`schema/machine.ts:16`: `^[a-z][a-z0-9-]{1,62}$`, and
  **never `"local"`** — the server's own machine id, `schema/environment.ts:14`),
  rest must be *rooted* (`/…`, `~/…`, drive-letter on machine prefixes —
  `environment/path.ts:50-78`). Anything else (relative rest, no prefix, NUL)
  → 400 `InvalidRequestError{field:"path", message:"Not a machine path: … Write <machine>:/… or <machine>:~/…"}`.
  Note: literal `local:` is therefore **400 on the machine file routes**
  upstream (local files go through `/api/fs`), even though `EnvironmentPath.parse`
  itself accepts `local:`.
- **Locate/dispatch** (:491-515): workspace prefix → registry lookup, unknown →
  404 `MachineNotFoundError{machine:id}`; machine prefix → `machines.ready()`:
  unknown → 404 `MachineNotFoundError`, known-but-not-connected (`NotSent`) →
  503 `ServiceUnavailableError{service:machine, "machine X is offline"}` (:434).
  `~` resolves against the environment's home (machine `hello.home`, workspace
  home); non-rooted rest that survives parse → 400 `{field:"path"}`.
- **Ticket mint** (:550-557): `parse()` only — **no existence, online, or
  file check**. Password set → signed ticket in URL + `expires`; no password →
  bare read URL, no `expires` key. Ticket machinery (`server/src/auth.ts:70-85`):
  stateless HMAC-SHA256, key derived from server password (label
  `opencode-machine-file-v1`), message `"<expiry_sec>\n<exact path text>"`,
  TTL `FILE_TICKET_TTL_SECONDS = 3600` (:18). Password rotation revokes.
- **Read auth order** (:558-568, plus middleware `authorization.ts:135-144`
  pre-verifying the same ticket): password required + ticket present but
  invalid/expired/wrong-path → 401 `"File ticket is invalid, expired or for
  another path"` (even if credentials also present); no ticket + no valid
  credentials → 401 `"Authentication required"`. Auth precedes locate.
- **Read body** (:569-608): 1-byte probe first (size/mtime + open-refusal
  before headers), then `serveFile` = ETag/Last-Modified/single-range (same
  core as `fs.read`). Errors mapped centrally (`fileErrors`, :517-547):
  not-found/wrong-kind → 404 `FileNotFoundError{path:<text as written>,
  message:"File not found: <text>"}` (list: `"Directory not found: …"`);
  workspace-connect failure → 503 `{service:<workspace id>, "workspace X is
  unavailable: <cause>"}`; transient/not-sent → 503 offline; machine refusal →
  403 if reason matches `EACCES|EPERM|permission denied|access is denied`,
  else 409 `ConflictError{resource:<text>, message:"<machine> could not serve
  <text>: <reason>"}`.
- **List** (:609-655): direct children only; symlink listed as its target's
  type (zero-byte probe), dangling/refused symlinks and non-file/dir entries
  omitted; **directories first, then path ascending**; entry paths are full
  resource paths (`<prefix>:<absolute>`) even when the query used `~/`.
- **Add** (:660-709): invalid name → 400 `{kind:"invalid_name", field:"name",
  message:"\"X\" is not a machine name. Use lowercase letters, digits and
  hyphens, starting with a letter, 2 to 63 characters, and not \"local\"."}`
  (`core/machine/machines.ts:25`); joins longer than 4096 (`core/machine/join.ts:8`)
  → 400 `{kind:"join_too_long", field:"reach"}`; record upserted
  (`AlreadyExists` → reuse, so re-add of unpaired name is fine); invite minted
  (`core/machine/machines.ts:580-596`, TTL `INVITE_TTL = 5*60*1000` ms :189,
  one pending invite per name in KV, secret stored only as SHA-256 hash);
  already-**paired** without `replace` → 409 `ConflictError{resource:machine}`
  (`"<name>" is already paired. Use replace to pair it again.`); invite's
  reach = client URLs first, `{type:"iroh", relays?}` appended when Iroh bound.
  Response is decoded back out of the join string: `{name, join, expires, reach}`
  where `join = "ocjoin_" + base64url(JSON{v:1, home:32B b64url, secret:32B
  b64url, expires, reach})` (`join.ts:14-34`).
- **List status derivation** (`machines.ts:296-308, 525-529`): sorted by id
  (`localeCompare`); connected → `online{os, arch, version?, connection?}`;
  refused → `incompatible`; known + paired key + disconnected → `offline`;
  known, never paired → `unpaired`.
- **Remove** (:710-715): unknown → 404 `MachineNotFoundError` with message
  ``No machine named ${JSON.stringify(name)}.``; known → 204 (closes live
  link, revokes key — core-side).
- **Update** (:716-747): unknown → 404 (same core `NotFound` message,
  `environment/path.ts:20`: ``No machine named "X".``); malformed version
  (`schema/machine.ts:23`: `^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$`) → 400
  `{kind:"invalid_version", field:"version"}`; offline/not-sent → 503
  `{service:name}` (`"<name> is offline: …"` or `"<name> is offline; its worker
  updates once it reconnects and is asked again."`); lost-connection/timeout →
  503; worker refusal → 409 `{resource:name}`. Success returns the worker's
  first answer merged as `{machine:name, …UpdateResult}` (:746).

### 1.3 Upstream test skim — `machine-workspace-routes.test.ts` (124 lines, class C)

In-memory workspace driver + broken provider injected via
`WorkspaceDriver.node.replace` (:44-50), `experimental.machines:true` (:39).
Pins: read 200 plain body; range `bytes=6-14` → 206 + `Content-Range: bytes
6-14/15`; `~/dir` list → `{data:[{path:"<id>:/workspace/dir/sub",type:"directory"},
{path:"<id>:/workspace/dir/b.txt",type:"file"}]}` (dirs first, absolute
resource paths); missing file → 404 `{_tag:"FileNotFoundError"}`; unknown
workspace `wrk_nope` → 404 `{_tag:"MachineNotFoundError", machine:"wrk_nope"}`
with message `'No workspace named "wrk_nope".'`; relative rests
(`a.txt`, `./a.txt`, `C:\a.txt`) → 400 `{_tag:"InvalidRequestError", field:"path"}`;
broken provider → 503 `{_tag:"ServiceUnavailableError", service:<broken id>}`
with cause in message. The fake-driver registry **is** the SUT — stays
class-C/ignored (`tests/official_experimental.rs:423-430`); nothing here is
portable to a server with no workspace registry, and the local design below
deliberately does not fake one.

### 1.4 Repo today (`src/routes_misc.rs`)

| Route | Today | Problem vs spec |
|---|---|---|
| GET `/api/experimental/machine` (:5940) | `accept_list` → `{location:{directory}, data:[]}` (:5090) | Extra `location` key (spec `additionalProperties:false`); no flag gate; ignores any store |
| POST same (:5940) | `accept_empty` → `{location, data:{}}` (:5087) | Wrong shape (not `Invite`); no validation |
| GET `…/machine/link` (:5941) | `accept_empty` 200 JSON | Upstream: WS upgrade, else empty 404 |
| DELETE `…/machine/{name}` (:5942) | `machine_remove` → always 404 `Machine not found: {name}` (:5570-5583) | Message ≠ upstream `No machine named "X".`; can never 204 |
| POST `…/machine/{name}/update` (:5943) | `machine_update` → always 404 (:5585) | Known machine should be 503, not 404; no payload validation |
| `…/machine/file/{list,read,ticket}` | **not registered** (comment :5521-5525) | Axum fallback 404 with no spec error shape |

Reusable pieces already in-file: `confine()` (:594, lexical+symlink-escape
proof containment), `fs_entry()` (:645), `fs_list` (:725), `fs_read` (:928 —
ETag `W/"{size:x}-{mtime:x}"`, Last-Modified, INM/IMS→304, single-range→206,
416, If-Range), `file_not_found()` (:756), `download_headers()`/`mime_for_path()`
(:763/:815), `percent_encode_component()` (:799), `types::err_body` /
`invalid_request` / `conflict` (`src/types.rs:172/190/196`), `gen_id("ticket")`
(`types.rs:144`), password check helpers `basic_auth_matches` (:3628) +
env-password convention (:3612), PTY `TicketStore` (`src/pty_ws.rs:539` —
mint/prune pattern; its *consume* semantics must not be reused here, §4.6),
flag resolution `resolve_feature_flags` (`src/config.rs:472`; `"machines"` is
in the registry :345, not opt-in-only/local-only → on for local/dev channels,
off for explicit non-local channels), `AppState.directory` (`src/main.rs:42`).
No `hmac`/`sha2` crate in `Cargo.toml` — stateless HMAC tickets would need a
new dependency, which is why §4.6 chooses a store.

`docs/route-coverage.md:210-217` is stale (lists remove/update as MISSING;
they are registered stubs). Fix opportunistically when implementing.

## 2. Corrections to the brief's assumptions

The prompt's sketch diverges from spec/upstream in three load-bearing places.
The design below follows the evidence, not the sketch:

1. **Ticket does not 404 for unknown machines, and is not single-use.**
   Spec declares no 404 for `machine.file.ticket`; upstream mints for any
   syntactically valid machine path (§1.2). Tickets are **multi-use for 1 h**
   ("across any number of range requests", path-bound) — single-use would
   break media-element reloads/seeks. Unknown-machine reads then 404 at read
   time. (If a future upstream changes this, only §4.6's mint changes.)
2. **`POST /machine` is not "register a machine {name, reach?}".**
   `reach` is **required** (array of `{type:"url",url}`), and the response is
   an **Invite** (`{name, join, expires, reach}`), not the stored record.
   The record created is *unpaired* upstream. Locally we still store the
   record (name+reach) — but the response shape and semantics are invite,
   and re-add of a never-paired name is **not** a 409 (409 is
   already-*paired* without `replace`; locally nothing ever pairs).
3. **Literal `local` is not a registerable/serving name upstream.**
   `Machines.Name` forbids `"local"` (it is the server's own environment id),
   handler parse rejects `local:` with 400, and `add{name:"local"}` → 400
   `invalid_name`. The brief's "machine==local registered name" is therefore
   implemented as: **a name registered via `add` becomes the local alias
   environment**; the literal prefix `local` stays 400 (upstream-exact).
   Corollary deviation (explicit): upstream serves files only for
   *paired+connected* machines (known-unpaired → 503 offline). Serving a
   merely-registered name from the server directory is a **local extension**,
   chosen because it is the only way file ops can ever succeed on this
   server, and it is confined + auth-gated exactly like `/api/fs/*`.

## 3. Decision table per op

| Op | Class | Local semantics (this design) |
|---|---|---|
| `machine.list` | **implementable-locally** | Store-backed; sorted by id; empty at boot. Status for local records: `online{os, arch, version}` (no `connection` — §4.2 deviation note) |
| `machine.add` | **implementable-locally** (shape-faithful, functionally inert) | Validate → upsert record → mint+store pending invite → return `Invite`. Join redeemable by nobody (no link) |
| `machine.remove` | **implementable-locally** | Delete record+invite → 204; unknown → 404. No link/key exists locally to close/revoke |
| `machine.update` | shape-only locally; faithful = **needs-remote-transport** | Unknown → 404; malformed version → 400; known → 503 offline shape. Never returns `UpdateResult` |
| `machine.file.ticket` | **implementable-locally** | Parse-only gate; store ticket, 1 h, multi-use, exact-path bound. No existence check |
| `machine.file.read` | **implementable-locally for registered names**; remote serving = transport | Registered prefix → confined self-serve reusing `fs_read` core. Unknown machine/workspace → 404; `wrk_*` always 404 (no workspace registry locally) |
| `machine.file.list` | **implementable-locally for registered names**; remote = transport | Same dispatch; dirs-first, symlink-as-target, dangling omitted |
| `machine.link` | **needs-remote-transport** | Leave stub; optionally align non-upgrade GET to empty 404 (§4.8). No fake upgrade |

## 4. Detailed local spec (implementer contract)

Global rules for all 8 ops:

- **Flag gate first** (except where noted): `experimental.machines` resolved
  for the request directory (add a `config::machines_enabled(directory)`-style
  helper wrapping the existing `resolve_feature_flags`; upstream reads the
  *base* config location — repo divergence noted in §5). Off → 403
  `{"_tag":"ForbiddenError","message":"Machines are disabled; enable experimental.machines"}`
  for list/add/remove/update/file\* (link: empty 404, §4.8). Note current
  stubs are ungated; gating is behaviour change only on non-local channels.
- **No `located()` envelope anywhere in machine ops.** Spec bodies are
  `{data:…}` with `additionalProperties:false`; errors are bare `err_body`
  (existing `machine_not_found` already bare; fix its message, §4.4).
- **Stores are process-local statics** (pattern of `PUSH_*` :5589, `VIDEO_JOBS`):
  restart loses machines/invites/tickets. Upstream persists (DB rows + KV
  invites); §5 deviation.
- Error bodies via `crate::types::err_body(tag, msg, extra)` — extra keys only
  where the `*Encoded` schema allows (`machine`, `path`, `field`, `kind`,
  `service`, `resource`).

### 4.1 Path parsing (`parse_machine_path`, shared by ticket/read/list)

```
fn parse_machine_path(text) -> Result<(Prefix, rest), Response>:
  reject if text contains '\0'
  (prefix, rest) = text.split_once(':') else 400
  reject if prefix.len() < 2 or rest.starts_with("//")          # bare drive / URL
  kind = if prefix matches ^wrk_[A-Za-z0-9_-]+$        -> Workspace(prefix)
         elif prefix matches ^[a-z][a-z0-9-]{1,62}$ and prefix != "local"
                                                       -> Machine(prefix)
         else 400
  rooted = rest.starts_with('/') or rest.starts_with('~')
  reject if !rooted                                       # relative, ./, C:\, empty
  ok(kind, rest)
400 body: InvalidRequestError{field:"path",
        message: format!("Not a machine path: {text:?}. Write <machine>:/… or <machine>:~/…")}
```
(`{text:?}` = JSON-stringified, matching upstream `JSON.stringify`.)
Missing `?path=` entirely → 400 payload-style (`bad_request("path is required
and must be a string")`, repo convention). Drive-letter rests (`win:C:\…`) are
400 locally even though upstream accepts them for machine prefixes — a POSIX
server cannot meaningfully confine them (§5).

Resolve (read/list only, after kind dispatch):
```
home := base_path(&s.directory)            # existing helper, :641
abs  = if rest == "~"        { home }
       elif rest starts "~/": { home.join(rest[2..]) }
       else /* rest starts '/' */ { PathBuf::from(rest) }
target = confine(&s.directory, &abs)       # absolute-inside-base accepted (:605)
       Err(_) -> 404 FileNotFound{path:<text as written>}   # escape == missing, like fs_read
```
`~` = server directory is the local-extension choice (upstream: remote home).
Ticket mint runs parse only — never resolve/confine/existence.

### 4.2 `machine.list` — GET `/api/experimental/machine`

Flag gate → 200 `{"data":[{id, status}…]}` sorted ascending by `id`
(byte order suffices: restricted alphabet `[a-z0-9-]`). Empty store → `{"data":[]}`
(no `location` — replaces `accept_list`).

Local record status: `{"type":"online","os":std::env::consts::OS,
"arch":std::env::consts::ARCH,"version":env!("CARGO_PKG_VERSION")}` and
**omit `connection`** (schema-optional). Rationale: the record *is*
serving files from this host, so host os/arch/version are truthful; claiming a
`websocket`/`iroh` transport or a worker hello would not be. Deviation from
upstream state derivation (`unpaired`/`offline`/`incompatible`) is inherent to
the §0 extension and must stay documented wherever `list` is documented.

### 4.3 `machine.add` — POST `/api/experimental/machine`

Flag gate → decode body (non-object / wrong types → 400 `bad_request(...)`):
`name: string` required; `reach: [{type:"url", url:string}]` required
(any other item shape, incl. `{type:"iroh"}`, → 400 decode error, per
`AddPayload` schema); `replace: bool|null` optional, accepted and ignored
except stored on the invite record (upstream: gates re-pair; locally nothing
pairs); unknown keys → 400 (spec `additionalProperties:false`, repo decode
convention).

Then, upstream order:
1. Name schema fail → 400 `InvalidRequestError{kind:"invalid_name",
   field:"name", message:"\"<name>\" is not a machine name. Use lowercase
   letters, digits and hyphens, starting with a letter, 2 to 63 characters,
   and not \"local\"."}`
2. Upsert record `{name, reach}` (re-add overwrites reach; never 409 locally).
3. Mint invite: `expires = now_ms() + 300_000` (upstream `INVITE_TTL` 5 min);
   `secret` = 32 random bytes (read `/dev/urandom`, as `gen_id` does);
   store pending invite on the record `{_invite_secret: base64url(secret),
   _invite_expires: expires, _invite_replace: replace==true}` — in memory
   only, so plaintext-secret storage is acceptable locally (upstream hashes
   because KV persists; §5). `home` key: fresh 32 random bytes base64url —
   no identity service exists; the field is shape-filler only.
   `join = "ocjoin_" + base64url(JSON{"v":1,"home":…,"secret":…,"expires":…,"reach":<payload reach verbatim>})`.
   If `join.len() > 4096` → 400 `{kind:"join_too_long", field:"reach"}`
   (cheap length check; upstream pre-checks before insert — locally,
   check before upserting invite but after name validation).
4. 200 `{"data":{"name":<name>,"join":<join>,"expires":<expires>,"reach":<payload reach>}}`
   — no `location`, no iroh reach appended (no Iroh; `experimental.machine_relays`
   config is parsed by `config.rs:1891` but unused locally).

Declared-but-unreachable locally: 404 (upstream invite-after-delete race),
409 (already-paired). Do not fake them.

### 4.4 `machine.remove` — DELETE `/api/experimental/machine/{name}`

Flag gate → known? delete record (incl. pending invite) → 204 empty.
Unknown → 404 `{"_tag":"MachineNotFoundError","machine":<name>,
"message":"No machine named \"<name>\"."}` — **fix existing stub message**
(`Machine not found: {name}`, :5575) to the upstream literal. Tickets already
minted for the name are not revoked (upstream tickets are stateless and reads
re-check existence → 404 there; locally reads check the store → same effect).

### 4.5 `machine.update` — POST `/api/experimental/machine/{name}/update`

Flag gate → decode `{version?: string, mode?: "drain"|"force"}` (other shapes
→ 400). Order: unknown name → 404 (same body as §4.4); known + `version`
present and not matching `^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$` → 400
`{kind:"invalid_version", field:"version", message:<upstream InvalidVersion
text>}`; known (valid/absent version) → 503
`{"_tag":"ServiceUnavailableError","service":<name>,
"message":"<name> is offline; its worker updates once it reconnects and is asked again."}`
(upstream `NotSent` non-refused wording). Never 200/409 locally: 409 is
worker-refusal, unreachable without a worker. (404-before-400 ordering is a
documented guess — upstream order inside `machines.update` was not verified;
both orders are spec-legal since the op declares both.)

### 4.6 `machine.file.ticket` — POST `…/file/ticket?path=<text>` (query, not body)

Flag gate → `path` required → parse (§4.1; failures 400 as above) → mint:

- Password present (`server_password()` = first non-empty of
  `OPENCODE_RUST_PASSWORD`/`OPENCODE_SERVER_PASSWORD`/`OPENCODE_PASSWORD`;
  empty env = no password, per `heap_authorized` :3612 — **do not** reuse its
  shim `"secret"` default): store `ticket = gen_id("ticket")` →
  `(exact path text, expires_ms = now_ms() + 3_600_000)` in
  `MACHINE_FILE_TICKETS: Mutex<HashMap<String,(String,i64)>>`, pruning expired
  entries on mint (mirror `pty_ws::TicketStore::mint_at` shape, but a
  **verify-without-consume** — see below). Respond
  `{"data":{"url":"/api/experimental/machine/file/read?path=<enc>&ticket=<ticket>",
  "expires":<expires_ms>}}` (`enc` via existing `percent_encode_component`).
- No password: no store entry; respond `{"data":{"url":"/api/experimental/machine/file/read?path=<enc>"}}`
  (no `expires` key — upstream-exact).
- **Multi-use until expiry; never consumed.** (PTY store consumes on success —
  wrong here; upstream tickets survive "any number of range requests".)
  Verify = lookup + exact-string path equality + `now < expires_ms`; expired
  entry removed on sight. Deviations vs upstream stateless HMAC (§5):
  restart loses tickets, password change does not revoke, ticket ids are
  lookup-able bearer strings rather than signed. Accepted: no crypto dep in
  tree, and external behaviour inside one process lifetime is identical.

### 4.7 `machine.file.read` / `machine.file.list`

Shared prefix pipeline:

1. **Read only — ticket/auth first** (upstream order): if password present:
   `?ticket=` present → must verify (§4.6) else 401
   `{"_tag":"UnauthorizedError","message":"File ticket is invalid, expired or for another path"}`;
   absent → `basic_auth_matches(headers, pw)` required else 401
   `"Authentication required"`. No password → skip. (List has no ticket
   param in spec; list relies on the same password check when set — repo has
   no global auth middleware, so this is handler-level only; if global auth
   is ever added it must exempt `file/read?ticket=…`, as upstream's
   middleware does.) Flag gate + parse (§4.1) follow — note this means
   bad-ticket + flag-off answers 401, matching upstream handler order.
2. **Kind dispatch**: `Workspace(_)` → 404 `MachineNotFoundError{machine:<prefix>,
   message:"No workspace named \"<prefix>\"."}` (no workspace registry locally;
   upstream message is test-pinned). `Machine(name)` unregistered → 404
   `{"_tag":"MachineNotFoundError","machine":<name>,"message":"No machine named \"<name>\"."}`.
   Registered → resolve+confine (§4.1); escape → 404 `FileNotFoundError`.
3. **Read**: serve via refactored `fs_read` core on the confined target
   (extract the post-confinement body of `fs_read` :934-1034 into a helper
   taking `(target, download_name, headers, method)`, or duplicate its
   contract): pre-header metadata check (`is_file`, else 404
   `FileNotFoundError{path:<text as written>, message:"File not found: <text>"}`;
   directory-as-file → same 404, upstream `WrongKind` mapping), ETag/
   Last-Modified/INM/IMS→304, single Range→206 `Content-Range`, unsatisfiable
   → 416, If-Range gating — all inherited. Download filename = basename of the
   *resolved* absolute path (upstream uses environment basename). Open/read
   `PermissionDenied` → 403 `ForbiddenError{message:"<machine> could not serve
   <text>: <io error>"}`; other io errors → 409
   `ConflictError{resource:<text>, message:same pattern}` (upstream regex
   mapping, `fileErrors` :541-543). GET only (spec registers no HEAD).
4. **List**: `read_dir` on confined target; missing or not-a-dir → 404
   `FileNotFoundError{path:<text>, message:"Directory not found: <text>"}`.
   Entries: `symlink_metadata` first — symlink → follow with `metadata()`
   (error/dangling → omit), classify by target; keep only file/dir; sort
   **directories first, then path ascending**; entry
   `path = "<prefix>:<confined absolute path>"` (`/` separators — always true
   on POSIX). 200 `{"data":[…]}` bare (empty dir → `{"data":[]}`). Note
   `fs_entry()` (:645) classifies dangling symlinks as `"file"` — do not reuse
   it directly for list.
5. Never 503 for registered names; 503 remains declared for a future remote
   transport (known-but-unreachable paired machine), unreachable locally.

### 4.8 `machine.link` — GET `/api/experimental/machine/link` (transport, stub)

Needs-remote-transport: WS carrier with ≤65,535-byte binary frames, Noise
handshake admitting paired keys/valid joins, keepalive, `machines.connect`
(`handlers/machine.ts:303-388`). No local subset is honest — a fake upgrade
that accepts bytes would be worse than the stub. This round: leave
`accept_empty` untouched. Cheapest honest alignment for the implementer
round (optional, separate decision): non-upgrade GET → empty 404 body
(upstream flag-off/non-upgrade answer), still no upgrade path. Do not return
spec `boolean` JSON pretending link state.

## 5. Deviation register (all deliberate, all documented above)

| # | Upstream | Local | Why / risk |
|---|---|---|---|
| 1 | Registered known-unpaired machine: files 503 offline; `local:` 400 | Registered name serves confined server dir; `local:` still 400 | Only way file ops succeed locally. Risk: registered name aliases whole server dir — mitigated by add requiring (when set) password auth like all routes + `confine()`. Same exposure class as existing `/api/fs/*` |
| 2 | `online` status implies worker hello (os/arch/version/connection) | `online{os,arch,version}`, no `connection` | Host facts are true; transport claim omitted (schema allows) |
| 3 | Invite redeemable by real worker (Noise, persisted hash) | Join minted in correct wire format, secret stored in-memory plaintext, redeemable by nobody | No link route; a real worker given this join fails at handshake, silently (link stub). Shapes stay spec-true |
| 4 | Tickets stateless HMAC; password rotation revokes; survive restart | In-memory store `ticket_…`; rotation does not revoke; restart loses | No hmac/sha2 dep in tree; one-process behaviour identical. Add crypto dep later if fidelity required |
| 5 | `~` = remote/workspace home | `~` = server directory | Confinement requirement; nothing outside `AppState.directory` is ever served |
| 6 | Escape/refusal mapping is machine-dependent (403/409) | Escape → 404 `FileNotFoundError` (like repo `fs_read`) | Repo precedent; avoids leaking which outside paths exist |
| 7 | Machines/invites durable (DB+KV) | In-memory static stores | Minimal subset; restart = empty machine list (honest 404s follow) |
| 8 | Flag read from base-config location | Flag resolved per request directory (repo pattern) | Existing `resolve_feature_flags` plumbing; add tiny accessor |
| 9 | Windows drive/UNC rests accepted per machine rules | 400 (POSIX server) | Cannot confine Windows paths meaningfully |
| 10 | Update addressed to live worker (409 refusal possible) | Always 503 for known local machines | No worker protocol; 503-offline is the spec's own "cannot answer" shape |

Out of scope but adjacent (flag for implementer, do not fold in silently):
shell/tool cwd with machine prefix (`routes_misc.rs:4859-4861` always 503s
today; `tools.rs:2122` rejects locally). If local serving lands, decide
separately whether `cwd:"<registered>:/abs/inside"` should strip the prefix
and `validate_workdir` locally — upstream execs on the paired machine, so
local exec would be another extension, mirroring deviation #1.

## 6. Alternatives rejected

- **Upstream-faithful-only (no self-serving):** registered = `unpaired`,
  file ops → 503 offline, ticket still mints. Maximally faithful, but file
  ticket/read/list can *never* succeed locally, making §0's subset pointless
  and leaving `route-coverage` file ops permanently dead. Kept as fallback if
  deviation #1 is judged unacceptable at review.
- **Store-based single-use tickets (brief sketch):** contradicts spec text and
  breaks range-request media reads; rejected (§2.1).
- **Stateless HMAC tickets now:** most faithful, but adds `hmac`+`sha2` deps
  for externally-equivalent behaviour; revisit if global password auth lands.
- **Persisting machines in rusqlite:** infrastructure exists, but no consumer
  needs durability in the minimal subset; in-memory matches `PUSH_*`/`SHELL_RUNS`
  precedents in the same file.
- **Fake `machine.link` upgrade / fake update success:** dishonest transport
  claims; explicitly rejected (cf. browser-tunnel precedent in
  `docs/r5-routes-plan.md:244-245`).

## 7. Suggested test surface for the implementer (not written here)

Local-subset active tests (new, `tests/official_experimental.rs` or unit):
boot-empty list → add (bad name 400 `invalid_name`; missing reach 400;
`local` 400; good → Invite shape, `join` prefix `ocjoin_`, `expires≈now+300000`)
→ list shows one `online` entry (no `connection` key) → ticket for
`<name>:/a.txt` and for `nope:/a.txt` both 200 → read ticketed bytes +
range 206 + wrong-path ticket 401 → list dirs-first with symlink/dangling
cases → unknown read 404 `No machine named "nope".` → `wrk_nope` 404
`No workspace named "wrk_nope".` → relative rest 400 `field:"path"` →
escape (`~/..`-style) 404 `FileNotFoundError` → remove 204 → read 404 →
remove again 404 → update known 503 / unknown 404 / bad version 400 →
flag-off (explicit channel) 403 on list/add/file ops. Class-C upstream
machine tests (`machine-iroh/link/routes/workspace-routes`,
`workerd-machine-link`) stay ignored — transport, not shapes.
