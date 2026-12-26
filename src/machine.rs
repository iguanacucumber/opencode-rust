//! Unified in-memory machine store (experimental machine ops).
//!
//! Single source of truth for machine records + multi-use file tickets.
//! Process-local only: a restart loses both maps. HTTP machine routes,
//! the machine-link accept/refusal/drop binding, the peer driver's
//! `paired()`/`changed()` checks, the `machine_*` tools and the
//! workspace/file routes all read and mutate the same singleton
//! ([`global`]), and route-shaped helpers appear in `routes_misc` only
//! as thin wrappers over this store.
//!
//! Invite join strings use the upstream `join.ts` wire shape:
//! `"ocjoin_" + base64url(JSON{v: 1, home, secret, expires, reach})`
//! where `home` and `secret` are 32-byte base64url keys. `secret` is
//! retained on the record (spent on pairing) so link handshakes can
//! admit a fresh worker by secret and paired keys reconnect. A file
//! ticket is a bearer id bound to the exact `(machine, path)` pair it
//! was minted for.
//!
//! Wire shapes emitted here:
//! - [`MachineStore::add`] / [`MachineStore::invite_at`] return the spec
//!   `Machine.Invite`: `{name, join, expires, reach}` (`expires` in ms,
//!   TTL [`INVITE_TTL_MS`]; `join` ≤ [`JOIN_MAX_LEN`] chars).
//! - [`MachineStore::list`] / [`MachineStore::get`] return spec
//!   `Machine.Info`: `{id, status}` with the route statuses (`unpaired`,
//!   `offline`, `online` from the hello overlay, `incompatible` from a
//!   refusal).
//! - [`MachineStore::mint_ticket`] returns `{ticket, expires_in}` with
//!   `expires_in` = [`TICKET_EXPIRES_IN`] (seconds), for the route layer
//!   to embed in the spec `Machine.FileTicket` URL.
//!
//! [`MachineStore::add`] / [`invite_at`] error kinds (the `String` in
//! `Err`):
//! - [`ERR_INVALID_NAME`] (`"invalid_name"`): name fails
//!   `^[a-z][a-z0-9-]{1,62}$` or is `"local"`.
//! - [`ERR_INVALID_REACH`] (`"invalid_reach"`): reach items fail the
//!   upstream `InviteReach` shape (`{type:"url",url}` or
//!   `{type:"iroh",relays?}`).
//! - [`ERR_JOIN_TOO_LONG`] (`"join_too_long"`): minted `join` exceeds
//!   [`JOIN_MAX_LEN`].
//! - [`ERR_ALREADY_PAIRED`] (`"already_paired"`): the machine already
//!   has a proven worker key and `replace` was not requested.
//!
//! [`MachineStore::redeem_invite`] error kinds:
//! - [`ERR_MALFORMED_JOIN`] (`"malformed_join"`): missing `ocjoin_`
//!   prefix, bad/non-canonical base64url, invalid join payload shape, or
//!   no pending invite in this store matches the secret.
//! - [`ERR_EXPIRED_JOIN`] (`"expired_join"`): well-formed payload whose
//!   `expires` is at or before now (validity is `now < expires`).
//!
//! A failed `add` or redeem leaves the store unchanged. Re-adding an
//! unpaired name upserts `reach` and the invite expiry and preserves the
//! original `added_ms`; re-adding a paired name needs `replace` and
//! preserves the pairing until the new join is completed. Removing a
//! machine does not revoke its tickets; reads re-check machine existence
//! separately (r6 §4.4).

use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex, MutexGuard};

use serde_json::{Value, json};

/// Invite lifetime in milliseconds (upstream `INVITE_TTL`, 5 minutes).
#[allow(dead_code)]
pub const INVITE_TTL_MS: i64 = 300_000;

/// File-ticket lifetime in milliseconds (1 hour, upstream
/// `FILE_TICKET_TTL_SECONDS`).
#[allow(dead_code)]
pub const TICKET_TTL_MS: i64 = 3_600_000;

/// File-ticket lifetime in seconds, as returned in `expires_in`.
#[allow(dead_code)]
pub const TICKET_EXPIRES_IN: i64 = 3_600;

/// Maximum accepted `join` length (upstream `join.ts` guard).
#[allow(dead_code)]
pub const JOIN_MAX_LEN: usize = 4096;

/// [`MachineStore::add`] error kind: invalid machine name.
#[allow(dead_code)]
pub const ERR_INVALID_NAME: &str = "invalid_name";

/// [`MachineStore::invite_at`] error kind: already paired without `replace`.
#[allow(dead_code)]
pub const ERR_ALREADY_PAIRED: &str = "already_paired";

/// [`MachineStore::add`] error kind: malformed `reach`.
#[allow(dead_code)]
pub const ERR_INVALID_REACH: &str = "invalid_reach";

/// [`MachineStore::add`] error kind: minted `join` too long.
#[allow(dead_code)]
pub const ERR_JOIN_TOO_LONG: &str = "join_too_long";

/// [`MachineStore::redeem_invite`] error kind: `join` is not a
/// well-formed invite payload.
#[allow(dead_code)]
pub const ERR_MALFORMED_JOIN: &str = "malformed_join";

/// [`MachineStore::redeem_invite`] error kind: invite payload expired.
#[allow(dead_code)]
pub const ERR_EXPIRED_JOIN: &str = "expired_join";

