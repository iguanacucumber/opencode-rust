//! Minimal WebSocket handlers for the browser tunnel and machine link.
//!
//! First-assertion slice only. The ported ignored tests
//! (`browser_tunnel_ignored`, `machine_link_ignored` in
//! `tests/official_experimental.rs`) assert exactly one thing each: a
//! WebSocket upgrade of `/api/experimental/browser/tunnel` resp.
//! `/api/experimental/machine/link` returns `101`. Neither ported test
//! passes a ticket or asserts a first frame (upstream's first browser
//! expect — plugin `Browser.Definition` capabilities — is unreachable
//! without the browser plugin RPC), so:
//!
//! - [`browser_tunnel_ws`] / [`machine_link_ws`] send nothing on
//!   connect and then run a stub frame loop: text frames go through
//!   the pure responders ([`browser_tunnel_respond`] /
//!   [`machine_link_respond`]), binary frames are echoed verbatim,
//!   ping/pong are ignored (tungstenite answers pings), and
//!   close/EOF/error ends the loop. There is no `StreamWire` framing,
//!   no `Link` handshake/keepalive state, and no plugin RPC behind
//!   these sockets yet — a peer that completes the upgrade will be
//!   talking to an echo stub, not a tunnel.
//! - Browser-tunnel ticket gating is pre-upgrade and route-owned:
//!   `browser_tunnel` in `routes_misc.rs` classifies the
//!   `x-opencode-browser-ticket` header with [`browser_tunnel_gate`]
//!   before any `101`. No ticket can ever validate today (Rust has no
//!   browser plugin host, ticket issuer, or attachment registry), so
//!   every ticket is refused and the echo stub below is unreachable —
//!   the same observable outcome as upstream with no registered
//!   attachment, whose gateway `consumeTicket` misses and whose
//!   handler answers bare `403` (`handlers/experimental/
//!   browser-tunnel.ts:191-193`). The stub is kept for the future
//!   gateway. The older caller-shaped [`ticket_gate`] /
//!   [`browser_tunnel_ws_gated`] / [`machine_link_ws_gated`] helpers
//!   (post-upgrade `4403` close on a present-but-invalid ticket)
//!   remain for the machine-link slice; they are not the browser
//!   tunnel route's gate.

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::Arc;

/// Close code for a present-but-invalid tunnel/link ticket (`4403`,
/// private-use range; the task-specified stub code — upstream's exact
/// browser-tunnel ticket failure code is unverified).
#[allow(dead_code)]
pub const CLOSE_INVALID_TICKET: u16 = 4403;

/// Gate an optional ticket: no ticket is allowed (the `101`-only tests
/// send none), a present ticket must satisfy `verify`. An empty ticket
/// is rejected without calling `verify`. Returns `Err(code)` with
/// [`CLOSE_INVALID_TICKET`] on rejection.
#[allow(dead_code)]
pub fn ticket_gate(ticket: Option<&str>, verify: &dyn Fn(&str) -> bool) -> Result<(), u16> {
    match ticket {
        None => Ok(()),
        Some(ticket) if !ticket.is_empty() && verify(ticket) => Ok(()),
        Some(_) => Err(CLOSE_INVALID_TICKET),
    }
}

/// Whether a `x-opencode-browser-ticket` header value counts as a
/// presented ticket: present and non-empty after trimming (upstream
/// `hasBrowserTunnelUpgrade` / handler ticket checks trim,
/// `protocol/.../browser-tunnel.ts:25`, `handlers/...:166`).
#[must_use]
pub fn browser_ticket_present(ticket: Option<&str>) -> bool {
    ticket.is_some_and(|ticket| !ticket.trim().is_empty())
}

/// Pre-upgrade gate decision for `/api/experimental/browser/tunnel`.
#[allow(dead_code)] // `Upgrade` awaits a future ticket issuer (see docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserTunnelGate {
    /// No usable ticket and no credentials: `401 UnauthorizedError`
    /// (upstream auth-middleware shape, `middleware/authorization.ts:74-79,154`).
    Unauthorized,
    /// Refuse the upgrade: `403 ForbiddenError`. Covers a missing/empty
    /// ticket from an already-credentialed caller (upstream handler,
    /// `browser-tunnel.ts:166-169`) and every presented ticket today
    /// (gateway consume miss, `:191-193`).
    Forbidden,
    /// Ticket validated; upgrade and hand the socket to the stub.
    /// Unreachable until a Rust ticket issuer/gateway exists.
    Upgrade,
}

/// Classify a browser-tunnel upgrade attempt before any `101`.
///
/// `has_credentials` is whether the request carries an `Authorization`
/// header (the caller already passed, or can pass, credential auth):
/// upstream's middleware answers credential-less, ticket-less upgrade
/// attempts `401` itself when a password is set, and its handler
/// answers ticket failures `403` for everyone who reaches it. A
/// presented ticket never upgrades here — no issuer exists to have
/// minted it, mirroring upstream's consume-miss `403` with no
/// registered attachment (not a `503`: the handler and the protocol
/// endpoint, which declares only `ForbiddenError`, have no
/// unavailable path for this route).
#[must_use]
pub fn browser_tunnel_gate(ticket: Option<&str>, has_credentials: bool) -> BrowserTunnelGate {
    if !browser_ticket_present(ticket) {
        return if has_credentials {
            BrowserTunnelGate::Forbidden
        } else {
            BrowserTunnelGate::Unauthorized
        };
    }
    BrowserTunnelGate::Forbidden
}

fn respond(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => {
            return Some(json!({"jsonrpc": "2.0", "id": Value::Null, "error": {"code": -32700, "message": "Parse error"}}).to_string());
        }
    };
    if value.get("type").and_then(Value::as_str) == Some("ping") {
        return Some(json!({"type": "pong"}).to_string());
    }
    if let Some(method) = value.get("method").and_then(Value::as_str) {
        let id = value.get("id").cloned().unwrap_or(Value::Null);
        if method == "ping" {
            return Some(json!({"jsonrpc": "2.0", "id": id, "result": "pong"}).to_string());
        }
        return Some(
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Method not found: {method}")}}).to_string(),
        );
    }
    // Not a JSON-RPC request shape: echo the frame verbatim (stub).
    Some(text.to_owned())
}

/// Pure responder for browser-tunnel text frames: `{"type":"ping"}` →
/// `{"type":"pong"}`; a JSON-RPC `ping` method → a `pong` result
/// echoing `id`; any other `method` → JSON-RPC `-32601`; invalid JSON
/// → `-32700`; other valid JSON is echoed verbatim; empty/whitespace
/// frames get no reply (`None`).
#[must_use]
pub fn browser_tunnel_respond(text: &str) -> Option<String> {
    respond(text)
}

