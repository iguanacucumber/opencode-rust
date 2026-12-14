//! Iroh transport core for the machine link (r42 adoption, CORE slice).
//!
//! Upstream shape (read in `/tmp/opencode/upstream`):
//!
//! - ALPN is `opencode-link/1` (`packages/core/src/machine/iroh.ts:16`).
//! - The invite `reach` entry for iroh is exactly
//!   `{type: "iroh"}` plus optional `relays` — it carries **no**
//!   endpoint id (`packages/schema/src/machine.ts:157-166`,
//!   appended at `packages/server/src/handlers/machine.ts:686`).
//!   Dialing uses the join string's `home` key instead: iroh dials
//!   the join's `home` (`machine.ts:157` doc comment), and the home
//!   endpoint's id *is* that key because the endpoint is bound with
//!   `secretKey(seed)` whose public half is `home` (`iroh.ts:58-63`).
//! - Relay modes from `experimental.machine_relays` (upstream
//!   `iroh.ts` listen config; mapping read at `docs/r17-iroh.md` §3):
//!   absent → N0 preset defaults (unchanged pre-r44 behavior);
//!   `false` or `[]` → relays disabled (`N0DisableRelay` preset, i.e.
//!   N0 lookup with `RelayMode::Disabled`); a non-empty URL array →
//!   N0 preset plus `RelayMode::custom(urls)`. Only the non-empty
//!   custom case puts `relays` into the invite entry. See
//!   [`RelaysConfig`].
//! - One bi-stream per link carries the existing 2-byte-BE carrier
//!   framing (`crate::machine_carrier`); datagrams are never used
//!   (max ~1.1 KiB and unreliable vs. 65,518-byte Frames pieces,
//!   `docs/r42-iroh.md` §3). Reads ask for 64 KiB chunks (`iroh.ts:18`).
//!
//! This module owns endpoint lifecycle (lazy singleton bound from the
//! persisted home seed via `crate::machine::home_seed`), by-id dialing,
//! and the carrier pump over a bi-stream pair. Serving inbound links
//! (accept loop feeding `tunnel_ws::MachineLinkResponder`) is the
//! integration slice: see `read_carrier`'s callback contract.

use std::str::FromStr;
use std::time::Duration;

pub use iroh::endpoint::{RecvStream, SendStream};

use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey};
use serde_json::{Value, json};

/// ALPN for every machine-link iroh connection (`iroh.ts:16`).
pub const ALPN: &[u8] = b"opencode-link/1";

/// Bytes requested per stream read (`iroh.ts:18` CHUNK).
#[allow(dead_code)]
pub const READ_CHUNK: usize = 64 * 1024;

/// How long [`finish_send`] waits for the peer to consume a finished
/// send stream before giving up (upstream `CLOSING = "5 seconds"`,
/// `iroh.ts:24-25,109-113`).
#[allow(dead_code)]
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// The endpoint id for a home seed: `SecretKey::from_bytes(seed).public()`.
/// Byte-identical to the Ed25519 public key in the join `home`
/// (`crate::machine::home_b64url_for_seed`), verified in
/// `docs/r42-iroh.md` §3 — no separate identity design.
#[must_use]
pub fn endpoint_id_for_seed(seed: &[u8; 32]) -> EndpointId {
    SecretKey::from_bytes(seed).public()
}

/// [`endpoint_id_for_seed`] rendered as its canonical string form:
/// lowercase hex of the 32 id bytes (`EndpointId`'s `Display`).
#[must_use]
#[allow(dead_code)]
pub fn endpoint_id_string_for_seed(seed: &[u8; 32]) -> String {
    endpoint_id_for_seed(seed).to_string()
}

/// This home's endpoint id, derived from the persisted home seed
/// (`crate::machine::home_seed`: env override → DB `machine.home-key`
/// → process-stable fallback). Never binds a socket.
#[must_use]
pub fn home_endpoint_id() -> EndpointId {
    endpoint_id_for_seed(&crate::machine::home_seed())
}

/// This home's endpoint id as lowercase hex ([`EndpointId`] `Display`).
///
/// This is the *dial identifier*, not a wire reach entry: upstream
/// reach objects carry no id (see module docs). The string round-trips
/// through [`parse_endpoint_id`].
#[must_use]
#[allow(dead_code)]
pub fn endpoint_id_string() -> String {
    home_endpoint_id().to_string()
}