#[allow(dead_code)]
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// `^[a-z][a-z0-9-]{1,62}$` and not `"local"` (upstream `Machines.Name`).
#[allow(dead_code)]
fn is_valid_name(name: &str) -> bool {
    if name == "local" || !(2..=63).contains(&name.len()) {
        return false;
    }
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase()) && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Every item matches upstream `InviteReach` (`Machine.Reach` URL or
/// `{type:"iroh", relays?: string[]}`), reusing the carrier-leg
/// validator so invite payloads share one reach shape.
#[allow(dead_code)]
fn is_valid_reach(reach: &[Value]) -> bool {
    crate::machine_carrier::validate_invite_reach(reach).is_ok()
}

#[allow(dead_code)]
const BASE64URL_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Manual base64url encoding (no padding), for the invite payload.
#[allow(dead_code)]
pub(crate) fn base64url_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = u32::from_be_bytes([0, chunk[0], chunk.get(1).copied().unwrap_or(0), chunk.get(2).copied().unwrap_or(0)]);
        out.push(BASE64URL_ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(BASE64URL_ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(BASE64URL_ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(BASE64URL_ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

/// Manual base64url decoding. Strict: optional trailing `=` padding is
/// accepted, but any non-alphabet byte, a lone trailing char
/// (`len % 4 == 1`), or a non-canonical encoding (non-zero trailing
/// bits) is rejected.
#[allow(dead_code)]
pub(crate) fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    if trimmed.is_empty() || trimmed.len() % 4 == 1 {
        return None;
    }
    let mut vals: Vec<u32> = Vec::with_capacity(trimmed.len());
    for &b in trimmed.as_bytes() {
        let v = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a' + 26),
            b'0'..=b'9' => u32::from(b - b'0' + 52),
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        vals.push(v);
    }
    let mut out: Vec<u8> = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for &v in chunk {
            n = (n << 6) | v;
        }
        n <<= 6 * (4 - chunk.len());
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    (base64url_encode(&out) == trimmed).then_some(out)
}

/// One registered machine, shared by HTTP routes, link binding,
/// peer driver accessors and tools.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)]
pub struct MachineRecord {
    /// Machine name (also the map key).
    pub name: String,
    /// Caller-supplied reach entries plus any appended iroh entry.
    pub reach: Vec<Value>,
    /// Pending invite secret (base64url 32 bytes; empty when spent/none).
    pub invite_secret: String,
    /// Pending-invite expiry in Unix ms (`added_ms + INVITE_TTL_MS`,
    /// refreshed on invite/re-add).
    pub invite_expires_ms: i64,
    /// Whether the pending invite allows replacing an existing pairing.
    pub invite_replace: bool,
    /// First registration instant in Unix ms (preserved on re-add).
    pub added_ms: i64,
    /// Proven worker Ed25519 key (base64url) persisted once a handshake
    /// joins this machine: `Some` = paired.
    pub worker_key: Option<String>,
    /// Socket id currently serving this machine's link, claimed at
    /// hello-accept.
    pub live_socket: Option<u64>,
    /// Prebuilt `online` status overlay from the live hello; cleared on drop.
    pub online_status: Option<Value>,
    /// Last hello refusal reason, cleared on the next accepted hello.
    pub refusal: Option<Value>,
}

/// Backwards-compatible alias for the older store surface.
#[allow(dead_code)]
pub type MachineEntry = MachineRecord;

impl MachineRecord {
    /// The proven worker key (base64url), if paired.
    #[must_use]
    pub fn worker_key(&self) -> Option<&str> {
        self.worker_key.as_deref()
    }

    /// Spec `Machine.Info` status for this record (without live route refresh).
    #[must_use]
    pub fn status_wire(&self) -> Value {
        if let Some(online) = &self.online_status {
            online.clone()
        } else if let Some(reason) = &self.refusal {
            json!({"type": "incompatible", "reason": reason})
        } else if self.worker_key.is_some() {
            json!({"type": "offline"})
        } else {
            json!({"type": "unpaired"})
        }
    }

    /// Spec `Machine.Info` `{id, status}` for this record.
    #[must_use]
    pub fn info_wire(&self) -> Value {
        json!({"id": self.name, "status": self.status_wire()})
    }

    fn fresh(name: &str, reach: Vec<Value>, now_ms: i64) -> Self {
        Self {
            name: name.to_owned(),
            reach,
            invite_secret: String::new(),
            invite_expires_ms: 0,
            invite_replace: false,
            added_ms: now_ms,
            worker_key: None,
            live_socket: None,
            online_status: None,
            refusal: None,
        }
    }
}

/// Store state: machines by name, tickets by ticket id.
#[derive(Debug, Default)]
#[allow(dead_code)]
pub struct Inner {
    /// Registered machines, keyed by name (iteration is name-sorted).
    pub machines: BTreeMap<String, MachineRecord>,
    /// Ticket id → `(machine, exact path, expiry_ms)`. Multi-use until
    /// expiry; verification never consumes.
    pub tickets: HashMap<String, (String, String, i64)>,
}

/// In-memory machine + ticket store. See the module docs.
#[allow(dead_code)]
pub struct MachineStore {
    pub inner: Mutex<Inner>,
}

static GLOBAL: LazyLock<MachineStore> = LazyLock::new(MachineStore::new);

/// Process-wide singleton shared by every machine surface (same pattern
/// as `machine_workspace::global`). `AppState` also exposes it.
#[must_use]
pub fn global() -> &'static MachineStore {
    &GLOBAL
}

impl Default for MachineStore {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl MachineStore {
    /// An empty machine store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Register (or re-invite) `name` with `reach` and mint an invite.
    ///
    /// Returns the `Machine.Invite` wire value. Errors are the documented
    /// kinds ([`ERR_INVALID_NAME`], [`ERR_INVALID_REACH`],
    /// [`ERR_JOIN_TOO_LONG`], [`ERR_ALREADY_PAIRED`]); on error the store
    /// is unchanged.
    pub fn add(&self, name: &str, reach: &[Value]) -> Result<Value, String> {
        self.add_at(name, reach, crate::types::now_ms())
    }

    /// Like [`MachineStore::add`], but stamped at the injected `now_ms`
    /// (deterministic tests / clock injection).
    pub fn add_at(&self, name: &str, reach: &[Value], now_ms: i64) -> Result<Value, String> {
        self.invite_at(name, reach, false, now_ms)
    }

    /// Mint a fresh invite for `name` (`Machines.invite`): validates the
    /// name and reach, rejects an already-paired machine unless
    /// `replace`, generates a random 32-byte secret, and stores the
    /// invite expiry on the unified record.
    pub fn invite_at(&self, name: &str, reach: &[Value], replace: bool, now_ms: i64) -> Result<Value, String> {
        if !is_valid_name(name) {
            return Err(ERR_INVALID_NAME.to_owned());
        }
        if !is_valid_reach(reach) {
            return Err(ERR_INVALID_REACH.to_owned());
        }
        let expires = now_ms.saturating_add(INVITE_TTL_MS);
        let secret = base64url_encode(&random_seed_32());
        let home = home_b64url();
        let reach = reach.to_vec();
        let payload = json!({"v": 1, "home": home, "secret": secret, "expires": expires, "reach": &reach});
        let join = format!("ocjoin_{}", base64url_encode(payload.to_string().as_bytes()));
        if join.len() > JOIN_MAX_LEN {
            return Err(ERR_JOIN_TOO_LONG.to_owned());
        }
        let mut inner = lock(&self.inner);
        if let Some(entry) = inner.machines.get_mut(name) {
            if entry.worker_key.is_some() && !replace {
                return Err(ERR_ALREADY_PAIRED.to_owned());
            }
            entry.reach.clone_from(&reach);
            entry.invite_secret = secret;
            entry.invite_expires_ms = expires;
            entry.invite_replace = replace;
        } else {
            let mut record = MachineRecord::fresh(name, reach.clone(), now_ms);
            record.invite_secret = secret;
            record.invite_expires_ms = expires;
            record.invite_replace = replace;
            inner.machines.insert(name.to_owned(), record);
        }
        Ok(json!({
            "name": name,
            "join": join,
            "expires": expires,
            "reach": reach,
        }))
    }

    /// Redeem a canonical `join` string against this store's pending
    /// invites: decode `{v:1,home,secret,expires,reach}`, validate the
    /// 32-byte keys and reach, check expiry against the wall clock and
    /// return the matching machine's spec `Machine.Info` value.
    pub fn redeem_invite(&self, join: &str) -> Result<Value, String> {
        self.redeem_invite_at(join, crate::types::now_ms())
    }

    /// Like [`MachineStore::redeem_invite`], but expiry is evaluated
    /// at the injected `now_ms` (validity is `now_ms < expires`).
    pub fn redeem_invite_at(&self, join: &str, now_ms: i64) -> Result<Value, String> {
        let malformed = || ERR_MALFORMED_JOIN.to_owned();
        if join.len() > JOIN_MAX_LEN {
            return Err(malformed());
        }
        let Some(payload) = join.strip_prefix("ocjoin_") else {
            return Err(malformed());
        };
        let Some(bytes) = base64url_decode(payload) else {
            return Err(malformed());
        };
        let Ok(payload) = serde_json::from_slice::<Value>(&bytes) else {
            return Err(malformed());
        };
        let Some(obj) = payload.as_object() else {
            return Err(malformed());
        };
        if obj.len() != 5 {
            return Err(malformed());
        }
        let (Some(v), Some(home), Some(secret), Some(expires), Some(reach)) = (
            obj.get("v").and_then(Value::as_i64),
            obj.get("home").and_then(Value::as_str),
            obj.get("secret").and_then(Value::as_str),
            obj.get("expires").and_then(Value::as_i64),
            obj.get("reach").and_then(Value::as_array),
        ) else {
            return Err(malformed());
        };
        if v != 1
            || base64url_decode(home).as_ref().is_none_or(|key| key.len() != 32)
            || base64url_decode(secret).as_ref().is_none_or(|key| key.len() != 32)
            || !is_valid_reach(reach)
        {
            return Err(malformed());
        }
        if expires <= now_ms {
            return Err(ERR_EXPIRED_JOIN.to_owned());
        }
        let inner = lock(&self.inner);
        let Some(entry) = inner.machines.values().find(|entry| entry.invite_secret == secret) else {
            return Err(malformed());
        };
        Ok(entry.info_wire())
    }

    /// All machines as spec `Machine.Info` values, sorted by id.
    #[must_use]
    pub fn list(&self) -> Vec<Value> {
        lock(&self.inner).machines.values().map(MachineRecord::info_wire).collect()
    }

    /// One machine as a `Machine.Info` value, or `None` if unknown.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Value> {
        lock(&self.inner).machines.get(name).map(MachineRecord::info_wire)
    }

    /// One stored record (including route/link fields), or `None`.
    #[must_use]
    pub fn get_entry(&self, name: &str) -> Option<MachineRecord> {
        lock(&self.inner).machines.get(name).cloned()
    }

    /// Alias for [`Self::get_entry`] used by the route layer.
    #[must_use]
    pub fn get_record(&self, name: &str) -> Option<MachineRecord> {
        self.get_entry(name)
    }

    /// All records sorted by name (cloned snapshot).
    #[must_use]
    pub fn snapshot_records(&self) -> Vec<MachineRecord> {
        lock(&self.inner).machines.values().cloned().collect()
    }

    /// Whether `name` is registered.
    #[must_use]
    pub fn registered(&self, name: &str) -> bool {
        lock(&self.inner).machines.contains_key(name)
    }

    /// The proven worker key for `machine`: outer `None` = no record,
    /// `Some(None)` = known but never paired, `Some(Some(key))` = paired.
    #[must_use]
    pub fn worker_key(&self, name: &str) -> Option<Option<String>> {
        lock(&self.inner)
            .machines
            .get(name)
            .map(|rec| rec.worker_key().map(ToOwned::to_owned))
    }

    /// Mutate one existing record under the store lock; `None` when
    /// `name` is unknown. Closure must not call back into the store.
    pub fn with_record_mut<T>(&self, name: &str, f: impl FnOnce(&mut MachineRecord) -> T) -> Option<T> {
        let mut inner = lock(&self.inner);
        inner.machines.get_mut(name).map(f)
    }

    /// Insert an empty record for `name`, replacing any previous one
    /// (test-only seed used by link/route unit tests).
    #[cfg(test)]
    pub fn seed_record(&self, name: &str) {
        let mut inner = lock(&self.inner);
        inner
            .machines
            .insert(name.to_owned(), MachineRecord::fresh(name, Vec::new(), crate::types::now_ms()));
    }

    /// Delete `name`; `true` if it was registered. Tickets minted for
    /// the name are kept (verify stays path-bound; reads re-check
    /// existence).
    #[must_use]
    pub fn remove(&self, name: &str) -> bool {
        lock(&self.inner).machines.remove(name).is_some()
    }

    /// Mint a multi-use ticket for the exact `(machine, path)` pair.
    /// No existence check: the route layer owns path parsing, and
    /// reads re-check machine/file existence. Returns
    /// `{ticket, expires_in}` with `expires_in` in seconds; expired
    /// tickets are pruned first.
    #[must_use]
    pub fn mint_ticket(&self, machine: &str, path: &str) -> Value {
        self.mint_ticket_at(machine, path, crate::types::now_ms())
    }

    /// Like [`MachineStore::mint_ticket`], but stamped at `now_ms`.
    #[must_use]
    pub fn mint_ticket_at(&self, machine: &str, path: &str, now_ms: i64) -> Value {
        let expiry_ms = now_ms.saturating_add(TICKET_TTL_MS);
        let mut inner = lock(&self.inner);
        inner.tickets.retain(|_, (_, _, expiry)| *expiry > now_ms);
        loop {
            let ticket = crate::types::gen_id("ticket");
            if inner.tickets.contains_key(&ticket) {
                continue;
            }
            inner
                .tickets
                .insert(ticket.clone(), (machine.to_owned(), path.to_owned(), expiry_ms));
            return json!({"ticket": ticket, "expires_in": TICKET_EXPIRES_IN});
        }
    }

    /// Whether `ticket` is live for exactly `(machine, path)` right
    /// now. Multi-use: never consumes. An expired entry is removed on
    /// sight; validity is `now < expiry`.
    #[must_use]
    pub fn verify_ticket(&self, ticket: &str, machine: &str, path: &str) -> bool {
        self.verify_ticket_at(ticket, machine, path, crate::types::now_ms())
    }

    /// Like [`MachineStore::verify_ticket`], but evaluated at `now_ms`.
    #[must_use]
    pub fn verify_ticket_at(&self, ticket: &str, machine: &str, path: &str, now_ms: i64) -> bool {
        let mut inner = lock(&self.inner);
        match inner.tickets.get(ticket).cloned() {
            Some((m, p, expiry)) if expiry > now_ms => m == machine && p == path,
            Some(_) => {
                inner.tickets.remove(ticket);
                false
            }
            None => false,
        }
    }
}

/// Env override for the persistent home seed: 32 bytes as 64-char hex
/// or unpadded base64url (43 chars). When valid it wins over every
/// other source (tests/determinism); an invalid value is ignored.
pub const MACHINE_HOME_SEED_ENV: &str = "OPENCODE_RUST_MACHINE_HOME_SEED";

/// `schema_meta` key holding the base64url-encoded home seed (upstream
/// KV `machine.home-key`, mirrored on the Rust DB written by
/// `storage::Db::open`).
pub const MACHINE_HOME_SEED_META_KEY: &str = "machine.home-key";

pub(crate) fn random_seed_32() -> [u8; 32] {
    use ring::rand::SecureRandom as _;
    let mut seed = [0u8; 32];
    let rng = ring::rand::SystemRandom::new();
    rng.fill(&mut seed).expect("system RNG must provide machine seed material");
    seed
}

/// Parse a home seed from [`MACHINE_HOME_SEED_ENV`] text (or a stored
/// `schema_meta` value): exactly 32 bytes as 64-char hex (either case)
/// or unpadded base64url. `None` on any other shape.
#[must_use]
#[allow(dead_code)]
pub fn parse_home_seed_value(value: &str) -> Option<[u8; 32]> {
    let value = value.trim();
    if value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut seed = [0u8; 32];
        for (i, pair) in value.as_bytes().chunks(2).enumerate() {
            let hi = (pair[0] as char).to_digit(16)? as u8;
            let lo = (pair[1] as char).to_digit(16)? as u8;
            seed[i] = (hi << 4) | lo;
        }
        return Some(seed);
    }
    let decoded = base64url_decode(value)?;
    <[u8; 32]>::try_from(decoded).ok()
}

#[allow(dead_code)]
fn env_home_seed() -> Option<[u8; 32]> {
    crate::types::env_var_compat(MACHINE_HOME_SEED_ENV)
        .ok()
        .and_then(|v| parse_home_seed_value(&v))
}

/// Load-or-generate the home seed persisted in `db_path`'s
/// `schema_meta` table under [`MACHINE_HOME_SEED_META_KEY`]
/// (base64url, upstream KV `machine.home-key` form).
///
/// `None` — the caller falls back — when the DB file does not exist
/// (unit contexts without a server DB yet) or cannot be opened/
/// written. A concurrent first generation converges: the insert is
/// `OR IGNORE` and the stored value is re-read, so every process
/// ends up with the one persisted seed.
#[must_use]
#[allow(dead_code)]
pub fn home_seed_for_db(db_path: &std::path::Path) -> Option<[u8; 32]> {
    if !db_path.is_file() {
        return None;
    }
    let conn = rusqlite::Connection::open(db_path).ok()?;
    conn.busy_timeout(std::time::Duration::from_secs(5)).ok()?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .ok()?;
    let stored = |conn: &rusqlite::Connection| -> Option<String> {
        match conn.query_row("SELECT value FROM schema_meta WHERE key = ?1", [MACHINE_HOME_SEED_META_KEY], |r| {
            r.get(0)
        }) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(_) => None,
        }
    };
    if let Some(seed) = stored(&conn).and_then(|v| parse_home_seed_value(&v)) {
        return Some(seed);
    }
    let seed = random_seed_32();
    let encoded = crate::machine_noise::base64url_encode(&seed);
    conn.execute(
        "INSERT OR IGNORE INTO schema_meta(key, value) VALUES(?1, ?2)",
        rusqlite::params![MACHINE_HOME_SEED_META_KEY, encoded],
    )
    .ok()?;
    stored(&conn).and_then(|v| parse_home_seed_value(&v))
}

/// The server DB path whose `schema_meta` holds the home seed,
/// mirroring `main.rs` resolution (`OPENCODE_RUST_DB`, else
/// `$XDG_DATA_HOME/opencode/opencode.db`, else
/// `~/.local/share/opencode/opencode.db`). `None` for
/// `:memory:`/empty overrides and — in unit-test builds only, when no
/// explicit override is set — at all, so `cargo test` never touches
/// the developer's real DB.
#[allow(dead_code)]
fn default_home_db_path() -> Option<std::path::PathBuf> {
    match crate::types::env_var_compat("OPENCODE_RUST_DB") {
        Ok(p) if !p.trim().is_empty() && p.trim() != ":memory:" => Some(std::path::PathBuf::from(p)),
        Ok(_) => None,
        Err(_) if cfg!(test) => None,
        Err(_) => {
            let base = match std::env::var_os("XDG_DATA_HOME") {
                Some(x) if !x.is_empty() => std::path::PathBuf::from(x),
                _ => std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share"),
            };
            Some(base.join("opencode/opencode.db"))
        }
    }
}

/// Process-local seed override for embedders such as the workerd profile,
/// whose Identity lives in Durable Object KV rather than the DB file. Set
/// before the first [`home_seed`] call; the explicit env override still wins.
static HOME_SEED_OVERRIDE: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();

/// Install the workerd-profile Identity seed loaded from Durable Object KV.
#[allow(dead_code)]
pub fn set_home_seed_override(seed: [u8; 32]) {
    let _ = HOME_SEED_OVERRIDE.set(seed);
}

/// The single home-seed source shared by `machine_add` (join `home`)
/// and the machine-link handler: env override
/// ([`MACHINE_HOME_SEED_ENV`]) first, then a profile-injected seed
/// ([`set_home_seed_override`]), then the DB-persisted seed
/// ([`home_seed_for_db`]), then a process-stable `/dev/urandom`
/// fallback (unit contexts with no server DB). The non-env result is
/// cached per process; the persisted/env value is identical across
/// calls and restarts.
#[must_use]
#[allow(dead_code)]
pub fn home_seed() -> [u8; 32] {
    if let Some(seed) = env_home_seed() {
        return seed;
    }
    if let Some(seed) = HOME_SEED_OVERRIDE.get() {
        return *seed;
    }
    static SEED: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    *SEED.get_or_init(|| {
        default_home_db_path()
            .and_then(|p| home_seed_for_db(&p))
            .unwrap_or_else(random_seed_32)
    })
}

/// The join `home` for a seed: its Ed25519 public key, unpadded
/// base64url (`machine_noise::Identity`, upstream
/// `identity.ts` seed → keypair).
#[must_use]
#[allow(dead_code)]
pub fn home_b64url_for_seed(seed: [u8; 32]) -> String {
    crate::machine_noise::Identity::from_seed_array(seed).home_b64url()
}

/// The join `home` for this server's persistent home identity
/// ([`home_seed`]) — what `machine_add` mints and the link handler's
/// message 2 is checked against.
#[must_use]
#[allow(dead_code)]
pub fn home_b64url() -> String {
    home_b64url_for_seed(home_seed())
}

/// Spec `Machine.Info` for one entry (kept as a helper for tests/callers
/// that used the pre-unification surface).
#[allow(dead_code)]
fn info_wire(entry: &MachineEntry) -> Value {
    entry.info_wire()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    const T0: i64 = 1_700_000_000_000;

    fn keys(v: &Value) -> BTreeSet<&str> {
        v.as_object().expect("wire value is an object").keys().map(String::as_str).collect()
    }

    fn url_reach() -> Vec<Value> {
        vec![json!({"type": "url", "url": "ws://127.0.0.1:4096"})]
    }

    #[test]
    fn add_valid_returns_invite_wire_and_stores_entry() {
        let store = MachineStore::new();
        let invite = store.add_at("alpha", &url_reach(), T0).unwrap();
        assert_eq!(keys(&invite), BTreeSet::from(["expires", "join", "name", "reach"]));
        assert_eq!(invite["name"], "alpha");
        assert!(invite["join"].as_str().unwrap().starts_with("ocjoin_"));
        assert_eq!(invite["expires"], json!(T0 + INVITE_TTL_MS));
        assert_eq!(invite["reach"], json!(url_reach()));

        let entry = store.get_entry("alpha").unwrap();
        assert_eq!(entry.name, "alpha");
        assert_eq!(entry.reach, url_reach());
        assert_eq!(entry.invite_expires_ms, T0 + INVITE_TTL_MS);
        assert_eq!(entry.added_ms, T0);
        assert!(!entry.invite_secret.is_empty());
        // One canonical join shape: `{v:1, home, secret, expires, reach}`.
        let join = invite["join"].as_str().unwrap();
        let payload: Value = serde_json::from_slice(&base64url_decode(join.strip_prefix("ocjoin_").unwrap()).unwrap()).unwrap();
        assert_eq!(keys(&payload), BTreeSet::from(["expires", "home", "reach", "secret", "v"]));
        assert_eq!(payload["v"], json!(1));
        assert_eq!(payload["home"], json!(home_b64url()));
        assert_eq!(payload["secret"], json!(entry.invite_secret));
        assert_eq!(payload["expires"], json!(T0 + INVITE_TTL_MS));
        assert_eq!(payload["reach"], json!(url_reach()));
        assert_eq!(base64url_decode(payload["secret"].as_str().unwrap()).unwrap().len(), 32);
    }

    #[test]
    fn add_rejects_invalid_names_and_leaves_store_unchanged() {
        let store = MachineStore::new();
        let long = "a".repeat(64);
        let bad = ["", "a", "1abc", "-abc", "Alpha", "a_b", "a b", "local", long.as_str()];
        for name in bad {
            assert_eq!(
                store.add_at(name, &url_reach(), T0),
                Err(ERR_INVALID_NAME.to_owned()),
                "name {name:?}"
            );
        }
        assert!(store.list().is_empty());
        assert_eq!(lock(&store.inner).machines.len(), 0);
    }

    #[test]
    fn add_accepts_name_boundaries() {
        let store = MachineStore::new();
        assert!(store.add_at("ab", &url_reach(), T0).is_ok());
        assert!(store.add_at("a-1-b", &[], T0).is_ok());
        let max63 = format!("a{}", "b".repeat(62));
        assert_eq!(max63.len(), 63);
        assert!(store.add_at(&max63, &url_reach(), T0).is_ok());
        assert_eq!(store.list().len(), 3);
    }

    #[test]
    fn add_rejects_invalid_reach_and_leaves_store_unchanged() {
        let store = MachineStore::new();
        let bad: Vec<Vec<Value>> = vec![
            vec![json!({"type": "url"})],
            vec![json!({"url": "ws://x"})],
            vec![json!({"type": "url", "url": 7})],
            vec![json!({"type": "url", "url": "ws://x", "extra": true})],
            vec![Value::String("ws://x".into())],
            vec![json!({"type": "iroh", "relays": [42]})],
        ];
        for reach in &bad {
            assert_eq!(
                store.add_at("alpha", reach, T0),
                Err(ERR_INVALID_REACH.to_owned()),
                "reach {reach:?}"
            );
        }
        assert!(store.list().is_empty());
        // Canonical InviteReach accepts URL and iroh entries together.
        let ok = [json!({"type": "url", "url": "ws://x"}), json!({"type": "iroh"})];
        assert!(store.add_at("alpha", &ok, T0).is_ok());
    }

    #[test]
    fn paired_add_requires_replace_and_preserves_pairing_until_rejoin() {
        let store = MachineStore::new();
        store.add_at("alpha", &url_reach(), T0).unwrap();
        let mut key = [0u8; 32];
        key[0] = 7;
        let key_b64 = base64url_encode(&key);
        store
            .with_record_mut("alpha", |rec| rec.worker_key = Some(key_b64.clone()))
            .unwrap();
        assert_eq!(store.add_at("alpha", &url_reach(), T0 + 1), Err(ERR_ALREADY_PAIRED.to_owned()));
        let replaced = store.invite_at("alpha", &url_reach(), true, T0 + 2).unwrap();
        assert_eq!(replaced["name"], "alpha");
        assert_eq!(store.worker_key("alpha"), Some(Some(key_b64)), "pairing kept until re-join");
    }

    #[test]
    fn add_readd_upserts_reach_and_invite_but_preserves_added_ms() {
        let store = MachineStore::new();
        let first = store.add_at("alpha", &url_reach(), T0).unwrap();
        let second_reach = vec![json!({"type": "url", "url": "ws://other:1"})];
        let second = store.add_at("alpha", &second_reach, T0 + 60_000).unwrap();
        assert_ne!(first["join"], second["join"]);
        assert_eq!(second["expires"], json!(T0 + 60_000 + INVITE_TTL_MS));

        let entry = store.get_entry("alpha").unwrap();
        assert_eq!(entry.reach, second_reach);
        assert_eq!(entry.added_ms, T0);
        assert_eq!(entry.invite_expires_ms, T0 + 60_000 + INVITE_TTL_MS);
        assert_eq!(store.list().len(), 1);
    }

    #[test]
    fn list_is_sorted_info_wire_without_connection() {
        let store = MachineStore::new();
        assert_eq!(store.list(), Vec::<Value>::new());
        store.add_at("zeta", &url_reach(), T0).unwrap();
        store.add_at("alpha", &url_reach(), T0).unwrap();

        let list = store.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["id"], "alpha");
        assert_eq!(list[1]["id"], "zeta");
        for info in &list {
            assert_eq!(keys(info), BTreeSet::from(["id", "status"]));
            assert_eq!(keys(&info["status"]), BTreeSet::from(["type"]));
            assert_eq!(info["status"]["type"], "unpaired");
        }
        // Link state + pairing feed the same record's status.
        store.with_record_mut("alpha", |rec| {
            rec.online_status = Some(json!({"type": "online", "os": "linux", "arch": "x64"}));
        });
        assert_eq!(store.get("alpha").unwrap()["status"]["type"], "online");
        store.with_record_mut("alpha", |rec| {
            rec.online_status = None;
            rec.worker_key = Some("key".to_owned());
        });
        assert_eq!(store.get("alpha").unwrap()["status"]["type"], "offline");
    }

    #[test]
    fn get_hit_matches_list_element_and_miss_is_none() {
        let store = MachineStore::new();
        assert_eq!(store.get("alpha"), None);
        assert_eq!(store.get_entry("alpha"), None);
        store.add_at("alpha", &url_reach(), T0).unwrap();
        assert_eq!(store.get("alpha").unwrap(), store.list()[0]);
        assert_eq!(store.get_entry("alpha").unwrap().name, "alpha");
    }

    #[test]
    fn remove_reports_presence_and_keeps_tickets() {
        let store = MachineStore::new();
        assert!(!store.remove("alpha"));
        store.add_at("alpha", &url_reach(), T0).unwrap();
        let minted = store.mint_ticket_at("alpha", "alpha:/a.txt", T0);
        let ticket = minted["ticket"].as_str().unwrap().to_owned();

        assert!(store.remove("alpha"));
        assert_eq!(store.get("alpha"), None);
        assert!(!store.remove("alpha"));

        // Removal does not revoke tickets (r6 §4.4); a re-added machine
        // with the same name verifies against the old ticket again.
        assert!(store.verify_ticket_at(&ticket, "alpha", "alpha:/a.txt", T0 + 1));
        store.add_at("alpha", &url_reach(), T0 + 2).unwrap();
        assert!(store.verify_ticket_at(&ticket, "alpha", "alpha:/a.txt", T0 + 3));
    }

    #[test]
    fn mint_ticket_shape_and_multiuse_verify() {
        let store = MachineStore::new();
        let minted = store.mint_ticket_at("alpha", "alpha:/a.txt", T0);
        assert_eq!(keys(&minted), BTreeSet::from(["expires_in", "ticket"]));
        assert_eq!(minted["expires_in"], json!(TICKET_EXPIRES_IN));
        assert_eq!(TICKET_EXPIRES_IN, 3_600);
        let ticket = minted["ticket"].as_str().unwrap();
        assert!(ticket.starts_with("ticket_"), "ticket {ticket:?}");

        // Multi-use: verification does not consume.
        assert!(store.verify_ticket_at(ticket, "alpha", "alpha:/a.txt", T0));
        assert!(store.verify_ticket_at(ticket, "alpha", "alpha:/a.txt", T0 + 1));
        // Exact machine and path binding.
        assert!(!store.verify_ticket_at(ticket, "alpha", "alpha:/b.txt", T0));
        assert!(!store.verify_ticket_at(ticket, "other", "alpha:/a.txt", T0));
        assert!(!store.verify_ticket_at("ticket_nope", "alpha", "alpha:/a.txt", T0));

        let again = store.mint_ticket_at("alpha", "alpha:/a.txt", T0);
        assert_ne!(again["ticket"], minted["ticket"]);
    }

    #[test]
    fn ticket_expiry_boundary_removes_on_sight() {
        let store = MachineStore::new();
        let minted = store.mint_ticket_at("alpha", "alpha:/a.txt", T0);
        let ticket = minted["ticket"].as_str().unwrap().to_owned();

        assert!(store.verify_ticket_at(&ticket, "alpha", "alpha:/a.txt", T0 + TICKET_TTL_MS - 1));
        assert!(!store.verify_ticket_at(&ticket, "alpha", "alpha:/a.txt", T0 + TICKET_TTL_MS));
        assert!(lock(&store.inner).tickets.is_empty());
        assert!(!store.verify_ticket_at(&ticket, "alpha", "alpha:/a.txt", T0));
    }

    #[test]
    fn mint_ticket_prunes_expired_entries() {
        let store = MachineStore::new();
        let stale = store.mint_ticket_at("alpha", "alpha:/a.txt", T0)["ticket"]
            .as_str()
            .unwrap()
            .to_owned();
        let fresh = store.mint_ticket_at("alpha", "alpha:/b.txt", T0 + TICKET_TTL_MS);
        let fresh_ticket = fresh["ticket"].as_str().unwrap().to_owned();
        assert!(!lock(&store.inner).tickets.contains_key(&stale));
        assert!(store.verify_ticket_at(&fresh_ticket, "alpha", "alpha:/b.txt", T0 + TICKET_TTL_MS));
    }

    #[test]
    fn mint_ticket_needs_no_registered_machine() {
        let store = MachineStore::new();
        let minted = store.mint_ticket_at("ghost", "ghost:/x", T0);
        let ticket = minted["ticket"].as_str().unwrap();
        assert!(store.verify_ticket_at(ticket, "ghost", "ghost:/x", T0));
        assert_eq!(store.get("ghost"), None);
    }

    #[test]
    fn redeem_roundtrip_add_to_redeem_to_list() {
        let source = MachineStore::new();
        let invite = source.add_at("alpha", &url_reach(), T0).unwrap();
        let join = invite["join"].as_str().unwrap().to_owned();

        // The join payload is exactly the upstream canonical wire.
        let payload: Value = serde_json::from_slice(&base64url_decode(join.strip_prefix("ocjoin_").unwrap()).unwrap()).unwrap();
        assert_eq!(keys(&payload), BTreeSet::from(["expires", "home", "reach", "secret", "v"]));
        assert_eq!(payload["v"], 1);
        assert_eq!(payload["reach"], json!(url_reach()));
        assert_eq!(payload["expires"], T0 + INVITE_TTL_MS);

        // Redeeming matches this store's pending invite secret and
        // returns the same Machine.Info wire as list/get.
        let info = source.redeem_invite_at(&join, T0 + 1).unwrap();
        assert_eq!(keys(&info), BTreeSet::from(["id", "status"]));
        assert_eq!(info["id"], "alpha");
        assert_eq!(source.list(), vec![info.clone()]);
        assert_eq!(source.get("alpha").unwrap(), info);
        let entry = source.get_entry("alpha").unwrap();
        assert_eq!(entry.reach, url_reach());
        assert_eq!(entry.invite_expires_ms, T0 + INVITE_TTL_MS);
        assert_eq!(entry.added_ms, T0);

        // A different store has no matching pending invite.
        assert_eq!(
            MachineStore::new().redeem_invite_at(&join, T0 + 1),
            Err(ERR_MALFORMED_JOIN.to_owned())
        );

        // Wall-clock wrapper redeems a just-minted join on its store.
        let other = MachineStore::new();
        let minted = other.add("beta", &url_reach()).unwrap();
        let info = other.redeem_invite(minted["join"].as_str().unwrap()).unwrap();
        assert_eq!(info["id"], "beta");
        assert!(other.list().iter().any(|m| m["id"] == "beta"));
    }

    #[test]
    fn redeem_expired_at_boundary_leaves_store_unchanged() {
        let source = MachineStore::new();
        let invite = source.add_at("alpha", &url_reach(), T0).unwrap();
        let join = invite["join"].as_str().unwrap().to_owned();
        let expires = T0 + INVITE_TTL_MS;

        // One ms before expiry still redeems.
        assert!(source.redeem_invite_at(&join, expires - 1).is_ok());
        for now in [expires, expires + 1] {
            let target = MachineStore::new();
            assert_eq!(target.redeem_invite_at(&join, now), Err(ERR_EXPIRED_JOIN.to_owned()), "now {now}");
            assert!(target.list().is_empty());
            assert_eq!(target.get_entry("alpha"), None);
            assert_eq!(source.get_entry("alpha").unwrap().name, "alpha");
        }
    }

    #[test]
    fn redeem_rejects_tampered_and_malformed_joins() {
        let source = MachineStore::new();
        let invite = source.add_at("alpha", &url_reach(), T0).unwrap();
        let join = invite["join"].as_str().unwrap().to_owned();
        let payload = join.strip_prefix("ocjoin_").unwrap().to_owned();
        let secret = base64url_encode(&[9u8; 32]);
        let home = home_b64url();

        // Flip the first payload char: the first decoded byte is no
        // longer `{`, so the payload cannot parse as a JSON object.
        let first = if payload.starts_with('A') { 'B' } else { 'A' };
        let flipped = format!("ocjoin_{first}{}", &payload[1..]);
        // Truncate the payload in half: the decoded JSON is cut off.
        let truncated = format!("ocjoin_{}", &payload[..payload.len() / 2]);

        let craft = |v: Value| format!("ocjoin_{}", base64url_encode(v.to_string().as_bytes()));
        let canonical = |v: i64, home: &str, secret: &str, expires: Value, reach: Value| json!({"v": v, "home": home, "secret": secret, "expires": expires, "reach": reach});
        let bad_version = craft(canonical(2, &home, &secret, json!(T0 + 1000), json!(url_reach())));
        let bad_home = craft(canonical(1, "short", &secret, json!(T0 + 1000), json!(url_reach())));
        let bad_secret = craft(canonical(1, &home, "short", json!(T0 + 1000), json!(url_reach())));
        let bad_reach = craft(canonical(1, &home, &secret, json!(T0 + 1000), json!([{"type": "url"}])));
        let missing_expires = craft(json!({"v": 1, "home": home, "secret": secret, "reach": url_reach()}));
        let extra_key = craft(json!({"v": 1, "home": home, "secret": secret, "expires": T0 + 1000, "reach": url_reach(), "extra": true}));
        let string_expires = craft(canonical(1, &home, &secret, json!("soon"), json!(url_reach())));
        let unknown_secret = craft(canonical(
            1,
            &home,
            &base64url_encode(&[8u8; 32]),
            json!(T0 + 1000),
            json!(url_reach()),
        ));
        let not_json = format!("ocjoin_{}", base64url_encode(b"hello"));
        let not_object = craft(json!(["alpha"]));

        let cases = [
            String::new(),
            "ocjoin_".to_owned(),
            payload.clone(),
            format!("ocjoin_{payload}!"),
            "ocjoin_!!!".to_owned(),
            flipped,
            truncated,
            bad_version,
            bad_home,
            bad_secret,
            bad_reach,
            missing_expires,
            extra_key,
            string_expires,
            unknown_secret,
            not_json,
            not_object,
        ];
        for case in &cases {
            let target = MachineStore::new();
            assert_eq!(
                target.redeem_invite_at(case, T0 + 1),
                Err(ERR_MALFORMED_JOIN.to_owned()),
                "join {case:?}"
            );
            assert!(target.list().is_empty(), "store unchanged for {case:?}");
        }
        // The real payload (without its prefix) is not a join either.
        assert_eq!(source.redeem_invite_at(&payload, T0 + 1), Err(ERR_MALFORMED_JOIN.to_owned()));
    }

    #[test]
    fn base64url_known_vectors_roundtrip_and_rejects() {
        assert_eq!(base64url_encode(b""), "");
        assert_eq!(base64url_encode(b"f"), "Zg");
        assert_eq!(base64url_encode(b"fo"), "Zm8");
        assert_eq!(base64url_encode(b"foo"), "Zm9v");
        assert_eq!(base64url_encode(b"hello"), "aGVsbG8");
        assert_eq!(base64url_encode(&[0xff, 0xfe]), "__4");
        assert_eq!(base64url_decode("Zm9v"), Some(b"foo".to_vec()));
        assert_eq!(base64url_decode("Zg=="), Some(b"f".to_vec()));
        assert_eq!(base64url_decode(""), None);
        assert_eq!(base64url_decode("Z"), None);
        assert_eq!(base64url_decode("Z!"), None);
        // `Zh` decodes towards `f` but has non-zero trailing bits.
        assert_eq!(base64url_decode("Zh"), None);

        let data: Vec<u8> = (0..=255u8).collect();
        for len in 1..=data.len() {
            let slice = &data[..len];
            assert_eq!(base64url_decode(&base64url_encode(slice)), Some(slice.to_vec()), "len {len}");
        }
    }

    #[test]
    fn wall_clock_wrappers_roundtrip() {
        let store = MachineStore::new();
        let before = crate::types::now_ms();
        let invite = store.add("alpha", &url_reach()).unwrap();
        let after = crate::types::now_ms();
        let expires = invite["expires"].as_i64().unwrap();
        assert!((before + INVITE_TTL_MS..=after + INVITE_TTL_MS).contains(&expires));

        let minted = store.mint_ticket("alpha", "alpha:/a.txt");
        let ticket = minted["ticket"].as_str().unwrap();
        assert!(store.verify_ticket(ticket, "alpha", "alpha:/a.txt"));
        assert!(store.remove("alpha"));
    }
}

