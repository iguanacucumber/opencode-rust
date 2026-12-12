//! In-memory machine store for the experimental machine ops (r6 notes §4).
//!
//! Holds registered machines and multi-use file tickets. Process-local
//! only: a restart loses both maps. There is no link transport behind
//! this store — invite `join` strings are minted in wire shape but
//! redeemable by nobody, and file tickets are bearer ids bound to the
//! exact `(machine, path)` pair they were minted for.
//!
//! Wire shapes emitted here:
//! - [`MachineStore::add`] returns the spec `Machine.Invite`:
//!   `{name, join, expires, reach}` (`expires` in ms, TTL
//!   [`INVITE_TTL_MS`]; `join` ≤ [`JOIN_MAX_LEN`] chars).
//! - [`MachineStore::list`] / [`MachineStore::get`] return spec
//!   `Machine.Info` minimal: `{id, status}` with an `online` status of
//!   host `os`/`arch`/`version` and no `connection` (r6 §4.2).
//! - [`MachineStore::mint_ticket`] returns `{ticket, expires_in}` with
//!   `expires_in` = [`TICKET_EXPIRES_IN`] (seconds), for the route layer
//!   to embed in the spec `Machine.FileTicket` URL.
//!
//! [`MachineStore::add`] error kinds (the `String` in `Err`):
//! - [`ERR_INVALID_NAME`] (`"invalid_name"`): name fails
//!   `^[a-z][a-z0-9-]{1,62}$` or is `"local"`.
//! - [`ERR_INVALID_REACH`] (`"invalid_reach"`): an item is not exactly
//!   `{type: "url", url: string}`.
//! - [`ERR_JOIN_TOO_LONG`] (`"join_too_long"`): minted `join` exceeds
//!   [`JOIN_MAX_LEN`] (unreachable at the current join size; kept as the
//!   §4.3 guard).
//!
//! A failed `add` leaves the store unchanged. Re-adding a name upserts
//! `reach` and the invite expiry (never a conflict) and preserves the
//! original `added_ms`. Removing a machine does not revoke its tickets;
//! reads re-check machine existence separately (r6 §4.4).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, MutexGuard};

use serde_json::{Value, json};

/// Invite lifetime in milliseconds (upstream `INVITE_TTL`, 5 minutes).
pub const INVITE_TTL_MS: i64 = 300_000;

/// File-ticket lifetime in milliseconds (1 hour, upstream
/// `FILE_TICKET_TTL_SECONDS`).
pub const TICKET_TTL_MS: i64 = 3_600_000;

/// File-ticket lifetime in seconds, as returned in `expires_in`.
pub const TICKET_EXPIRES_IN: i64 = 3_600;

/// Maximum accepted `join` length (upstream `join.ts` guard).
pub const JOIN_MAX_LEN: usize = 4096;

/// [`MachineStore::add`] error kind: invalid machine name.
pub const ERR_INVALID_NAME: &str = "invalid_name";

/// [`MachineStore::add`] error kind: malformed `reach`.
pub const ERR_INVALID_REACH: &str = "invalid_reach";

/// [`MachineStore::add`] error kind: minted `join` too long.
pub const ERR_JOIN_TOO_LONG: &str = "join_too_long";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// `^[a-z][a-z0-9-]{1,62}$` and not `"local"` (upstream `Machines.Name`).
fn is_valid_name(name: &str) -> bool {
    if name == "local" || !(2..=63).contains(&name.len()) {
        return false;
    }
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase()) && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Every item exactly `{type: "url", url: string}` (spec `Machine.Reach`).
fn is_valid_reach(reach: &[Value]) -> bool {
    reach.iter().all(|item| {
        let Some(map) = item.as_object() else {
            return false;
        };
        map.len() == 2 && map.get("type").and_then(Value::as_str) == Some("url") && map.get("url").is_some_and(Value::is_string)
    })
}

/// One registered machine.
#[derive(Debug, Clone, PartialEq)]
pub struct MachineEntry {
    /// Machine name (also the map key).
    pub name: String,
    /// Caller-supplied `reach` entries, verbatim.
    pub reach: Vec<Value>,
    /// Pending-invite expiry in Unix ms (`added_ms + INVITE_TTL_MS`,
    /// refreshed on re-add).
    pub invite_expires_ms: i64,
    /// First registration instant in Unix ms (preserved on re-add).
    pub added_ms: i64,
}

