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
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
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

/// The upstream invite reach entry appended by `machine_add` when this
/// node's endpoint is bound: exactly `{"type": "iroh"}`
/// (`handlers/machine.ts:686`, no custom relays in this slice).
#[must_use]
pub fn iroh_reach_entry() -> Value {
    json!({"type": "iroh"})
}

/// Whether `reach` contains an iroh entry (`{"type": "iroh", ...}`),
/// the first such entry being the one [`dial_reach`] selects.
#[must_use]
pub fn has_iroh_reach(reach: &[Value]) -> bool {
    reach.iter().any(|item| item.get("type").and_then(Value::as_str) == Some("iroh"))
}

static HOME_ENDPOINT: std::sync::OnceLock<tokio::sync::OnceCell<Option<Endpoint>>> = std::sync::OnceLock::new();

/// The process-lazy home endpoint: bound once, on first use, from the
/// persisted home seed with the production preset (`presets::N0`:
/// pkarr/DNS lookup + default relays — required for connect-by-id).
/// `None` when the bind fails; the failure is cached for the process
/// and callers fall back to WS-only, mirroring upstream's
/// `listen`-failure behavior (`iroh.ts:52-57`, legs 10–11).
pub async fn home_endpoint() -> Option<&'static Endpoint> {
    HOME_ENDPOINT
        .get_or_init(tokio::sync::OnceCell::new)
        .get_or_init(|| async {
            Endpoint::builder(presets::N0)
                .secret_key(SecretKey::from_bytes(&crate::machine::home_seed()))
                .alpns(vec![ALPN.to_vec()])
                .bind()
                .await
                .ok()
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