/// Parse an endpoint id from hex (canonical [`Display`] form) or
/// z-base-32. A leading `iroh:` prefix is tolerated so string-form
/// reach/dial lists (`"iroh:<id>"`) also parse; upstream wire reach
/// objects never carry the id in any form.
#[must_use]
#[allow(dead_code)]
pub fn parse_endpoint_id(text: &str) -> Option<EndpointId> {
    let text = text.strip_prefix("iroh:").unwrap_or(text);
    EndpointId::from_str(text).ok()
}

/// Parsed `experimental.machine_relays` for the home endpoint,
/// mirroring upstream's listen relay-mode mapping (`iroh.ts` via
/// `docs/r17-iroh.md` §3): unset → N0 preset defaults, `false`/`[]`
/// → relays disabled, non-empty URLs → N0 + custom relay mode.
/// [`Invalid`](RelaysConfig::Invalid) covers values rejected by
/// [`crate::machine_carrier::validate_machine_relays`] (and, at bind
/// time, URLs [`RelayUrl`] cannot parse): upstream's synchronous
/// `RelayMode.customFromUrls` throw on a bad URL fails the listen
/// (test 11), so the endpoint does not bind here either and invites
/// keep URL-only reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelaysConfig {
    /// Config absent: preserve the pre-r44 behavior (`presets::N0`,
    /// default relays).
    Unset,
    /// `false` or `[]`: `presets::N0DisableRelay` (N0 address lookup
    /// with `RelayMode::Disabled`).
    Disabled,
    /// Non-empty custom relay URLs, in configured order: `presets::N0`
    /// plus `RelayMode::custom(urls)`.
    Custom(Vec<String>),
    /// Present but invalid (validate/parse failure): no bind →
    /// WS-only fallback.
    Invalid,
}

/// Map one raw/normalized `machine_relays` value to a [`RelaysConfig`]
/// via [`crate::machine_carrier::validate_machine_relays`]: `false`
/// and `[]` → [`Disabled`](RelaysConfig::Disabled), a non-empty
/// string array → [`Custom`](RelaysConfig::Custom), absent (`None`)
/// → [`Unset`](RelaysConfig::Unset), anything else →
/// [`Invalid`](RelaysConfig::Invalid). Pure.
#[must_use]
pub fn relays_config_from_value(value: Option<&Value>) -> RelaysConfig {
    match value {
        None => RelaysConfig::Unset,
        Some(value) => match crate::machine_carrier::validate_machine_relays(value) {
            Ok(crate::machine_carrier::MachineRelays::Disabled) => RelaysConfig::Disabled,
            Ok(crate::machine_carrier::MachineRelays::Custom(urls)) => RelaysConfig::Custom(urls),
            Err(_) => RelaysConfig::Invalid,
        },
    }
}

/// The effective `machine_relays` over normalized config `entries`
/// (lowest-to-highest precedence, as
/// [`crate::config::config_documents`] emits them): the value from
/// the highest-priority document that sets the key (per-key
/// `findLast`, mirroring `flag_all_flags` in `config.rs`), mapped by
/// [`relays_config_from_value`]. Pure; no I/O. Note the normalized
/// layer (`normalize_experimental_section`, `config.rs:2230`) has
/// already dropped shape-invalid values (`true`, scalars) and
/// filtered non-string array entries, so those arrive here as unset
/// / shorter arrays rather than [`Invalid`](RelaysConfig::Invalid).
#[must_use]
pub fn relays_config_from_entries(entries: &[Value]) -> RelaysConfig {
    let value = entries.iter().rev().find_map(|entry| {
        if entry.get("type")?.as_str()? != "document" {
            return None;
        }
        entry.get("info")?.pointer("/experimental/machine_relays")
    });
    relays_config_from_value(value)
}

static HOME_RELAYS: std::sync::OnceLock<RelaysConfig> = std::sync::OnceLock::new();
static HOME_RELAYS_EFFECTIVE: std::sync::OnceLock<RelaysConfig> = std::sync::OnceLock::new();

