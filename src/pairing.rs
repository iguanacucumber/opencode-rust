//! Server pairing codes (`POST /api/pair`, `GET /auth/connect/{code}`).
//!
//! Spec (`docs/spec/openapi.json`):
//! - `PairingCode`: `{"code": string, "expires_in": integer}` — both
//!   required, no additional properties. The spec constrains `code` only
//!   as a string (no pattern/length); codes are 16 random bytes in base64url
//!   (22 chars, upstream format), single-use
//!   zero-padded numeric strings. `expires_in` is in seconds.
//! - `PairingSession`: `{"token": string}` — the redeemed session token.
//!
//! Codes are short-lived (5 minutes, upstream TTL) and single-use. Redeeming marks
//! the entry redeemed instead of deleting it, so a second attempt
//! before expiry reports [`ERR_ALREADY_REDEEMED`] rather than unknown;
//! the entry is dropped once expired (pruned on the next
//! [`PairingStore::create`] / [`PairingStore::create_at`], or removed on
//! sight by an expired redeem attempt). Validity is `now < expires_at_ms`:
//! a code is expired at exactly `created_ms + TTL`.
//!
//! A successful redeem also retains the issued session token in
//! [`PairingStore::tokens`] until `redeem_ms + TOKEN_TTL_MS` (10
//! minutes, same boundary rule): [`PairingStore::validate_token`] /
//! [`PairingStore::validate_at`] report whether a token was issued by
//! this store and is unexpired, and [`PairingStore::revoke_token`]
//! removes it.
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

use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

/// Pairing-code lifetime in milliseconds (5 minutes, upstream TTL).
pub const PAIRING_TTL_MS: i64 = 300_000;

/// Pairing-code lifetime in seconds, as returned in `expires_in`.
pub const PAIRING_EXPIRES_IN: i64 = 300;

/// Session-token lifetime in milliseconds (400 days from redeem, the
/// upstream browser-cookie cap; refreshed by re-pairing).
pub const TOKEN_TTL_MS: i64 = 400 * 24 * 60 * 60 * 1000;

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

/// Fresh pairing code: 16 random bytes, base64url (22 chars).
fn gen_code(seed_ms: i64) -> String {
    // Upstream: 16 random bytes, base64url without padding (22 chars).
    let mut buf = [0u8; 16];
    fill_random(&mut buf, seed_ms);
    base64url_encode(&buf)
}

fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let mut n = 0u32;
        for (i, b) in chunk.iter().enumerate() {
            n |= (*b as u32) << (16 - 8 * i);
        }
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        }
    }
    out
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

// --- browser sessions (upstream ServerAuth.issueSession/verifySession) ---

/// Browser-cookie lifetime cap (RFC 6265bis), seconds.
pub const SESSION_COOKIE_SECONDS: i64 = 400 * 24 * 60 * 60;

/// Browser body for a failed `/auth/connect/{code}` navigation (upstream
/// `HttpServerResponse.text(..., { status: 401 })`).
pub const BROWSER_CONNECT_FAILED_MESSAGE: &str = "This pairing link expired or was already used. Run `opencode pair` to get a new one.";

/// API body message for a failed `/auth/connect/{code}` redeem (upstream
/// `UnauthorizedError`).
pub const API_CONNECT_FAILED_MESSAGE: &str = "Pairing link expired or already used";

/// Signature-domain separation label (upstream `SESSION_KEY`).
const SESSION_KEY: &[u8] = b"opencode-session-v1";

fn hmac_sha256(key: &[u8], payload: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(payload);
    mac.finalize().into_bytes().into()
}

/// Upstream `ServerAuth.sign`: `HMAC(key = HMAC(password, label), payload)`,
/// base64url without padding.
fn sign_session(password: &str, payload: &str) -> String {
    let key = hmac_sha256(password.as_bytes(), SESSION_KEY);
    base64url_encode(&hmac_sha256(&key, payload.as_bytes()))
}

/// Whether a server password is configured (upstream `ServerAuth.required`,
/// `auth.ts:39-41` over `passwordOf`, `:30-33`): `None` and `Some("")` both
/// mean "no password" — auth is disabled and no session/file credential
/// can be issued or verified. The `&str` helpers below take the password
/// by value, encoding absence as `""`; callers holding an
/// `Option<String>` server password (upstream `Info.password`) should
/// gate on this (or on `Option::filter(|pw| !pw.is_empty())`).
#[must_use]
#[allow(dead_code)]
pub fn password_required(password: Option<&str>) -> bool {
    matches!(password, Some(pw) if !pw.is_empty())
}

/// Issue a session token `<future-seconds>.<mac>` signed with the server
/// password. Rotating the password revokes every session.
///
/// An empty password issues nothing: upstream `issueSession` returns
/// `undefined` when `passwordOf` is `undefined` (`auth.ts:54-56`, and
/// `""` counts as no password, `:31`). This helper's `String` return has
/// no `Option`, so the empty string is the sentinel for "no token" and
/// [`verify_session`] rejects it under every password, empty included.
/// Pure upstream `ServerAuth.authorized` (`auth.ts:44-50`): configured
/// username + password equality (timing-safe via [`tokens_match`]) or a
/// valid session token as the presented password. No pairing-store leg
/// (that stays in the HTTP `credential_authorized`).
#[must_use]
pub fn authorized(username: &str, presented: &str, config_username: &str, expected_password: &str) -> bool {
    if expected_password.is_empty() || username != config_username {
        return false;
    }
    tokens_match(presented, expected_password) || verify_session(presented, expected_password)
}

pub fn issue_session(password: &str, now_ms: i64) -> String {
    if password.is_empty() {
        return String::new();
    }
    let stamp = (now_ms / 1000 + SESSION_COOKIE_SECONDS).to_string();
    let mac = sign_session(password, &stamp);
    format!("{stamp}.{mac}")
}

/// Verify a session token's `<seconds>.<mac>` signature. Like upstream
/// `verifySignature`, this checks the format and signature only: the
/// timestamp is in the future and cookie expiry is the browser's job.
///
/// An empty password verifies nothing (upstream `verifySession` returns
/// `false` when `passwordOf` is `undefined`, `auth.ts:61-65`), and the
/// stamp must be a safe integer (`Number.isSafeInteger`, `auth.ts:90-91`):
/// digit-only (so `" 1"`, `"+1"`, `"0x1"` never verify) and at most
/// `2^53 - 1`. The MAC binds the exact stamp string, so non-canonical
/// spellings of a minted stamp fail the signature check as well.
pub fn verify_session(token: &str, password: &str) -> bool {
    if password.is_empty() {
        return false;
    }
    let Some((stamp, mac)) = token.split_once('.') else {
        return false;
    };
    if stamp.is_empty() || !stamp.bytes().all(|b| b.is_ascii_digit()) || mac.contains('.') {
        return false;
    }
    match stamp.parse::<i64>() {
        Ok(ts) if ts <= 9_007_199_254_740_991 => {}
        _ => return false,
    }
    let expected = sign_session(password, stamp);
    constant_time_eq(mac.as_bytes(), expected.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Cookie name carries the server port so browsers sharing a host keep
/// local servers apart (upstream `sessionCookieName`).
pub fn session_cookie_name(host: Option<&str>) -> String {
    let port = host.and_then(|h| {
        let (_, tail) = h.rsplit_once(':')?;
        (!tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit())).then_some(tail)
    });
    match port {
        Some(port) => format!("opencode_session_{port}"),
        None => "opencode_session".to_string(),
    }
}

/// The session token in a `Cookie` header value for this request host.
pub fn session_cookie_token<'a>(cookie_header: Option<&'a str>, host: Option<&str>) -> Option<&'a str> {
    let name = session_cookie_name(host);
    cookie_header?
        .split(';')
        .filter_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            (key == name && !value.is_empty()).then_some(value)
        })
        .next()
}

