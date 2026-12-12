//! Server pairing codes (`POST /api/pair`, `GET /auth/connect/{code}`).
//!
//! Spec (`docs/spec/openapi.json`):
//! - `PairingCode`: `{"code": string, "expires_in": integer}` — both
//!   required, no additional properties. The spec constrains `code` only
//!   as a string (no pattern/length), so codes here are 6-digit
//!   zero-padded numeric strings. `expires_in` is in seconds.
//! - `PairingSession`: `{"token": string}` — the redeemed session token.
//!
//! Codes are short-lived (10 minutes) and single-use. Redeeming marks
//! the entry redeemed instead of deleting it, so a second attempt
//! before expiry reports [`ERR_ALREADY_REDEEMED`] rather than unknown;
//! the entry is dropped once expired (pruned on the next
//! [`PairingStore::create`] / [`PairingStore::create_at`], or removed on
//! sight by an expired redeem attempt). Validity is `now < expires_at_ms`:
//! a code is expired at exactly `created_ms + TTL`.
//!
//! [`PairingStore::redeem`] error kinds (the `String` in `Err`):
//! - [`ERR_UNKNOWN_CODE`] (`"unknown_code"`): no entry for the code.
//! - [`ERR_EXPIRED_CODE`] (`"expired_code"`): entry existed but expired;
//!   it is removed on sight. Expiry takes precedence over already-redeemed.
//! - [`ERR_ALREADY_REDEEMED`] (`"already_redeemed"`): entry is unexpired
//!   but was already redeemed.
//!
//! Main maps these kinds onto the connect endpoint's spec'd
//! 400/401 responses.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use serde_json::{Value, json};

/// Pairing-code lifetime in milliseconds (10 minutes).
pub const PAIRING_TTL_MS: i64 = 600_000;

/// Pairing-code lifetime in seconds, as returned in `expires_in`.
pub const PAIRING_EXPIRES_IN: i64 = 600;

/// [`PairingStore::redeem`] error kind: no entry exists for the code.
pub const ERR_UNKNOWN_CODE: &str = "unknown_code";

/// [`PairingStore::redeem`] error kind: the code expired (entry removed).
pub const ERR_EXPIRED_CODE: &str = "expired_code";

/// [`PairingStore::redeem`] error kind: the code was already redeemed.
pub const ERR_ALREADY_REDEEMED: &str = "already_redeemed";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// Fill `buf` from `/dev/urandom`, falling back to a splitmix64 mix of
/// `seed_ms`, pid and a process-wide counter (same pattern as
/// `crate::events::stream_id`).
fn fill_random(buf: &mut [u8], seed_ms: i64) {
    use std::io::Read as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static CTR: AtomicU64 = AtomicU64::new(0);

    let filled = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_ok();
    if filled {
        return;
    }
    let ctr = CTR.fetch_add(1, Ordering::Relaxed);
    let mut state =
        u64::try_from(seed_ms).unwrap_or(0) ^ u64::from(std::process::id()).rotate_left(32) ^ ctr.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for chunk in buf.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_le_bytes()[..chunk.len()]);
    }
}

/// Fresh 6-digit zero-padded pairing code.
fn gen_code(seed_ms: i64) -> String {
    let mut buf = [0u8; 4];
    fill_random(&mut buf, seed_ms);
    let n = u32::from_le_bytes(buf) % 1_000_000;
    format!("{n:06}")
}