/// `400 InvalidRequestError{kind, field, message}` body shared by the
/// `*_response` helpers below. `InvalidRequestErrorEncoded` allows exactly
/// `_tag`/`message` plus optional `kind`/`field`, so no other keys are added.
#[allow(dead_code)]
fn invalid_request_body(kind: &str, field: &str, message: &str) -> Value {
    crate::types::err_body("InvalidRequestError", message, vec![("kind", json!(kind)), ("field", json!(field))])
}

/// Handler-ready `(status, body)` for redeeming a `join` string via
/// [`MachineStore::redeem_invite`] (wall clock). See [`redeem_response_at`]
/// for the status mapping and the spec evidence behind it.
#[must_use]
#[allow(dead_code)]
pub fn redeem_response(store: &MachineStore, join: &str) -> (u16, Value) {
    redeem_response_at(store, join, crate::types::now_ms())
}

/// Like [`redeem_response`], but expiry is evaluated at the injected
/// `now_ms` (validity is `now_ms < expires`, as in
/// [`MachineStore::redeem_invite_at`]).
///
/// Mapping:
/// - success: `200` with the bare spec `Machine.Info` wire returned by
///   `redeem_invite` (`{id, status}`; a route wiring a spec envelope wraps
///   it as `{data: …}` itself).
/// - [`ERR_MALFORMED_JOIN`]: `400 InvalidRequestError{kind: "malformed_join",
///   field: "join"}`.
/// - [`ERR_EXPIRED_JOIN`]: `400 InvalidRequestError{kind: "expired_join",
///   field: "join"}` — deliberately not `410`: verified in
///   `docs/spec/openapi.json`, there is no machine/join (or redeem/invite)
///   path, no `410` response on any operation, and no Gone-style error
///   schema; the nearest machine op, `POST /api/experimental/machine`
///   (`experimental.machine.add`), declares `400 InvalidRequestError` for
///   client errors. Expiry stays distinguishable via `kind`, so a future
///   local-only route can remap this one arm to `410` if that deviation is
///   wanted.
///
/// On error the store is unchanged (as in `redeem_invite`).
#[must_use]
#[allow(dead_code)]
pub fn redeem_response_at(store: &MachineStore, join: &str, now_ms: i64) -> (u16, Value) {
    match store.redeem_invite_at(join, now_ms) {
        Ok(info) => (200, info),
        Err(kind) if kind == ERR_EXPIRED_JOIN => (
            400,
            invalid_request_body(ERR_EXPIRED_JOIN, "join", "join has expired; request a new invite"),
        ),
        Err(kind) if kind == ERR_MALFORMED_JOIN => (
            400,
            invalid_request_body(ERR_MALFORMED_JOIN, "join", "join is not a valid machine invite"),
        ),
        Err(kind) => (400, invalid_request_body(&kind, "join", "join is not a valid machine invite")),
    }
}