/// Pure responder for machine-link text frames. Same stub rules as
/// [`browser_tunnel_respond`]; kept as a separate entry point so the
/// two protocols can diverge when real `Link` framing lands. The
/// WS link handler itself now ends on text frames (upstream carrier
/// semantics); this remains for the gated-stub tests.
#[allow(dead_code)]
#[must_use]
pub fn machine_link_respond(text: &str) -> Option<String> {
    respond(text)
}

/// Pure responder for binary frames on either socket: echoed verbatim,
/// except empty frames get no reply (`None`).
#[must_use]
pub fn respond_binary(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.is_empty() { None } else { Some(bytes.to_vec()) }
}

#[allow(dead_code)]
async fn close_invalid_ticket(mut ws: WebSocket) {
    let _ = ws
        .send(Message::Close(Some(CloseFrame {
            code: CLOSE_INVALID_TICKET,
            reason: "Invalid ticket".into(),
        })))
        .await;
}

async fn serve(mut ws: WebSocket, respond: fn(&str) -> Option<String>) {
    loop {
        let Some(message) = ws.next().await else {
            break;
        };
        let Ok(message) = message else {
            break;
        };
        match message {
            Message::Text(text) => {
                let text = text.to_string();
                if let Some(reply) = respond(&text) {
                    if ws.send(Message::Text(reply.into())).await.is_err() {
                        break;
                    }
                }
            }
            Message::Binary(bytes) => {
                if let Some(reply) = respond_binary(&bytes) {
                    if ws.send(Message::Binary(reply.into())).await.is_err() {
                        break;
                    }
                }
            }
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => break,
        }
    }
    let _ = ws.send(Message::Close(None)).await;
}

/// Browser tunnel socket: sends nothing on connect, then echoes via
/// [`browser_tunnel_respond`] / [`respond_binary`] until either side
/// ends. Upgrade success is the handler's job (`WebSocketUpgrade` in
/// the route layer returns `101` before this runs).
pub async fn browser_tunnel_ws(ws: WebSocket) {
    serve(ws, browser_tunnel_respond).await;
}

/// Close code for every home-ended machine link: policy violation
/// (1008), no reason. Upstream `handlers/machine.ts` `CLOSE`
/// (`socket.close(CLOSE)` for refused handshakes, bad frames and
/// shutdown alike, so they are indistinguishable) and `iroh.ts`
/// `CLOSE = 1008n` for the Iroh carrier.
pub const LINK_CLOSE_CODE: u16 = 1008;

/// Wire protocol range this home speaks (`wire.ts` `PROTOCOL_MIN` /
/// `PROTOCOL_MAX`): 3 is Frames-v3, 4 is mux-v1 (not served by this
/// slice — see [`MachineLinkResponder`]).
pub const LINK_PROTOCOL_MIN: i64 = 3;
/// See [`LINK_PROTOCOL_MIN`].
pub const LINK_PROTOCOL_MAX: i64 = 4;
/// Worker version recommended in a `hello-refused` hint to a worker
/// older than [`LINK_PROTOCOL_MIN`] (`wire.ts` `WORKER_VERSION`).
pub const LINK_WORKER_VERSION: &str = "0.2.0";
/// Per-read handshake deadline while hello is still pending
/// (upstream `Link.serve` bounds handshake + hello at 10 seconds:
/// `link.ts` `DEADLINE`). Applied per carrier read in this slice.
pub const LINK_HANDSHAKE_TIMEOUT_SECS: u64 = 10;

/// One pending invite secret snapshot handed to the link layer: the
/// machine name it was minted for, the raw 32-byte secret, and its
/// expiry in Unix ms (valid while `now_ms < expires_ms`, upstream
/// `machines.ts` `findInvitation`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkInviteSecret {
    pub machine: String,
    pub secret: [u8; 32],
    pub expires_ms: i64,
}

/// Responder configuration for [`MachineLinkResponder`]: the home
/// Ed25519 seed (persistent identity upstream `identity.ts`; here
/// [`process_machine_link_seed`] = `machine::home_seed`, the same
/// source `machine_add` mints join `home` values from, unless the
/// caller injects one), pending invite secrets, and already-paired
/// worker keys (`(key, machine)`, upstream `Machines.identify`).
#[derive(Debug, Clone)]
pub struct MachineLinkConfig {
    pub home_seed: [u8; 32],
    pub invites: Vec<LinkInviteSecret>,
    pub paired: Vec<([u8; 32], String)>,
}

impl MachineLinkConfig {
    /// The home Ed25519 public key for this config's seed (the
    /// identity a dialling worker checks message 2 against).
    #[allow(dead_code)] // exercised by tests / future driver wiring
    #[must_use]
    pub fn home_public_key(&self) -> [u8; 32] {
        crate::machine_noise::Identity::from_seed_array(self.home_seed).public_key()
    }

    /// The admitted machine for a proven worker key: a paired key is
    /// a reconnect whatever secret is carried (upstream
    /// `authenticateMachine`: `identify` first); an unknown key needs
    /// a valid, unexpired invite secret (`machines.join`).
    fn authenticate(&self, now_ms: i64, key: &[u8; 32], has_secret: bool, secret: &[u8; 32]) -> Option<String> {
        if let Some((_, machine)) = self.paired.iter().find(|(paired, _)| paired == key) {
            return Some(machine.clone());
        }
        if has_secret {
            return self
                .invites
                .iter()
                .find(|invite| invite.expires_ms > now_ms && invite.secret == *secret)
                .map(|invite| invite.machine.clone());
        }
        None
    }
}

/// Home seed for the link route wiring: the one shared provider in
/// `machine::home_seed` (env override → DB-persisted
/// `schema_meta[machine.home-key]` → process-stable `/dev/urandom`
/// fallback), the same source `machine_add` derives the join `home`
/// from, so a worker's join `home` check against message 2 passes
/// after an add + restart. Name kept for the existing callers.
#[must_use]
pub fn process_machine_link_seed() -> [u8; 32] {
    crate::machine::home_seed()
}

/// Decode a raw 32-byte link secret from unpadded base64url (the
/// `invite_secret` form minted by `machine_add`). `None` on any
/// non-32-byte, non-alphabet or non-canonical input.
#[must_use]
pub fn decode_link_secret_b64url(value: &str) -> Option<[u8; 32]> {
    let trimmed = value.trim_end_matches('=');
    if trimmed.is_empty() || trimmed.len() % 4 == 1 {
        return None;
    }
    let mut vals: Vec<u32> = Vec::with_capacity(trimmed.len());
    for &b in trimmed.as_bytes() {
        vals.push(match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a' + 26),
            b'0'..=b'9' => u32::from(b - b'0' + 52),
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        });
    }
    match trimmed.len() % 4 {
        2 if vals.last().is_some_and(|v| v & 0x0f != 0) => return None,
        3 if vals.last().is_some_and(|v| v & 0x03 != 0) => return None,
        _ => {}
    }
    let mut out: Vec<u8> = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for &v in chunk {
            n = (n << 6) | v;
        }
        n <<= 6 * (4 - chunk.len());
        let bytes = n.to_be_bytes();
        out.push(bytes[1]);
        if chunk.len() > 2 {
            out.push(bytes[2]);
        }
        if chunk.len() > 3 {
            out.push(bytes[3]);
        }
    }
    if crate::machine_noise::base64url_encode(&out) != trimmed {
        return None;
    }
    <[u8; 32]>::try_from(out).ok()
}

