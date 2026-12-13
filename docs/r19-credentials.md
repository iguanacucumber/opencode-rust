# R19-6b — credential routes: upstream returns plaintext; ours matches (no fix)

Round 19, subagent 6b (docs only; owns only this file; no code edited,
no `cargo` build, no secret files read). Question: does upstream
`GET /api/credential` return plaintext `value.key` to clients or mask
it, and if upstream masks, does our port leak the key?

**Bottom line: upstream does not mask.** `credential.list` returns each
stored entry's `value` verbatim (plaintext `key.key`; OAuth
`access`/`refresh`) and `credential.create` echoes it. Our probe
returns the same plaintext shape. There is **no parity divergence and
no fix to apply** — masking would be a regression, including for
`opencode auth export`, which consumes the plaintext list.

## Snapshot

- Audit time **2026-12-13** (probe ~05:53–05:56 UTC), our HEAD
  `a006d5b7f8a7455701160778655b676d3eda7a47` ("docs(upstream): fix
  route coverage reference", 2026-12-13 09:49 +0400).
- Upstream clone `/tmp/opencode/upstream` at
  `d98c6c183c72d0f9aa66108721b2a27c04936df2`, tag **v2.5.1**
  (2026-12-09).
- Probe binary: reused `target/release/opencode-rust`,
  sha256 `7f5584e2f1b9b8d4c02fe7a1b05b2aa3a038ae849bc0c3793e4adae296145e70`,
  mtime 2026-12-13 09:52. `src/routes_misc.rs` mtime 09:54 (the tree
  was dirty from parallel r19 agents); the credential block read for
  this audit matches the observed binary behavior.
- Probe environment: temp dirs `/tmp/opencode/r19-cred{,-2}`, ports
  48196/48197, loopback host, per-probe DB/XDG dirs under the temp dir;
  removed after probing. Fake key only (`test-key-123`, `key-A`, …).
- **No** `~/.local/share/opencode/auth.json`, `service.json`, or other
  secret file was opened, printed, or replayed. Line numbers below are
  working-tree at read time; function names are the stable anchor.

## 1. Upstream evidence — plaintext, by contract

The handler maps every stored `Credential.Info` straight to the wire
entry; there is no redaction layer, and the protocol description says
so explicitly.

| Evidence | What it shows |
|---|---|
| `packages/server/src/handlers/credential.ts:22-28` | `credential.list` returns `{ data: entries(yield* credential.all()) }` — all credentials, unfiltered. |
| `packages/server/src/handlers/credential.ts:77-86` | `entries()` maps `value: item.value` verbatim (plus computed `active`); no masking. |
| `packages/server/src/handlers/credential.ts:29-47` | `credential.create` returns the created entry via the same `entries()` mapping (fallback `{ ...created, active: false }`), also plaintext. |
| `packages/protocol/src/groups/credential.ts:8-16` | OpenAPI summary **"List every stored integration credential, including its secret value."** Success schema is `{ data: Credential.Entry[] }`. |
| `packages/schema/src/credential.ts:32-47` | `Credential.Key.key` is a plain `Schema.String`; `Credential.OAuth.access`/`refresh` are plain strings. No `Redacted`/masked variant. |
| `packages/schema/src/credential.ts:62-69` | `Credential.Entry.value` is the raw `Credential.Value` union. |
| `packages/core/src/credential.ts:36-41`, `:95-103` | `Info.value` is the decoded stored value; `stored(row)` returns `value: decode(row.value)` unchanged. |
| `docs/spec/openapi.json` `GET /api/credential` | Generator output carries the same description: "List every stored integration credential, including its secret value." |
| `packages/cli/src/commands/handlers/auth/export.ts:15-24` | The CLI **depends** on plaintext: it calls `client.credential.list()` and prints the result after warning "the output contains secrets". |
| `packages/cli/src/commands/handlers/auth/import.ts:22-27` | Import reads `/api/credential` and re-creates entries from exported values (round-trip requires plaintext). |
| `packages/protocol/src/groups/credential.ts:6-72` | Upstream has exactly five credential endpoints: list, create, update, activate, remove. **There is no `GET /api/credential/{id}`.** |

So "masking upstream" is not a thing at this revision. Plaintext is the
documented secrets-export contract, not an accidental leak.

## 2. Probe of our release binary

Sequential, loopback, no server password configured (the auth gate is
conditional on `OPENCODE_RUST_PASSWORD`, `src/main.rs:1755`, `:1994`;
default bind is loopback, `src/options.rs:25`). With a password set the
routes sit behind Basic auth, but the response shape is unchanged.

```sh
OPENCODE_RUST_PORT=48196 OPENCODE_RUST_HOST=127.0.0.1 \
OPENCODE_RUST_DIRECTORY=/tmp/opencode/r19-cred \
OPENCODE_RUST_DB=/tmp/opencode/r19-cred/db.sqlite \
XDG_DATA_HOME=/tmp/opencode/r19-cred/xdg \
  ./target/release/opencode-rust
```

| # | Request | Observed | Upstream match |
|---|---|---|---|
| 1 | `POST /api/credential` `{"integrationID":"test-int","label":"probe","value":{"type":"key","key":"test-key-123"},"activate":true}` | `200`; body `{"data":{"active":true,...,"value":{"key":"test-key-123","type":"key"}}}` | ✔ (upstream echoes value) |
| 2 | `POST /api/credential` `{"integrationID":"test-int2","value":"test-key-123"}` (string shorthand) | `200`; normalized to `{"key":"test-key-123","type":"key"}`, `active:false`, `label:""` | ✘ payload laxity + defaults, see A2/A4 |
| 3 | `GET /api/credential` | `200`; both entries include `"value":{"key":"test-key-123","type":"key"}` | ✔ |
| 4 | `GET /api/credential/{id}` | `405 Method Not Allowed`, `allow: PATCH,DELETE`, empty body | ✔ route absent upstream (status-code detail differs; no value returned) |
| 5 | `PATCH /api/credential/{id}` `{"label":"renamed"}` | `204`; subsequent list shows new label, value still plaintext | ✔ update returns no content |
| 6 | `POST /api/credential` duplicate `id:"dup1"` | `200`, second row appended; list contains **two** `dup1` entries | ✘ upstream `409 ConflictError`, see A3 |
| 7 | `POST /api/credential` intB active, then list | intA's previously active credential flipped to `active:false` | ✘ upstream deactivates only intB, see A1 |
| 8 | `POST /api/credential/cred_nope/activate` | `204`, then all 6 entries `active:false` | ✘ upstream no-ops on missing id, see A1 |
| 9 | two creds on one integration; delete the active one | remaining credential stays `active:false` | ✘ upstream promotes newest remaining, see A5 |

Non-leak positives checked while probing:

- `integration_info` connections expose only `type/id/label/method` —
  no `value` (`src/routes_misc.rs:6815-6834`), matching upstream
  `Connection.CredentialInfo` (no value field in `docs/spec/openapi.json`).
- `PATCH`, `DELETE`, and `/activate` return `204` with no body; no
  secret is echoed on those paths.
- `credential_list` is a straight store clone (`src/routes_misc.rs:514-517`);
  routes registered at `src/routes_misc.rs:13008-13010`.

## 3. Why `docs/r10-security.md` F2 should be reclassified

`docs/r10-security.md` F2 ("High — `GET`/`POST /api/credential` return
stored plaintext `value.key`") inferred intent from neighbouring
handlers (`secret_summary`, `integration_info`) and called the
credential response an unintentional leak. That inference is wrong at
the upstream contract level:

- The upstream OpenAPI description **advertises** the secret value.
- The upstream CLI needs the secret value to implement
  `opencode auth export` / `auth import`; masking would break both.
- The two "safe patterns" protect different contracts: env-secret
  listings are summaries by design, and `Connection.CredentialInfo` is
  a connection descriptor (never carried a value). Credential export is
  deliberately a secrets-export API.
- Protection is the auth boundary (upstream CLI always generates or
  requires a server password — `packages/cli/src/server-process.ts:91-97`),
  not response redaction.

Recommendation: downgrade F2 from **High** to **Informational /
not-a-divergence**, or delete it from the ranked findings and keep the
auth/exposure concern under F1. Do not implement F2's implied fix.

## 4. Severity ranking (this audit)

| ID | Severity | Finding | Action |
|---|---|---|---|
| C1 | **Informational — no divergence** | Plaintext `value.key` in `GET /api/credential` and create echo. Matches upstream handler, protocol description, and CLI export contract. | **None. Do not mask.** |
| C2 | **High (inherited F1, out of scope)** | With no `OPENCODE_RUST_PASSWORD`, any process that can reach the loopback port can read every stored key. Upstream's standalone CLI always generates/requires a password. | Fix the auth default / require a password (F1). Not a credential-handler change. |
| C3 | **Medium (functional, adjacent)** | `credential_activate` and `credential_create(activate:true)` deactivate credentials of **all** integrations; activating an unknown id deactivates everything. | See A1; scope the loops by `integrationID`. |
| C4 | **Low-Medium (contract, adjacent)** | Duplicate explicit id accepted (200, duplicate rows) instead of `409 ConflictError`. | See A3. |
| C5 | **Low-Medium (functional, adjacent)** | First credential with omitted/`false` `activate` stays inactive (upstream activates when the integration has none); list trusts stored flags instead of deriving selection. | See A2. |
| C6 | **Low (contract, adjacent)** | `POST /api/credential` accepts a bare string or arbitrary JSON as `value` (upstream requires the tagged `Credential.Value` union); default label is `""` vs upstream `"default"`. | See A4. |
| C7 | **Low (functional, adjacent)** | Deleting the active credential does not promote a replacement or publish `credential.switched`. | See A5. |

## 5. Exact fix recipe for the audited question

**None.** The handler is already upstream-correct:

- `credential_list` (`src/routes_misc.rs:514-517`) — keep returning
  `{"data": [entry...]}` with `value` intact.
- `credential_create` (`src/routes_misc.rs:602-661`) — keep echoing the
  created entry with `value` intact.

Any "mask `value.key`" patch would diverge from
`docs/spec/openapi.json` (`GET /api/credential` explicitly includes the
secret value), break `opencode auth export`/`import` parity, and fail
the protocol's `Credential.Entry` schema. If a deployment wants to
reduce exposure, the correct lever is authentication/authorization
(C2/F1) or binding to loopback — not response masking.

## 6. Adjacent divergences found while probing (out of scope, no code changed)

These are real parity gaps around the credential routes, but none is a
secret-exposure issue. They are recorded here because the integrator
may want them tracked; this audit did not fix any of them.

### A1 — Active flags are deactivated globally, not per integration

- **Evidence:** `credential_create` flips `active` to `false` on every
  stored entry when `activate` is true (`src/routes_misc.rs:641-649`);
  `credential_activate` sets every entry other than the target to
  `false` without checking `integrationID`
  (`src/routes_misc.rs:684-697`). Upstream only deactivates rows for
  the credential's own integration
  (`packages/core/src/credential.ts:125-131`, `:245-262`) and returns
  silently when the id does not exist.
- **Probe:** activating intB made the active intA credential
  `active:false`; `POST /api/credential/cred_nope/activate` returned
  `204` and left 6/6 credentials inactive.
- **Suggested fix:** in `credential_create`, capture the new entry's
  `integrationID` and only clear `active` on entries whose
  `integrationID` equals it. In `credential_activate`, first find the
  target entry; if absent, return `204` without mutating. Otherwise
  capture its `integrationID`, set `active = (id == target)` only for
  entries with that `integrationID`, and publish
  `credential.switched` only for that integration. Same-integration
  variants in `integration_connect_key` /
  `integration_oauth_complete` (`src/routes_misc.rs:6980-6990`,
  `:7071-7082`) already do this correctly and can be copied.
- **Severity:** Medium (API-visible selection state corrupted; no key
  material lost).

### A2 — Creation defaults and `active` derivation differ

- **Evidence:** ours defaults `activate` to `false` and `label` to `""`
  (`src/routes_misc.rs:632-639`); upstream defaults label `"default"`
  (`packages/core/src/credential.ts:191-197`), activates when the
  integration has no current credential (`activate !== false || !current`,
  `:198-217`), and computes the list's `active` from the selected row
  (`packages/server/src/handlers/credential.ts:77-86`) rather than
  trusting a stored flag.
- **Probe:** `POST {"integrationID":"intC","value":"key-C"}` returned
  `active:false,label:""`; upstream would return `active:true,label:"default"`.
- **Suggested fix:** default `label` to `"default"`; default activation
  to true (or force true when the integration has zero stored
  credentials); derive `active` in `credential_list` as "selected id for
  this integration" if stored flags can be stale.
- **Severity:** Low-Medium (clients such as the integration dialog show
  no selected credential).

### A3 — Duplicate explicit credential id is accepted

- **Evidence:** `credential_create` pushes without checking for an
  existing id (`src/routes_misc.rs:626-651`); upstream returns
  `ConflictError` 409 when `payload.id` already exists
  (`packages/server/src/handlers/credential.ts:38-42`).
- **Probe:** second `POST` with `id:"dup1"` returned `200`; list then
  contained two `dup1` rows with different values.
- **Suggested fix:** before push, if the request supplied an id and the
  store already contains it, return
  `err_status(StatusCode::CONFLICT, crate::types::err_body("ConflictError",
  &format!("Credential already exists: {id}"), vec![("resource", json!(id))]))`.
  `err_body` supports extra fields (`src/types.rs:180-210`).
- **Severity:** Low-Medium (contract violation; duplicate ids break
  `PATCH`/`DELETE`/activate targeting).

### A4 — Create accepts non-schema values

- **Evidence:** ours wraps a string as `{"type":"key","key":s}` and
  otherwise stores arbitrary JSON (`src/routes_misc.rs:619-625`);
  upstream's `Credential.CreateInput.value` is `Credential.Value`, a
  tagged union (`packages/schema/src/credential.ts:57-60`, `:72-78`),
  so a bare string is rejected as `InvalidRequestError` 400 by schema
  validation.
- **Impact:** malformed/extra fields are stored and echoed by list;
  future consumers may not understand them. Not a secret leak.
- **Suggested fix:** validate `value.type` against
  `key`/`oauth`/`external` and the required fields per
  `docs/spec/openapi.json` (`Credential.Key/OAuth/External`), returning
  `400 InvalidRequestError` otherwise. If the string shorthand is kept
  as an intentional extension, document it and stop treating it as
  upstream parity. Note existing tests post string values
  (`tests/official_events.rs:1478-1479`, `:1498-1499`, `:1568-1569`,
  `:1656-1657`), so tightening requires updating those callers.
- **Severity:** Low (payload laxity/contract drift).

### A5 — Deleting the active credential leaves no selection

- **Evidence:** `credential_delete` only removes the row
  (`src/routes_misc.rs:663-667`). Upstream's `credential.remove` goes
  through `Integration.connection.remove`
  (`packages/server/src/handlers/credential.ts:64-72`), then
  `Credential.remove` selects the newest remaining credential for the
  integration, activates it, and publishes both `credential.updated`
  and `credential.switched` (`packages/core/src/credential.ts:300-343`).
- **Probe:** two credentials on one integration, active B deleted →
  remaining A stayed `active:false`.
- **Suggested fix:** `credential_delete` needs `State<AppState>`; when
  the removed row was active and another row exists for the same
  integration, mark the newest remaining row active and publish
  `credential.switched` with the replacement id (or `null` when none).
- **Severity:** Low (selection lost; this port's provider key lookup
  does not read the flag today, so impact is API/UI state).

## 7. Method and limitations

- Upstream was **read, not run**: conclusions rest on the handler,
  protocol/OpenAPI schema, core service, and the CLI consumers plus the
  generated `docs/spec/openapi.json`. No upstream server was started.
- No `cargo` build was run (audit constraint); the existing release
  binary was reused sequentially. The binary predates the current
  `src/routes_misc.rs` mtime by ~2 minutes because of parallel edits,
  but the probed credential behavior matches the read source.
- The probe used only loopback, a temp directory, and the literal fake
  key `test-key-123` (plus `key-A`/`key-B`/`key-C`). No real credential
  or auth/service file was read. Temp dirs were removed and both probe
  servers stopped after the run.
- The binary does not implement `--help`: an initial invocation started
  a default server on port 4096 briefly before being stopped. It served
  no requests and wrote no credentials; all credential probes above
  used the isolated temp-dir instances.
- Working tree was dirty from parallel r19 agents; if line numbers
  shift, use the function names (`credential_list`,
  `credential_create`, `credential_activate`, `credential_delete`,
  `credential_patch`, `integration_info`) and the upstream file/line
  anchors at `d98c6c1`.
