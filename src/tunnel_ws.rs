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
//! - [`browser_tunnel_ws`] sends nothing on connect, then speaks
//!   `StreamWire` via [`StreamMuxEchoSession`] (see the gateway
//!   bullet below; its local target is loopback echo, not egress
//!   TCP yet). [`machine_link_ws`] runs the Noise `Link` responder
//!   below; the pure text responders ([`browser_tunnel_respond`] /
//!   [`machine_link_respond`]) remain as test-pinned stub rules, no
//!   longer on the browser-tunnel socket path. There is no plugin
//!   RPC behind the browser socket yet.
//! - Browser-tunnel ticket gating is pre-upgrade and route-owned:
//!   `browser_tunnel` in `routes_misc.rs` classifies the
//!   `x-opencode-browser-ticket` header with [`browser_tunnel_gate`]
//!   before any `101`, after atomically consuming the ticket from
//!   the process-wide [`BrowserTicketStore`] (upstream gateway
//!   `core/src/experimental/browser-tunnel.ts:80-133`: 32-byte
//!   base64url tickets, 30s TTL (`DEFAULT_TTL`, `:14`), full-match-
//!   or-keep binding check, delete-on-success). Minting is
//!   `pub(crate)` only ([`mint_browser_ticket`]) — without the
//!   browser plugin host there is no RPC caller and no HTTP mint
//!   route (upstream has none either), so black-box callers still
//!   only ever see refusals (`401` no ticket/no credentials, `403`
//!   handler-side / consume-miss, mirroring
//!   `handlers/experimental/browser-tunnel.ts:166-193`). A consumed
//!   ticket hands the socket to [`StreamMuxEchoSession`]: a
//!   `StreamWire` mux over [`crate::tunnel_mux::Demux`] whose local
//!   stream target is an echo loopback (OPEN→OPENED, DATA echoed
//!   under window/credit accounting) standing in for upstream's
//!   egress-policy TCP connect, which is not wired yet. The older
//!   caller-shaped [`ticket_gate`] / [`browser_tunnel_ws_gated`] /
//!   [`machine_link_ws_gated`] helpers (post-upgrade `4403` close
//!   on a present-but-invalid ticket) remain for the machine-link
//!   slice; they are not the browser tunnel route's gate.

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserTunnelGate {
    /// No usable ticket and no credentials: `401 UnauthorizedError`
    /// (upstream auth-middleware shape, `middleware/authorization.ts:74-79,154`).
    Unauthorized,
    /// Refuse the upgrade: `403 ForbiddenError`. Covers a missing/empty
    /// ticket from an already-credentialed caller (upstream handler,
    /// `browser-tunnel.ts:166-169`), a `?ticket=` query presentation,
    /// and every presented ticket that does not consume (unknown,
    /// expired, reused, or binding-mismatched — gateway consume
    /// miss, `:191-193`, `core/.../browser-tunnel.ts:102-122`).
    Forbidden,
    /// Ticket atomically consumed; upgrade and hand the socket to
    /// the mux session (`browser_tunnel_ws`).
    Upgrade,
}

/// Classify a browser-tunnel upgrade attempt before any `101`.
///
/// `has_credentials` is whether the request carries an `Authorization`
/// header (the caller already passed, or can pass, credential auth):
/// upstream's middleware answers credential-less, ticket-less upgrade
/// attempts `401` itself when a password is set, and its handler
/// answers ticket failures `403` for everyone who reaches it.
/// `ticket_valid` is the gateway consume outcome for a presented
/// ticket (`false` for absent/empty/`?ticket=` presentations, which
/// never reach the store): a consumed ticket upgrades, everything
/// else is refused (not a `503`: the handler and the protocol
/// endpoint, which declares only `ForbiddenError`, have no
/// unavailable path for this route).
#[must_use]
pub fn browser_tunnel_gate(ticket: Option<&str>, has_credentials: bool, ticket_valid: bool) -> BrowserTunnelGate {
    if !browser_ticket_present(ticket) {
        return if has_credentials {
            BrowserTunnelGate::Forbidden
        } else {
            BrowserTunnelGate::Unauthorized
        };
    }
    if ticket_valid {
        BrowserTunnelGate::Upgrade
    } else {
        BrowserTunnelGate::Forbidden
    }
}

/// Pending browser-tunnel ticket TTL in seconds: upstream gateway
/// `DEFAULT_TTL = Duration.seconds(30)`
/// (`core/src/experimental/browser-tunnel.ts:14`; `expiresIn` is the
/// rounded seconds, `:56`, expiry is `now + ttlMs` at issue, `:90`).
#[allow(dead_code)]
pub(crate) const BROWSER_TUNNEL_TICKET_TTL_SECS: u64 = 30;
/// [`BROWSER_TUNNEL_TICKET_TTL_SECS`] as a [`Duration`].
#[allow(dead_code)]
pub(crate) const BROWSER_TUNNEL_TICKET_TTL: Duration = Duration::from_secs(BROWSER_TUNNEL_TICKET_TTL_SECS);
/// Cap on simultaneously pending tickets: upstream
/// `MAX_PENDING_TICKETS = 2_048` (`core/.../browser-tunnel.ts:15`);
/// issue beyond it fails (`:85-87`).
#[allow(dead_code)]
pub(crate) const MAX_PENDING_BROWSER_TICKETS: usize = 2048;
/// Ticket protocol version (`protocol/.../browser-tunnel.ts:11`).
#[allow(dead_code)]
pub(crate) const BROWSER_TUNNEL_PROTOCOL_VERSION: u32 = 1;

/// Attachment binding a browser-tunnel ticket is minted for. The
/// data half of upstream `TicketBinding` (`tunnel-host.ts:27-34`:
/// location/session/connection/generation/protocol) minus
/// `onUpgrade`, which needs the absent plugin host; the route
/// handler instead hands a consumed socket to the local mux
/// session. Each string field is optional in this slice because
/// the future mint caller is the plugin RPC `tunnel.ticket`,
/// which always binds all of them — `None` means "unbound on this
/// dimension" for the consume match (see [`BrowserTicketStore`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct BrowserTicketBinding {
    pub(crate) session_id: Option<String>,
    pub(crate) connection_id: Option<String>,
    pub(crate) location_directory: Option<String>,
    pub(crate) generation: u64,
    pub(crate) protocol: Option<u32>,
}

/// What a consume attempt presents (upstream `ConsumeInput`,
/// `core/.../browser-tunnel.ts:23-29`, with the location reduced
/// to its directory — the only field `sameLocation` compares
/// besides `workspaceID`, `:49-51`, which this slice does not
/// carry).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct BrowserTicketConsume<'a> {
    pub(crate) session_id: Option<&'a str>,
    pub(crate) connection_id: Option<&'a str>,
    pub(crate) location_directory: Option<&'a str>,
    pub(crate) protocol: Option<u32>,
}

fn browser_attachment_key(session_id: &str, connection_id: &str, generation: u64) -> String {
    // Upstream `attachmentKey` (`core/.../browser-tunnel.ts:45-47`).
    format!("{session_id}\0{connection_id}\0{generation}")
}

struct BrowserTicketEntry {
    binding: BrowserTicketBinding,
    expires_at: Instant,
}

#[derive(Default)]
struct BrowserTicketInner {
    tickets: HashMap<String, BrowserTicketEntry>,
    by_attachment: HashMap<String, HashSet<String>>,
}

impl BrowserTicketInner {
    /// Upstream `removeTicket` (`core/.../browser-tunnel.ts:62-72`):
    /// drop from both indexes.
    fn remove_ticket(&mut self, ticket: &str) -> Option<BrowserTicketEntry> {
        let entry = self.tickets.remove(ticket)?;
        let key = browser_attachment_key(
            entry.binding.session_id.as_deref().unwrap_or(""),
            entry.binding.connection_id.as_deref().unwrap_or(""),
            entry.binding.generation,
        );
        if let Some(set) = self.by_attachment.get_mut(&key) {
            set.remove(ticket);
            if set.is_empty() {
                self.by_attachment.remove(&key);
            }
        }
        Some(entry)
    }

    /// Upstream `sweep` (`core/.../browser-tunnel.ts:74-78`):
    /// expired entries (`expiresAt <= now`) are dropped.
    fn sweep(&mut self, now: Instant) {
        let expired: Vec<String> = self
            .tickets
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(ticket, _)| ticket.clone())
            .collect();
        for ticket in expired {
            self.remove_ticket(&ticket);
        }
    }
}