/// Record the home relays config for `directory` (normalized config
/// layering via [`crate::config::config_documents`]) before the
/// first [`home_endpoint`] bind. Idempotent: the first caller wins —
/// concurrent callers race on the `OnceLock` and losers are ignored,
/// and once a bind has captured its config ("effective"), later
/// init attempts are ignored entirely because the singleton endpoint
/// is already bound (or binding) with the earlier config. Callers:
/// `main.rs` startup (machines gate) and `machine_add`, both before
/// any `home_endpoint()` call / serve-loop spawn.
pub fn init_home_relays(directory: &str) {
    if HOME_RELAYS_EFFECTIVE.get().is_some() {
        return;
    }
    let config = relays_config_from_entries(&crate::config::config_documents(directory));
    let _ = HOME_RELAYS.set(config);
}

/// The relays config the next (or current) home bind uses/used:
/// effective-at-bind when a bind has started, else the config
/// recorded by [`init_home_relays`], else
/// [`Unset`](RelaysConfig::Unset) (the pre-r44 default).
#[must_use]
pub fn configured_relays() -> RelaysConfig {
    HOME_RELAYS_EFFECTIVE
        .get()
        .or_else(|| HOME_RELAYS.get())
        .cloned()
        .unwrap_or(RelaysConfig::Unset)
}

/// The upstream invite reach entry for a relays config: exactly
/// `{"type": "iroh"}` except for
/// [`Custom`](RelaysConfig::Custom), which adds `"relays": [urls…]`
/// in configured order (`handlers/machine.ts:686` shape; only the
/// non-empty custom case carries `relays`). Pure.
#[must_use]
pub fn iroh_reach_entry_for(relays: &RelaysConfig) -> Value {
    match relays {
        RelaysConfig::Custom(urls) if !urls.is_empty() => {
            json!({"type": "iroh", "relays": urls})
        }
        _ => json!({"type": "iroh"}),
    }
}

/// The upstream invite reach entry appended by `machine_add` when this
/// node's endpoint is bound (`handlers/machine.ts:686`): plain
/// `{"type": "iroh"}` unless a non-empty custom relays config is in
/// effect (see [`iroh_reach_entry_for`]).
#[must_use]
pub fn iroh_reach_entry() -> Value {
    iroh_reach_entry_for(&configured_relays())
}

/// Whether `reach` contains an iroh entry (`{"type": "iroh", ...}`),
/// the first such entry being the one [`dial_reach`] selects.
#[must_use]
pub fn has_iroh_reach(reach: &[Value]) -> bool {
    reach.iter().any(|item| item.get("type").and_then(Value::as_str) == Some("iroh"))
}

/// Endpoint builder for a relays config, before secret key/ALPN are
/// applied: [`Unset`](RelaysConfig::Unset) → `presets::N0` (default
/// relays, the pre-r44 behavior), [`Disabled`](RelaysConfig::Disabled)
/// → `presets::N0DisableRelay` (N0 lookup, `RelayMode::Disabled`),
/// [`Custom`](RelaysConfig::Custom) → `presets::N0` plus
/// `.relay_mode(RelayMode::custom(urls))` (preset first, then the
/// mode override — upstream `iroh.ts` ordering). `None` for
/// [`Invalid`](RelaysConfig::Invalid) and for custom URLs
/// [`RelayUrl::from_str`] rejects (no bind; WS-only fallback).
fn home_builder(relays: &RelaysConfig) -> Option<iroh::endpoint::Builder> {
    match relays {
        RelaysConfig::Unset => Some(Endpoint::builder(presets::N0)),
        RelaysConfig::Disabled => Some(Endpoint::builder(presets::N0DisableRelay)),
        RelaysConfig::Custom(urls) => {
            let parsed: Vec<RelayUrl> = urls.iter().map(|u| u.parse()).collect::<Result<_, _>>().ok()?;
            if parsed.is_empty() {
                // Unreachable via validate (empty array → Disabled); stay safe.
                Some(Endpoint::builder(presets::N0DisableRelay))
            } else {
                Some(Endpoint::builder(presets::N0).relay_mode(RelayMode::custom(parsed)))
            }
        }
        RelaysConfig::Invalid => None,
    }
}