/// A refused link: the peer is told nothing (upstream `Link.Refused`)
/// and the carrier is closed with [`LINK_CLOSE_CODE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MachineLinkRefused;

/// What one carrier message produced: carrier messages to send, and
/// whether to close (1008) right after sending them (the
/// `hello-refused` hint path; a plain refusal sends nothing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineLinkReply {
    pub send: Vec<Vec<u8>>,
    pub close_after: bool,
}

/// A worker hello that passed [`parse_link_hello`] (the fields this
/// slice reads; upstream `Hello` also carries `shell`, `links`,
/// `capabilities` and per-process state this layer does not use).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkHello {
    pub protocol: i64,
    pub os: String,
    pub arch: String,
    pub home: String,
    pub instance: String,
    pub version: Option<String>,
}

/// Outcome of parsing a worker's first Frames message
/// (`link.ts` `parseHello`).
#[derive(Debug, Clone, PartialEq)]
pub enum LinkHelloParse {
    Accepted(LinkHello),
    /// Decodable `{type:"hello", protocol}` outside [3, 4].
    ProtocolMismatch {
        worker: f64,
    },
    /// Anything else unreadable (bad UTF-8/JSON, wrong shape,
    /// missing/invalid required `Hello` fields).
    ProtocolError,
}

fn link_home_shape_ok(home: &str) -> bool {
    // Upstream pattern: ^(/|[A-Za-z]:[\\/]|\\[^\\/]+[\\/]+[^\\/]+)
    if home.starts_with('/') {
        return true;
    }
    let b = home.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\') {
        return true;
    }
    if let Some(rest) = home.strip_prefix("\\\\") {
        // \\server\share… or \\server/share…
        if let Some((server, after)) = rest.split_once(['\\', '/']) {
            return !server.is_empty() && after.split(['\\', '/']).next().is_some_and(|s| !s.is_empty());
        }
    }
    false
}

/// Parse a worker hello exactly in `parseHello` order: UTF-8 + JSON,
/// then `{type:"hello", protocol:<number>}`, then the protocol range
/// check (mismatch is reported before full decode), then the
/// required `Hello` fields.
#[allow(clippy::cast_precision_loss)] // 3 and 4 are exact in f64
#[allow(clippy::cast_possible_truncation)] // guarded by the fract check
#[must_use]
pub fn parse_link_hello(bytes: &[u8]) -> LinkHelloParse {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return LinkHelloParse::ProtocolError;
    };
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return LinkHelloParse::ProtocolError;
    };
    let is_hello = value.get("type").and_then(Value::as_str) == Some("hello");
    let Some(protocol) = value.get("protocol").and_then(Value::as_f64).filter(|_| is_hello) else {
        return LinkHelloParse::ProtocolError;
    };
    if protocol < LINK_PROTOCOL_MIN as f64 || protocol > LINK_PROTOCOL_MAX as f64 {
        return LinkHelloParse::ProtocolMismatch { worker: protocol };
    }
    let protocol_i = protocol as i64;
    if protocol.fract() != 0.0 || !(LINK_PROTOCOL_MIN..=LINK_PROTOCOL_MAX).contains(&protocol_i) {
        return LinkHelloParse::ProtocolError;
    }
    let field = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let (Some(os), Some(arch), Some(home), Some(instance)) = (field("os"), field("arch"), field("home"), field("instance")) else {
        return LinkHelloParse::ProtocolError;
    };
    if !link_home_shape_ok(&home) || !value.get("processes").is_some_and(Value::is_array) {
        return LinkHelloParse::ProtocolError;
    }
    if matches!(value.get("version"), Some(v) if !v.is_null() && !v.is_string()) {
        return LinkHelloParse::ProtocolError;
    }
    LinkHelloParse::Accepted(LinkHello {
        protocol: protocol_i,
        os,
        arch,
        home,
        instance,
        version: field("version"),
    })
}

/// The welcome name for an admitted machine (`link.ts`
/// `toWelcomeName`): the name itself when it is a valid machine
/// name, else a slugified candidate, else `"workspace"`.
#[must_use]
pub fn link_welcome_name(machine: &str) -> String {
    fn valid(name: &str) -> bool {
        if name == "local" || !(2..=63).contains(&name.len()) {
            return false;
        }
        let mut chars = name.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_lowercase()) && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    }
    if valid(machine) {
        return machine.to_owned();
    }
    let slug: String = machine
        .chars()
        .flat_map(char::to_lowercase)
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let candidate: String = if slug.starts_with(|c: char| c.is_ascii_lowercase()) {
        slug
    } else {
        format!("w-{slug}")
    };
    let candidate: String = candidate.chars().take(63).collect();
    if valid(&candidate) { candidate } else { "workspace".to_owned() }
}

const LINK_PHASE_AWAIT_HELLO: u8 = 2;
const LINK_PHASE_OPEN: u8 = 3;
const LINK_PHASE_CLOSED: u8 = 4;
/// `frames.ts` piece cap: `65_535 − 16 (tag) − 1 (frame tag byte)`.
const LINK_FRAME_PIECE: usize = crate::machine_carrier::MAX_FRAMES_PIECE_LEN;
/// `frames.ts` `MAX_MESSAGE` (160 MiB).
const LINK_MAX_MESSAGE: usize = 160 * 1024 * 1024;