/// In-memory store of single-use browser-tunnel attachment
/// tickets, mirroring the upstream gateway
/// (`core/src/experimental/browser-tunnel.ts:53-133`) and the PTY
/// analogue ([`crate::pty_ws::TicketStore`], incl. its injected-
/// clock `*_at` test pattern):
///
/// - mint sweeps expired tickets, refuses at
///   [`MAX_PENDING_BROWSER_TICKETS`], and issues a 32-byte random
///   base64url ticket (`randomBytes(32).toString("base64url")`,
///   `:88`) expiring [`BROWSER_TICKET_TTL`] later;
/// - consume of an expired ticket removes it and misses (`:106-109`);
/// - consume whose presented session/connection/location/protocol
///   does not fully match the binding misses **without** removing
///   the ticket (`:111-118`) — a field bound on the ticket must be
///   presented and equal, an unbound (`None`) field accepts any
///   presentation;
/// - a full match removes the ticket atomically and returns the
///   binding (`:119-121`): single-use, replay misses;
/// - [`BrowserTicketStore::revoke_attachment`] drops every
///   outstanding ticket of one attachment (`:124-133`).
pub(crate) struct BrowserTicketStore {
    inner: Mutex<BrowserTicketInner>,
}

impl Default for BrowserTicketStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserTicketStore {
    /// An empty ticket store (own lock; the process-wide store is
    /// [`browser_ticket_store`]).
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(BrowserTicketInner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BrowserTicketInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Mint a ticket for `binding`, expiring
    /// [`BROWSER_TUNNEL_TICKET_TTL`] from now; `None` at the
    /// pending cap (upstream issue failure, `core/...:85-87`).
    #[must_use]
    pub(crate) fn mint(&self, binding: BrowserTicketBinding) -> Option<String> {
        self.mint_at(binding, Instant::now())
    }

    /// Like [`BrowserTicketStore::mint`], but stamped at the
    /// injected `now` (deterministic tests / clock injection).
    #[must_use]
    pub(crate) fn mint_at(&self, binding: BrowserTicketBinding, now: Instant) -> Option<String> {
        let mut inner = self.lock();
        inner.sweep(now);
        if inner.tickets.len() >= MAX_PENDING_BROWSER_TICKETS {
            return None;
        }
        let key = browser_attachment_key(
            binding.session_id.as_deref().unwrap_or(""),
            binding.connection_id.as_deref().unwrap_or(""),
            binding.generation,
        );
        loop {
            let ticket = random_browser_ticket();
            if inner.tickets.contains_key(&ticket) {
                continue;
            }
            inner.tickets.insert(
                ticket.clone(),
                BrowserTicketEntry {
                    binding,
                    expires_at: now + BROWSER_TUNNEL_TICKET_TTL,
                },
            );
            inner.by_attachment.entry(key).or_default().insert(ticket.clone());
            return Some(ticket);
        }
    }

    /// Consume `ticket` against `input` at the current instant.
    /// See the struct docs for the single-use / expired /
    /// mismatch-keeps semantics.
    pub(crate) fn consume(&self, ticket: &str, input: &BrowserTicketConsume<'_>) -> Option<BrowserTicketBinding> {
        self.consume_at(ticket, input, Instant::now())
    }

    /// Like [`BrowserTicketStore::consume`], but evaluated at the
    /// injected `now` (deterministic tests / clock injection).
    pub(crate) fn consume_at(&self, ticket: &str, input: &BrowserTicketConsume<'_>, now: Instant) -> Option<BrowserTicketBinding> {
        let mut inner = self.lock();
        let entry = inner.tickets.get(ticket)?;
        if entry.expires_at <= now {
            inner.remove_ticket(ticket);
            return None;
        }
        let binding = &entry.binding;
        let bound_matches = |bound: &Option<String>, presented: Option<&str>| bound.is_none() || bound.as_deref() == presented;
        if !bound_matches(&binding.session_id, input.session_id)
            || !bound_matches(&binding.connection_id, input.connection_id)
            || !bound_matches(&binding.location_directory, input.location_directory)
            || !(binding.protocol.is_none() || binding.protocol == input.protocol)
        {
            // Mismatch: rejected, but the ticket is NOT consumed
            // (upstream `:111-118`).
            return None;
        }
        let removed = inner.remove_ticket(ticket)?;
        Some(removed.binding)
    }

    /// Drop every outstanding ticket for one attachment (upstream
    /// `revokeAttachment`, `core/.../browser-tunnel.ts:124-133`):
    /// used on attachment close/replacement once the plugin host
    /// exists; harmless before that.
    #[allow(dead_code)] // future plugin-RPC wiring (close/replace)
    pub(crate) fn revoke_attachment(&self, session_id: &str, connection_id: &str, generation: u64) {
        let mut inner = self.lock();
        let key = browser_attachment_key(session_id, connection_id, generation);
        let Some(tickets) = inner.by_attachment.remove(&key) else {
            return;
        };
        // remove_ticket maintains both indexes; the by-attachment
        // entry is already gone, so its cleanup is a no-op here.
        for ticket in tickets {
            inner.remove_ticket(&ticket);
        }
    }

    /// Number of stored tickets (including expired ones not yet
    /// swept by a mint or a consume attempt).
    #[allow(dead_code)] // exercised by tests / future adopter callers
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.lock().tickets.len()
    }

    /// Whether no tickets are stored.
    #[allow(dead_code)] // exercised by tests / future adopter callers
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 32 random bytes as unpadded base64url (upstream
/// `randomBytes(32).toString("base64url")`, `core/...:88`):
/// `/dev/urandom`, with a time/pid/counter splitmix fallback like
/// the other in-tree secret minters.
fn random_browser_ticket() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut buf = [0u8; 32];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut buf))
        .is_ok();
    if !filled {
        let mut state = (Instant::now().elapsed().as_nanos() as u64)
            ^ u64::from(std::process::id()) << 32
            ^ COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        for chunk in buf.chunks_mut(8) {
            // splitmix64 step
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            chunk.copy_from_slice(&z.to_le_bytes()[..chunk.len()]);
        }
    }
    crate::machine_noise::base64url_encode(&buf)
}

static BROWSER_TICKET_STORE: OnceLock<Arc<BrowserTicketStore>> = OnceLock::new();

/// The process-wide browser-tunnel ticket gateway store the route
/// handler consumes from. A bespoke store is used via
/// [`BrowserTicketStore::new`] in tests.
#[must_use]
pub(crate) fn browser_ticket_store() -> Arc<BrowserTicketStore> {
    BROWSER_TICKET_STORE.get_or_init(|| Arc::new(BrowserTicketStore::new())).clone()
}

/// Mint a single-use attachment ticket into the process-wide
/// store. `pub(crate)` only: upstream tickets are minted by the
/// browser plugin's `tunnel.ticket` RPC (`connection.ts:357-410`)
/// against a live attachment; without the plugin host there is no
/// mint caller and no HTTP mint route (upstream has none), so this
/// is the future RPC wiring point. Returns `None` at the pending
/// cap.
#[allow(dead_code)] // future plugin-RPC wiring (`tunnel.ticket`)
#[must_use]
pub(crate) fn mint_browser_ticket(binding: BrowserTicketBinding) -> Option<String> {
    browser_ticket_store().mint(binding)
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
#[allow(dead_code)] // test-pinned stub rules; no longer on the socket path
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
#[allow(dead_code)] // test-pinned stub rules; no longer on the socket path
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

/// Per-stream echo queue for [`StreamMuxEchoSession`]: DATA the
/// peer sent, looped back under the peer's send window, plus the
/// outbound-FIN state upstream tracks as `outboundFinPending` /
/// `outboundFinSent` (`stream-mux.ts:291,414-415,444-449`).
#[derive(Debug, Default)]
struct EchoStreamQueue {
    queued: Vec<u8>,
    fin_pending: bool,
    fin_sent: bool,
}

/// What one inbound frame (or terminal condition) produced inside
/// [`StreamMuxEchoSession`]: encoded `StreamWire` frames to send,
/// then, when `close` is set, a WebSocket close with that code and
/// reason (upstream `shutdown(code, reason, …)`,
/// `stream-mux.ts:659-681`).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct StreamMuxOutcome {
    pub(crate) frames: Vec<Vec<u8>>,
    pub(crate) close: Option<(u16, String)>,
}