/// Handler-ready `(status, body)` for minting an invite via
/// [`MachineStore::add`] (wall clock). See [`invite_response_at`].
#[must_use]
#[allow(dead_code)]
pub fn invite_response(store: &MachineStore, name: &str, reach: &[Value]) -> (u16, Value) {
    invite_response_at(store, name, reach, crate::types::now_ms())
}

/// Like [`invite_response`], but stamped at the injected `now_ms`
/// (as in [`MachineStore::add_at`]).
///
/// Mapping, following the spec op `POST /api/experimental/machine`
/// (`experimental.machine.add`: `200 {data: Machine.Invite}`, `400
/// InvalidRequestError`):
/// - success: `200` with the bare spec `Machine.Invite` wire returned by
///   `add` (`{name, join, expires, reach}`; a route wiring the spec
///   envelope wraps it as `{data: …}` itself).
/// - [`ERR_INVALID_NAME`]: `400` with `kind: "invalid_name"`,
///   `field: "name"` and the upstream message.
/// - [`ERR_INVALID_REACH`]: `400` with `kind: "invalid_reach"`,
///   `field: "reach"`.
/// - [`ERR_JOIN_TOO_LONG`]: `400` with `kind: "join_too_long"`,
///   `field: "reach"`.
///
/// On error the store is unchanged (as in `add`).
#[must_use]
#[allow(dead_code)]
pub fn invite_response_at(store: &MachineStore, name: &str, reach: &[Value], now_ms: i64) -> (u16, Value) {
    match store.add_at(name, reach, now_ms) {
        Ok(invite) => (200, invite),
        Err(kind) if kind == ERR_INVALID_NAME => (
            400,
            invalid_request_body(
                ERR_INVALID_NAME,
                "name",
                &format!(
                    "\"{name}\" is not a machine name. Use lowercase letters, digits and hyphens, starting with a letter, 2 to 63 characters, and not \"local\"."
                ),
            ),
        ),
        Err(kind) if kind == ERR_INVALID_REACH => (
            400,
            invalid_request_body(ERR_INVALID_REACH, "reach", "reach items must be {type: \"url\", url: string}"),
        ),
        Err(kind) if kind == ERR_JOIN_TOO_LONG => (
            400,
            invalid_request_body(ERR_JOIN_TOO_LONG, "reach", "\"reach\" join string exceeds 4096 characters"),
        ),
        Err(kind) => (400, invalid_request_body(&kind, "reach", "invalid machine invite request")),
    }
}