/// Bind an endpoint for `seed` under `relays` (production presets;
/// no loopback restriction). `None` when the builder is rejected
/// (see [`home_builder`]) or the bind fails.
async fn bind_home_with(relays: &RelaysConfig, seed: &[u8; 32]) -> Option<Endpoint> {
    home_builder(relays)?
        .secret_key(SecretKey::from_bytes(seed))
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .ok()
}

static HOME_ENDPOINT: std::sync::OnceLock<tokio::sync::OnceCell<Option<Endpoint>>> = std::sync::OnceLock::new();

/// The process-lazy home endpoint: bound once, on first use, from the
/// persisted home seed with the production preset (`presets::N0`:
/// pkarr/DNS lookup + default relays — required for connect-by-id),
/// adjusted by the relays config recorded via [`init_home_relays`]
/// (or [`Unset`](RelaysConfig::Unset) when init never ran, preserving
/// the pre-r44 default). The config in effect at bind start is
/// captured as the effective config so the invite reach entry and
/// the bound endpoint can never disagree. `None` when the config is
/// invalid or the bind fails; the failure is cached for the process
/// and callers fall back to WS-only, mirroring upstream's
/// `listen`-failure behavior (`iroh.ts:52-57`, legs 10–11).
pub async fn home_endpoint() -> Option<&'static Endpoint> {
    HOME_ENDPOINT
        .get_or_init(tokio::sync::OnceCell::new)
        .get_or_init(|| async {
            let relays = HOME_RELAYS.get().cloned().unwrap_or(RelaysConfig::Unset);
            let _ = HOME_RELAYS_EFFECTIVE.set(relays.clone());
            let seed = crate::machine::home_seed();
            bind_home_with(&relays, &seed).await
        })
        .await
        .as_ref()
}

/// Bind a loopback-only endpoint (`presets::Minimal` +
/// `127.0.0.1:0`, no relays/lookup) for a given seed — the upstream
/// offline/`Testing` shape (`iroh.ts:94-98`). For tests and fixtures;
/// production code uses [`home_endpoint`].
#[allow(dead_code)]
pub async fn bind_loopback(seed: &[u8; 32]) -> Option<Endpoint> {
    Endpoint::builder(presets::Minimal)
        .bind_addr("127.0.0.1:0")
        .ok()?
        .secret_key(SecretKey::from_bytes(seed))
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .ok()
}

/// Connect this endpoint to `addr` and open one bi-stream on the
/// machine-link ALPN. `addr` is `EndpointAddr::new(id)` for by-id
/// dialing (needs lookup/relay on this endpoint) or
/// `.with_ip_addr(sock)` when the peer's socket is already known.
pub async fn dial_endpoint(endpoint: &Endpoint, addr: EndpointAddr) -> Option<(SendStream, RecvStream)> {
    let conn = endpoint.connect(addr, ALPN).await.ok()?;
    conn.open_bi().await.ok()
}

/// Dial the home identified by `home` (the join string's `home` key —
/// see module docs) iff `reach` carries an iroh entry, using the
/// singleton [`home_endpoint`]. Returns `None` on no iroh entry, no
/// bound endpoint, or a failed connect/stream open.
pub async fn dial_reach(reach: &[Value], home: EndpointId) -> Option<(SendStream, RecvStream)> {
    if !has_iroh_reach(reach) {
        return None;
    }
    let endpoint = home_endpoint().await?;
    dial_endpoint(endpoint, EndpointAddr::new(home)).await
}

/// Write `payloads` as carrier frames to `stream`: each payload is
/// framed with the existing codec ([`crate::machine_carrier::encode_frame`],
/// 2-byte BE length + payload) into one buffer, written with a single
/// `write_all` — upstream's send shape (`iroh.ts:198-209`).
/// An empty slice writes nothing.
#[allow(dead_code)]
pub async fn pump_outgoing(stream: &mut SendStream, payloads: &[Vec<u8>]) -> Result<(), String> {
    if payloads.is_empty() {
        return Ok(());
    }
    let mut bytes = Vec::new();
    for payload in payloads {
        crate::machine_carrier::encode_frame(payload, &mut bytes).map_err(|e| e.to_string())?;
    }
    stream.write_all(&bytes).await.map_err(|e| e.to_string())
}