/// Server-side `StreamWire` mux session over one upgraded browser
/// tunnel socket, minus the egress TCP target: the stand-in for
/// upstream `createServerMux(socket, {policy})`
/// (`stream-mux.ts:274-705`) when no plugin attachment/egress
/// policy is registered. Observable behaviour mirrors that mux
/// over [`crate::tunnel_mux::Demux`]:
///
/// - OPEN registers the stream and the local side completes
///   immediately (`complete_open` where upstream awaits the TCP
///   connect, `:455-474`), replying `OPENED` with the local
///   receive window; the OPEN host/port are **not** connected
///   (egress connect is the remaining §6.6 work — upstream would
///   `resolveAndConnect` under policy, `:276,455-459`, and
///   RESET CONNECT_FAILED/POLICY_DENIED on failure, `:518-526`);
/// - DATA is accounted against the receive window
///   (`handle_data`, `:530-549`), then echoed back as DATA on the
///   same stream, chunked to 16 KiB and debiting the peer's send
///   window (`note_sent`, sends at most the credit `:425-443`);
///   excess waits for WINDOW_UPDATE (`:573-590`). Once delivered
///   locally, batched receive credit is repaid as WINDOW_UPDATE
///   (`flush_credit`, `:563-569`); violations RESET the stream
///   with PROTOCOL_ERROR (`:533-541`, unknown streams silently
///   dropped, `:532`);
/// - FIN half-closes: queued echo drains first, then our FIN
///   (`mark_outbound_fin`, `:444-449,592-599`); both FINs finish
///   and remove the stream (`maybeFinishStream`, `:357-361`);
/// - RESET drops the stream silently (`:601-605`); PING→PONG
///   (`:637-639`); PONG ignored (`:640-641`); peer GOAWAY closes
///   1000 with its reason (`:642-644`);
/// - text frames, undecodable frames, client-sent OPENED and
///   duplicate OPEN are protocol failures: GOAWAY(PROTOCOL_ERROR)
///   then close 1002 (`:363-367,607-649`); stream-cap OPEN is
///   RESET(LIMIT_EXCEEDED) (`:374-382`).
#[derive(Debug)]
pub(crate) struct StreamMuxEchoSession {
    demux: crate::tunnel_mux::Demux,
    streams: HashMap<u32, EchoStreamQueue>,
    closed: bool,
}

fn encode_mux_frame(frame: &crate::tunnel_mux::Frame) -> Option<Vec<u8>> {
    crate::tunnel_mux::encode_frame(frame).ok()
}

impl StreamMuxEchoSession {
    /// A session with the server-mux defaults (1.5 MiB receive
    /// window, 128 streams).
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::with_demux(crate::tunnel_mux::Demux::new())
    }

    /// A session over a pre-limited demux (tests pin small
    /// windows/caps here).
    #[must_use]
    pub(crate) fn with_demux(demux: crate::tunnel_mux::Demux) -> Self {
        Self {
            demux,
            streams: HashMap::new(),
            closed: false,
        }
    }

    /// Whether a protocol failure or peer GOAWAY ended the session.
    #[allow(dead_code)] // exercised by tests / future attachment owner
    #[must_use]
    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }

    /// Live streams in the demux table.
    #[allow(dead_code)] // exercised by tests / future attachment owner
    #[must_use]
    pub(crate) fn active_streams(&self) -> usize {
        self.demux.active_streams()
    }

    /// One inbound text frame: upstream permits none on this
    /// socket (`stream-mux.ts:610-612`).
    pub(crate) fn handle_text(&mut self) -> StreamMuxOutcome {
        if self.closed {
            return StreamMuxOutcome::default();
        }
        self.protocol_fail("Text WebSocket frames are not permitted on browser stream tunnel.")
    }

    /// One inbound binary message: decode exactly one `StreamWire`
    /// frame (upstream `decodeFrame` per WS message, `:614-620`)
    /// and dispatch it.
    pub(crate) fn handle_binary(&mut self, bytes: &[u8]) -> StreamMuxOutcome {
        if self.closed {
            return StreamMuxOutcome::default();
        }
        match crate::tunnel_mux::decode_frame(bytes) {
            Ok(frame) => self.handle_frame(frame),
            Err(error) => self.protocol_fail(&error.to_string()),
        }
    }

    /// GOAWAY(PROTOCOL_ERROR, reason) + close 1002, tearing every
    /// stream down (`protocolFail`, `stream-mux.ts:363-367`;
    /// `shutdown` cleanup, `:659-681`).
    fn protocol_fail(&mut self, reason: &str) -> StreamMuxOutcome {
        self.closed = true;
        self.demux.close_all();
        self.streams.clear();
        let mut frames = Vec::new();
        if let Some(bytes) = encode_mux_frame(&crate::tunnel_mux::Frame::GoAway {
            code: crate::tunnel_mux::ResetCode::ProtocolError,
            reason: reason.to_owned(),
        }) {
            frames.push(bytes);
        }
        StreamMuxOutcome {
            frames,
            close: Some((1002, reason.chars().take(120).collect())),
        }
    }

    fn reset(&self, stream_id: u32, code: crate::tunnel_mux::ResetCode, reason: &str) -> Option<Vec<u8>> {
        encode_mux_frame(&crate::tunnel_mux::Frame::Reset {
            stream_id,
            code,
            reason: reason.to_owned(),
        })
    }

    /// Send queued echo DATA for one stream while the peer's send
    /// window allows (`nextOutboundFrame`, `stream-mux.ts:425-451`),
    /// then the outbound FIN once the queue has drained and both
    /// FINs finish the stream.
    fn flush_stream(&mut self, stream_id: u32, out: &mut Vec<Vec<u8>>) {
        loop {
            let send_window = match self.demux.stream(stream_id) {
                Some(state) => state.send_window() as usize,
                None => {
                    self.streams.remove(&stream_id);
                    return;
                }
            };
            if send_window == 0 {
                return;
            }
            let Some(queue) = self.streams.get_mut(&stream_id) else {
                return;
            };
            if queue.queued.is_empty() {
                break;
            }
            let take = queue.queued.len().min(crate::tunnel_mux::FRAME_DATA_CHUNK_BYTES).min(send_window);
            if take == 0 {
                return;
            }
            if self.demux.note_sent(stream_id, take).is_err() {
                return;
            }
            let chunk: Vec<u8> = queue.queued.drain(..take).collect();
            if let Some(bytes) = encode_mux_frame(&crate::tunnel_mux::Frame::Data { stream_id, data: chunk }) {
                out.push(bytes);
            }
        }
        let fin_ready = self
            .streams
            .get(&stream_id)
            .is_some_and(|queue| queue.fin_pending && !queue.fin_sent && queue.queued.is_empty());
        if fin_ready {
            if let Some(bytes) = encode_mux_frame(&crate::tunnel_mux::Frame::Fin { stream_id }) {
                out.push(bytes);
            }
            if let Some(queue) = self.streams.get_mut(&stream_id) {
                queue.fin_sent = true;
            }
            if matches!(self.demux.mark_outbound_fin(stream_id), Ok(true)) {
                self.streams.remove(&stream_id);
            }
        }
    }

    fn handle_frame(&mut self, frame: crate::tunnel_mux::Frame) -> StreamMuxOutcome {
        use crate::tunnel_mux::{DemuxError, Frame, ResetCode};
        let mut out: Vec<Vec<u8>> = Vec::new();
        match frame {
            Frame::Open {
                stream_id, initial_window, ..
            } => match self.demux.register_open(stream_id, initial_window) {
                Ok(()) => {
                    self.streams.insert(stream_id, EchoStreamQueue::default());
                    // Local echo target is up immediately (upstream:
                    // on TCP connect, `:467`); register_open just
                    // put the stream in `Opening`.
                    let _ = self.demux.complete_open(stream_id);
                    if let Some(bytes) = encode_mux_frame(&Frame::Opened {
                        stream_id,
                        initial_window: self.demux.recv_window(),
                    }) {
                        out.push(bytes);
                    }
                }
                Err(DemuxError::DuplicateStreamId { stream_id }) => {
                    return self.protocol_fail(&format!("Duplicate streamID {stream_id}."));
                }
                Err(DemuxError::TooManyStreams { .. }) => {
                    if let Some(bytes) = self.reset(stream_id, ResetCode::LimitExceeded, "Browser attachment stream limit exceeded.") {
                        out.push(bytes);
                    }
                }
                Err(error) => return self.protocol_fail(&error.to_string()),
            },
            Frame::Opened { .. } => {
                return self.protocol_fail("Client may not send OPENED frames.");
            }
            Frame::Data { stream_id, data } => match self.demux.handle_data(stream_id, data.len()) {
                Ok(()) => {
                    if let Some(queue) = self.streams.get_mut(&stream_id) {
                        queue.queued.extend_from_slice(&data);
                    }
                    self.flush_stream(stream_id, &mut out);
                    // Local delivery is synchronous here, so the
                    // batched credit repayment upstream does on
                    // target-write completion (`:563-569`) is due
                    // immediately after the echo.
                    if let Ok(delta) = self.demux.flush_credit(stream_id)
                        && delta > 0
                        && let Some(bytes) = encode_mux_frame(&Frame::WindowUpdate { stream_id, delta })
                    {
                        out.push(bytes);
                    }
                }
                // Unknown stream: upstream silently returns (`:532`).
                Err(DemuxError::UnknownStream { .. }) => {}
                Err(DemuxError::RecvWindowExceeded { .. }) => {
                    self.streams.remove(&stream_id);
                    if let Some(bytes) = self.reset(stream_id, ResetCode::ProtocolError, "Stream receive window exceeded.") {
                        out.push(bytes);
                    }
                }
                Err(DemuxError::EmptyData { .. }) => {
                    // Unreachable post-codec (empty DATA fails
                    // decode, `:234`); keep the tables in sync.
                    let _ = self.demux.remove(stream_id);
                    self.streams.remove(&stream_id);
                    if let Some(bytes) = self.reset(stream_id, ResetCode::ProtocolError, "DATA frame must carry at least 1 byte.") {
                        out.push(bytes);
                    }
                }
                Err(_) => {
                    // StreamNotOpen / DataAfterFin / Closed: the
                    // demux already dropped the stream.
                    self.streams.remove(&stream_id);
                    if let Some(bytes) = self.reset(stream_id, ResetCode::ProtocolError, "DATA on non-writable stream.") {
                        out.push(bytes);
                    }
                }
            },
            Frame::WindowUpdate { stream_id, delta } => match self.demux.handle_window_update(stream_id, delta) {
                Ok(()) => self.flush_stream(stream_id, &mut out),
                Err(DemuxError::UnknownStream { .. }) => {}
                Err(_) => {
                    self.streams.remove(&stream_id);
                    if let Some(bytes) = self.reset(stream_id, ResetCode::ProtocolError, "Send window overflow.") {
                        out.push(bytes);
                    }
                }
            },
            Frame::Fin { stream_id } => match self.demux.handle_fin(stream_id) {
                Ok(true) => {
                    // Both FINs already in: stream finished and
                    // removed by the demux, our FIN went out with
                    // the earlier drain.
                    self.streams.remove(&stream_id);
                }
                Ok(false) => {
                    if let Some(queue) = self.streams.get_mut(&stream_id) {
                        queue.fin_pending = true;
                    }
                    self.flush_stream(stream_id, &mut out);
                }
                // Unknown / still-`Opening` FINs are ignored
                // upstream (`:594`).
                Err(_) => {}
            },
            Frame::Reset { stream_id, .. } => {
                let _ = self.demux.handle_reset(stream_id);
                self.streams.remove(&stream_id);
            }
            Frame::Ping { token } => {
                if let Some(bytes) = encode_mux_frame(&Frame::Pong { token }) {
                    out.push(bytes);
                }
            }
            Frame::Pong { .. } => {}
            Frame::GoAway { reason, .. } => {
                self.closed = true;
                self.demux.close_all();
                self.streams.clear();
                let reason = if reason.is_empty() {
                    "peer goaway".to_owned()
                } else {
                    reason.chars().take(120).collect()
                };
                return StreamMuxOutcome {
                    frames: out,
                    close: Some((1000, reason)),
                };
            }
        }
        StreamMuxOutcome { frames: out, close: None }
    }
}