#[cfg(test)]
mod response_tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    const T0: i64 = 1_700_000_000_000;

    fn keys(v: &Value) -> BTreeSet<&str> {
        v.as_object().expect("body is an object").keys().map(String::as_str).collect()
    }

    fn url_reach() -> Vec<Value> {
        vec![json!({"type": "url", "url": "ws://127.0.0.1:4096"})]
    }

    fn assert_invalid_request(body: &Value, kind: &str, field: &str) {
        assert_eq!(keys(body), BTreeSet::from(["_tag", "field", "kind", "message"]), "body {body:?}");
        assert_eq!(body["_tag"], "InvalidRequestError");
        assert_eq!(body["kind"], json!(kind));
        assert_eq!(body["field"], json!(field));
        assert!(body["message"].as_str().is_some_and(|m| !m.is_empty()));
    }

    #[test]
    fn redeem_response_success_is_200_bare_machine_info_and_persists() {
        let source = MachineStore::new();
        let invite = source.add_at("alpha", &url_reach(), T0).unwrap();
        let join = invite["join"].as_str().unwrap().to_owned();

        let (status, body) = redeem_response_at(&source, &join, T0 + 1);
        assert_eq!(status, 200);
        assert_eq!(keys(&body), BTreeSet::from(["id", "status"]));
        assert_eq!(body["id"], "alpha");
        assert_eq!(body["status"]["type"], "unpaired");
        assert_eq!(body, source.get("alpha").unwrap());
        assert_eq!(source.list(), vec![body]);

        // Wall-clock wrapper redeems a just-minted join on its store.
        let other = MachineStore::new();
        let (status, body) = invite_response(&other, "beta", &url_reach());
        assert_eq!(status, 200);
        let (status, body) = redeem_response(&other, body["join"].as_str().unwrap());
        assert_eq!(status, 200);
        assert_eq!(body["id"], "beta");
        assert!(other.get("beta").is_some());
    }

    #[test]
    fn redeem_response_malformed_is_400_and_leaves_store_unchanged() {
        let source = MachineStore::new();
        let invite = source.add_at("alpha", &url_reach(), T0).unwrap();
        let join = invite["join"].as_str().unwrap();
        let payload = join.strip_prefix("ocjoin_").unwrap();

        let cases = [
            String::new(),
            "ocjoin_".to_owned(),
            "ocjoin_!!!".to_owned(),
            payload.to_owned(),
            format!("ocjoin_{payload}!"),
        ];
        for case in &cases {
            let target = MachineStore::new();
            let (status, body) = redeem_response_at(&target, case, T0 + 1);
            assert_eq!(status, 400, "join {case:?}");
            assert_invalid_request(&body, ERR_MALFORMED_JOIN, "join");
            assert_eq!(body["message"], "join is not a valid machine invite");
            assert!(target.list().is_empty(), "store unchanged for {case:?}");
        }
    }

    #[test]
    fn redeem_response_expired_is_400_kind_expired_join_not_410() {
        // Spec evidence pinned by this test: openapi.json declares no
        // machine/join path and no 410 anywhere, so expiry maps to the
        // spec's machine-op client-error status (400), kind-distinguished.
        let source = MachineStore::new();
        let invite = source.add_at("alpha", &url_reach(), T0).unwrap();
        let join = invite["join"].as_str().unwrap().to_owned();
        let expires = T0 + INVITE_TTL_MS;

        assert_eq!(redeem_response_at(&source, &join, expires - 1).0, 200);
        for now in [expires, expires + 1] {
            let target = MachineStore::new();
            let (status, body) = redeem_response_at(&target, &join, now);
            assert_eq!(status, 400, "now {now}");
            assert_ne!(status, 410, "now {now}");
            assert_invalid_request(&body, ERR_EXPIRED_JOIN, "join");
            assert!(target.list().is_empty(), "store unchanged at {now}");
            assert_eq!(target.get_entry("alpha"), None);
            let (status, body) = redeem_response_at(&source, &join, now);
            assert_eq!(status, 400, "source now {now}");
            assert_invalid_request(&body, ERR_EXPIRED_JOIN, "join");
        }
    }

    #[test]
    fn invite_response_success_is_200_bare_machine_invite_and_persists() {
        let store = MachineStore::new();
        let (status, body) = invite_response_at(&store, "alpha", &url_reach(), T0);
        assert_eq!(status, 200);
        assert_eq!(keys(&body), BTreeSet::from(["expires", "join", "name", "reach"]));
        assert_eq!(body["name"], "alpha");
        assert!(body["join"].as_str().unwrap().starts_with("ocjoin_"));
        assert_eq!(body["expires"], json!(T0 + INVITE_TTL_MS));
        assert_eq!(body["reach"], json!(url_reach()));
        assert!(store.get("alpha").is_some());

        // Fresh stores mint fresh secrets (different join strings) with
        // the same wire shape and expiry.
        let fresh = MachineStore::new();
        let (status, fresh_body) = invite_response_at(&fresh, "alpha", &url_reach(), T0);
        assert_eq!(status, 200);
        assert_ne!(fresh_body["join"], body["join"]);
        assert_eq!(fresh_body["expires"], body["expires"]);
        assert_eq!(fresh_body["reach"], body["reach"]);

        // Wall-clock wrapper.
        let (status, body) = invite_response(&MachineStore::new(), "beta", &url_reach());
        assert_eq!(status, 200);
        assert_eq!(body["name"], "beta");
    }

    #[test]
    fn invite_response_errors_are_400_with_kinds_and_leave_store_unchanged() {
        for name in ["local", "Bad Name", "a"] {
            let store = MachineStore::new();
            let (status, body) = invite_response_at(&store, name, &url_reach(), T0);
            assert_eq!(status, 400, "name {name:?}");
            assert_invalid_request(&body, ERR_INVALID_NAME, "name");
            assert_eq!(
                body["message"],
                format!(
                    "\"{name}\" is not a machine name. Use lowercase letters, digits and hyphens, starting with a letter, 2 to 63 characters, and not \"local\"."
                )
            );
            assert!(store.list().is_empty(), "store unchanged for {name:?}");
        }

        let store = MachineStore::new();
        let (status, body) = invite_response_at(&store, "alpha", &[json!({"type": "url"})], T0);
        assert_eq!(status, 400);
        assert_invalid_request(&body, ERR_INVALID_REACH, "reach");
        assert!(store.list().is_empty());

        let huge_reach = vec![json!({"type": "url", "url": format!("ws://{}", "x".repeat(5000))})];
        let (status, body) = invite_response_at(&store, "alpha", &huge_reach, T0);
        assert_eq!(status, 400);
        assert_invalid_request(&body, ERR_JOIN_TOO_LONG, "reach");
        assert!(store.list().is_empty());
    }
}