/// Server-side machine `Link` session over one carrier message
/// stream (upstream `Link.accept` + `Link.serve`, minus mux-4,
/// resume and rekeying).
///
/// Mirrored wire steps (`link.ts` `handshake`):
/// 1. read message 1 (32 bytes, initiator ephemeral only,
///    [`crate::machine_noise::LINK_FIRST_LEN`]);
/// 2. write message 2 (192 bytes): payload
///    `home_pub(32) ‖ sign(home, HOME‖home_static‖h1)(64)` with
///    `HOME = b"opencode-link-v1/home:"`;
/// 3. read message 3 (193 bytes): payload
///    `worker_pub(32) ‖ sig(64) ‖ flag(1) ‖ secret(32)`; verify
///    `sig` over `MACHINE‖worker_static‖h2` with
///    `MACHINE = b"opencode-link-v1/machine:"`, reject `flag > 1`
///    or `flag == 0` with a non-zero secret, then admit (paired
///    key reconnect, else invite-secret join);
/// 4. send the welcome as the first raw transport message (no
///    Frames tag byte): the admitted machine's welcome name;
/// 5. read the first Frames message (tag byte + JSON piece(s)) and
///    require a hello (see [`parse_link_hello`]); a protocol
///    mismatch gets a best-effort `hello-refused` Frames message
///    then close, other hello failures close silently;
/// 6. Frames echo loop (this slice's stand-in for the machine
///    driver): every further reassembled application payload that
///    is not a second hello is echoed back as one Frames message.
///
/// Rekeying at 2^20 messages, cipher snapshot/resume, mux
/// (protocol 4) and the `Machines.connect` driver are not done
/// here: protocol-4 hellos are accepted by the parser but this
/// session then refuses, exactly as a bad frame would close.
pub struct MachineLinkResponder {
    config: MachineLinkConfig,
    now_ms: i64,
    handshake: Option<crate::machine_noise::Handshake>,
    local_static_public: [u8; 32],
    h2: [u8; 32],
    phase: u8,
    transport: Option<crate::machine_noise::Transport>,
    machine: Option<String>,
    worker_key: Option<[u8; 32]>,
    hello: Option<LinkHello>,
    reassembly: Vec<u8>,
}

#[allow(dead_code)] // accessors are for tests / the future driver wiring
impl MachineLinkResponder {
    /// Start a responder with a fresh per-connection X25519 static
    /// keypair and the `opencode-link-v1` Noise prologue.
    pub fn new(config: MachineLinkConfig, now_ms: i64) -> Result<Self, MachineLinkRefused> {
        let pair = crate::machine_noise::generate_key_pair().map_err(|_| MachineLinkRefused)?;
        let handshake = crate::machine_noise::Handshake::new_responder(&pair.private_key).map_err(|_| MachineLinkRefused)?;
        Ok(Self {
            config,
            now_ms,
            handshake: Some(handshake),
            local_static_public: pair.public_key,
            h2: [0u8; 32],
            phase: 0,
            transport: None,
            machine: None,
            worker_key: None,
            hello: None,
            reassembly: Vec::new(),
        })
    }

    /// The admitted machine name, once message 3 authenticated
    /// (the welcome has been produced).
    #[must_use]
    pub fn machine(&self) -> Option<&str> {
        self.machine.as_deref()
    }

    /// The proven worker Ed25519 public key (upstream carries it
    /// base64url on the connection for the paired-key recheck).
    #[must_use]
    pub fn worker_key(&self) -> Option<[u8; 32]> {
        self.worker_key
    }

    /// The accepted hello, once read.
    #[must_use]
    pub fn hello(&self) -> Option<&LinkHello> {
        self.hello.as_ref()
    }