/// Browser tunnel socket: sends nothing on connect, then speaks
/// `StreamWire` through [`StreamMuxEchoSession`] until either side
/// ends. Upgrade success is the handler's job (`WebSocketUpgrade`
/// in the route layer returns `101` before this runs); the ticket
/// was already consumed there. WS-layer ping/pong is answered by
/// the transport and ignored here; a text frame, decode failure or
/// protocol violation ends the session per the mux rules above.
pub async fn browser_tunnel_ws(ws: WebSocket) {
    let mut ws = ws;
    let mut session = StreamMuxEchoSession::new();
    loop {
        let Some(message) = ws.next().await else {
            break;
        };
        let Ok(message) = message else {
            break;
        };
        let outcome = match message {
            Message::Text(_) => session.handle_text(),
            Message::Binary(bytes) => session.handle_binary(&bytes),
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(_) => break,
        };
        let mut send_failed = false;
        for frame in outcome.frames {
            if ws.send(Message::Binary(frame.into())).await.is_err() {
                send_failed = true;
                break;
            }
        }
        if send_failed {
            break;
        }
        if let Some((code, reason)) = outcome.close {
            let _ = ws
                .send(Message::Close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                })))
                .await;
            break;
        }
    }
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
/// stream (upstream `Link.accept` + `Link.serve`, minus mux-4).
/// Rekeying is wired through the transport (see
/// [`crate::machine_noise::Transport`]: each direction rekeys
/// after its `REKEY_INTERVAL`-th message, welcome included), and
/// resume is library-level (see [`MachineLinkResponder::resume_snapshot`]
/// / [`MachineLinkResponder::resume`]): upstream `Link.resume`
/// (`link.ts:400–430`) rebuilds ciphers from a key+nonce
/// `Resumable` snapshot (`link.ts:77–88`), but snow 0.10.0 cannot
/// export live transport keys, so this slice's snapshot carries
/// machine/hello/worker key + nonces/counters and resume moves the
/// live `Transport` (single-copy rule, as upstream's snapshot
/// ownership rule `noise.ts:48–52`).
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
/// Rekeying at 2^20 messages per direction and snapshot/resume
/// (library-level, live-transport) are wired here; mux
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
    rekey_interval: u64,
}

/// Library-level resumable snapshot of an open protocol-3 link:
/// the upstream `Link.Resumable` shape (`link.ts:77–88`) minus the
/// transport keys snow cannot export (see
/// [`crate::machine_noise::Transport::snapshot`]) and minus the
/// protocol-4 `mux` state. Produced only at a Frames message
/// boundary — upstream `persist` likewise reports `undefined`
/// while a message is half across in either direction
/// (`link.ts:98`, `open`'s `save` at `link.ts:292–308`), because
/// resuming then would splice its pieces. The live `Transport`
/// is moved into the resumed session (single live copy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkResumeSnapshot {
    /// Machine the handshake proved.
    pub machine: String,
    /// Hello the driver is given (protocol 3 only here).
    pub hello: LinkHello,
    /// Worker Ed25519 public key the handshake proved.
    pub worker_key: Option<[u8; 32]>,
    /// Send nonce of the live transport at snapshot time.
    pub send_nonce: u64,
    /// Receive nonce of the live transport at snapshot time.
    pub receive_nonce: u64,
    /// Successful encrypts at snapshot time (== `send_nonce`).
    pub sent_messages: u64,
    /// Successful decrypts at snapshot time (== `receive_nonce`).
    pub received_messages: u64,
    /// Per-direction rekey interval the link was served with;
    /// resume must use the same one (upstream `Link.resume`
    /// requires `fixed.rekeyInterval` to match, `link.ts:398`).
    pub rekey_interval: u64,
}

#[allow(dead_code)] // accessors are for tests / the future driver wiring
impl MachineLinkResponder {
    /// Start a responder with a fresh per-connection X25519 static
    /// keypair and the `opencode-link-v1` Noise prologue,
    /// rekeying each direction every
    /// [`crate::machine_noise::REKEY_INTERVAL`] messages.
    pub fn new(config: MachineLinkConfig, now_ms: i64) -> Result<Self, MachineLinkRefused> {
        Self::with_rekey_interval(config, now_ms, crate::machine_noise::REKEY_INTERVAL)
    }