/// Store state: machines by name, tickets by ticket id.
#[derive(Debug, Default)]
pub struct Inner {
    /// Registered machines, keyed by name (iteration is name-sorted).
    pub machines: BTreeMap<String, MachineEntry>,
    /// Ticket id → `(machine, exact path, expiry_ms)`. Multi-use until
    /// expiry; verification never consumes.
    pub tickets: HashMap<String, (String, String, i64)>,
}

/// In-memory machine + ticket store. See the module docs.
pub struct MachineStore {
    pub inner: Mutex<Inner>,
}

impl Default for MachineStore {
    fn default() -> Self {
        Self::new()
    }
}

impl MachineStore {
    /// An empty machine store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Register (or re-register) `name` with `reach` and mint an invite.
    ///
    /// Returns the `Machine.Invite` wire value. Errors are the documented
    /// kinds ([`ERR_INVALID_NAME`], [`ERR_INVALID_REACH`],
    /// [`ERR_JOIN_TOO_LONG`]); on error the store is unchanged.
    pub fn add(&self, name: &str, reach: &[Value]) -> Result<Value, String> {
        self.add_at(name, reach, crate::types::now_ms())
    }

    /// Like [`MachineStore::add`], but stamped at the injected `now_ms`
    /// (deterministic tests / clock injection).
    pub fn add_at(&self, name: &str, reach: &[Value], now_ms: i64) -> Result<Value, String> {
        if !is_valid_name(name) {
            return Err(ERR_INVALID_NAME.to_owned());
        }
        if !is_valid_reach(reach) {
            return Err(ERR_INVALID_REACH.to_owned());
        }
        let join = crate::types::gen_id("ocjoin");
        if join.len() > JOIN_MAX_LEN {
            return Err(ERR_JOIN_TOO_LONG.to_owned());
        }
        let expires = now_ms.saturating_add(INVITE_TTL_MS);
        let reach = reach.to_vec();
        let mut inner = lock(&self.inner);
        match inner.machines.get_mut(name) {
            Some(entry) => {
                entry.reach.clone_from(&reach);
                entry.invite_expires_ms = expires;
            }
            None => {
                inner.machines.insert(
                    name.to_owned(),
                    MachineEntry {
                        name: name.to_owned(),
                        reach: reach.clone(),
                        invite_expires_ms: expires,
                        added_ms: now_ms,
                    },
                );
            }
        }
        Ok(json!({
            "name": name,
            "join": join,
            "expires": expires,
            "reach": reach,
        }))
    }

    /// All machines as spec `Machine.Info` values, sorted by id.
    #[must_use]
    pub fn list(&self) -> Vec<Value> {
        lock(&self.inner).machines.values().map(info_wire).collect()
    }

    /// One machine as a `Machine.Info` value, or `None` if unknown.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Value> {
        lock(&self.inner).machines.get(name).map(info_wire)
    }

    /// One stored entry (including `reach`/invite fields), or `None`.
    #[must_use]
    pub fn get_entry(&self, name: &str) -> Option<MachineEntry> {
        lock(&self.inner).machines.get(name).cloned()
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

/// Spec `Machine.Info` for one entry: host facts only, no `connection`.
fn info_wire(entry: &MachineEntry) -> Value {
    json!({
        "id": entry.name,
        "status": {
            "type": "online",
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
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
            vec![json!({"type": "iroh"})],
            vec![json!({"type": "url"})],
            vec![json!({"url": "ws://x"})],
            vec![json!({"type": "url", "url": 7})],
            vec![json!({"type": "url", "url": "ws://x", "extra": true})],
            vec![Value::String("ws://x".into())],
            vec![json!({"type": "url", "url": "ws://x"}), json!({"type": "iroh", "relays": []})],
        ];
        for reach in &bad {
            assert_eq!(
                store.add_at("alpha", reach, T0),
                Err(ERR_INVALID_REACH.to_owned()),
                "reach {reach:?}"
            );
        }
        assert!(store.list().is_empty());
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
            assert_eq!(keys(&info["status"]), BTreeSet::from(["arch", "os", "type", "version"]));
            assert_eq!(info["status"]["type"], "online");
            assert_eq!(info["status"]["os"], json!(std::env::consts::OS));
            assert_eq!(info["status"]["arch"], json!(std::env::consts::ARCH));
            assert_eq!(info["status"]["version"], json!(env!("CARGO_PKG_VERSION")));
        }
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