    /// Whether a protocol-3 hello was accepted and the Frames echo
    /// loop is running.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.phase == LINK_PHASE_OPEN
    }

    /// Whether this session can no longer produce output.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.phase == LINK_PHASE_CLOSED
    }

    fn refuse<T>(&mut self) -> Result<T, MachineLinkRefused> {
        self.phase = LINK_PHASE_CLOSED;
        Err(MachineLinkRefused)
    }

    fn encrypt_frames(&mut self, message: &[u8]) -> Result<Vec<Vec<u8>>, MachineLinkRefused> {
        if message.len() > LINK_MAX_MESSAGE {
            return self.refuse();
        }
        let transport = self.transport.as_mut().expect("frames need transport");
        let mut out = Vec::new();
        let mut offset = 0usize;
        loop {
            let end = (offset + LINK_FRAME_PIECE).min(message.len());
            let mut frame = Vec::with_capacity(1 + (end - offset));
            frame.push(u8::from(end < message.len()));
            frame.extend_from_slice(&message[offset..end]);
            out.push(transport.encrypt(&frame).map_err(|_| MachineLinkRefused)?);
            if end >= message.len() {
                return Ok(out);
            }
            offset = end;
        }
    }

    /// Feed one carrier message (one Noise handshake/transport
    /// message, exactly as the carrier delivered it).
    pub fn handle_carrier_message(&mut self, message: &[u8]) -> Result<MachineLinkReply, MachineLinkRefused> {
        match self.phase {
            0 => self.handle_first(message),
            1 => self.handle_third(message),
            LINK_PHASE_AWAIT_HELLO | LINK_PHASE_OPEN => self.handle_frame(message),
            _ => Err(MachineLinkRefused),
        }
    }

    fn handle_first(&mut self, message: &[u8]) -> Result<MachineLinkReply, MachineLinkRefused> {
        if message.len() != crate::machine_noise::LINK_FIRST_LEN {
            return self.refuse();
        }
        let Some(mut handshake) = self.handshake.take() else {
            return self.refuse();
        };
        if handshake.read_message(message).is_err() {
            self.handshake = Some(handshake);
            return self.refuse();
        }
        let h1 = handshake.handshake_hash();
        let identity = crate::machine_noise::Identity::from_seed_array(self.config.home_seed);
        let mut signed = Vec::with_capacity(64);
        signed.extend_from_slice(crate::machine_noise::HOME_PREFIX);
        signed.extend_from_slice(&self.local_static_public);
        signed.extend_from_slice(&h1);
        let mut payload = identity.public_key().to_vec();
        payload.extend_from_slice(&identity.sign(&signed));
        let second = match handshake.write_message(&payload) {
            Ok(second) => second,
            Err(_) => {
                self.handshake = Some(handshake);
                return self.refuse();
            }
        };
        if second.len() != crate::machine_noise::LINK_SECOND_LEN {
            self.handshake = Some(handshake);
            return self.refuse();
        }
        self.h2 = handshake.handshake_hash();
        self.handshake = Some(handshake);
        self.phase = 1;
        Ok(MachineLinkReply {
            send: vec![second],
            close_after: false,
        })
    }

    fn handle_third(&mut self, message: &[u8]) -> Result<MachineLinkReply, MachineLinkRefused> {
        if message.len() != crate::machine_noise::LINK_THIRD_LEN {
            return self.refuse();
        }
        let Some(mut handshake) = self.handshake.take() else {
            return self.refuse();
        };
        let payload = match handshake.read_message(message) {
            Ok(payload) => payload,
            Err(_) => {
                self.handshake = Some(handshake);
                return self.refuse();
            }
        };
        let proven = (|| {
            if payload.len() != 32 + 64 + 1 + 32 {
                return None;
            }
            let key: [u8; 32] = payload[..32].try_into().ok()?;
            let signature = &payload[32..96];
            let flag = payload[96];
            let secret: [u8; 32] = payload[97..129].try_into().ok()?;
            let remote_static = handshake.remote_static()?;
            let mut signed = Vec::with_capacity(88);
            signed.extend_from_slice(crate::machine_noise::MACHINE_PREFIX);
            signed.extend_from_slice(&remote_static);
            signed.extend_from_slice(&self.h2);
            if !crate::machine_noise::Identity::verify(&key, &signed, signature) {
                return None;
            }
            if flag > 1 || (flag == 0 && secret != [0u8; 32]) {
                return None;
            }
            let machine = self.config.authenticate(self.now_ms, &key, flag == 1, &secret)?;
            Some((key, machine))
        })();
        let Some((key, machine)) = proven else {
            self.handshake = Some(handshake);
            return self.refuse();
        };
        let mut transport = match handshake.into_transport() {
            Ok(transport) => transport,
            Err(_) => return self.refuse(),
        };
        let welcome = link_welcome_name(&machine);
        let sealed = match transport.encrypt(welcome.as_bytes()) {
            Ok(sealed) => sealed,
            Err(_) => return self.refuse(),
        };
        self.transport = Some(transport);
        self.machine = Some(machine);
        self.worker_key = Some(key);
        self.phase = LINK_PHASE_AWAIT_HELLO;
        Ok(MachineLinkReply {
            send: vec![sealed],
            close_after: false,
        })
    }

    fn handle_frame(&mut self, message: &[u8]) -> Result<MachineLinkReply, MachineLinkRefused> {
        let plaintext = {
            let transport = self.transport.as_mut().expect("frames need transport");
            match transport.decrypt(message) {
                Ok(plaintext) => plaintext,
                Err(_) => return self.refuse(),
            }
        };
        let Some(tag) = plaintext.first().copied() else {
            return self.refuse();
        };
        if tag == 1 && plaintext.len() != LINK_FRAME_PIECE + 1 {
            return self.refuse();
        }
        if tag > 1 {
            return self.refuse();
        }
        self.reassembly.extend_from_slice(&plaintext[1..]);
        if self.reassembly.len() > LINK_MAX_MESSAGE {
            return self.refuse();
        }
        if tag == 1 {
            return Ok(MachineLinkReply {
                send: Vec::new(),
                close_after: false,
            });
        }
        let app = std::mem::take(&mut self.reassembly);
        if self.phase == LINK_PHASE_AWAIT_HELLO {
            return self.handle_hello(&app);
        }
        // Open: a second hello is refused by the worker codec
        // upstream; anything else is echoed by this slice's driver
        // stand-in.
        let is_hello = serde_json::from_slice::<Value>(&app)
            .ok()
            .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_owned))
            == Some("hello".to_owned());
        if is_hello {
            return self.refuse();
        }
        let send = self.encrypt_frames(&app)?;
        Ok(MachineLinkReply { send, close_after: false })
    }

    #[allow(clippy::cast_precision_loss)] // 3 is exact in f64
    fn handle_hello(&mut self, app: &[u8]) -> Result<MachineLinkReply, MachineLinkRefused> {
        match parse_link_hello(app) {
            LinkHelloParse::Accepted(hello) => {
                if hello.protocol == 4 {
                    // Mux-v1 links are not served by this slice.
                    return self.refuse();
                }
                self.hello = Some(hello);
                self.phase = LINK_PHASE_OPEN;
                Ok(MachineLinkReply {
                    send: Vec::new(),
                    close_after: false,
                })
            }
            LinkHelloParse::ProtocolMismatch { worker } => {
                let mut hint = json!({
                    "type": "hello-refused",
                    "reason": "protocol-mismatch",
                    "minProtocol": LINK_PROTOCOL_MIN,
                    "maxProtocol": LINK_PROTOCOL_MAX,
                });
                if worker < LINK_PROTOCOL_MIN as f64
                    && let Some(map) = hint.as_object_mut()
                {
                    map.insert("recommendedVersion".to_owned(), json!(LINK_WORKER_VERSION));
                }
                let send = self.encrypt_frames(hint.to_string().as_bytes())?;
                self.phase = LINK_PHASE_CLOSED;
                Ok(MachineLinkReply { send, close_after: true })
            }
            LinkHelloParse::ProtocolError => self.refuse(),
        }
    }
}

async fn close_machine_link(ws: &mut WebSocket) {
    let _ = ws
        .send(Message::Close(Some(CloseFrame {
            code: LINK_CLOSE_CODE,
            reason: String::new().into(),
        })))
        .await;
}

/// Machine link socket over the Noise XX `Link` handshake
/// ([`MachineLinkResponder`]): binary WebSocket messages are carrier
/// messages. Two wire shapes are accepted, locked in by the first
/// message: upstream's raw shape (one WebSocket binary message per
/// Noise message, `handlers/machine.ts` `carrier`) when the first
/// message is exactly the 32-byte handshake message 1, and the
/// Iroh-style framed shape (2-byte big-endian length + payload,
/// [`crate::machine_carrier::FrameDecoder`]) for any other first
/// message — the shape the Iroh carrier uses verbatim. Text
/// messages, bad handshakes, bad frames and hello failures all end
/// the link with a bare 1008 close and no reason; a protocol-mismatch
/// hello first receives the encrypted `hello-refused` hint.
pub async fn machine_link_ws_with_config(ws: WebSocket, config: MachineLinkConfig) {
    let mut ws = ws;
    let mut session = match MachineLinkResponder::new(config, crate::types::now_ms()) {
        Ok(session) => session,
        Err(_) => {
            close_machine_link(&mut ws).await;
            return;
        }
    };
    #[derive(PartialEq)]
    enum Mode {
        Unknown,
        Raw,
        Framed,
    }
    let mut mode = Mode::Unknown;
    let mut decoder = crate::machine_carrier::FrameDecoder::new();
    let mut queue: std::collections::VecDeque<Vec<u8>> = std::collections::VecDeque::new();
    loop {
        if queue.is_empty() {
            let next = if session.is_open() {
                ws.next().await
            } else {
                match tokio::time::timeout(std::time::Duration::from_secs(LINK_HANDSHAKE_TIMEOUT_SECS), ws.next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        close_machine_link(&mut ws).await;
                        return;
                    }
                }
            };
            let Some(Ok(message)) = next else {
                return;
            };
            match message {
                Message::Binary(bytes) => {
                    if mode == Mode::Raw {
                        queue.push_back(bytes.to_vec());
                    } else if mode == Mode::Framed {
                        match decoder.push(&bytes) {
                            Ok(messages) => queue.extend(messages),
                            Err(_) => {
                                close_machine_link(&mut ws).await;
                                return;
                            }
                        }
                    } else if bytes.len() == crate::machine_noise::LINK_FIRST_LEN {
                        mode = Mode::Raw;
                        queue.push_back(bytes.to_vec());
                    } else {
                        mode = Mode::Framed;
                        match decoder.push(&bytes) {
                            Ok(messages) => queue.extend(messages),
                            Err(_) => {
                                close_machine_link(&mut ws).await;
                                return;
                            }
                        }
                    }
                }
                // A text message ends the carrier before anything
                // is decrypted (upstream WS `carrier`).
                Message::Text(_) => {
                    close_machine_link(&mut ws).await;
                    return;
                }
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Close(_) => return,
            }
            continue;
        }
        let Some(carrier_message) = queue.pop_front() else {
            continue;
        };
        match session.handle_carrier_message(&carrier_message) {
            Ok(reply) => {
                for out in reply.send {
                    let wire = if mode == Mode::Framed {
                        match crate::machine_carrier::encode(&out) {
                            Ok(wire) => wire,
                            Err(_) => {
                                close_machine_link(&mut ws).await;
                                return;
                            }
                        }
                    } else {
                        out
                    };
                    if ws.send(Message::Binary(wire.into())).await.is_err() {
                        return;
                    }
                }
                if reply.close_after {
                    close_machine_link(&mut ws).await;
                    return;
                }
            }
            Err(_) => {
                close_machine_link(&mut ws).await;
                return;
            }
        }
    }
}