#[cfg(test)]
mod home_seed_tests {
    use super::*;

    // RFC 8032 TEST 1 seed -> home, the same vector pinned in
    // `machine_noise::tests::ed25519_rfc8032_known_answer`.
    const RFC_SEED_HEX: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
    const RFC_HOME: &str = "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo";

    fn temp_db(label: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("opencode-rust-home-seed-{}-{nanos}-{n}-{label}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp db dir");
        dir
    }

    #[test]
    fn parse_seed_from_hex_and_base64url() {
        let rfc = parse_home_seed_value(RFC_SEED_HEX).expect("rfc hex seed parses");
        assert_eq!(rfc[0], 0x9d);
        assert_eq!(crate::machine_noise::base64url_encode(&rfc).len(), 43);
        assert_eq!(parse_home_seed_value(&crate::machine_noise::base64url_encode(&rfc)), Some(rfc));
        assert_eq!(parse_home_seed_value(&RFC_SEED_HEX.to_uppercase()), Some(rfc));
        assert_eq!(parse_home_seed_value(&format!("  {RFC_SEED_HEX} ")), Some(rfc));

        assert_eq!(parse_home_seed_value(""), None);
        assert_eq!(parse_home_seed_value("abcd"), None);
        assert_eq!(parse_home_seed_value(&"z".repeat(64)), None);
        assert_eq!(parse_home_seed_value(&crate::machine_noise::base64url_encode(b"short")), None);
        assert_eq!(parse_home_seed_value("not!base64url"), None);
    }