    /// Start a responder with an explicit per-direction rekey
    /// interval — upstream `Fixed.rekeyInterval` (`link.ts:140`),
    /// unset by production callers; tests shorten it exactly as
    /// upstream's rekey tests do. The worker side must use the
    /// same interval or the directions desynchronise at the
    /// threshold.
    ///
    /// # Errors
    /// [`MachineLinkRefused`] for interval 0 or keygen/handshake
    /// setup failure (the peer learns nothing either way).
    pub fn with_rekey_interval(config: MachineLinkConfig, now_ms: i64, rekey_interval: u64) -> Result<Self, MachineLinkRefused> {
        if rekey_interval == 0 {
            return Err(MachineLinkRefused);
        }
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
            rekey_interval,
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

    /// The per-direction rekey interval this session serves with.
    #[must_use]
    pub fn rekey_interval(&self) -> u64 {
        self.rekey_interval
    }

    /// Live transport nonces+counters, once the handshake split
    /// (before hello too); `None` pre-split or after either
    /// cipher failed. See [`crate::machine_noise::Transport::snapshot`].
    #[must_use]
    pub fn transport_snapshot(&self) -> Option<crate::machine_noise::TransportSnapshot> {
        self.transport.as_ref().and_then(|transport| transport.snapshot().ok())
    }

    /// Capture the Frames demux buffer: the pieces of the
    /// in-flight incoming application message reassembled so far
    /// (empty at a message boundary). Pure/in-process: restoring
    /// it (see [`MachineLinkResponder::restore_frames_reassembly`])
    /// continues the same live transport mid-message. Note the
    /// upstream divergence this is *not*: `Link.persist` reports
    /// `undefined` while a message is half across, so an upstream
    /// `Link.resume` never splices pieces (`link.ts:98`); that
    /// boundary rule is [`MachineLinkResponder::resume_snapshot`]'s.
    #[must_use]
    pub fn frames_reassembly_snapshot(&self) -> Vec<u8> {
        self.reassembly.clone()
    }

    /// Replace the Frames demux buffer with a captured one (see
    /// [`MachineLinkResponder::frames_reassembly_snapshot`]).
    /// Only valid once the transport exists (awaiting hello or
    /// open); the buffer replaces, never appends.
    ///
    /// # Errors
    /// [`MachineLinkRefused`] (and this session closes) outside
    /// those phases or over the `MAX_MESSAGE` cap.
    pub fn restore_frames_reassembly(&mut self, buffered: Vec<u8>) -> Result<(), MachineLinkRefused> {
        if self.phase != LINK_PHASE_AWAIT_HELLO && self.phase != LINK_PHASE_OPEN {
            return self.refuse();
        }
        if buffered.len() > LINK_MAX_MESSAGE {
            return self.refuse();
        }
        self.reassembly = buffered;
        Ok(())
    }

    /// Upstream-shaped resumable snapshot (`Link.Resumable`,
    /// `link.ts:77–88`) at a Frames message boundary: `Some` only
    /// when open past hello, no message half across in the
    /// receive direction (this slice encrypts whole messages
    /// synchronously, so no send half exists), and neither cipher
    /// failed — the same conditions under which upstream `save`
    /// persists instead of clearing (`link.ts:292–308`). Keys are
    /// not carried (snow blocker); resume with the live transport
    /// via [`MachineLinkResponder::resume`].
    #[must_use]
    pub fn resume_snapshot(&self) -> Option<LinkResumeSnapshot> {
        if self.phase != LINK_PHASE_OPEN || !self.reassembly.is_empty() {
            return None;
        }
        let machine = self.machine.clone()?;
        let hello = self.hello.clone()?;
        let snap = self.transport_snapshot()?;
        Some(LinkResumeSnapshot {
            machine,
            hello,
            worker_key: self.worker_key,
            send_nonce: snap.send_nonce,
            receive_nonce: snap.receive_nonce,
            sent_messages: snap.sent_messages,
            received_messages: snap.received_messages,
            rekey_interval: snap.rekey_interval,
        })
    }

    /// Carry on an open link from a [`LinkResumeSnapshot`] over
    /// its live transport: no handshake, no hello (upstream
    /// `Link.resume`, `link.ts:400–430`). The caller must have
    /// stopped the copy the snapshot was taken from — one live
    /// copy of each nonce. The snapshot's interval, nonces and
    /// counters must match the transport's exactly (upstream
    /// derives its rekey counters from `nonce % interval` at this
    /// point, `link.ts:411–414`; here the counters travel with
    /// the moved transport and are checked against the snapshot).
    ///
    /// # Errors
    /// [`MachineLinkRefused`] on any mismatch, a failed cipher,
    /// or a protocol-4 snapshot (mux state is not carried here,
    /// mirroring upstream refusing resume without it,
    /// `link.ts:415`).
    pub fn resume(
        config: MachineLinkConfig,
        snapshot: LinkResumeSnapshot,
        transport: crate::machine_noise::Transport,
    ) -> Result<Self, MachineLinkRefused> {
        if snapshot.hello.protocol != 3 {
            return Err(MachineLinkRefused);
        }
        let live = transport.snapshot().map_err(|_| MachineLinkRefused)?;
        if live.rekey_interval != snapshot.rekey_interval
            || live.send_nonce != snapshot.send_nonce
            || live.receive_nonce != snapshot.receive_nonce
            || live.sent_messages != snapshot.sent_messages
            || live.received_messages != snapshot.received_messages
        {
            return Err(MachineLinkRefused);
        }
        Ok(Self {
            config,
            now_ms: 0,
            handshake: None,
            // Post-hello these handshake fields are inert; the
            // session is already open past them.
            local_static_public: [0u8; 32],
            h2: [0u8; 32],
            phase: LINK_PHASE_OPEN,
            transport: Some(transport),
            machine: Some(snapshot.machine),
            worker_key: snapshot.worker_key,
            hello: Some(snapshot.hello),
            reassembly: Vec::new(),
            rekey_interval: snapshot.rekey_interval,
        })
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
        let mut transport = match handshake.into_transport_with_rekey_interval(self.rekey_interval) {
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
        use BrowserTunnelGate::{Forbidden, Unauthorized, Upgrade};
        // No ticket, no credentials: 401 (auth-middleware shape).
        assert_eq!(browser_tunnel_gate(None, false, false), Unauthorized);
        assert_eq!(browser_tunnel_gate(Some(""), false, false), Unauthorized);
        assert_eq!(browser_tunnel_gate(Some("   "), false, false), Unauthorized);
        // No ticket, credentialed caller: upstream handler 403.
        assert_eq!(browser_tunnel_gate(None, true, false), Forbidden);
        assert_eq!(browser_tunnel_gate(Some(""), true, false), Forbidden);
        // Presented but not consumed (unknown/expired/reused/
        // mismatched/never-minted): upstream consume-miss 403.
        assert_eq!(browser_tunnel_gate(Some("fake-ticket"), false, false), Forbidden);
        assert_eq!(browser_tunnel_gate(Some("fake-ticket"), true, false), Forbidden);
        // Presented and consumed by the gateway: upgrade proceeds.
        assert_eq!(browser_tunnel_gate(Some("minted-ticket"), false, true), Upgrade);
        assert_eq!(browser_tunnel_gate(Some("minted-ticket"), true, true), Upgrade);
    }

    fn bound_ticket_binding() -> BrowserTicketBinding {
        BrowserTicketBinding {
            session_id: Some("ses_1".to_owned()),
            connection_id: Some("conn_1".to_owned()),
            location_directory: Some("/tmp/browser-tunnel-test".to_owned()),
            generation: 7,
            protocol: Some(BROWSER_TUNNEL_PROTOCOL_VERSION),
        }
    }

    fn matching_consume<'a>() -> BrowserTicketConsume<'a> {
        BrowserTicketConsume {
            session_id: Some("ses_1"),
            connection_id: Some("conn_1"),
            location_directory: Some("/tmp/browser-tunnel-test"),
            protocol: Some(BROWSER_TUNNEL_PROTOCOL_VERSION),
        }
    }

    #[test]
    fn browser_ticket_store_single_use_and_mismatch_keeps() {
        let store = BrowserTicketStore::new();
        let binding = bound_ticket_binding();
        let t0 = Instant::now();
        let ticket = store.mint_at(binding.clone(), t0).expect("mint below cap");
        // 32 random bytes, unpadded base64url (upstream shape).
        assert_eq!(ticket.len(), 43, "32-byte base64url ticket: {ticket}");
        assert_eq!(store.len(), 1);

        // Binding mismatch (wrong session): rejected, NOT burned
        // (upstream full-match-or-keep, core:111-118).
        let wrong = BrowserTicketConsume {
            session_id: Some("ses_other"),
            ..matching_consume()
        };
        assert_eq!(store.consume_at(&ticket, &wrong, t0), None);
        assert_eq!(store.len(), 1, "mismatched attempt must not burn the ticket");
        // Missing a bound field also mismatches.
        let missing = BrowserTicketConsume {
            session_id: None,
            ..matching_consume()
        };
        assert_eq!(store.consume_at(&ticket, &missing, t0), None);
        assert_eq!(store.len(), 1);
        // Wrong protocol mismatches too.
        let wrong_protocol = BrowserTicketConsume {
            protocol: Some(2),
            ..matching_consume()
        };
        assert_eq!(store.consume_at(&ticket, &wrong_protocol, t0), None);

        // Full match: consumed once, returns the binding.
        assert_eq!(store.consume_at(&ticket, &matching_consume(), t0), Some(binding));
        assert!(store.is_empty(), "successful consume removes the ticket");
        // Replay and unknown tickets miss.
        assert_eq!(store.consume_at(&ticket, &matching_consume(), t0), None);
        assert_eq!(store.consume_at("never-minted", &matching_consume(), t0), None);

        // Unbound binding accepts any presentation (slice rule for
        // minimally minted tickets; plugin RPC always binds fully).
        let loose = store.mint_at(BrowserTicketBinding::default(), t0).expect("mint loose ticket");
        assert_eq!(
            store.consume_at(&loose, &matching_consume(), t0),
            Some(BrowserTicketBinding::default())
        );

        // The process-wide mint/consume pair round-trips.
        let process_ticket = mint_browser_ticket(bound_ticket_binding()).expect("process mint");
        assert_eq!(
            browser_ticket_store().consume(&process_ticket, &matching_consume()),
            Some(bound_ticket_binding())
        );
        assert_eq!(browser_ticket_store().consume(&process_ticket, &matching_consume()), None);
    }

    #[test]
    fn browser_ticket_store_expiry_injected_clock() {
        // Upstream TTL is 30s (core DEFAULT_TTL, :14): valid at
        // +29s, expired at exactly +30s (`expiresAt <= now`, :106).
        assert_eq!(BROWSER_TUNNEL_TICKET_TTL_SECS, 30);
        let store = BrowserTicketStore::new();
        let t0 = Instant::now();
        let fresh = store.mint_at(bound_ticket_binding(), t0).expect("mint fresh");
        let stale = store.mint_at(bound_ticket_binding(), t0).expect("mint stale");
        assert_eq!(
            store.consume_at(&fresh, &matching_consume(), t0 + Duration::from_secs(29)),
            Some(bound_ticket_binding()),
            "ticket still valid just inside the TTL"
        );
        assert_eq!(
            store.consume_at(&stale, &matching_consume(), t0 + BROWSER_TUNNEL_TICKET_TTL),
            None,
            "ticket expired at the TTL boundary misses"
        );
        assert!(store.is_empty(), "expired ticket is removed on the consume attempt");
    }

    #[test]
    fn browser_ticket_store_revoke_attachment_and_cap() {
        let store = BrowserTicketStore::new();
        let t0 = Instant::now();
        let revoked_a = store.mint_at(bound_ticket_binding(), t0).expect("mint a");
        let revoked_b = store.mint_at(bound_ticket_binding(), t0).expect("mint b");
        let mut other_binding = bound_ticket_binding();
        other_binding.connection_id = Some("conn_2".to_owned());
        let survivor = store.mint_at(other_binding.clone(), t0).expect("mint survivor");
        store.revoke_attachment("ses_1", "conn_1", 7);
        assert_eq!(store.consume_at(&revoked_a, &matching_consume(), t0), None);
        assert_eq!(store.consume_at(&revoked_b, &matching_consume(), t0), None);
        let survivor_consume = BrowserTicketConsume {
            connection_id: Some("conn_2"),
            ..matching_consume()
        };
        assert_eq!(store.consume_at(&survivor, &survivor_consume, t0), Some(other_binding));

        // Pending cap mirrors MAX_PENDING_TICKETS (core:15,85-87);
        // a mint after expiry sweeps instead of refusing.
        let capped = BrowserTicketStore::new();
        for _ in 0..MAX_PENDING_BROWSER_TICKETS {
            assert!(capped.mint_at(BrowserTicketBinding::default(), t0).is_some());
        }
        assert_eq!(capped.mint_at(BrowserTicketBinding::default(), t0), None, "mint at cap fails");
        assert!(
            capped
                .mint_at(
                    BrowserTicketBinding::default(),
                    t0 + BROWSER_TUNNEL_TICKET_TTL + Duration::from_secs(1)
                )
                .is_some(),
            "expired tickets sweep on the next mint"
        );
    }

    // ---- StreamMux echo session (frame-level duplex) ----

    fn mux_replies(outcome: &StreamMuxOutcome) -> Vec<crate::tunnel_mux::Frame> {
        outcome
            .frames
            .iter()
            .map(|bytes| crate::tunnel_mux::decode_frame(bytes).expect("session emits valid frames"))
            .collect()
    }

    fn mux_feed(session: &mut StreamMuxEchoSession, frame: &crate::tunnel_mux::Frame) -> StreamMuxOutcome {
        let bytes = crate::tunnel_mux::encode_frame(frame).expect("test frame encodes");
        session.handle_binary(&bytes)
    }

    fn mux_open(stream_id: u32, initial_window: u32) -> crate::tunnel_mux::Frame {
        crate::tunnel_mux::Frame::Open {
            stream_id,
            host: "127.0.0.1".to_owned(),
            port: 41_234,
            initial_window,
        }
    }

    #[test]
    fn stream_mux_echo_open_data_ping_fin() {
        use crate::tunnel_mux::{DEFAULT_STREAM_WINDOW_BYTES, Frame};
        let mut session = StreamMuxEchoSession::new();

        // OPEN -> OPENED advertising the local receive window
        // (upstream `:470-474`; host/port not connected in this
        // slice — the stream is a local echo loopback).
        let outcome = mux_feed(&mut session, &mux_open(1, 4096));
        assert_eq!(
            mux_replies(&outcome),
            vec![Frame::Opened {
                stream_id: 1,
                initial_window: DEFAULT_STREAM_WINDOW_BYTES,
            }]
        );
        assert_eq!(outcome.close, None);
        assert_eq!(session.active_streams(), 1);

        // DATA [120] echoes verbatim (browser-tunnel.test.ts shape);
        // below the credit batch, so no WINDOW_UPDATE yet.
        let outcome = mux_feed(
            &mut session,
            &Frame::Data {
                stream_id: 1,
                data: vec![120],
            },
        );
        assert_eq!(
            mux_replies(&outcome),
            vec![Frame::Data {
                stream_id: 1,
                data: vec![120],
            }]
        );

        // PING -> PONG with the same token; PONG is ignored.
        let outcome = mux_feed(
            &mut session,
            &Frame::Ping {
                token: [1, 2, 3, 4, 5, 6, 7, 8],
            },
        );
        assert_eq!(
            mux_replies(&outcome),
            vec![Frame::Pong {
                token: [1, 2, 3, 4, 5, 6, 7, 8]
            }]
        );
        let outcome = mux_feed(
            &mut session,
            &Frame::Pong {
                token: [1, 2, 3, 4, 5, 6, 7, 8],
            },
        );
        assert!(outcome.frames.is_empty() && outcome.close.is_none());

        // FIN -> our FIN once the (empty) echo queue drains; both
        // FINs finish and remove the stream, so the id reopens.
        let outcome = mux_feed(&mut session, &Frame::Fin { stream_id: 1 });
        assert_eq!(mux_replies(&outcome), vec![Frame::Fin { stream_id: 1 }]);
        assert_eq!(session.active_streams(), 0);
        let outcome = mux_feed(&mut session, &mux_open(1, 4096));
        assert_eq!(mux_replies(&outcome).len(), 1, "streamID reusable after FIN finish");
    }

    #[test]
    fn stream_mux_echo_window_queueing_and_credit() {
        use crate::tunnel_mux::Frame;
        // Peer send window bounds the echo: 5000 inbound bytes with
        // a 4096 initial window echo 4096 now, the rest after a
        // WINDOW_UPDATE grant (queued under the window, :425-443).
        let mut session = StreamMuxEchoSession::new();
        mux_feed(&mut session, &mux_open(1, 4096));
        let outcome = mux_feed(
            &mut session,
            &Frame::Data {
                stream_id: 1,
                data: vec![0xAB; 5000],
            },
        );
        let replies = mux_replies(&outcome);
        assert_eq!(replies.len(), 1, "only the credited prefix echoes immediately: {replies:?}");
        assert!(matches!(&replies[0], Frame::Data { data, .. } if data.len() == 4096));
        let outcome = mux_feed(&mut session, &Frame::WindowUpdate { stream_id: 1, delta: 1024 });
        let replies = mux_replies(&outcome);
        assert_eq!(replies.len(), 1, "remainder flushes on credit: {replies:?}");
        assert!(matches!(&replies[0], Frame::Data { data, .. } if data.len() == 904));

        // Receive credit: with a 4096 window the batch is 1024, so
        // a 3000-byte DATA (within both windows) echoes and repays
        // a WINDOW_UPDATE of the full consumed delta (:563-569).
        let mut small = StreamMuxEchoSession::with_demux(crate::tunnel_mux::Demux::with_limits(4096, 128));
        let outcome = mux_feed(&mut small, &mux_open(1, 4096));
        assert_eq!(
            mux_replies(&outcome),
            vec![Frame::Opened {
                stream_id: 1,
                initial_window: 4096,
            }]
        );
        let outcome = mux_feed(
            &mut small,
            &Frame::Data {
                stream_id: 1,
                data: vec![7; 3000],
            },
        );
        assert_eq!(
            mux_replies(&outcome),
            vec![
                Frame::Data {
                    stream_id: 1,
                    data: vec![7; 3000],
                },
                Frame::WindowUpdate { stream_id: 1, delta: 3000 },
            ]
        );
    }

    #[test]
    fn stream_mux_echo_reset_and_protocol_failures() {
        use crate::tunnel_mux::{Frame, ResetCode};

        // RESET drops the stream silently; later DATA on the dead
        // id is silently ignored (upstream `:532,601-605`); the id
        // can reopen.
        let mut session = StreamMuxEchoSession::new();
        mux_feed(&mut session, &mux_open(1, 4096));
        let outcome = mux_feed(
            &mut session,
            &Frame::Reset {
                stream_id: 1,
                code: ResetCode::Cancelled,
                reason: "client done".to_owned(),
            },
        );
        assert!(outcome.frames.is_empty() && outcome.close.is_none());
        assert_eq!(session.active_streams(), 0);
        let outcome = mux_feed(
            &mut session,
            &Frame::Data {
                stream_id: 1,
                data: vec![1],
            },
        );
        assert!(outcome.frames.is_empty(), "DATA on unknown stream is silent");
        assert_eq!(mux_replies(&mux_feed(&mut session, &mux_open(1, 4096))).len(), 1);

        // DATA after inbound FIN (echo still queued behind a tiny
        // send window): RESET PROTOCOL_ERROR, stream dropped.
        let mut fin_session = StreamMuxEchoSession::new();
        mux_feed(&mut fin_session, &mux_open(1, 4096));
        mux_feed(
            &mut fin_session,
            &Frame::Data {
                stream_id: 1,
                data: vec![0xCD; 5000],
            },
        );
        let outcome = mux_feed(&mut fin_session, &Frame::Fin { stream_id: 1 });
        assert!(
            outcome.frames.is_empty(),
            "FIN waits behind queued echo: {:?}",
            mux_replies(&outcome)
        );
        let outcome = mux_feed(
            &mut fin_session,
            &Frame::Data {
                stream_id: 1,
                data: vec![9],
            },
        );
        assert_eq!(
            mux_replies(&outcome),
            vec![Frame::Reset {
                stream_id: 1,
                code: ResetCode::ProtocolError,
                reason: "DATA on non-writable stream.".to_owned(),
            }]
        );
        assert_eq!(fin_session.active_streams(), 0);

        // Duplicate OPEN: GOAWAY(PROTOCOL_ERROR) + close 1002
        // (upstream protocolFail `:363-371`); session stays closed.
        let outcome = mux_feed(&mut session, &mux_open(1, 4096));
        assert_eq!(
            mux_replies(&outcome),
            vec![Frame::GoAway {
                code: ResetCode::ProtocolError,
                reason: "Duplicate streamID 1.".to_owned(),
            }]
        );
        assert_eq!(outcome.close, Some((1002, "Duplicate streamID 1.".to_owned())));
        assert!(session.is_closed());
        assert!(mux_feed(&mut session, &mux_open(2, 4096)).frames.is_empty());

        // Client-sent OPENED: GOAWAY + 1002 (`:645-647`).
        let mut opened_session = StreamMuxEchoSession::new();
        let outcome = mux_feed(
            &mut opened_session,
            &Frame::Opened {
                stream_id: 1,
                initial_window: 4096,
            },
        );
        assert_eq!(
            mux_replies(&outcome),
            vec![Frame::GoAway {
                code: ResetCode::ProtocolError,
                reason: "Client may not send OPENED frames.".to_owned(),
            }]
        );
        assert_eq!(outcome.close.as_ref().map(|(code, _)| *code), Some(1002));

        // Text frame: GOAWAY + 1002 (`:610-612`).
        let mut text_session = StreamMuxEchoSession::new();
        let outcome = text_session.handle_text();
        assert_eq!(
            mux_replies(&outcome),
            vec![Frame::GoAway {
                code: ResetCode::ProtocolError,
                reason: "Text WebSocket frames are not permitted on browser stream tunnel.".to_owned(),
            }]
        );
        assert_eq!(outcome.close.as_ref().map(|(code, _)| *code), Some(1002));

        // Undecodable binary: GOAWAY(PROTOCOL_ERROR, wire message)
        // + 1002 (`:614-619`).
        let mut junk_session = StreamMuxEchoSession::new();
        let outcome = junk_session.handle_binary(&[0xEE, 0x01]);
        let replies = mux_replies(&outcome);
        assert!(
            matches!(&replies[..], [Frame::GoAway { code: ResetCode::ProtocolError, reason }] if reason.starts_with("Frame too short")),
            "decode failure GOAWAYs with the wire error: {replies:?}"
        );
        assert_eq!(outcome.close.as_ref().map(|(code, _)| *code), Some(1002));

        // Peer GOAWAY: close 1000 with its reason, no reply frames.
        let mut goaway_session = StreamMuxEchoSession::new();
        let outcome = mux_feed(
            &mut goaway_session,
            &Frame::GoAway {
                code: ResetCode::AttachmentClosed,
                reason: "replaced".to_owned(),
            },
        );
        assert!(outcome.frames.is_empty());
        assert_eq!(outcome.close, Some((1000, "replaced".to_owned())));

        // Stream cap: RESET LIMIT_EXCEEDED, no GOAWAY (`:374-382`).
        let mut capped = StreamMuxEchoSession::with_demux(crate::tunnel_mux::Demux::with_limits(4096, 1));
        mux_feed(&mut capped, &mux_open(1, 4096));
        let outcome = mux_feed(&mut capped, &mux_open(2, 4096));
        assert_eq!(
            mux_replies(&outcome),
            vec![Frame::Reset {
                stream_id: 2,
                code: ResetCode::LimitExceeded,
                reason: "Browser attachment stream limit exceeded.".to_owned(),
            }]
        );
        assert_eq!(outcome.close, None);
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
        link_admitted_with_interval(config, flag_secret, crate::machine_noise::REKEY_INTERVAL)
    }

    fn link_admitted_with_interval(
        config: MachineLinkConfig,
        flag_secret: Option<[u8; 32]>,
        rekey_interval: u64,
    ) -> (MachineLinkResponder, Transport) {
        link_admitted_with_intervals(config, flag_secret, rekey_interval, rekey_interval)
    }

    fn link_admitted_with_intervals(
        config: MachineLinkConfig,
        flag_secret: Option<[u8; 32]>,
        responder_interval: u64,
        worker_interval: u64,
    ) -> (MachineLinkResponder, Transport) {
        let home_pub = config.home_public_key();
        let mut responder = MachineLinkResponder::with_rekey_interval(config, LINK_TEST_NOW, responder_interval).unwrap();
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
        let mut transport = initiator.into_transport_with_rekey_interval(worker_interval).unwrap();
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

    #[test]
    fn link_rekey_at_small_interval_echoes_across_thresholds() {
        // Interval 2 both sides. Counting (welcome included):
        // responder sent — welcome(1), echo1(2: rekey), echo2(3),
        // echo3(4: rekey), echo4(5); worker mirrors on decrypt.
        let (mut responder, mut transport) = link_admitted_with_interval(link_test_config(), Some([42u8; 32]), 2);
        assert_eq!(responder.rekey_interval(), 2);
        let snap = responder.transport_snapshot().unwrap();
        assert_eq!((snap.sent_messages, snap.received_messages), (1, 0), "only the welcome sent");
        assert_eq!(transport.received_messages(), 1, "worker counted the welcome");

        let sealed = frames_encrypt(&mut transport, &link_hello_json(3));
        responder.handle_carrier_message(&sealed).unwrap();
        assert!(responder.is_open());
        assert_eq!(responder.resume_snapshot().unwrap().sent_messages, 1);

        for round in 0..4 {
            let ping = format!(r#"{{"type":"ping","round":{round}}}"#);
            let sealed = frames_encrypt(&mut transport, ping.as_bytes());
            let reply = responder.handle_carrier_message(&sealed).unwrap();
            assert_eq!(reply.send.len(), 1, "echo {round}");
            assert_eq!(
                frames_decrypt(&mut transport, &reply.send[0]),
                ping.as_bytes(),
                "echo {round} across rekey"
            );
        }
        let snap = responder.transport_snapshot().unwrap();
        assert_eq!((snap.sent_messages, snap.received_messages), (5, 5));
        assert_eq!((transport.sent_messages(), transport.received_messages()), (5, 5));
    }

    #[test]
    fn link_rekey_interval_mismatch_desyncs_at_threshold() {
        // Responder rekeys at 2, worker at 3. Counting:
        // welcome resp-sent1/worker-recv1; hello worker-sent1/
        // resp-recv1; echo1 request worker-sent2/resp-recv2
        // (responder rekeys its RECEIVE side), echo1 resp-sent2
        // (rekeys SEND) still reads fine at the worker (recv2,
        // message rode the old key). Echo2 request is worker-
        // sent3 under the old key: responder's rekeyed receive
        // cipher rejects it.
        let (mut responder, mut transport) = link_admitted_with_intervals(link_test_config(), Some([42u8; 32]), 2, 3);
        let sealed = frames_encrypt(&mut transport, &link_hello_json(3));
        responder.handle_carrier_message(&sealed).unwrap();
        let sealed = frames_encrypt(&mut transport, br#"{"type":"ping"}"#);
        let reply = responder.handle_carrier_message(&sealed).unwrap();
        assert_eq!(
            frames_decrypt(&mut transport, &reply.send[0]),
            br#"{"type":"ping"}"#,
            "echo1 precedes worker rekey"
        );
        let sealed = frames_encrypt(&mut transport, br#"{"type":"ping"}"#);
        assert_eq!(
            responder.handle_carrier_message(&sealed),
            Err(MachineLinkRefused),
            "echo2 request under the old key"
        );
        assert!(responder.is_closed());
        assert!(responder.transport_snapshot().is_none(), "failed cipher: no snapshot");
    }

    #[test]
    fn link_frames_resume_mid_message_restores_reassembly() {
        let (mut responder, mut transport) = link_admitted(link_test_config(), Some([42u8; 32]));
        let sealed = frames_encrypt(&mut transport, &link_hello_json(3));
        responder.handle_carrier_message(&sealed).unwrap();
        assert!(responder.is_open());
        assert!(responder.frames_reassembly_snapshot().is_empty());

        // First piece of a two-piece message: tag 1 (MORE) with a
        // full PIECE payload, as `Frames.write` emits.
        let mut first = vec![1u8];
        first.extend_from_slice(&vec![b'A'; LINK_FRAME_PIECE]);
        let sealed = transport.encrypt(&first).unwrap();
        let reply = responder.handle_carrier_message(&sealed).unwrap();
        assert!(reply.send.is_empty(), "mid-message piece gets no reply");
        assert_eq!(responder.frames_reassembly_snapshot().len(), LINK_FRAME_PIECE);
        assert!(responder.resume_snapshot().is_none(), "upstream persist clears mid-message");

        // Capture, drop, restore the demux buffer, then finish.
        let captured = responder.frames_reassembly_snapshot();
        responder.restore_frames_reassembly(Vec::new()).unwrap();
        assert!(responder.frames_reassembly_snapshot().is_empty());
        responder.restore_frames_reassembly(captured).unwrap();

        let mut last = vec![0u8];
        last.extend_from_slice(b"end");
        let sealed = transport.encrypt(&last).unwrap();
        let reply = responder.handle_carrier_message(&sealed).unwrap();
        assert!(responder.frames_reassembly_snapshot().is_empty());
        assert!(responder.resume_snapshot().is_some(), "boundary again after the final piece");
        // Echo of PIECE+3 bytes splits MORE+FINAL; reassemble.
        assert_eq!(reply.send.len(), 2);
        let mut echoed = Vec::new();
        for carrier in &reply.send {
            let frame = transport.decrypt(carrier).unwrap();
            echoed.extend_from_slice(&frame[1..]);
        }
        assert_eq!(echoed.len(), LINK_FRAME_PIECE + 3);
        assert!(echoed[..LINK_FRAME_PIECE].iter().all(|b| *b == b'A'));
        assert_eq!(&echoed[LINK_FRAME_PIECE..], b"end");
    }

    #[test]
    fn link_resume_snapshot_boundary_and_live_transport_resume() {
        let (mut responder, mut transport) = link_admitted(link_test_config(), Some([42u8; 32]));
        assert!(responder.resume_snapshot().is_none(), "no hello yet: nothing resumable");
        let sealed = frames_encrypt(&mut transport, &link_hello_json(3));
        responder.handle_carrier_message(&sealed).unwrap();
        let sealed = frames_encrypt(&mut transport, br#"{"type":"ping"}"#);
        let reply = responder.handle_carrier_message(&sealed).unwrap();
        assert_eq!(frames_decrypt(&mut transport, &reply.send[0]), br#"{"type":"ping"}"#);

        let snapshot = responder.resume_snapshot().expect("at a boundary, past hello");
        assert_eq!(snapshot.machine, "ws1");
        assert_eq!(snapshot.hello.protocol, 3);
        assert_eq!(snapshot.worker_key, Some(Identity::from_seed_array([7u8; 32]).public_key()));
        // welcome + echo sent; hello + ping received.
        assert_eq!((snapshot.sent_messages, snapshot.received_messages), (2, 2));
        assert_eq!((snapshot.send_nonce, snapshot.receive_nonce), (2, 2));

        // The live transport moved into resume matches the snapshot.
        let live = responder.transport.take().expect("transport");
        let mut resumed = MachineLinkResponder::resume(link_test_config(), snapshot, live).unwrap();
        assert!(resumed.is_open());
        assert_eq!(resumed.machine(), Some("ws1"));
        assert_eq!(resumed.hello().map(|h| h.protocol), Some(3));
        let sealed = frames_encrypt(&mut transport, br#"{"type":"ping2"}"#);
        let reply = resumed.handle_carrier_message(&sealed).unwrap();
        assert_eq!(frames_decrypt(&mut transport, &reply.send[0]), br#"{"type":"ping2"}"#);
        let after = resumed.resume_snapshot().unwrap();
        assert_eq!((after.sent_messages, after.received_messages), (3, 3));

        // Tamper check on a fresh admitted pair.
        let (mut responder2, mut transport2) = link_admitted(link_test_config(), Some([42u8; 32]));
        let sealed = frames_encrypt(&mut transport2, &link_hello_json(3));
        responder2.handle_carrier_message(&sealed).unwrap();
        let mut bad = responder2.resume_snapshot().unwrap();
        bad.rekey_interval = 7;
        let live2 = responder2.transport.take().expect("transport");
        assert_eq!(
            MachineLinkResponder::resume(link_test_config(), bad, live2).map(|_| ()),
            Err(MachineLinkRefused)
        );
    }
}