fn origin_host(origin: &str) -> Option<&str> {
    let rest = origin.split_once("://")?.1;
    let host = rest.split('/').next().unwrap_or(rest);
    (!host.is_empty()).then_some(host)
}

/// Whether the request's session cookie authenticates. Same-site pages on
/// other ports still send this cookie, so an `Origin` that differs from the
/// request host is rejected (upstream `authorizedSessionCookie`).
pub fn session_cookie_authorized(cookie_header: Option<&str>, host: Option<&str>, origin: Option<&str>, password: &str) -> bool {
    let Some(token) = session_cookie_token(cookie_header, host) else {
        return false;
    };
    if let (Some(origin), Some(host)) = (origin, host) {
        if origin_host(origin) != Some(host) {
            return false;
        }
    }
    verify_session(token, password)
}

/// Upstream browser detection for `/auth/connect/{code}`: the handler
/// treats any `Accept` value containing `text/html` as a navigation.
#[must_use]
pub fn is_browser_navigation(accept: Option<&str>) -> bool {
    accept.is_some_and(|value| value.contains("text/html"))
}

/// `Set-Cookie` value for a paired browser session. Attribute order is
/// upstream `Cookies.serializeCookie` order for the handler's options:
/// `Max-Age`, `Path`, `HttpOnly`, `SameSite`.
#[must_use]
pub fn session_set_cookie(host: Option<&str>, token: &str) -> String {
    format!(
        "{}={token}; Max-Age={SESSION_COOKIE_SECONDS}; Path=/; HttpOnly; SameSite=Lax",
        session_cookie_name(host)
    )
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
    /// Issued session tokens, keyed by token string; value is the
    /// token expiry instant in Unix ms (`redeem_ms + TOKEN_TTL_MS`).
    pub tokens: Mutex<HashMap<String, i64>>,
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
            tokens: Mutex::new(HashMap::new()),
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
        lock(&self.tokens).retain(|_, token_expires_at_ms| *token_expires_at_ms > now_ms);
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
    /// `PairingSession` body `{"token": "..."}`, marks the code
    /// redeemed (single-use) and retains the token for
    /// [`PairingStore::validate_token`] until `now + TOKEN_TTL_MS`.
    /// Errors are the documented kinds:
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
                let token = loop {
                    let candidate = gen_token(now_ms);
                    let exists = lock(&self.tokens).contains_key(&candidate);
                    if !exists {
                        break candidate;
                    }
                };
                lock(&self.tokens).insert(token.clone(), now_ms.saturating_add(TOKEN_TTL_MS));
                Ok(json!({"token": token}))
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

    /// Whether `token` was issued by a successful redeem on this
    /// store and is unexpired right now. Non-consuming peek: nothing
    /// is removed (expired tokens are pruned on the next
    /// [`PairingStore::create_at`]; validity is `now < expires_at_ms`).
    #[must_use]
    pub fn validate_token(&self, token: &str) -> bool {
        self.validate_at(token, crate::types::now_ms())
    }

    /// Like [`PairingStore::validate_token`], but evaluated at the
    /// injected `now_ms`.
    #[must_use]
    pub fn validate_at(&self, token: &str, now_ms: i64) -> bool {
        lock(&self.tokens).get(token).is_some_and(|&expires_at_ms| expires_at_ms > now_ms)
    }

    /// Alias for [`PairingStore::validate_at`].
    #[must_use]
    pub fn validate_token_at(&self, token: &str, now_ms: i64) -> bool {
        self.validate_at(token, now_ms)
    }

    /// Revoke `token`: remove it from the store so it no longer
    /// validates. Returns `true` if a stored token was removed,
    /// `false` if the token was unknown (already revoked / never
    /// issued).
    pub fn revoke_token(&self, token: &str) -> bool {
        lock(&self.tokens).remove(token).is_some()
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

    fn is_pairing_code(code: &str) -> bool {
        code.len() == 22 && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }

    #[test]
    fn create_at_shape_entry_and_expiry_boundary() {
        let store = PairingStore::new();
        let value = store.create_at(T0);
        assert_eq!(value.as_object().unwrap().len(), 2);
        assert_eq!(value["expires_in"], json!(PAIRING_EXPIRES_IN));
        let code = value["code"].as_str().unwrap();
        assert!(is_pairing_code(code), "code {code:?} is not base64url(16 bytes)");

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
        assert!(is_pairing_code(created["code"].as_str().unwrap()));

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
        assert!(is_pairing_code(&code));
        assert!(store.is_valid(&code));

        let session = store.redeem(&code).unwrap();
        assert!(!session["token"].as_str().unwrap().is_empty());
        assert!(!store.is_valid(&code));
        assert_eq!(store.redeem(&code), Err(ERR_ALREADY_REDEEMED.to_owned()));
    }

    fn redeem_token_at(store: &PairingStore, code: &str, now_ms: i64) -> String {
        store.redeem_at(code, now_ms).unwrap()["token"].as_str().unwrap().to_owned()
    }

    #[test]
    fn redeemed_token_validates_until_expiry_boundary() {
        let store = PairingStore::new();
        let code = store.create_at(T0)["code"].as_str().unwrap().to_owned();
        let token = redeem_token_at(&store, &code, T0 + 1);

        // Retained with expiry TOKEN_TTL_MS after redeem.
        assert_eq!(lock(&store.tokens)[&token], T0 + 1 + TOKEN_TTL_MS);
        assert!(store.validate_at(&token, T0 + 1));
        assert!(store.validate_token_at(&token, T0 + TOKEN_TTL_MS));
        assert!(store.validate_at(&token, T0 + 1 + TOKEN_TTL_MS - 1));
        // Expired at exactly the expiry instant (now < expires_at_ms).
        assert!(!store.validate_at(&token, T0 + 1 + TOKEN_TTL_MS));
        assert!(!store.validate_at(&token, T0 + 1 + TOKEN_TTL_MS + 1));
    }

    #[test]
    fn validate_token_unknown_is_false() {
        let store = PairingStore::new();
        assert!(!store.validate_token("no-such-token"));
        assert!(!store.validate_at("no-such-token", T0));
        assert!(!store.validate_token_at("", T0));

        // Failed redeems issue no token.
        assert_eq!(store.redeem_at("000000", T0), Err(ERR_UNKNOWN_CODE.to_owned()));
        insert(&store, "654321", T0, T0 + PAIRING_TTL_MS, false);
        assert_eq!(store.redeem_at("654321", T0 + PAIRING_TTL_MS), Err(ERR_EXPIRED_CODE.to_owned()));
        assert!(lock(&store.tokens).is_empty());
    }

    #[test]
    fn revoke_token_invalidates_and_isolates_other_tokens() {
        let store = PairingStore::new();
        let code_a = store.create_at(T0)["code"].as_str().unwrap().to_owned();
        let code_b = store.create_at(T0)["code"].as_str().unwrap().to_owned();
        let token_a = redeem_token_at(&store, &code_a, T0 + 1);
        let token_b = redeem_token_at(&store, &code_b, T0 + 2);
        assert_ne!(token_a, token_b);
        assert!(store.validate_at(&token_a, T0 + 2));
        assert!(store.validate_at(&token_b, T0 + 2));

        assert!(store.revoke_token(&token_a));
        assert!(!store.validate_at(&token_a, T0 + 2));
        assert!(store.validate_at(&token_b, T0 + 2));
        // Second revoke / unknown token: nothing removed.
        assert!(!store.revoke_token(&token_a));
        assert!(!store.revoke_token("no-such-token"));
    }

    #[test]
    fn wall_clock_validate_and_revoke_token_roundtrip() {
        let store = PairingStore::new();
        let code = store.create()["code"].as_str().unwrap().to_owned();
        let token = store.redeem(&code).unwrap()["token"].as_str().unwrap().to_owned();
        assert!(store.validate_token(&token));
        assert!(store.revoke_token(&token));
        assert!(!store.validate_token(&token));
    }
}

/// Constant-time-ish equality for token strings: compares `a` and `b`
/// byte by byte over `max(a.len(), b.len())` iterations with no early
/// exit on a length mismatch or on the first differing byte, folding
/// every XOR into an accumulator. Out-of-range bytes read as `0`, so
/// a length difference is captured both by the initial
/// `a.len() ^ b.len()` seed and by the padded tail bytes.
///
/// This is *pure equality*: `tokens_match("", "")` is `true`. Callers
/// that authenticate a presented credential should reject an empty
/// presented token first ([`verify`] does). Runtime still scales with
/// the longer input (padding to a fixed length would be needed to hide
/// even that), and the compiler/CPU may vary timing — for a hard
/// guarantee use a vetted constant-time crate (e.g. `subtle`) behind
/// this same signature.
#[must_use]
pub fn tokens_match(a: &str, b: &str) -> bool {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    let mut diff: usize = a_bytes.len() ^ b_bytes.len();
    for i in 0..a_bytes.len().max(b_bytes.len()) {
        let x = a_bytes.get(i).copied().unwrap_or(0);
        let y = b_bytes.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    std::hint::black_box(diff);
    diff == 0
}

/// Whether `pairing_token` matches any of `candidates`, compared with
/// [`tokens_match`] over *every* candidate (no early exit on a match,
/// so timing does not reveal which candidate matched).
///
/// An empty `pairing_token` never verifies, even if `candidates`
/// contains an empty string; an empty `candidates` slice never
/// verifies either.
#[must_use]
#[allow(dead_code)]
pub fn verify(pairing_token: &str, candidates: &[String]) -> bool {
    if pairing_token.is_empty() {
        return false;
    }
    let mut matched = false;
    for candidate in candidates {
        matched |= tokens_match(pairing_token, candidate);
    }
    matched
}

/// Safe-to-log prefix of `token`: its first 4 chars followed by `…`
/// (e.g. `"abcd…"`). Tokens of 4 chars or fewer (including empty)
/// collapse to a bare `"…"` so a short credential is never logged in
/// full. Char-based, so multi-byte input cannot panic on a byte
/// boundary. Never log the returned prefix together with enough
/// context to reconstruct the token.
///
/// [`PairingStore`] tokens are 32 hex chars and codes are 6 digits,
/// so real values always take the long-token branch.
#[must_use]
#[allow(dead_code)]
pub fn mask_token_prefix(token: &str) -> String {
    let mut prefix = String::with_capacity(16);
    let mut chars = token.chars();
    for _ in 0..4 {
        match chars.next() {
            Some(c) => prefix.push(c),
            None => return "…".to_owned(),
        }
    }
    if chars.next().is_none() {
        return "…".to_owned();
    }
    prefix.push('…');
    prefix
}

#[cfg(test)]
mod verify_tests {
    use super::*;

    // Synthetic fixtures only — never real issued tokens/passwords.
    const FAKE_A: &str = "fake-token-alpha-0001";
    const FAKE_B: &str = "fake-token-bravo-0002";

    #[test]
    fn tokens_match_equal_and_unequal() {
        assert!(tokens_match(FAKE_A, FAKE_A));
        assert!(tokens_match("", ""));
        assert!(!tokens_match(FAKE_A, FAKE_B));
        // Differs only in the last byte.
        assert!(!tokens_match("fake-token-0001", "fake-token-0002"));
        // Differs only in the first byte.
        assert!(!tokens_match("xake-token-0001", "fake-token-0001"));
    }

    #[test]
    fn tokens_match_length_differences() {
        assert!(!tokens_match(FAKE_A, ""));
        assert!(!tokens_match("", FAKE_A));
        // One is a strict prefix of the other.
        assert!(!tokens_match("fake-token", "fake-token-"));
        assert!(!tokens_match("fake-token-", "fake-token"));
        assert!(!tokens_match(FAKE_A, &format!("{FAKE_A}0")));
    }

    #[test]
    fn verify_matches_any_candidate() {
        let candidates = vec![FAKE_A.to_owned(), FAKE_B.to_owned(), "other-fake".to_owned()];
        assert!(verify(FAKE_A, &candidates));
        assert!(verify(FAKE_B, &candidates));
        assert!(verify("other-fake", &candidates));
        assert!(!verify("fake-token-charlie-0003", &candidates));
        // Prefix / suffix near-misses do not verify.
        assert!(!verify("fake-token-alpha-000", &candidates));
        assert!(!verify("fake-token-alpha-0001x", &candidates));
    }

    #[test]
    fn verify_rejects_empty_and_no_candidates() {
        assert!(!verify(FAKE_A, &[]));
        assert!(!verify("", &[]));
        // Empty presented token never matches, even an empty candidate.
        assert!(!verify("", &[String::new()]));
        assert!(!verify("", &[FAKE_A.to_owned()]));
        assert!(!verify(FAKE_A, &[String::new()]));
    }

    #[test]
    fn mask_token_prefix_long_token() {
        assert_eq!(mask_token_prefix("abcdefghij"), "abcd…");
        assert_eq!(mask_token_prefix(FAKE_A), "fake…");
        let masked = mask_token_prefix(FAKE_A);
        assert!(!masked.contains("token-alpha"));
        assert_eq!(masked.chars().count(), 5);
    }

    #[test]
    fn mask_token_prefix_short_and_empty() {
        assert_eq!(mask_token_prefix(""), "…");
        assert_eq!(mask_token_prefix("ab"), "…");
        assert_eq!(mask_token_prefix("abcd"), "…");
        assert_eq!(mask_token_prefix("abcde"), "abcd…");
    }

    #[test]
    fn mask_token_prefix_unicode_no_panic() {
        // Char-based (not byte slicing): multi-byte chars stay intact.
        assert_eq!(mask_token_prefix("éééééx"), "éééé…");
        assert_eq!(mask_token_prefix("éé"), "…");
    }
}

// --- remote-access pair policy (upstream `packages/server/src/remote-access.ts`) ---

/// Managed-policy action denying remote access upstream
/// (`@opencode/schema/config/policy.ts` `ConfigPolicy.Action`).
pub const PAIR_POLICY_ACTION: &str = "experimental.server.pair";

/// Resource the pair statement is matched against upstream
/// (`ManagedPolicy.match(statements, "experimental.server.pair", "*")`).
#[allow(dead_code)]
pub const PAIR_POLICY_RESOURCE: &str = "*";

/// Statement effect that denies pairing upstream.
pub const PAIR_POLICY_EFFECT_DENY: &str = "deny";

/// Top-level config key holding native policy statements.
pub const POLICIES_CONFIG_KEY: &str = "policies";

/// Legacy config object: `experimental.policies` merges into top-level
/// `policies` during upstream normalization, before native statements.
pub const EXPERIMENTAL_CONFIG_KEY: &str = "experimental";

/// `_tag` of the upstream denial body.
pub const REMOTE_ACCESS_DENIED_TAG: &str = "ForbiddenError";

/// Denial message: upstream `ManagedPolicy.statements` prefixes plain
/// documents with `"Blocked by configuration policy"`, and
/// `RemoteAccess.make` appends `": remote access is turned off"`.
pub const REMOTE_ACCESS_DENIED_MESSAGE: &str = "Blocked by configuration policy: remote access is turned off";

/// HTTP status of the upstream denial (`HttpServerResponse` 403 in
/// `remote-access.ts` layer; `ForbiddenError` encodes as 403).
#[allow(dead_code)]
pub const REMOTE_ACCESS_DENIED_STATUS: u16 = 403;

/// Whether `pattern` wildcard-matches the literal `"*"` resource.
/// Mirrors upstream `Wildcard.match("*", pattern)` (`*` -> any run,
/// `?` -> exactly one char): a pattern of only `*`/`?` chars with at
/// most one `?` matches (same check as upstream cli-rs `remote_denied`).
fn pair_policy_resource_matches_star(pattern: &str) -> bool {
    !pattern.is_empty() && pattern.bytes().all(|b| matches!(b, b'*' | b'?')) && pattern.matches('?').count() <= 1
}

/// Effect of the deciding `experimental.server.pair` statement in one
/// config document (or one `{"type":"document","info":{...}}` entry),
/// if any matching statement exists. Legacy `experimental.policies`
/// scans before native `policies` (upstream `normalizePolicies` merge
/// order), so within a document the last matching statement wins.
/// Statements with a missing/non-string `action`/`resource`/`effect`
/// never decide.
fn pair_policy_deciding_effect(config: &Value) -> Option<String> {
    fn scan(list: Option<&Value>, deciding: &mut Option<String>) {
        let Some(statements) = list.and_then(Value::as_array) else {
            return;
        };
        for statement in statements {
            if statement.get("action").and_then(Value::as_str) != Some(PAIR_POLICY_ACTION) {
                continue;
            }
            let Some(resource) = statement.get("resource").and_then(Value::as_str) else {
                continue;
            };
            if !pair_policy_resource_matches_star(resource) {
                continue;
            }
            if let Some(effect) = statement.get("effect").and_then(Value::as_str) {
                *deciding = Some(effect.to_owned());
            }
        }
    }

    // Unwrap a config-document entry to its `info` when that is the
    // part carrying policies; otherwise treat `config` as the document.
    let info = config
        .get("info")
        .filter(|info| info.is_object() && (info.get(POLICIES_CONFIG_KEY).is_some() || info.get(EXPERIMENTAL_CONFIG_KEY).is_some()))
        .unwrap_or(config);
    let mut deciding: Option<String> = None;
    scan(
        info.get(EXPERIMENTAL_CONFIG_KEY).and_then(|exp| exp.get(POLICIES_CONFIG_KEY)),
        &mut deciding,
    );
    scan(info.get(POLICIES_CONFIG_KEY), &mut deciding);
    deciding
}

/// Whether pairing is allowed by the upstream remote-access policy
/// (`experimental.server.pair` deny turns remote access off).
///
/// Upstream has no env knob and no `experimental.remote_access`
/// boolean for this, and the server password is irrelevant here:
/// `RemoteAccess.make` reads managed-policy statements from config
/// entries and denies when the deciding statement's effect is
/// `"deny"`. The condition is purely:
///
/// ```json
/// {"policies": [{"action": "experimental.server.pair",
///                 "resource": "*", "effect": "deny"}]}
/// ```
///
/// (legacy spelling: the same statement under `experimental.policies`).
///
/// `config` may be a single config document (`config::load(dir).raw`,
/// normalized or not), a single document entry
/// (`{"type":"document","info":{...}}`), or an array of such entries
/// (`config_documents(dir)`). Precedence mirrors upstream
/// `ManagedPolicy.statements` + `match` (earliest-loaded document
/// wins across documents; last matching statement wins within one),
/// with native `policies` after legacy `experimental.policies`
/// within a document. No matching statement (including malformed
/// input) defaults to allowed, as upstream.
#[must_use]
pub fn pair_allowed_by_policy(config: &Value) -> bool {
    if let Some(entries) = config.as_array() {
        for entry in entries {
            if let Some(effect) = pair_policy_deciding_effect(entry) {
                return effect != PAIR_POLICY_EFFECT_DENY;
            }
        }
        return true;
    }
    pair_policy_deciding_effect(config).is_none_or(|effect| effect != PAIR_POLICY_EFFECT_DENY)
}

/// The `remoteAccessDenied` value `ServerProcess.start` reports (upstream
/// `RemoteAccess.make`): the denied message string when policy denies
/// pairing, else `None`. Exposed to the shim over the test seam.
#[must_use]
pub fn remote_access_denied_message(config: &Value) -> Option<&'static str> {
    if pair_allowed_by_policy(config) {
        None
    } else {
        Some(REMOTE_ACCESS_DENIED_MESSAGE)
    }
}

/// Upstream denial body for a denied pair request: exactly
/// `{"_tag":"ForbiddenError","message":REMOTE_ACCESS_DENIED_MESSAGE}`,
/// served with [`REMOTE_ACCESS_DENIED_STATUS`] (403).
#[must_use]
pub fn pair_policy_denied_body() -> Value {
    crate::types::err_body(REMOTE_ACCESS_DENIED_TAG, REMOTE_ACCESS_DENIED_MESSAGE, Vec::new())
}

#[cfg(test)]
mod pair_policy_tests {
    use super::*;

    // Upstream `remote-access.test.ts:10` deny fixture, verbatim shape.
    const DENY_DOC: &str = r#"{"policies":[{"action":"experimental.server.pair","resource":"*","effect":"deny"}]}"#;

    fn doc(json_text: &str) -> Value {
        serde_json::from_str(json_text).unwrap()
    }

    #[test]
    fn allowed_by_default_without_matching_statement() {
        for config in [
            json!(null),
            json!({}),
            json!([]),
            json!({"policies": []}),
            // Other actions never decide pairing, even when denied.
            doc(r#"{"policies":[{"action":"provider.use","resource":"*","effect":"deny"}]}"#),
            // Malformed statements are ignored.
            doc(r#"{"policies":[{"action":"experimental.server.pair","resource":"*"}]}"#),
            doc(r#"{"policies":[{"action":"experimental.server.pair","effect":"deny"}]}"#),
            doc(r#"{"policies":[{"resource":"*","effect":"deny"}]}"#),
            doc(r#"{"policies":["experimental.server.pair"]}"#),
            doc(r#"{"policies":"deny"}"#),
        ] {
            assert!(pair_allowed_by_policy(&config), "config: {config}");
        }
    }

    #[test]
    fn native_deny_star_refuses_pairing() {
        assert!(!pair_allowed_by_policy(&doc(DENY_DOC)));
        // A single document entry unwraps to its `info`.
        let entry = json!({"type": "document", "path": "/tmp/opencode.json", "info": doc(DENY_DOC)});
        assert!(!pair_allowed_by_policy(&entry));
    }

    #[test]
    fn last_matching_statement_wins_within_document() {
        let allow_last = doc(
            r#"{"policies":[{"action":"experimental.server.pair","resource":"*","effect":"deny"},{"action":"experimental.server.pair","resource":"*","effect":"allow"}]}"#,
        );
        assert!(pair_allowed_by_policy(&allow_last));
        let deny_last = doc(
            r#"{"policies":[{"action":"experimental.server.pair","resource":"*","effect":"allow"},{"action":"experimental.server.pair","resource":"*","effect":"deny"}]}"#,
        );
        assert!(!pair_allowed_by_policy(&deny_last));
        // Only the literal effect "deny" denies; any other deciding
        // effect (schema allows only allow/deny) counts as allowed.
        let ask = doc(r#"{"policies":[{"action":"experimental.server.pair","resource":"*","effect":"ask"}]}"#);
        assert!(pair_allowed_by_policy(&ask));
    }

    #[test]
    fn legacy_experimental_policies_and_native_precedence() {
        let legacy = doc(r#"{"experimental":{"policies":[{"action":"experimental.server.pair","resource":"*","effect":"deny"}]}}"#);
        assert!(!pair_allowed_by_policy(&legacy));

        // Native `policies` merge after `experimental.policies`, so a
        // native statement wins a same-document tie.
        let native_allow = doc(
            r#"{"experimental":{"policies":[{"action":"experimental.server.pair","resource":"*","effect":"deny"}]},"policies":[{"action":"experimental.server.pair","resource":"*","effect":"allow"}]}"#,
        );
        assert!(pair_allowed_by_policy(&native_allow));
        let native_deny = doc(
            r#"{"experimental":{"policies":[{"action":"experimental.server.pair","resource":"*","effect":"allow"}]},"policies":[{"action":"experimental.server.pair","resource":"*","effect":"deny"}]}"#,
        );
        assert!(!pair_allowed_by_policy(&native_deny));
    }

    #[test]
    fn resource_pattern_must_wildcard_match_star() {
        for pattern in ["*", "**", "?", "*?", "?*", "**?"] {
            let config = json!({"policies": [{"action": PAIR_POLICY_ACTION, "resource": pattern, "effect": "deny"}]});
            assert!(!pair_allowed_by_policy(&config), "pattern {pattern:?} should match");
        }
        for pattern in ["", "??", "??*", "phone", "*a", "a*"] {
            let config = json!({"policies": [{"action": PAIR_POLICY_ACTION, "resource": pattern, "effect": "deny"}]});
            assert!(pair_allowed_by_policy(&config), "pattern {pattern:?} should not match");
        }
    }

    #[test]
    fn entries_first_document_with_statement_wins() {
        let deny_entry = json!({"type": "document", "info": doc(DENY_DOC)});
        let allow_entry =
            doc(r#"{"type":"document","info":{"policies":[{"action":"experimental.server.pair","resource":"*","effect":"allow"}]}}"#);
        let directory_entry = json!({"type": "directory", "path": "/tmp"});

        // Earliest-loaded document carrying a statement decides
        // (upstream `ManagedPolicy.statements` + `match`).
        assert!(!pair_allowed_by_policy(&json!([deny_entry.clone(), allow_entry.clone()])));
        assert!(pair_allowed_by_policy(&json!([allow_entry.clone(), deny_entry.clone()])));
        // Non-document entries and statement-free documents are skipped.
        assert!(!pair_allowed_by_policy(&json!([
            directory_entry,
            json!({"type":"document","info":{}}),
            deny_entry
        ])));
        assert!(pair_allowed_by_policy(&json!([directory_entry, allow_entry])));
    }

    #[test]
    fn denied_body_exact_upstream_shape() {
        let body = pair_policy_denied_body();
        assert_eq!(body.as_object().unwrap().len(), 2);
        assert_eq!(body["_tag"], json!(REMOTE_ACCESS_DENIED_TAG));
        assert_eq!(body["_tag"], json!("ForbiddenError"));
        assert_eq!(body["message"], json!(REMOTE_ACCESS_DENIED_MESSAGE));
        assert_eq!(
            body["message"],
            json!("Blocked by configuration policy: remote access is turned off")
        );
        assert_eq!(REMOTE_ACCESS_DENIED_STATUS, 403);
        assert_eq!(PAIR_POLICY_RESOURCE, "*");
    }

    #[test]
    fn session_token_matches_upstream_issue_session() {
        // Constant from upstream `ServerAuth.issueSession` (Node crypto) with
        // password "secret" and now=1_700_000_000_000.
        let token = issue_session("secret", 1_700_000_000_000);
        assert_eq!(token, "1734560000.42tuv47MVJQOmaTt47F5r9ARnpsGGCyWjVJe1ngW5js");
        assert!(verify_session(&token, "secret"));
        assert!(!verify_session(&token, "other"));
        assert!(!verify_session("1734560000.deadbeef", "secret"));
        assert!(!verify_session("not-a-token", "secret"));
        assert!(!verify_session("1.2.3", "secret"));
        assert!(!verify_session(".abc", "secret"));
        assert!(!verify_session("abc.def", "secret"));
    }

    #[test]
    fn session_cookie_name_and_lookup() {
        assert_eq!(session_cookie_name(Some("127.0.0.1:4096")), "opencode_session_4096");
        assert_eq!(session_cookie_name(Some("[::1]:1455")), "opencode_session_1455");
        assert_eq!(session_cookie_name(Some("localhost")), "opencode_session");
        assert_eq!(session_cookie_name(None), "opencode_session");
        let header = "a=1; opencode_session_4096=tok; b=2";
        assert_eq!(session_cookie_token(Some(header), Some("127.0.0.1:4096")), Some("tok"));
        assert_eq!(session_cookie_token(Some(header), Some("127.0.0.1:4097")), None);
    }

    #[test]
    fn session_cookie_requires_same_origin_and_valid_signature() {
        let token = issue_session("secret", 1_700_000_000_000);
        let cookie = format!("opencode_session_4096={token}");
        assert!(session_cookie_authorized(Some(&cookie), Some("127.0.0.1:4096"), None, "secret"));
        assert!(session_cookie_authorized(
            Some(&cookie),
            Some("127.0.0.1:4096"),
            Some("http://127.0.0.1:4096"),
            "secret"
        ));
        assert!(!session_cookie_authorized(
            Some(&cookie),
            Some("127.0.0.1:4096"),
            Some("http://127.0.0.1:1"),
            "secret"
        ));
        assert!(!session_cookie_authorized(Some(&cookie), Some("127.0.0.1:4096"), None, "rotated"));
    }

    #[test]
    fn browser_navigation_detection() {
        assert!(is_browser_navigation(Some("text/html")));
        assert!(is_browser_navigation(Some(
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"
        )));
        assert!(!is_browser_navigation(Some("application/json")));
        assert!(!is_browser_navigation(Some("*/*")));
        assert!(!is_browser_navigation(None));
        // Upstream `accept.includes("text/html")` is exact-case.
        assert!(!is_browser_navigation(Some("TEXT/HTML")));
    }

    #[test]
    fn browser_set_cookie_matches_upstream_serialization() {
        let token = issue_session("secret", 1_700_000_000_000);
        let cookie = session_set_cookie(Some("127.0.0.1:4096"), &token);
        assert_eq!(
            cookie,
            format!("opencode_session_4096={token}; Max-Age=34560000; Path=/; HttpOnly; SameSite=Lax")
        );
        // Upstream `serializeCookie` order: Max-Age, Path, HttpOnly, SameSite.
        let tail = cookie.split_once(';').unwrap().1;
        assert_eq!(tail, " Max-Age=34560000; Path=/; HttpOnly; SameSite=Lax");
        // No port in the host -> bare upstream cookie name.
        assert!(session_set_cookie(Some("localhost"), &token).starts_with("opencode_session="));
        assert!(session_set_cookie(None, &token).starts_with("opencode_session="));
        // IPv6 bracket host keeps its port.
        assert!(session_set_cookie(Some("[::1]:1455"), &token).starts_with("opencode_session_1455="));
        assert_eq!(SESSION_COOKIE_SECONDS, 34_560_000);
    }

    #[test]
    fn browser_cookie_authenticates_after_issue() {
        let token = issue_session("secret", 1_700_000_000_000);
        let cookie_header = session_set_cookie(Some("127.0.0.1:4096"), &token)
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(
            session_cookie_token(Some(&cookie_header), Some("127.0.0.1:4096")),
            Some(token.as_str())
        );
        assert!(session_cookie_authorized(
            Some(&cookie_header),
            Some("127.0.0.1:4096"),
            Some("http://127.0.0.1:4096"),
            "secret"
        ));
        // Same-origin with a trailing path still matches on host:port.
        assert!(session_cookie_authorized(
            Some(&cookie_header),
            Some("127.0.0.1:4096"),
            Some("http://127.0.0.1:4096/session/abc"),
            "secret"
        ));
        // Another origin on the same host (different port) is refused.
        assert!(!session_cookie_authorized(
            Some(&cookie_header),
            Some("127.0.0.1:4096"),
            Some("http://127.0.0.1:4097"),
            "secret"
        ));
        // Tampered tokens fail the HMAC check.
        let (stamp, mac) = token.split_once('.').unwrap();
        let tampered = format!("{stamp}.{mac}x");
        assert!(!session_cookie_authorized(
            Some(&format!("opencode_session_4096={tampered}")),
            Some("127.0.0.1:4096"),
            None,
            "secret"
        ));
        assert!(!session_cookie_authorized(
            Some(&format!("opencode_session_4096={}", issue_session("rotated", 1_700_000_000_000))),
            Some("127.0.0.1:4096"),
            None,
            "secret"
        ));
    }

    #[test]
    fn connect_failure_messages_match_upstream() {
        assert_eq!(
            BROWSER_CONNECT_FAILED_MESSAGE,
            "This pairing link expired or was already used. Run `opencode pair` to get a new one."
        );
        assert_eq!(API_CONNECT_FAILED_MESSAGE, "Pairing link expired or already used");
    }
}

#[cfg(test)]
mod upstream_auth_parity_tests {
    use super::*;

    const T0: i64 = 1_700_000_000_000;

    // Upstream `auth.test.ts:55-62`: an empty password is no password
    // (`passwordOf`, `auth.ts:30-33`): not required, nothing issued,
    // nothing verifiable. Rust encodes absence as `""` in these helpers
    // (and as `None` at the `AppState.password` boundary), so the
    // empty-string sentinel below is the `undefined` equivalent.
    #[test]
    fn empty_password_issues_and_verifies_no_session() {
        // `ServerAuth.required`: none/empty -> false, real -> true.
        assert!(!password_required(None));
        assert!(!password_required(Some("")));
        assert!(password_required(Some("secret")));

        // `issueSession(empty)` is undefined -> "" sentinel here, and the
        // sentinel never verifies, not even under the empty password.
        let issued = issue_session("", T0);
        assert_eq!(issued, "");
        assert!(!verify_session(&issued, ""));
        assert!(!verify_session(&issued, "secret"));

        // `verifySession("1.abc", empty)` is false under any token shape.
        assert!(!verify_session("1.abc", ""));
        assert!(!verify_session("", ""));

        // A real token does not verify under the empty password either.
        let token = issue_session("secret", T0);
        assert!(!token.is_empty());
        assert!(verify_session(&token, "secret"));
        assert!(!verify_session(&token, ""));

        // Browser-cookie path inherits the guard through verify_session.
        let cookie = format!("opencode_session_4096={token}");
        assert!(session_cookie_authorized(Some(&cookie), Some("127.0.0.1:4096"), None, "secret"));
        assert!(!session_cookie_authorized(Some(&cookie), Some("127.0.0.1:4096"), None, ""));
        assert!(!session_cookie_authorized(
            Some("opencode_session_4096="),
            Some("127.0.0.1:4096"),
            None,
            ""
        ));
    }

    // Upstream `auth.test.ts:71-75` (session half): stamps with a leading
    // space, a `+`, or hex spelling are rejected; the MAC also binds the
    // exact stamp string, so a zero-padded re-spelling fails too.
    #[test]
    fn noncanonical_expiry_strings_are_rejected() {
        let token = issue_session("secret", T0);
        let (exp, mac) = token.split_once('.').unwrap();
        for candidate in [
            format!(" {exp}.{mac}"),
            format!("+{exp}.{mac}"),
            format!("0x{:x}.{mac}", exp.parse::<i64>().unwrap()),
            format!("0{exp}.{mac}"),
            format!("-{exp}.{mac}"),
            format!("{exp} .{mac}"),
        ] {
            assert!(!verify_session(&candidate, "secret"), "must reject {candidate:?}");
        }
        assert!(verify_session(&token, "secret"));
    }

    // Upstream `verifySignature` rejects stamps that are not safe
    // integers (`auth.ts:90-91`, `Number.isSafeInteger`): `2^53 - 1`
    // verifies (with a MAC over that exact string), `2^53` does not,
    // however valid its MAC is.
    #[test]
    fn unsafe_integer_stamps_are_rejected() {
        for (stamp, expected) in [("9007199254740991", true), ("9007199254740992", false)] {
            let token = format!("{stamp}.{}", sign_session("secret", stamp));
            assert_eq!(verify_session(&token, "secret"), expected, "stamp {stamp}");
        }
        // Stamp too large for i64 at all: parse failure, still false.
        let huge = format!(
            "999999999999999999999999999.{}",
            sign_session("secret", "999999999999999999999999999")
        );
        assert!(!verify_session(&huge, "secret"));
    }

    // Upstream `auth.test.ts:11-30` (session half): tokens carry a future
    // stamp, never expire server-side (a token minted in the past still
    // verifies), and rotation/tampering revoke them. The fixed
    // username/password equality half of `authorized` lives in
    // `main.rs::credential_authorized`, whose empty-expected case is
    // unreachable there (`AppState.password` filters empty env to
    // `None`); see `password_required` for the guard it should share.
    #[test]
    fn session_tokens_do_not_expire_and_resist_tampering() {
        let token = issue_session("secret", T0);
        let (stamp, mac) = token.split_once('.').unwrap();
        assert_eq!(
            stamp.parse::<i64>().unwrap(),
            T0 / 1000 + SESSION_COOKIE_SECONDS,
            "stamp is floor(now/1000) + SESSION_COOKIE_SECONDS"
        );

        // Minted already-expired by cookie standards: still verifies,
        // because verifySession checks the signature only.
        let past = issue_session("secret", T0 - (SESSION_COOKIE_SECONDS + 60) * 1000);
        assert!((past.split('.').next().unwrap().parse::<i64>().unwrap() * 1000) < T0);
        assert!(verify_session(&past, "secret"));

        // Rotation revokes; appended junk and a bumped stamp fail the MAC.
        assert!(!verify_session(&token, "rotated"));
        assert!(!verify_session(&past, "rotated"));
        assert!(!verify_session(&format!("{token}x"), "secret"));
        let bumped: i64 = stamp.parse::<i64>().unwrap() + 1;
        assert!(!verify_session(&format!("{bumped}.{mac}"), "secret"));
    }
}

/// Round 35 unit mirror for the upstream `auth.test.ts` legs not pinned
/// above or in `main.rs` / `routes_misc.rs`:
///
/// - `sessionCookieName` host/port variants (`auth.ts:99-102`, exercised
///   upstream only via `remote-access.test.ts:15`): parity cases plus
///   pinned divergences from `URL.parse` port semantics (see
///   [`session_cookie_name_known_divergences_from_url_parse`]).
/// - `verifySession` stamp-spelling edges beyond r22 (`auth.ts:87-96`):
///   correctly-signed leading-zero / zero stamps, signed non-digit
///   stamps, extra-dot and safe-integer spellings past `2^53`.
/// - `issueSession` stamp flooring (`auth.ts:57`) at non-second-aligned
///   and epoch instants.
/// - `constant_time_eq` (the Rust stand-in for `timingSafeEqual`,
///   `auth.ts:94`) length-difference units.
/// - `authorized` username/password gates (`auth.ts:44-49`,
///   `auth.test.ts:5-9,17,22,28,48`) and `decodeCredential` edges
///   (`middleware/authorization.ts:27-38`: empty user/password, no
///   colon, base64 garbage, non-UTF-8). The production implementations
///   are the root-private `main.rs::credential_authorized` /
///   `main.rs::decode_basic_credential`, visible here because this
///   module is a descendant of the crate root (the same visibility
///   `routes_misc` relies on for `crate::query_one`); no seam helper is
///   needed and nothing outside this module's tests changes.
/// - File-ticket/session cross-domain rejection in the session
///   direction (`auth.test.ts:47-48`): the ticket MAC is minted with
///   the file-domain key exactly as `routes_misc::machine_file_sign`
///   does (that module's mint/verify fns are private to it), and
///   `pairing::verify_session` must refuse it. The reverse direction
///   (session token as a file ticket, `auth.test.ts:51`) lives in
///   `routes_misc` and is not reachable from here.
#[cfg(test)]
mod upstream_auth_edge_tests {
    use super::*;

    const T0: i64 = 1_700_000_000_000;

    /// Mint an upstream file-domain ticket (`auth.ts:70-78`):
    /// `HMAC(HMAC(password, FILE_TICKET_KEY), "<stamp>\n<path>")`.
    /// Test-local mirror of `routes_misc::machine_file_sign`, used only
    /// to prove the session verifier rejects file-domain MACs.
    fn file_domain_ticket(password: &str, stamp: &str, path: &str) -> String {
        let key = hmac_sha256(password.as_bytes(), b"opencode-machine-file-v1");
        let mac = base64url_encode(&hmac_sha256(&key, format!("{stamp}\n{path}").as_bytes()));
        format!("{stamp}.{mac}")
    }

    /// `Basic <base64url>` for raw credential bytes, via this module's
    /// own encoder; `main.rs::b64_decode` accepts the urlsafe alphabet
    /// and padding-free tokens (as upstream `Base64.decodeString` does
    /// for the tokens `credentialFromRequest` feeds it).
    fn basic_of(raw: &[u8]) -> String {
        format!("Basic {}", base64url_encode(raw))
    }

    // Upstream `sessionCookieName` (`auth.ts:99-102`):
    // `URL.parse("http://" + (host ?? ""))?.port`, bare name when the
    // parse fails or the port is empty. These hosts parse the same way
    // in Rust's `rsplit_once(':')` extraction, so Rust must match.
    #[test]
    fn session_cookie_name_url_parse_parity_cases() {
        for (host, expected) in [
            (None, "opencode_session"),
            (Some(""), "opencode_session"),
            (Some("localhost"), "opencode_session"),
            (Some("localhost:"), "opencode_session"),
            (Some("localhost:0"), "opencode_session_0"),
            (Some("127.0.0.1:4096"), "opencode_session_4096"),
            (Some("127.0.0.1:0"), "opencode_session_0"),
            (Some("[::1]:1455"), "opencode_session_1455"),
            (Some("[::1]"), "opencode_session"),
            // Non-numeric ports: `URL.parse` fails -> bare name.
            (Some("localhost:abc"), "opencode_session"),
            (Some("host:12a3"), "opencode_session"),
            (Some("host:-1"), "opencode_session"),
            (Some("host:+123"), "opencode_session"),
            (Some("a:b:c"), "opencode_session"),
            (Some("host:65535"), "opencode_session_65535"),
            (Some("HOST:4096"), "opencode_session_4096"),
        ] {
            assert_eq!(session_cookie_name(host), expected, "host {host:?}");
        }
    }

    // Documented divergences from upstream `URL.parse` port semantics,
    // pinned at the current Rust behavior (fixing them would be a
    // behavior change: an `rsplit_once(':')` suffix check is not a
    // WHATWG URL parser). Upstream results verified against Node's
    // `URL.parse` for the `http://<host>` construction in `auth.ts:100`:
    // - default http port 80 / leading-zero `080` normalizes away
    //   upstream (bare name); Rust keeps the suffix verbatim.
    // - ports above 65535, an empty host, an unterminated bracket, and
    //   unbracketed IPv6 all fail `URL.parse` upstream (bare name);
    //   Rust's last-colon suffix is still all digits there.
    // - a path suffix is stripped by `URL.parse` upstream
    //   (`host:4096/path` -> `_4096`); Rust's tail is not all digits.
    // Real `Host` headers from HTTP clients are host[:port] only, so
    // the parity test above covers the reachable cases; these pins
    // make any future divergence fix fail loudly here first.
    #[test]
    fn session_cookie_name_known_divergences_from_url_parse() {
        for (host, expected_rust) in [
            (Some("example.com:80"), "opencode_session_80"),
            (Some("localhost:080"), "opencode_session_080"),
            (Some("localhost:99999"), "opencode_session_99999"),
            (Some("host:65536"), "opencode_session_65536"),
            (Some("::1"), "opencode_session_1"),
            (Some("[::1"), "opencode_session_1"),
            (Some(":4096"), "opencode_session_4096"),
            (Some("host:4096/path"), "opencode_session"),
        ] {
            assert_eq!(session_cookie_name(host), expected_rust, "host {host:?}");
        }
    }

    // `timingSafeEqual` length pre-check (`auth.ts:94`): unequal
    // lengths never compare equal, equal content always does, and the
    // verdict agrees with `tokens_match` on the same bytes.
    #[test]
    fn constant_time_eq_length_and_content_edges() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(constant_time_eq(b"\x00\x00", b"\x00\x00"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(!constant_time_eq(b"a", b""));
        assert!(!constant_time_eq(b"", b"\x00"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"abcd", b"abc"));
        // First-byte and last-byte differences.
        assert!(!constant_time_eq(b"abc", b"xbc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        for (a, b) in [
            ("", ""),
            ("abc", "abc"),
            ("abc", "abd"),
            ("abc", "ab"),
            ("", "a"),
            ("secret", "secre"),
        ] {
            assert_eq!(
                constant_time_eq(a.as_bytes(), b.as_bytes()),
                tokens_match(a, b),
                "constant_time_eq vs tokens_match for {a:?}/{b:?}"
            );
        }
    }

    // `verifySignature` (`auth.ts:87-96`) does not categorically reject
    // leading zeros: `/^\d+$/` passes, `Number("0123")` is a safe
    // integer, and the MAC binds the exact stamp string — so a token
    // whose MAC was computed over the zero-padded spelling verifies,
    // while the canonical MAC under a padded spelling fails (r22).
    // Only a signer holding the password can mint the former.
    #[test]
    fn verify_session_signed_leading_zero_stamps() {
        let exp = (T0 / 1000 + SESSION_COOKIE_SECONDS).to_string();
        for stamp in [format!("0{exp}"), "0".to_string(), "09007199254740991".to_string()] {
            let token = format!("{stamp}.{}", sign_session("secret", &stamp));
            assert!(verify_session(&token, "secret"), "signed stamp {stamp:?} must verify");
            assert!(!verify_session(&token, "rotated"), "stamp {stamp:?} under rotated password");
        }
    }

    // The format gate runs before the MAC: stamps that are not
    // digit-only, an empty stamp, an extra dot, or an empty MAC are
    // rejected even when the MAC is valid for that exact string.
    #[test]
    fn verify_session_signed_non_digit_stamps_rejected() {
        let token = issue_session("secret", T0);
        let (exp, mac) = token.split_once('.').unwrap();
        let exp_num: i64 = exp.parse().unwrap();
        for stamp in [
            format!(" {exp}"),
            format!("+{exp}"),
            format!("0x{exp_num:x}"),
            format!("{exp} "),
            format!("-{exp}"),
            format!("{exp}e0"),
            String::new(),
            "１２３".to_string(),
        ] {
            let signed = format!("{stamp}.{}", sign_session("secret", &stamp));
            assert!(!verify_session(&signed, "secret"), "signed non-digit stamp {stamp:?}");
            // And with the canonical MAC the r22 forms stay rejected.
            assert!(
                !verify_session(&format!("{stamp}.{mac}"), "secret"),
                "canonical-mac stamp {stamp:?}"
            );
        }
        assert!(!verify_session(&format!("{token}.x"), "secret"), "extra dot part");
        assert!(!verify_session(&format!("{token}."), "secret"), "trailing dot part");
        assert!(!verify_session(&format!("{exp}."), "secret"), "empty mac");
    }

    // Safe-integer spellings beyond r22's `2^53 - 1` / `2^53` pair:
    // `2^53 + 1` rounds to `2^53` under `Number(...)` upstream and is
    // not a safe integer; a many-zero-padded overflow is rejected by
    // both parsers even with a valid MAC.
    #[test]
    fn verify_session_safe_integer_spellings_beyond_r22() {
        for stamp in ["9007199254740993", "0000000000000000000000999999999999999999999999"] {
            let token = format!("{stamp}.{}", sign_session("secret", stamp));
            assert!(!verify_session(&token, "secret"), "unsafe stamp {stamp}");
        }
        assert!(verify_session(
            &format!("9007199254740991.{}", sign_session("secret", "9007199254740991")),
            "secret"
        ));
    }

    // `issueSession` floors to seconds (`auth.ts:57`,
    // `Math.floor(now / 1000)`): sub-second milliseconds do not move
    // the stamp, and the epoch issues the bare cookie-lifetime stamp.
    #[test]
    fn issue_session_floor_and_epoch_stamps() {
        let base = issue_session("secret", T0);
        assert_eq!(issue_session("secret", T0 + 999), base);
        assert_eq!(
            issue_session("secret", T0 + 1000).split('.').next().unwrap(),
            format!("{}", T0 / 1000 + 1 + SESSION_COOKIE_SECONDS)
        );
        for now_ms in [0, 999] {
            let token = issue_session("secret", now_ms);
            assert_eq!(
                token.split('.').next().unwrap(),
                SESSION_COOKIE_SECONDS.to_string(),
                "now_ms {now_ms}"
            );
            assert!(verify_session(&token, "secret"));
        }
    }

    // Upstream `authorized` (`auth.ts:44-49`) truth table through the
    // production gate `main.rs::credential_authorized` (fixed
    // `opencode` username; server password or a `verifySession` token
    // as the presented password; no password configured authorizes
    // nothing). Pins `auth.test.ts:7-8,17,22,28,48,58` at this level;
    // `main.rs::basic_credential_authorization` pins the same gate for
    // pairing-store tokens.
    #[test]
    fn authorized_username_and_password_gates() {
        let store = PairingStore::new();
        let token = issue_session("secret", T0);
        let past = issue_session("secret", T0 - (SESSION_COOKIE_SECONDS + 60) * 1000);
        let file_ticket = file_domain_ticket("secret", &format!("{}", T0 / 1000 + 3600), "gpu:~/clip.mp4");

        assert!(crate::credential_authorized("opencode", "secret", "secret", &store));
        // `auth.test.ts:8`: only the fixed username, exact case.
        assert!(!crate::credential_authorized("custom", "secret", "secret", &store));
        assert!(!crate::credential_authorized("OpenCode", "secret", "secret", &store));
        assert!(!crate::credential_authorized("", "secret", "secret", &store));
        // Empty presented password never matches a real password.
        assert!(!crate::credential_authorized("opencode", "", "secret", &store));
        // `auth.test.ts:58`: no configured password (empty sentinel)
        // authorizes nothing, not even an empty presented password.
        assert!(!crate::credential_authorized("opencode", "secret", "", &store));
        assert!(!crate::credential_authorized("opencode", "", "", &store));
        // Session tokens as the presented password (`auth.test.ts:17,22`),
        // still behind the fixed-username gate (`auth.ts:46`).
        assert!(crate::credential_authorized("opencode", &token, "secret", &store));
        assert!(crate::credential_authorized("opencode", &past, "secret", &store));
        assert!(!crate::credential_authorized("custom", &token, "secret", &store));
        // Rotation revokes the session-as-password leg (`auth.test.ts:28`).
        assert!(!crate::credential_authorized("opencode", &token, "rotated", &store));
        // `auth.test.ts:48`: a file ticket never passes as a password.
        assert!(!crate::credential_authorized("opencode", &file_ticket, "secret", &store));
    }

    // `auth.test.ts:47`: file tickets verify only in the file domain;
    // the session verifier (and its MAC domain) must refuse them even
    // at the matching stamp, under the issuing password.
    #[test]
    fn file_ticket_never_passes_as_session_at_pairing_level() {
        let stamp = (T0 / 1000 + 3600).to_string();
        let ticket = file_domain_ticket("secret", &stamp, "gpu:~/clip.mp4");
        assert!(!verify_session(&ticket, "secret"));
        assert!(!verify_session(&ticket, ""));
        let session = issue_session("secret", T0);
        assert!(verify_session(&session, "secret"));
        assert_ne!(ticket, session);
    }

    // Upstream `decodeCredential` (`authorization.ts:27-38`) edges
    // through the production decoder `main.rs::decode_basic_credential`.
    // Shape note: upstream maps decode failure / missing colon to the
    // empty credential `("", "")`, which `authorized` then refuses on
    // the username gate; the Rust decoder returns `None` and its
    // callers treat that as unauthenticated — same authorization
    // outcome, different intermediate shape. Empty user/password
    // *decode* successfully upstream and here, then fail authorization.
    #[test]
    fn decode_basic_credential_edge_cases_at_pairing_level() {
        let store = PairingStore::new();
        // Empty user / empty password / both: split at the first colon.
        assert_eq!(
            crate::decode_basic_credential(&basic_of(b":secret")),
            Some(("".to_string(), "secret".to_string()))
        );
        assert_eq!(
            crate::decode_basic_credential(&basic_of(b"opencode:")),
            Some(("opencode".to_string(), "".to_string()))
        );
        assert_eq!(
            crate::decode_basic_credential(&basic_of(b":")),
            Some(("".to_string(), "".to_string()))
        );
        // No colon, base64 garbage, lone trailing char (`len % 4 == 1`),
        // padding-only token, and non-UTF-8 payload all decode to
        // no credential.
        assert_eq!(crate::decode_basic_credential(&basic_of(b"opencode")), None);
        assert_eq!(crate::decode_basic_credential("Basic !!!notb64!!!"), None);
        assert_eq!(crate::decode_basic_credential("Basic Y"), None);
        assert_eq!(crate::decode_basic_credential("Basic ===="), None);
        assert_eq!(crate::decode_basic_credential(&basic_of(&[0xff, b':', b'a'])), None);

        // Decoded-but-unauthorized combinations: the username gate and
        // the empty-presented-password gate refuse them downstream.
        let (user, pass) = crate::decode_basic_credential(&basic_of(b":secret")).unwrap();
        assert!(!crate::credential_authorized(&user, &pass, "secret", &store));
        let (user, pass) = crate::decode_basic_credential(&basic_of(b"opencode:")).unwrap();
        assert!(!crate::credential_authorized(&user, &pass, "secret", &store));
        let (user, pass) = crate::decode_basic_credential(&basic_of(b"custom:secret")).unwrap();
        assert!(!crate::credential_authorized(&user, &pass, "secret", &store));
    }
}