    #[test]
    fn same_seed_same_home_across_calls() {
        let rfc = parse_home_seed_value(RFC_SEED_HEX).unwrap();
        assert_eq!(home_b64url_for_seed(rfc), RFC_HOME);
        assert_eq!(home_b64url_for_seed(rfc), home_b64url_for_seed(rfc));
        assert_eq!(
            home_b64url_for_seed([9u8; 32]),
            crate::machine_noise::Identity::from_seed_array([9u8; 32]).home_b64url()
        );
        assert_ne!(home_b64url_for_seed([9u8; 32]), home_b64url_for_seed([8u8; 32]));
    }

    #[test]
    fn home_seed_is_stable_and_matches_shared_provider() {
        // `home_seed()` (the source behind both `machine_add` home and
        // the link handler) is stable within the process, and its home
        // is exactly the derivation of that seed.
        assert_eq!(home_seed(), home_seed());
        assert_eq!(home_b64url(), home_b64url_for_seed(home_seed()));
        assert_eq!(
            home_b64url(),
            crate::machine_noise::Identity::from_seed_array(home_seed()).home_b64url()
        );
    }

    #[test]
    fn seed_persists_in_db_across_reopen() {
        let dir = temp_db("persist");
        let db_path = dir.join("opencode-rust.db");
        // A fresh DB file (as `Db::open` leaves it): provider creates
        // `schema_meta` + row on first use, then re-reads the same seed.
        rusqlite::Connection::open(&db_path).expect("create temp db file");
        let first = home_seed_for_db(&db_path).expect("seed generated in temp db");
        let second = home_seed_for_db(&db_path).expect("seed re-read from temp db");
        assert_eq!(first, second);
        assert_eq!(home_b64url_for_seed(first), home_b64url_for_seed(second));

        // The persisted value is the b64url seed under the meta key.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let stored: String = conn
            .query_row("SELECT value FROM schema_meta WHERE key = ?1", [MACHINE_HOME_SEED_META_KEY], |r| {
                r.get(0)
            })
            .expect("machine.home-key row persisted");
        assert_eq!(parse_home_seed_value(&stored), Some(first));

        // A pre-seeded known row wins verbatim (restart with old DB).
        let dir2 = temp_db("preseeded");
        let db_path2 = dir2.join("opencode-rust.db");
        let conn2 = rusqlite::Connection::open(&db_path2).unwrap();
        conn2
            .execute_batch("CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        conn2
            .execute(
                "INSERT INTO schema_meta(key, value) VALUES(?1, ?2)",
                rusqlite::params![MACHINE_HOME_SEED_META_KEY, crate::machine_noise::base64url_encode(&[7u8; 32])],
            )
            .unwrap();
        drop(conn2);
        assert_eq!(home_seed_for_db(&db_path2), Some([7u8; 32]));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn missing_db_file_falls_back_none() {
        let dir = temp_db("missing");
        assert_eq!(home_seed_for_db(&dir.join("no-such.db")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