/// Finish `stream` and wait (bounded by [`FLUSH_TIMEOUT`]) for the
/// peer to acknowledge the end before the caller closes the
/// connection — the upstream flush-before-close(1008) ordering
/// (`iroh.ts:109-113`).
#[allow(dead_code)]
pub async fn finish_send(stream: &mut SendStream) -> Result<(), String> {
    stream.finish().map_err(|e| e.to_string())?;
    let _ = tokio::time::timeout(FLUSH_TIMEOUT, stream.stopped()).await;
    Ok(())
}

/// Read carrier messages from `stream` until EOF, invoking `cb` once
/// per decoded message (`Vec<u8>` payload, in order). Chunks arrive
/// at arbitrary boundaries; [`crate::machine_carrier::FrameDecoder`]
/// reassembles (the 900-message coalesced fixture crosses many reads).
/// `Err` on a read failure or a stream ending mid-frame.
#[allow(dead_code)]
pub async fn read_carrier(stream: &mut RecvStream, mut cb: impl FnMut(Vec<u8>)) -> Result<(), String> {
    let mut decoder = crate::machine_carrier::FrameDecoder::new();
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        match stream.read(&mut buf).await.map_err(|e| e.to_string())? {
            Some(n) => {
                for message in decoder.push(&buf[..n]).map_err(|e| e.to_string())? {
                    cb(message);
                }
            }
            None => break,
        }
    }
    decoder.finish().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Fixed test seeds (not secrets; never printed).
    const SEED_A: [u8; 32] = [7u8; 32];
    const SEED_B: [u8; 32] = [9u8; 32];

    #[test]
    fn seed_to_id_matches_ed25519_home_and_is_stable() {
        let id = endpoint_id_for_seed(&SEED_A);
        // Same seed → same id across calls, distinct seed → distinct id.
        assert_eq!(id, endpoint_id_for_seed(&SEED_A));
        assert_ne!(id, endpoint_id_for_seed(&SEED_B));
        // The id bytes are the standard Ed25519 public key of the seed:
        // exactly the join `home` for this seed.
        let identity = crate::machine_noise::Identity::from_seed_array(SEED_A);
        assert_eq!(id.as_bytes(), &identity.public_key());
        assert_eq!(crate::machine::home_b64url_for_seed(SEED_A), identity.home_b64url());
        // String form: 64 lowercase hex chars of the id bytes, stable,
        // and round-trips through the parser.
        let text = endpoint_id_string_for_seed(&SEED_A);
        assert_eq!(text.len(), 64);
        assert!(text.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(text, endpoint_id_string_for_seed(&SEED_A));
        assert_eq!(parse_endpoint_id(&text), Some(id));
        assert_eq!(parse_endpoint_id(&format!("iroh:{text}")), Some(id));
        assert_eq!(parse_endpoint_id("not-an-endpoint-id"), None);
        // The process home id is stable across calls within the process.
        assert_eq!(endpoint_id_string(), endpoint_id_string());
        assert_eq!(parse_endpoint_id(&endpoint_id_string()), Some(home_endpoint_id()));
    }

    #[test]
    fn reach_entry_is_exact_upstream_shape() {
        assert_eq!(iroh_reach_entry(), json!({"type": "iroh"}));
        let reach = vec![json!({"type": "url", "url": "ws://127.0.0.1:4096"}), iroh_reach_entry()];
        assert!(has_iroh_reach(&reach));
        assert!(!has_iroh_reach(&reach[..1]));
        assert!(!has_iroh_reach(&[]));
        // Passes the carrier leg-12 invite validation.
        assert_eq!(crate::machine_carrier::validate_invite_reach(&reach), Ok(()));
    }

    #[test]
    fn relays_config_from_value_legs() {
        // Unset preserves the pre-r44 default; false/[] disable (the
        // carrier validate legs); non-empty URLs are custom; every
        // other shape is Invalid (validate Err).
        assert_eq!(relays_config_from_value(None), RelaysConfig::Unset);
        assert_eq!(relays_config_from_value(Some(&json!(false))), RelaysConfig::Disabled);
        assert_eq!(relays_config_from_value(Some(&json!([]))), RelaysConfig::Disabled);
        assert_eq!(
            relays_config_from_value(Some(&json!(["https://relay.example.com", "https://r2.example"]))),
            RelaysConfig::Custom(vec!["https://relay.example.com".to_owned(), "https://r2.example".to_owned()])
        );
        for bad in [
            json!(true),
            json!("https://relay.example.com"),
            json!(42),
            json!(null),
            json!([42]),
            json!(["not a url"]),
            json!({"url": "x"}),
        ] {
            assert_eq!(relays_config_from_value(Some(&bad)), RelaysConfig::Invalid, "value {bad:?}");
        }
    }

    #[test]
    fn relays_config_from_entries_uses_highest_priority_document() {
        let doc = |info: Value| json!({"type": "document", "path": "/x/opencode.json", "info": info});
        let entries = vec![
            doc(json!({"experimental": {"machine_relays": ["https://global.example"]}})),
            json!({"type": "directory", "path": "/x"}),
            // Highest-priority document that sets the key wins (false).
            doc(json!({"experimental": {"machine_relays": false}})),
            // A later document without the key does not override it.
            doc(json!({"experimental": {"machines": true}})),
        ];
        assert_eq!(relays_config_from_entries(&entries), RelaysConfig::Disabled);
        // No document sets it → unset; non-document entries ignored.
        assert_eq!(relays_config_from_entries(&entries[3..]), RelaysConfig::Unset);
        assert_eq!(relays_config_from_entries(&[]), RelaysConfig::Unset);
        assert_eq!(
            relays_config_from_entries(&entries[..1]),
            RelaysConfig::Custom(vec!["https://global.example".to_owned()])
        );
    }

    #[test]
    fn reach_entry_for_config_shapes() {
        // Only the non-empty custom case carries `relays`
        // (handlers/machine.ts:686 shape); every other config is the
        // plain entry, byte-identical to the pre-r44 default.
        assert_eq!(iroh_reach_entry_for(&RelaysConfig::Unset), json!({"type": "iroh"}));
        assert_eq!(iroh_reach_entry_for(&RelaysConfig::Disabled), json!({"type": "iroh"}));
        assert_eq!(iroh_reach_entry_for(&RelaysConfig::Custom(vec![])), json!({"type": "iroh"}));
        assert_eq!(iroh_reach_entry_for(&RelaysConfig::Invalid), json!({"type": "iroh"}));
        let custom = RelaysConfig::Custom(vec!["https://relay.example.com".to_owned(), "https://r2.example".to_owned()]);
        let entry = iroh_reach_entry_for(&custom);
        assert_eq!(
            entry,
            json!({"type": "iroh", "relays": ["https://relay.example.com", "https://r2.example"]})
        );
        // Passes the carrier leg-12 invite validation.
        assert_eq!(crate::machine_carrier::validate_invite_reach(std::slice::from_ref(&entry)), Ok(()));
        // The no-init default entry is the plain shape (task pin).
        assert_eq!(iroh_reach_entry(), json!({"type": "iroh"}));
    }

    #[test]
    fn home_builder_construction_legs() {
        // Builder-only check (no bind): construction must not panic
        // or block. Invalid configs and unparsable custom URLs yield
        // no builder (WS-only fallback upstream test-11 shape).
        assert!(home_builder(&RelaysConfig::Unset).is_some());
        assert!(home_builder(&RelaysConfig::Disabled).is_some());
        assert!(home_builder(&RelaysConfig::Custom(vec!["https://relay.example.com".to_owned()])).is_some());
        assert!(home_builder(&RelaysConfig::Custom(vec!["not a url".to_owned()])).is_none());
        assert!(home_builder(&RelaysConfig::Invalid).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn home_builder_binds_loopback_disabled_and_custom_bogus_relay() {
        async fn bind_loopback_with(relays: &RelaysConfig, seed: &[u8; 32]) -> Option<Endpoint> {
            home_builder(relays)?
                .bind_addr("127.0.0.1:0")
                .ok()?
                .secret_key(SecretKey::from_bytes(seed))
                .alpns(vec![ALPN.to_vec()])
                .bind()
                .await
                .ok()
        }

        // bind_loopback (Minimal preset) is unaffected by relay config.
        let ep = bind_loopback(&SEED_A).await.expect("loopback binds");
        assert_eq!(ep.id(), endpoint_id_for_seed(&SEED_A));
        ep.close().await;

        // Disabled (N0DisableRelay preset) on loopback: binds, home
        // id derived from the seed, no relay discovery needed.
        let ep = tokio::time::timeout(Duration::from_secs(15), bind_loopback_with(&RelaysConfig::Disabled, &SEED_A))
            .await
            .expect("disabled home bind within deadline")
            .expect("disabled home binds on loopback");
        assert_eq!(ep.id(), endpoint_id_for_seed(&SEED_A));
        ep.close().await;

        // Custom with a bogus unreachable relay URL: the URL parses,
        // and bind must not block on relay discovery (connectivity
        // is an async actor after bind). Assert graceful completion
        // within the deadline: a constructed endpoint with the seed
        // id, or a graceful bind failure — never a hang/panic.
        let bogus = RelaysConfig::Custom(vec!["https://127.0.0.1:9/".to_owned()]);
        let outcome = tokio::time::timeout(Duration::from_secs(15), bind_loopback_with(&bogus, &SEED_A)).await;
        match outcome.expect("custom bogus bind within deadline") {
            Some(ep) => {
                assert_eq!(ep.id(), endpoint_id_for_seed(&SEED_A));
                ep.close().await;
            }
            None => {}
        }
    }

    #[tokio::test]
    async fn dial_reach_without_iroh_entry_is_none() {
        // No iroh entry: no dial attempted (no endpoint bound).
        let url_only = vec![json!({"type": "url", "url": "ws://127.0.0.1:4096"})];
        assert!(dial_reach(&url_only, endpoint_id_for_seed(&SEED_A)).await.is_none());
        assert!(dial_reach(&[], endpoint_id_for_seed(&SEED_A)).await.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn loopback_pair_carries_900_messages_via_carrier_pump() {
        let run = async {
            let home = bind_loopback(&SEED_A).await.expect("home binds loopback");
            let worker = bind_loopback(&SEED_B).await.expect("worker binds loopback");
            assert_ne!(home.id(), worker.id());
            assert_eq!(home.id(), endpoint_id_for_seed(&SEED_A));

            let sock = home
                .bound_sockets()
                .into_iter()
                .find(|s| s.is_ipv4())
                .expect("ipv4 loopback socket");
            let addr = EndpointAddr::new(home.id()).with_ip_addr(sock);

            // Server: accept, read_carrier-collect, reply with the count.
            let server_ep = home.clone();
            let server = tokio::spawn(async move {
                let incoming = server_ep.accept().await.expect("endpoint open");
                let conn = incoming.await.expect("handshake");
                assert!(conn.max_datagram_size().is_some());
                let (mut send, mut recv) = conn.accept_bi().await.expect("accept_bi");
                let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let sink = std::sync::Arc::clone(&got);
                read_carrier(&mut recv, move |msg| sink.lock().unwrap().push(msg))
                    .await
                    .expect("read_carrier");
                let messages = got.lock().unwrap().clone();
                let reply = format!("ok:{}", messages.len());
                pump_outgoing(&mut send, &[reply.into_bytes()]).await.expect("reply");
                finish_send(&mut send).await.expect("flush");
                conn.close(1008u32.into(), b"");
                messages
            });

            // Client: dial by id + known socket, pump the fixture.
            let expected: Vec<Vec<u8>> = (0..900u32)
                .map(|i| {
                    let mut m = vec![(i % 251) as u8; 70];
                    m[..4].copy_from_slice(&i.to_be_bytes());
                    m
                })
                .collect();
            let (mut send, mut recv) = dial_endpoint(&worker, addr).await.expect("dial");
            pump_outgoing(&mut send, &expected).await.expect("pump 900");
            finish_send(&mut send).await.expect("finish");

            let replies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = std::sync::Arc::clone(&replies);
            read_carrier(&mut recv, move |msg| sink.lock().unwrap().push(msg))
                .await
                .expect("read reply");
            assert_eq!(*replies.lock().unwrap(), vec![b"ok:900".to_vec()]);

            let got = server.await.expect("server task");
            assert_eq!(got, expected, "900x70B frames intact and in order");
            worker.close().await;
            home.close().await;
        };
        tokio::time::timeout(Duration::from_secs(30), run)
            .await
            .expect("loopback fixture within deadline");
    }
}