/// Machine link socket with an empty invite/paired snapshot (see
/// [`machine_link_ws_with_config`]); the route handler passes the
/// live store snapshot instead.
pub async fn machine_link_ws(ws: WebSocket) {
    machine_link_ws_with_config(
        ws,
        MachineLinkConfig {
            home_seed: process_machine_link_seed(),
            invites: Vec::new(),
            paired: Vec::new(),
        },
    )
    .await;
}

/// [`browser_tunnel_ws`] behind [`ticket_gate`]: a present-but-invalid
/// `ticket` closes with [`CLOSE_INVALID_TICKET`] before any frame is
/// handled; no ticket (or a valid one) proceeds to the stub loop.
#[allow(dead_code)]
pub async fn browser_tunnel_ws_gated(ws: WebSocket, ticket: Option<String>, verify: Arc<dyn Fn(&str) -> bool + Send + Sync>) {
    if ticket_gate(ticket.as_deref(), verify.as_ref()).is_err() {
        close_invalid_ticket(ws).await;
        return;
    }
    browser_tunnel_ws(ws).await;
}

/// [`machine_link_ws`] behind [`ticket_gate`]; see
/// [`browser_tunnel_ws_gated`].
#[allow(dead_code)]
pub async fn machine_link_ws_gated(ws: WebSocket, ticket: Option<String>, verify: Arc<dyn Fn(&str) -> bool + Send + Sync>) {
    if ticket_gate(ticket.as_deref(), verify.as_ref()).is_err() {
        close_invalid_ticket(ws).await;
        return;
    }
    machine_link_ws(ws).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn ping_frames_get_pong() {
        assert_eq!(browser_tunnel_respond(r#"{"type":"ping"}"#).as_deref(), Some(r#"{"type":"pong"}"#));
        assert_eq!(machine_link_respond(r#"{"type":"ping"}"#).as_deref(), Some(r#"{"type":"pong"}"#));

        let reply: Value = serde_json::from_str(&browser_tunnel_respond(r#"{"method":"ping","id":7}"#).unwrap()).unwrap();
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["result"], "pong");

        let reply: Value = serde_json::from_str(&machine_link_respond(r#"{"method":"ping"}"#).unwrap()).unwrap();
        assert_eq!(reply["id"], Value::Null, "missing id echoes as null");
        assert_eq!(reply["result"], "pong");
    }

    #[test]
    fn unknown_method_and_parse_error_are_json_rpc_errors() {
        let reply: Value = serde_json::from_str(&browser_tunnel_respond(r#"{"method":"Browser.Definition","id":"abc"}"#).unwrap()).unwrap();
        assert_eq!(reply["id"], "abc");
        assert_eq!(reply["error"]["code"], -32601);
        assert_eq!(reply["error"]["message"], "Method not found: Browser.Definition");

        let reply: Value = serde_json::from_str(&machine_link_respond("not json {").unwrap()).unwrap();
        assert_eq!(reply["id"], Value::Null);
        assert_eq!(reply["error"]["code"], -32700);
    }

    #[test]
    fn non_rpc_and_empty_frames() {
        assert_eq!(browser_tunnel_respond(r#"{"hello":1}"#).as_deref(), Some(r#"{"hello":1}"#));
        assert_eq!(machine_link_respond(""), None);
        assert_eq!(browser_tunnel_respond("  \n\t "), None);
    }

    #[test]
    fn binary_frames_echo_unless_empty() {
        assert_eq!(respond_binary(b""), None);
        assert_eq!(respond_binary(&[0, 1, 2, 255]), Some(vec![0, 1, 2, 255]));
    }

    #[test]
    fn ticket_gate_rules() {
        // No ticket: allowed without consulting the verifier.
        assert_eq!(ticket_gate(None, &|_| false), Ok(()));

        let accept = |ticket: &str| ticket == "ticket_good";
        assert_eq!(ticket_gate(Some("ticket_good"), &accept), Ok(()));
        assert_eq!(ticket_gate(Some("ticket_bad"), &accept), Err(CLOSE_INVALID_TICKET));
        assert_eq!(CLOSE_INVALID_TICKET, 4403);

        // Empty ticket: rejected, verifier never consulted.
        let calls = Cell::new(0_u32);
        let counting = |_: &str| {
            calls.set(calls.get() + 1);
            true
        };
        assert_eq!(ticket_gate(Some(""), &counting), Err(CLOSE_INVALID_TICKET));
        assert_eq!(calls.get(), 0, "empty ticket must not reach the verifier");
    }

    #[test]
    fn browser_ticket_present_trims() {
        assert!(!browser_ticket_present(None));
        assert!(!browser_ticket_present(Some("")));
        assert!(!browser_ticket_present(Some("  \t ")));
        assert!(browser_ticket_present(Some("ticket_good")));
        assert!(browser_ticket_present(Some(" ticket_good ")));
    }

    #[test]
    fn browser_tunnel_gate_refusal_matrix() {
        use BrowserTunnelGate::{Forbidden, Unauthorized};
        // No ticket, no credentials: 401 (auth-middleware shape).
        assert_eq!(browser_tunnel_gate(None, false), Unauthorized);
        assert_eq!(browser_tunnel_gate(Some(""), false), Unauthorized);
        assert_eq!(browser_tunnel_gate(Some("   "), false), Unauthorized);
        // No ticket, credentialed caller: upstream handler 403.
        assert_eq!(browser_tunnel_gate(None, true), Forbidden);
        assert_eq!(browser_tunnel_gate(Some(""), true), Forbidden);
        // Any presented ticket: no issuer exists, upstream consume-miss 403.
        assert_eq!(browser_tunnel_gate(Some("fake-ticket"), false), Forbidden);
        assert_eq!(browser_tunnel_gate(Some("fake-ticket"), true), Forbidden);
    }

    // ---- machine link (Noise XX responder) duplex tests ----

    use crate::machine_noise::{Handshake, Identity, Transport, X25519KeyPair};

    const LINK_TEST_NOW: i64 = 1_700_000_000_000;

    fn link_test_config() -> MachineLinkConfig {
        MachineLinkConfig {
            home_seed: [9u8; 32],
            invites: vec![LinkInviteSecret {
                machine: "ws1".to_owned(),
                secret: [42u8; 32],
                expires_ms: LINK_TEST_NOW + 300_000,
            }],
            paired: Vec::new(),
        }
    }

    fn link_hello_json(protocol: i64) -> Vec<u8> {
        format!(
            r#"{{"type":"hello","protocol":{protocol},"os":"linux","arch":"x86_64","home":"/home/tester","instance":"inst-1","processes":[]}}"#
        )
        .into_bytes()
    }

    fn frames_encrypt(transport: &mut Transport, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0u8];
        frame.extend_from_slice(payload);
        transport.encrypt(&frame).unwrap()
    }

    fn frames_decrypt(transport: &mut Transport, carrier: &[u8]) -> Vec<u8> {
        let frame = transport.decrypt(carrier).unwrap();
        assert_eq!(frame[0], 0, "expected a final frames piece");
        frame[1..].to_vec()
    }

    /// Drive message 1 + dial-side verification of message 2
    /// (mirrors `Link.dial`: claimed home must match and verify
    /// `HOME||remote_static||h1`). Ready to write message 3.
    fn link_start(responder: &mut MachineLinkResponder, worker_static: &X25519KeyPair, home_pub: [u8; 32]) -> Handshake {
        let mut initiator = Handshake::new_initiator(&worker_static.private_key).unwrap();
        let first = initiator.write_message(b"").unwrap();
        assert_eq!(first.len(), crate::machine_noise::LINK_FIRST_LEN);
        let h1 = initiator.handshake_hash();
        let mut decoder = crate::machine_carrier::FrameDecoder::new();
        let framed = crate::machine_carrier::encode(&first).unwrap();
        let unframed = decoder.push(&framed).unwrap();
        assert_eq!(unframed, vec![first.clone()]);
        let reply = responder.handle_carrier_message(&unframed[0]).unwrap();
        assert!(!reply.close_after);
        assert_eq!(reply.send.len(), 1);
        assert_eq!(reply.send[0].len(), crate::machine_noise::LINK_SECOND_LEN);
        let payload = initiator.read_message(&reply.send[0]).unwrap();
        assert_eq!(payload.len(), 96);
        assert_eq!(payload[..32], home_pub);
        let mut signed = Vec::new();
        signed.extend_from_slice(crate::machine_noise::HOME_PREFIX);
        signed.extend_from_slice(&initiator.remote_static().unwrap());
        signed.extend_from_slice(&h1);
        assert!(Identity::verify(&home_pub, &signed, &payload[32..]), "home proof must verify");
        initiator
    }

    /// Write message 3 (`worker||sign(MACHINE||static||h2)||flag||secret`).
    #[allow(clippy::too_many_arguments)]
    fn link_finish(
        responder: &mut MachineLinkResponder,
        initiator: &mut Handshake,
        identity: &Identity,
        worker_static: &X25519KeyPair,
        flag: u8,
        secret: [u8; 32],
        tamper_signature: bool,
    ) -> Result<MachineLinkReply, MachineLinkRefused> {
        let mut signed = Vec::new();
        signed.extend_from_slice(crate::machine_noise::MACHINE_PREFIX);
        signed.extend_from_slice(&worker_static.public_key);
        signed.extend_from_slice(&initiator.handshake_hash());
        let mut signature = identity.sign(&signed);
        if tamper_signature {
            signature[0] ^= 1;
        }
        let mut payload = identity.public_key().to_vec();
        payload.extend_from_slice(&signature);
        payload.push(flag);
        payload.extend_from_slice(&secret);
        let third = initiator.write_message(&payload).unwrap();
        assert_eq!(third.len(), crate::machine_noise::LINK_THIRD_LEN);
        responder.handle_carrier_message(&third)
    }

    fn link_admitted(config: MachineLinkConfig, flag_secret: Option<[u8; 32]>) -> (MachineLinkResponder, Transport) {
        let home_pub = config.home_public_key();
        let mut responder = MachineLinkResponder::new(config, LINK_TEST_NOW).unwrap();
        let worker_static = crate::machine_noise::generate_key_pair().unwrap();
        let identity = Identity::from_seed_array([7u8; 32]);
        let mut initiator = link_start(&mut responder, &worker_static, home_pub);
        let (flag, secret) = match flag_secret {
            Some(secret) => (1, secret),
            None => (0, [0u8; 32]),
        };
        let reply = link_finish(&mut responder, &mut initiator, &identity, &worker_static, flag, secret, false).unwrap();
        assert!(!reply.close_after);
        assert_eq!(reply.send.len(), 1, "welcome is the first transport message");
        let mut transport = initiator.into_transport().unwrap();
        let welcome = transport.decrypt(&reply.send[0]).unwrap();
        assert_eq!(welcome, b"ws1", "welcome carries the admitted machine name");
        assert_eq!(responder.machine(), Some("ws1"));
        assert_eq!(responder.worker_key(), Some(identity.public_key()));
        (responder, transport)
    }

    #[test]
    fn link_handshake_hello_and_frames_echo_duplex() {
        let (mut responder, mut transport) = link_admitted(link_test_config(), Some([42u8; 32]));
        let sealed = frames_encrypt(&mut transport, &link_hello_json(3));
        let reply = responder.handle_carrier_message(&sealed).unwrap();
        assert!(reply.send.is_empty() && !reply.close_after);
        assert!(responder.is_open());
        assert_eq!(responder.hello().map(|h| h.protocol), Some(3));
        assert_eq!(responder.hello().map(|h| h.os.as_str()), Some("linux"));
        let sealed = frames_encrypt(&mut transport, br#"{"type":"ping"}"#);
        let reply = responder.handle_carrier_message(&sealed).unwrap();
        assert_eq!(reply.send.len(), 1);
        assert_eq!(frames_decrypt(&mut transport, &reply.send[0]), br#"{"type":"ping"}"#);
    }

    #[test]
    fn link_paired_key_reconnect_without_secret_admits() {
        let worker_pub = Identity::from_seed_array([7u8; 32]).public_key();
        let mut config = link_test_config();
        config.paired = vec![(worker_pub, "ws1".to_owned())];
        let (_responder, _transport) = link_admitted(config, None);
    }

    #[test]
    fn link_refusals_bad_proof_flag_and_unknown_key() {
        let home_pub = link_test_config().home_public_key();
        let worker_static = crate::machine_noise::generate_key_pair().unwrap();
        let identity = Identity::from_seed_array([7u8; 32]);

        let mut responder = MachineLinkResponder::new(link_test_config(), LINK_TEST_NOW).unwrap();
        let mut initiator = link_start(&mut responder, &worker_static, home_pub);
        assert_eq!(
            link_finish(&mut responder, &mut initiator, &identity, &worker_static, 0, [0u8; 32], false),
            Err(MachineLinkRefused),
            "unknown key, no secret"
        );
        assert!(responder.is_closed());

        let mut responder = MachineLinkResponder::new(link_test_config(), LINK_TEST_NOW).unwrap();
        let mut initiator = link_start(&mut responder, &worker_static, home_pub);
        assert_eq!(
            link_finish(&mut responder, &mut initiator, &identity, &worker_static, 1, [1u8; 32], false),
            Err(MachineLinkRefused),
            "unknown key, wrong secret"
        );

        let mut responder = MachineLinkResponder::new(link_test_config(), LINK_TEST_NOW).unwrap();
        let mut initiator = link_start(&mut responder, &worker_static, home_pub);
        assert_eq!(
            link_finish(&mut responder, &mut initiator, &identity, &worker_static, 0, [42u8; 32], false),
            Err(MachineLinkRefused),
            "flag 0 with non-zero secret"
        );

        let mut responder = MachineLinkResponder::new(link_test_config(), LINK_TEST_NOW).unwrap();
        let mut initiator = link_start(&mut responder, &worker_static, home_pub);
        assert_eq!(
            link_finish(&mut responder, &mut initiator, &identity, &worker_static, 2, [42u8; 32], false),
            Err(MachineLinkRefused),
            "flag > 1"
        );

        let mut responder = MachineLinkResponder::new(link_test_config(), LINK_TEST_NOW).unwrap();
        let mut initiator = link_start(&mut responder, &worker_static, home_pub);
        assert_eq!(
            link_finish(&mut responder, &mut initiator, &identity, &worker_static, 1, [42u8; 32], true),
            Err(MachineLinkRefused),
            "tampered machine proof"
        );

        let mut responder = MachineLinkResponder::new(link_test_config(), LINK_TEST_NOW).unwrap();
        assert_eq!(responder.handle_carrier_message(b"garbage"), Err(MachineLinkRefused));

        let mut config = link_test_config();
        config.invites[0].expires_ms = LINK_TEST_NOW;
        let mut responder = MachineLinkResponder::new(config, LINK_TEST_NOW).unwrap();
        let mut initiator = link_start(&mut responder, &worker_static, home_pub);
        assert_eq!(
            link_finish(&mut responder, &mut initiator, &identity, &worker_static, 1, [42u8; 32], false),
            Err(MachineLinkRefused),
            "expired invite"
        );
        assert_eq!(LINK_CLOSE_CODE, 1008);
    }

    #[test]
    fn link_hello_protocol_mismatch_gets_hello_refused_hint() {
        let (mut responder, mut transport) = link_admitted(link_test_config(), Some([42u8; 32]));
        let sealed = frames_encrypt(&mut transport, &link_hello_json(2));
        let reply = responder.handle_carrier_message(&sealed).unwrap();
        assert!(reply.close_after, "mismatch hint is followed by the 1008 close");
        assert_eq!(reply.send.len(), 1);
        let hint: Value = serde_json::from_slice(&frames_decrypt(&mut transport, &reply.send[0])).unwrap();
        assert_eq!(hint["type"], "hello-refused");
        assert_eq!(hint["reason"], "protocol-mismatch");
        assert_eq!(hint["minProtocol"], LINK_PROTOCOL_MIN);
        assert_eq!(hint["maxProtocol"], LINK_PROTOCOL_MAX);
        assert_eq!(hint["recommendedVersion"], LINK_WORKER_VERSION);
        assert!(responder.is_closed());
    }

    #[test]
    fn link_hello_protocol_error_and_second_hello_refused() {
        let (mut responder, mut transport) = link_admitted(link_test_config(), Some([42u8; 32]));
        let sealed = frames_encrypt(&mut transport, b"not a hello");
        assert_eq!(responder.handle_carrier_message(&sealed), Err(MachineLinkRefused));

        let (mut responder, mut transport) = link_admitted(link_test_config(), Some([42u8; 32]));
        let sealed = frames_encrypt(&mut transport, &link_hello_json(3));
        responder.handle_carrier_message(&sealed).unwrap();
        assert!(responder.is_open());
        let sealed = frames_encrypt(&mut transport, &link_hello_json(3));
        assert_eq!(responder.handle_carrier_message(&sealed), Err(MachineLinkRefused));

        let (mut responder, mut transport) = link_admitted(link_test_config(), Some([42u8; 32]));
        let sealed = frames_encrypt(&mut transport, &link_hello_json(3));
        responder.handle_carrier_message(&sealed).unwrap();
        let mut bad_frame = vec![7u8];
        bad_frame.extend_from_slice(b"x");
        let sealed = transport.encrypt(&bad_frame).unwrap();
        assert_eq!(responder.handle_carrier_message(&sealed), Err(MachineLinkRefused));
    }

    #[test]
    fn link_config_secret_decode_and_process_seed_stable() {
        let secret = [42u8; 32];
        let encoded = crate::machine_noise::base64url_encode(&secret);
        assert_eq!(decode_link_secret_b64url(&encoded), Some(secret));
        assert_eq!(decode_link_secret_b64url("not!base64url"), None);
        assert_eq!(decode_link_secret_b64url(&crate::machine_noise::base64url_encode(b"short")), None);
        assert_eq!(process_machine_link_seed(), process_machine_link_seed());
        // One seed source: the link config built from the route seed
        // checks out against exactly the `home` `machine_add` mints
        // (`machine::home_b64url`), so a real worker's message-2
        // `home_pub` check passes for joins from `machine_add`.
        assert_eq!(process_machine_link_seed(), crate::machine::home_seed());
        let config = MachineLinkConfig {
            home_seed: process_machine_link_seed(),
            invites: Vec::new(),
            paired: Vec::new(),
        };
        assert_eq!(
            crate::machine_noise::base64url_encode(&config.home_public_key()),
            crate::machine::home_b64url()
        );
        assert_eq!(link_welcome_name("ws1"), "ws1");
        assert_eq!(link_welcome_name("Bad Name!"), "bad-name-");
        assert_eq!(link_welcome_name("9lives"), "w-9lives");
    }
}