/// Fresh session token: 16 random bytes, hex-encoded (32 chars).
fn gen_token(seed_ms: i64) -> String {
    let mut buf = [0u8; 16];
    fill_random(&mut buf, seed_ms);
    let mut out = String::with_capacity(32);
    for byte in buf {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// One pairing code and its redemption state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingEntry {
    /// The pairing code itself (also the map key).
    pub code: String,
    /// Expiry instant in Unix ms (`created_ms + PAIRING_TTL_MS`).
    pub expires_at_ms: i64,
    /// Whether the code has already been redeemed.
    pub redeemed: bool,
    /// Creation instant in Unix ms.
    pub created_ms: i64,
}

/// In-memory pairing-code store. See the module docs for semantics.
pub struct PairingStore {
    /// Live and redeemed-but-unexpired codes, keyed by code string.
    pub inner: Mutex<HashMap<String, PairingEntry>>,
}

impl Default for PairingStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PairingStore {
    /// An empty pairing store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    fn prune_expired(inner: &mut HashMap<String, PairingEntry>, now_ms: i64) {
        inner.retain(|_, entry| entry.expires_at_ms > now_ms);
    }

    /// Create a pairing code at the current time: `{"code", "expires_in"}`.
    #[must_use]
    pub fn create(&self) -> Value {
        self.create_at(crate::types::now_ms())
    }

    /// Like [`PairingStore::create`], but stamped at the injected
    /// `now_ms` (deterministic tests / clock injection). Expired
    /// entries are pruned first; unexpired redeemed entries are kept.
    #[must_use]
    pub fn create_at(&self, now_ms: i64) -> Value {
        let expires_at_ms = now_ms.saturating_add(PAIRING_TTL_MS);
        let mut inner = lock(&self.inner);
        Self::prune_expired(&mut inner, now_ms);
        loop {
            let code = gen_code(now_ms);
            if inner.contains_key(&code) {
                continue;
            }
            inner.insert(
                code.clone(),
                PairingEntry {
                    code: code.clone(),
                    expires_at_ms,
                    redeemed: false,
                    created_ms: now_ms,
                },
            );
            return json!({"code": code, "expires_in": PAIRING_EXPIRES_IN});
        }
    }

    /// Redeem `code` at the current time. On success returns the
    /// `PairingSession` body `{"token": "..."}` and marks the code
    /// redeemed (single-use). Errors are the documented kinds:
    /// [`ERR_UNKNOWN_CODE`], [`ERR_EXPIRED_CODE`] or
    /// [`ERR_ALREADY_REDEEMED`].
    pub fn redeem(&self, code: &str) -> Result<Value, String> {
        self.redeem_at(code, crate::types::now_ms())
    }

    /// Like [`PairingStore::redeem`], but evaluated at the injected
    /// `now_ms`.
    pub fn redeem_at(&self, code: &str, now_ms: i64) -> Result<Value, String> {
        let mut inner = lock(&self.inner);
        let state = inner.get(code).map(|entry| (entry.expires_at_ms <= now_ms, entry.redeemed));
        match state {
            None => Err(ERR_UNKNOWN_CODE.to_owned()),
            Some((true, _)) => {
                inner.remove(code);
                Err(ERR_EXPIRED_CODE.to_owned())
            }
            Some((false, true)) => Err(ERR_ALREADY_REDEEMED.to_owned()),
            Some((false, false)) => {
                if let Some(entry) = inner.get_mut(code) {
                    entry.redeemed = true;
                }
                Ok(json!({"token": gen_token(now_ms)}))
            }
        }
    }

    /// Whether `code` exists, is unexpired and unredeemed right now.
    /// Non-consuming peek: nothing is removed or marked.
    #[must_use]
    pub fn is_valid(&self, code: &str) -> bool {
        self.is_valid_at(code, crate::types::now_ms())
    }

    /// Like [`PairingStore::is_valid`], but evaluated at the injected
    /// `now_ms`.
    #[must_use]
    pub fn is_valid_at(&self, code: &str, now_ms: i64) -> bool {
        lock(&self.inner)
            .get(code)
            .is_some_and(|entry| !entry.redeemed && entry.expires_at_ms > now_ms)
    }

    /// Number of stored entries (including expired ones not yet pruned
    /// and redeemed-but-unexpired ones).
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.inner).len()
    }

    /// Whether no entries are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_700_000_000_000;

    fn insert(store: &PairingStore, code: &str, created_ms: i64, expires_at_ms: i64, redeemed: bool) {
        lock(&store.inner).insert(
            code.to_owned(),
            PairingEntry {
                code: code.to_owned(),
                expires_at_ms,
                redeemed,
                created_ms,
            },
        );
    }

    fn is_six_digits(code: &str) -> bool {
        code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit())
    }

    #[test]
    fn create_at_shape_entry_and_expiry_boundary() {
        let store = PairingStore::new();
        let value = store.create_at(T0);
        assert_eq!(value.as_object().unwrap().len(), 2);
        assert_eq!(value["expires_in"], json!(PAIRING_EXPIRES_IN));
        let code = value["code"].as_str().unwrap();
        assert!(is_six_digits(code), "code {code:?} is not 6 digits");

        {
            let inner = lock(&store.inner);
            let entry = &inner[code];
            assert_eq!(entry.code, code);
            assert_eq!(entry.created_ms, T0);
            assert_eq!(entry.expires_at_ms, T0 + PAIRING_TTL_MS);
            assert!(!entry.redeemed);
        }

        // Valid until the expiry instant, expired at it.
        assert!(store.is_valid_at(code, T0));
        assert!(store.is_valid_at(code, T0 + PAIRING_TTL_MS - 1));
        assert!(!store.is_valid_at(code, T0 + PAIRING_TTL_MS));
        assert!(!store.is_valid_at("nope12", T0));

        // A second code at the same instant differs and both stay valid.
        let other = store.create_at(T0);
        let other_code = other["code"].as_str().unwrap();
        assert_ne!(other_code, code);
        assert!(store.is_valid_at(other_code, T0));
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn redeem_success_is_single_use() {
        let store = PairingStore::new();
        insert(&store, "123456", T0, T0 + PAIRING_TTL_MS, false);

        let value = store.redeem_at("123456", T0 + 1).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 1);
        let token = value["token"].as_str().unwrap();
        assert_eq!(token.len(), 32);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));

        assert!(lock(&store.inner)["123456"].redeemed);
        assert!(!store.is_valid_at("123456", T0 + 1));
        assert_eq!(store.redeem_at("123456", T0 + 2), Err(ERR_ALREADY_REDEEMED.to_owned()));
    }

    #[test]
    fn redeem_unknown_and_expired_at_boundary() {
        let store = PairingStore::new();
        assert_eq!(store.redeem_at("000000", T0), Err(ERR_UNKNOWN_CODE.to_owned()));

        insert(&store, "654321", T0, T0 + PAIRING_TTL_MS, false);
        assert_eq!(store.redeem_at("654321", T0 + PAIRING_TTL_MS), Err(ERR_EXPIRED_CODE.to_owned()));
        // Expired entries are removed on sight, so a retry is unknown.
        assert!(store.is_empty());
        assert_eq!(store.redeem_at("654321", T0 + PAIRING_TTL_MS), Err(ERR_UNKNOWN_CODE.to_owned()));
    }

    #[test]
    fn expired_takes_precedence_over_redeemed() {
        let store = PairingStore::new();
        insert(&store, "111111", T0, T0 + PAIRING_TTL_MS, true);
        assert_eq!(store.redeem_at("111111", T0 + PAIRING_TTL_MS), Err(ERR_EXPIRED_CODE.to_owned()));
        assert!(store.is_empty());
    }

    #[test]
    fn create_prunes_expired_but_keeps_redeemed_unexpired() {
        let store = PairingStore::new();
        insert(&store, "expired-old", T0, T0, false);
        insert(&store, "redeemed-live", T0, T0 + PAIRING_TTL_MS, true);

        let created = store.create_at(T0);
        assert!(is_six_digits(created["code"].as_str().unwrap()));

        let inner = lock(&store.inner);
        assert!(!inner.contains_key("expired-old"));
        assert!(inner.contains_key("redeemed-live"));
        assert_eq!(inner.len(), 2);
        drop(inner);
        assert_eq!(store.redeem_at("redeemed-live", T0), Err(ERR_ALREADY_REDEEMED.to_owned()));
    }

    #[test]
    fn is_valid_is_peek_and_removes_nothing() {
        let store = PairingStore::new();
        insert(&store, "222222", T0, T0 + 10, false);
        assert!(!store.is_valid_at("222222", T0 + 10));
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn wall_clock_wrappers_roundtrip() {
        let store = PairingStore::new();
        let value = store.create();
        let code = value["code"].as_str().unwrap().to_owned();
        assert!(is_six_digits(&code));
        assert!(store.is_valid(&code));

        let session = store.redeem(&code).unwrap();
        assert!(!session["token"].as_str().unwrap().is_empty());
        assert!(!store.is_valid(&code));
        assert_eq!(store.redeem(&code), Err(ERR_ALREADY_REDEEMED.to_owned()));
    }
}
