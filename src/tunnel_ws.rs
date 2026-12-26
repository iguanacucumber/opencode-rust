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
//!   longer on the browser-tunnel socket path. The browser plugin
//!   RPC behind the socket is the Rust-alone `tunnel.*` surface in
//!   `routes_misc::rpc_call` (ticket registration, grants, legacy
//!   relays); the JS plugin host itself is not run.
//! - Browser-tunnel ticket gating is pre-upgrade and route-owned:
//!   `browser_tunnel` in `routes_misc.rs` classifies the
//!   `x-opencode-browser-ticket` header with [`browser_tunnel_gate`]
//!   before any `101`, after atomically consuming the ticket from
//!   the process-wide [`BrowserTicketStore`] (upstream gateway
//!   `core/src/experimental/browser-tunnel.ts:80-133`: 32-byte
//!   base64url tickets, 30s TTL (`DEFAULT_TTL`, `:14`), full-match-
//!   or-keep binding check, delete-on-success). Minting is
//!   `pub(crate)` only ([`mint_browser_ticket`] for direct tickets,
//!   [`register_attachment`] for parked attachments); the HTTP
//!   caller is the `experimental.browser` `tunnel.ticket` RPC in
//!   `routes_misc::rpc_call` (no HTTP mint route, upstream has none
//!   either), so black-box callers still only ever see refusals
//!   (`401` no ticket/no credentials, `403` handler-side /
//!   consume-miss, mirroring
//!   `handlers/experimental/browser-tunnel.ts:166-193`). A consumed
//!   ticket whose binding matches a registered attachment
//!   ([`BrowserAttachmentRegistry`], parked by session+connection)
//!   hands the socket to the egress mux
//!   ([`browser_tunnel_ws_egress`]): OPEN connects real TCP under
//!   the egress policy below and bridges DATA/FIN. A consumed
//!   ticket with no registration keeps the
//!   [`StreamMuxEchoSession`] test seam (OPEN→OPENED, DATA echoed
//!   under window/credit accounting over
//!   [`crate::tunnel_mux::Demux`]) — upstream never upgrades
//!   without an attachment, but in-crate direct mints are the only
//!   ticket source today, so echo stays documented behaviour for
//!   that seam rather than a black-box path. The older
//!   caller-shaped [`ticket_gate`] / [`browser_tunnel_ws_gated`] /
//!   [`machine_link_ws_gated`] helpers (post-upgrade `4403` close
//!   on a present-but-invalid ticket) remain for the machine-link
//!   slice; they are not the browser tunnel route's gate.

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};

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

/// Stream capability advertised in the `attached` control when the
/// stream tunnel is enabled (`tunnel-host.ts:8`
/// `STREAM_CAPABILITY = "tunnel.ws.v1"`).
#[allow(dead_code)]
pub(crate) const STREAM_CAPABILITY: &str = "tunnel.ws.v1";
/// Browser tunnel upgrade path (`tunnel-host.ts:9`
/// `BROWSER_TUNNEL_PATH`).
#[allow(dead_code)]
#[allow(dead_code)] // ticket-response shape for the future RPC caller
pub(crate) const BROWSER_TUNNEL_PATH: &str = "/api/experimental/browser/tunnel";
/// WebSocket close code when an attachment closes normally
/// (`tunnel-host.ts:10` `CLOSE_ATTACHMENT_CLOSED = 4001`).
pub(crate) const CLOSE_ATTACHMENT_CLOSED: u16 = 4001;
/// WebSocket close code when an attachment is replaced by a newer
/// registration for the same session (`tunnel-host.ts:11`
/// `CLOSE_ATTACHMENT_REPLACED = 4002`; reason `"replaced"`,
/// `connection.ts:168-173`).
#[allow(dead_code)] // used on the register path (future RPC caller in bin)
pub(crate) const CLOSE_ATTACHMENT_REPLACED: u16 = 4002;
/// Bus event type for browser RPC control events (upstream
/// `rpc.ts:188-193`: `` `rpc.${definition.id}.${name}` `` with
/// definition id `experimental.browser`, event `control`,
/// `plugin-browser/src/rpc.ts:750,780`). The `Control` union
/// (`rpc.ts:733-748`) has exactly `attached` / `command` /
/// `cancel` — there is no `detached` control type upstream.
pub(crate) const BROWSER_CONTROL_EVENT_TYPE: &str = "rpc.experimental.browser.control";

/// Data payload for the `attached` browser control event
/// (`rpc.ts:734-739`): `{type:"attached", connectionID, version:4}`
/// plus `capabilities:["tunnel.ws.v1"]` iff the stream tunnel is
/// enabled for this attachment (`connection.ts:183-190` injects
/// the capability only for a live stream-enabled attachment).
/// Published by the `routes_misc` handler wrapper (the registry
/// itself stays transport-local and bus-free); upstream emits it
/// from the plugin `attach` RPC once permissions sync
/// (`machine.ts:306`), which is the remaining RPC caller.
#[must_use]
pub(crate) fn browser_control_attached_data(connection_id: &str, stream_enabled: bool) -> Value {
    if stream_enabled {
        json!({
            "type": "attached",
            "connectionID": connection_id,
            "version": 4,
            "capabilities": [STREAM_CAPABILITY],
        })
    } else {
        json!({
            "type": "attached",
            "connectionID": connection_id,
            "version": 4,
        })
    }
}

/// One pending mux-close instruction for a live
/// [`BrowserAttachment`]: close the mux session identified by
/// `token` with this WebSocket code/reason (upstream mux
/// `close(code, reason)`, `stream-mux.ts:687-703`: best-effort
/// GOAWAY(ATTACHMENT_CLOSED) then WS close with `code`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MuxCloseSignal {
    pub(crate) token: u64,
    pub(crate) code: u16,
    pub(crate) reason: String,
}

/// A parked browser attachment: the transport-local owner for one
/// `(sessionID, connectionID)` pair. Mirrors the ownership half of
/// upstream's plugin `Attachment` (`connection.ts:20-33`): the
/// binding (incl. generation/attempt), the live server mux
/// (`stream`, `:30`), and disposal. Parking is by
/// session+connection key; a new registration for the same pair
/// replaces this one (see [`BrowserAttachmentRegistry::register`]).
/// One legacy `tunnel.open` TCP connection (`tunnel.ts:15-197`):
/// split halves behind async locks so concurrent RPC read/write
/// calls do not fight over one `std` guard held across `await`.
pub(crate) struct LegacyTunnel {
    read_half: tokio::sync::Mutex<tokio::net::tcp::OwnedReadHalf>,
    write_half: tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>,
    write_ended: AtomicBool,
}

/// Removes a legacy tunnel slot if `open_legacy_tunnel` is cancelled before
/// the connection is committed.
struct TunnelReservation<'a> {
    tunnels: &'a Mutex<HashMap<String, Option<Arc<LegacyTunnel>>>>,
    id: String,
    armed: bool,
}

impl Drop for TunnelReservation<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.tunnels.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        }
    }
}

pub(crate) struct BrowserAttachment {
    binding: BrowserTicketBinding,
    /// Snapshot of `experimental.browser_stream_tunnel` at
    /// registration (`connection.ts:277-292` snaps `streamEnabled`
    /// + policy per attachment). Gates ticket/grant and selects
    /// legacy policy-checked vs plain connects.
    stream_enabled: bool,
    /// Egress grants (`egress-policy.ts:110-119,195-219`): normalized
    /// host -> granted ports for this attachment only.
    grants: Mutex<HashMap<String, HashSet<u16>>>,
    /// Legacy tunnels by id; `None` is a claimed slot still
    /// connecting (`tunnel-machine.ts:9-14`, cap 64).
    tunnels: Mutex<HashMap<String, Option<Arc<LegacyTunnel>>>>,
    close_tx: watch::Sender<Option<MuxCloseSignal>>,
    current_mux: Mutex<Option<u64>>,
    next_mux_token: AtomicU64,
    attached_emitted: AtomicBool,
    registry: Mutex<Option<Weak<BrowserAttachmentRegistry>>>,
    /// Published browser state (`state` RPC, `rpc.ts:758`;
    /// upstream machine `browserState`, `machine.ts:44,301,465-473`):
    /// starts `{tabs:[],focusedTabID:null}` at attach, replaced
    /// wholesale by each accepted `state` publish for this
    /// attachment. Stored here and replayed to no one else —
    /// upstream reads it only server-side (`selectConnection`,
    /// `machine.ts:667`); a replacement attachment starts empty.
    browser_state: Mutex<Value>,
    /// Parked server->plugin commands by requestID (upstream
    /// machine `pending` map, `machine.ts:45,344-359`): stored by
    /// `request.started`, fetched via the `command` RPC
    /// (`selectPendingCommand`, `machine.ts:623-635` — a peek, the
    /// entry survives until `result` settles it).
    pending_commands: Mutex<HashMap<String, Value>>,
    /// Settled outcomes by requestID (`result` RPC, `rpc.ts:760`):
    /// upstream settles the in-process tool Deferred
    /// (`connection.ts:201-210`); with no tool host the outcome is
    /// parked here so correlation stays observable in-crate.
    settled_results: Mutex<HashMap<String, Value>>,
    /// Parked `attach` RPC outcome (`closed`/`replaced`,
    /// `rpc.ts:753-755`): first resolution wins, mirroring the
    /// one-shot `closed` Deferred (`connection.ts:24,176-179`).
    attach_outcome_tx: watch::Sender<Option<&'static str>>,
    /// Kept-alive receiver: `watch::send` drops the value when
    /// no receiver exists, so one lives on the attachment and
    /// `wait_attach_closed` clones it.
    attach_outcome_rx: Mutex<watch::Receiver<Option<&'static str>>>,
}

impl std::fmt::Debug for BrowserAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserAttachment")
            .field("binding", &self.binding)
            .field("current_mux", &self.current_mux.lock().unwrap_or_else(|e| e.into_inner()))
            .finish_non_exhaustive()
    }
}

impl BrowserAttachment {
    #[allow(dead_code)] // constructed by the registry register path
    fn new(binding: BrowserTicketBinding, stream_enabled: bool) -> Self {
        let (close_tx, _) = watch::channel(None);
        let (attach_outcome_tx, attach_outcome_rx) = watch::channel(None);
        Self {
            binding,
            stream_enabled,
            grants: Mutex::new(HashMap::new()),
            tunnels: Mutex::new(HashMap::new()),
            close_tx,
            current_mux: Mutex::new(None),
            next_mux_token: AtomicU64::new(0),
            attached_emitted: AtomicBool::new(false),
            registry: Mutex::new(None),
            browser_state: Mutex::new(json!({"tabs": [], "focusedTabID": null})),
            pending_commands: Mutex::new(HashMap::new()),
            settled_results: Mutex::new(HashMap::new()),
            attach_outcome_tx,
            attach_outcome_rx: Mutex::new(attach_outcome_rx),
        }
    }

    /// Cap on parked commands per attachment (bounded queue; the
    /// legacy-tunnel cap is 64, `tunnel-machine.ts:6`).
    const MAX_PENDING_COMMANDS: usize = 64;

    /// Current published browser state (see field docs).
    #[allow(dead_code)] // read side is in-crate/test only (no wire GET upstream)
    #[must_use]
    pub(crate) fn browser_state(&self) -> Value {
        self.browser_state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replace the published browser state (`state.updated`,
    /// `machine.ts:465-473`): caller validated it upstream-shaped.
    pub(crate) fn set_browser_state(&self, state: Value) {
        *self.browser_state.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }

    /// Park a command for `request_id` (`request.started`,
    /// `machine.ts:344-359`). `false` when the bounded queue is
    /// full or the requestID is already pending (upstream ignores
    /// a duplicate start, `machine.ts:345`).
    pub(crate) fn park_command(&self, request_id: &str, command: Value) -> bool {
        let mut pending = self.pending_commands.lock().unwrap_or_else(|e| e.into_inner());
        if pending.len() >= Self::MAX_PENDING_COMMANDS || pending.contains_key(request_id) {
            return false;
        }
        pending.insert(request_id.to_owned(), command);
        true
    }

    /// The parked command for `request_id`, if any — a peek
    /// (`selectPendingCommand`); settling removes it.
    #[must_use]
    pub(crate) fn pending_command(&self, request_id: &str) -> Option<Value> {
        self.pending_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(request_id)
            .cloned()
    }

    /// Settle `request_id` with `outcome` (`request.settled`,
    /// `machine.ts:361-374,475-513`): drops the pending command
    /// and parks the outcome. `false` when nothing was pending
    /// (upstream no-ops the settle but the RPC still succeeds).
    pub(crate) fn settle_command(&self, request_id: &str, outcome: Value) -> bool {
        let was_pending = self
            .pending_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(request_id)
            .is_some();
        self.settled_results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request_id.to_owned(), outcome);
        was_pending
    }

    /// The parked settled outcome for `request_id`, if any.
    #[allow(dead_code)] // read side is in-crate/test only (upstream settles a Deferred)
    #[must_use]
    pub(crate) fn settled_result(&self, request_id: &str) -> Option<Value> {
        self.settled_results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(request_id)
            .cloned()
    }

    /// Resolve the parked `attach` RPC: first outcome wins
    /// (`closed` on detach, `replaced` on supersession).
    pub(crate) fn resolve_attach(&self, outcome: &'static str) {
        let already = self.attach_outcome_tx.borrow().is_some();
        if !already {
            let _ = self.attach_outcome_tx.send(Some(outcome));
        }
    }

    /// Parked `attach` outcome so far, if resolved.
    #[must_use]
    pub(crate) fn attach_outcome(&self) -> Option<&'static str> {
        *self.attach_outcome_tx.borrow()
    }

    /// Wait for the parked `attach` RPC to resolve (`closed` /
    /// `replaced`; a dropped sender collapses to `closed`).
    pub(crate) async fn wait_attach_closed(&self) -> &'static str {
        let mut rx = self.attach_outcome_rx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        loop {
            if let Some(outcome) = *rx.borrow() {
                return outcome;
            }
            if rx.changed().await.is_err() {
                return "closed";
            }
        }
    }

    /// The binding this attachment was registered (and its tickets
    /// minted) for.
    #[must_use]
    pub(crate) fn binding(&self) -> &BrowserTicketBinding {
        &self.binding
    }

    /// Snapshotted stream-tunnel enablement for this attachment.
    #[must_use]
    pub(crate) fn stream_enabled(&self) -> bool {
        self.stream_enabled
    }

    /// Grant this attachment egress to `host:port` (+ `extra_ports`),
    /// mirroring `EgressPolicy.makePolicy().grant`
    /// (`egress-policy.ts:195-219`): metadata hosts/addresses and
    /// protected ports are refused with upstream's exact messages.
    /// Legacy connects honour grants (see
    /// [`Self::open_legacy_tunnel`]); the WS mux path evaluates its
    /// pre-grant policy snapshot (documented remaining work).
    pub(crate) fn grant(&self, host: &str, port: u16, extra_ports: &[u16]) -> Result<(), String> {
        let normalized = normalize_egress_host(host);
        if normalized.is_empty() || is_metadata_host(&normalized) {
            return Err(format!("Cannot grant reserved metadata host: {host}"));
        }
        if let Some(literal) = parse_ip_literal(&normalized) {
            let cls = classify_ip(literal);
            if matches!(cls, EgressAddressClass::Metadata | EgressAddressClass::Reserved) {
                return Err(format!("Cannot grant reserved address: {host}"));
            }
        }
        for candidate in std::iter::once(port).chain(extra_ports.iter().copied()) {
            if candidate == 0 {
                return Err(format!("Invalid port in grant: {candidate}"));
            }
            if is_reserved_port(candidate) {
                return Err(format!("Cannot grant protected management port {candidate}."));
            }
        }
        let mut grants = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        let entry = grants.entry(normalized).or_default();
        entry.insert(port);
        entry.extend(extra_ports.iter().copied());
        Ok(())
    }

    fn grants_snapshot(&self) -> HashMap<String, HashSet<u16>> {
        self.grants.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Whether `host:port` is granted to this attachment.
    #[allow(dead_code)] // exercised by tests / grant RPC path
    #[must_use]
    pub(crate) fn is_granted(&self, host: &str, port: u16) -> bool {
        grants_allow(&self.grants_snapshot(), host, port)
    }

    /// Open a legacy tunnel (`tunnel.ts:31-113`): plain TCP when the
    /// stream tunnel is disabled (pre-PR behaviour, `:36-78`),
    /// policy-checked egress (grants honoured) when enabled.
    /// Returns the opaque tunnel id (`crypto.randomUUID()` upstream).
    pub(crate) async fn open_legacy_tunnel(&self, host: &str, port: u16) -> Result<String, String> {
        /// `MAX_TUNNELS` (`tunnel-machine.ts:6`).
        const MAX_LEGACY_TUNNELS: usize = 64;
        let id = random_tunnel_id();
        {
            let mut tunnels = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
            if tunnels.len() >= MAX_LEGACY_TUNNELS {
                return Err(format!("Browser attachment has reached its {MAX_LEGACY_TUNNELS}-connection limit."));
            }
            tunnels.insert(id.clone(), None);
        }
        let mut reservation = TunnelReservation {
            tunnels: &self.tunnels,
            id: id.clone(),
            armed: true,
        };
        let connected = if self.stream_enabled {
            egress_connect_with_grants(host, port, &self.grants_snapshot())
                .await
                .map_err(|error| error.to_string())
        } else {
            match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect((host, port))).await {
                Ok(Ok(stream)) => Ok(stream),
                Ok(Err(error)) => Err(error.to_string()),
                Err(_) => Err("Browser tunnel target connection timed out.".to_owned()),
            }
        };
        let tcp = match connected {
            Ok(tcp) => tcp,
            Err(message) => return Err(message),
        };
        reservation.armed = false;
        let (read_half, write_half) = tcp.into_split();
        let tunnel = Arc::new(LegacyTunnel {
            read_half: tokio::sync::Mutex::new(read_half),
            write_half: tokio::sync::Mutex::new(write_half),
            write_ended: AtomicBool::new(false),
        });
        self.tunnels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), Some(tunnel));
        reservation.armed = false;
        Ok(id)
    }

    fn legacy_tunnel(&self, tunnel_id: &str) -> Option<Arc<LegacyTunnel>> {
        self.tunnels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(tunnel_id)
            .and_then(Clone::clone)
    }

    /// One legacy read of up to 64 KiB (`TUNNEL_CHUNK_BYTES`,
    /// `rpc.ts:70`; `tunnel.ts:114-153`): `(bytes, eof)`. EOF evicts
    /// the tunnel; unknown/closed ids fail `closed or unknown`.
    pub(crate) async fn read_legacy_tunnel(&self, tunnel_id: &str) -> Result<(Vec<u8>, bool), String> {
        let Some(tunnel) = self.legacy_tunnel(tunnel_id) else {
            return Err("Browser tunnel is closed or unknown.".to_owned());
        };
        let mut buf = vec![0u8; 64 * 1024];
        let mut half = tunnel.read_half.lock().await;
        match half.read(&mut buf).await {
            Ok(0) => {
                self.close_legacy_tunnel(tunnel_id);
                Ok((Vec::new(), true))
            }
            Ok(n) => {
                buf.truncate(n);
                Ok((buf, false))
            }
            Err(error) => {
                self.close_legacy_tunnel(tunnel_id);
                Err(error.to_string())
            }
        }
    }

    /// One legacy write (`tunnel.ts:154-191`); `end` half-closes
    /// after the bytes. Unknown/ended tunnels fail `not writable`.
    pub(crate) async fn write_legacy_tunnel(&self, tunnel_id: &str, data: &[u8], end: bool) -> Result<(), String> {
        let Some(tunnel) = self.legacy_tunnel(tunnel_id) else {
            return Err("Browser tunnel is not writable.".to_owned());
        };
        if tunnel.write_ended.load(Ordering::SeqCst) {
            return Err("Browser tunnel is not writable.".to_owned());
        }
        let mut half = tunnel.write_half.lock().await;
        if let Err(error) = half.write_all(data).await {
            drop(half);
            self.close_legacy_tunnel(tunnel_id);
            return Err(error.to_string());
        }
        if end {
            if let Err(error) = half.shutdown().await {
                drop(half);
                self.close_legacy_tunnel(tunnel_id);
                return Err(error.to_string());
            }
            tunnel.write_ended.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Close a legacy tunnel (`tunnel.ts:192`): idempotent, unknown
    /// ids are a no-op success upstream.
    pub(crate) fn close_legacy_tunnel(&self, tunnel_id: &str) {
        self.tunnels.lock().unwrap_or_else(|e| e.into_inner()).remove(tunnel_id);
    }

    fn dispose_legacy_tunnels(&self) {
        self.tunnels.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    #[allow(dead_code)] // register path
    fn set_registry(&self, registry: &Arc<BrowserAttachmentRegistry>) {
        *self.registry.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(registry));
    }

    /// Claim the live-mux slot for a newly upgraded socket and
    /// return its token plus the close-signal receiver. A previous
    /// live mux for this attachment is superseded: signalled to
    /// close `4001 "superseded"` (upstream `onUpgrade` previous-mux
    /// close, `connection.ts:379-383`).
    pub(crate) fn attach_mux(&self) -> (u64, watch::Receiver<Option<MuxCloseSignal>>) {
        let token = self.next_mux_token();
        let receiver = self
            .attach_mux_with_token(token)
            .expect("freshly minted token always wins the slot");
        (token, receiver)
    }

    /// Mint the next mux token. Callers assign this at HTTP handler
    /// entry (before upgrade), so token order matches upgrade order
    /// even when post-upgrade handler tasks are scheduled out of
    /// order — the supersede decision is then deterministic.
    pub(crate) fn next_mux_token(&self) -> u64 {
        self.next_mux_token.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Claim the live-mux slot for a pre-assigned `token`. Returns
    /// `None` when a NEWER mux is already live (this socket is the
    /// stale one and must self-supersede with 4001); otherwise takes
    /// the slot and supersedes any prior live mux.
    pub(crate) fn attach_mux_with_token(&self, token: u64) -> Option<watch::Receiver<Option<MuxCloseSignal>>> {
        let receiver = self.close_tx.subscribe();
        let prior = {
            let mut guard = self.current_mux.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_some_and(|live| live > token) {
                return None;
            }
            let prior = *guard;
            *guard = Some(token);
            prior
        };
        if prior.is_some_and(|prior| prior != token) {
            self.signal_close(prior.unwrap(), CLOSE_ATTACHMENT_CLOSED, "superseded");
        }
        Some(receiver)
    }

    /// Token of the live mux session, if any.
    #[allow(dead_code)] // register/unregister paths
    #[must_use]
    pub(crate) fn current_mux_token(&self) -> Option<u64> {
        *self.current_mux.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Clear the live-mux slot if it still holds `token`; returns
    /// whether it did.
    pub(crate) fn detach_mux(&self, token: u64) -> bool {
        let mut guard = self.current_mux.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == Some(token) {
            *guard = None;
            true
        } else {
            false
        }
    }

    /// Ask the mux session `token` to close with `code`/`reason`.
    /// Level-triggered (`watch`), so a signal sent just before the
    /// loop starts selecting is not lost.
    pub(crate) fn signal_close(&self, token: u64, code: u16, reason: &str) {
        let _ = self.close_tx.send(Some(MuxCloseSignal {
            token,
            code,
            reason: reason.to_owned(),
        }));
    }

    /// Whether the `attached` control for this attachment has been
    /// emitted yet; first caller wins (exactly-once per
    /// registration, so a re-upgraded socket does not re-emit).
    pub(crate) fn take_attached_emission(&self) -> bool {
        !self.attached_emitted.swap(true, Ordering::SeqCst)
    }

    /// A mux session ended. Natural ends (peer disconnect, GOAWAY,
    /// protocol failure) unregister the attachment — revoke its
    /// tickets and drop the registry entry — mirroring upstream
    /// mux-closed → `attach.closed` dispatch
    /// (`connection.ts:384-400`). Signal-driven ends (replaced /
    /// superseded / closed) only clear the mux slot: the registry
    /// already replaced or is replacing this entry. Delegates to
    /// the owning registry when it is still alive.
    pub(crate) fn mux_detached(self: &Arc<Self>, token: u64, natural: bool) {
        let owner = self
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(Weak::upgrade);
        match owner {
            Some(registry) => registry.mux_detached(self, token, natural),
            None => {
                self.detach_mux(token);
            }
        }
    }
}

fn browser_registry_key(session_id: &str, connection_id: &str) -> String {
    format!("{session_id}\0{connection_id}")
}

/// Registry of parked browser attachments keyed by
/// `(sessionID, connectionID)`, paired with the ticket store its
/// registrations mint into. Transport-local by design: it holds no
/// event bus (the `routes_misc` wrapper publishes control events),
/// no sessions, and no RPC state — the plugin-RPC `attach` caller
/// (remaining work) will park here.
pub(crate) struct BrowserAttachmentRegistry {
    store: Arc<BrowserTicketStore>,
    inner: Mutex<HashMap<String, Arc<BrowserAttachment>>>,
    /// Commands parked before any attachment registered for the
    /// `(session, connection)` pair, by requestID. Upstream a
    /// `request.started` with no attached connection settles
    /// disconnected-before-dispatch (`machine.ts:177-187`); with
    /// no in-process tool host the Rust-alone parking queue holds
    /// them until the pair attaches, then the `routes_misc`
    /// wrapper drains + emits their `command` controls.
    parked_commands: Mutex<HashMap<String, HashMap<String, Value>>>,
    /// Monotonic per-(session,connection) generation allocator
    /// (`BrowserMachine.selectNextAttempt`, `machine.ts:601-603`):
    /// never reset by unregister, so a re-registration can never
    /// reuse a revoked attachment's generation.
    last_generation: Mutex<HashMap<String, u64>>,
}

impl BrowserAttachmentRegistry {
    /// A registry minting into `store`.
    #[must_use]
    pub(crate) fn new(store: Arc<BrowserTicketStore>) -> Self {
        Self {
            store,
            inner: Mutex::new(HashMap::new()),
            parked_commands: Mutex::new(HashMap::new()),
            last_generation: Mutex::new(HashMap::new()),
        }
    }

    /// The ticket store registrations mint into (and replacement /
    /// unregister revoke from).
    #[allow(dead_code)] // register path / tests
    #[must_use]
    pub(crate) fn ticket_store(&self) -> &Arc<BrowserTicketStore> {
        &self.store
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<BrowserAttachment>>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Park an attachment for `binding` and mint its first ticket
    /// into the store; returns the ticket (`None` when the binding
    /// lacks session/connection keys or the store is at its
    /// pending cap — the attachment stays parked either way, as
    /// upstream parks before ticket issue, `connection.ts:293-311`).
    ///
    /// Replacement: registering the same session+connection
    /// revokes the prior attachment's outstanding tickets
    /// (upstream `revokeAttachment`, `core/...:124-133`, called by
    /// `connection.ts:163-167` on close-attachment) and closes its
    /// live mux with `4002 "replaced"`
    /// (`connection.ts:168-173`, `stream-mux.ts:687-703`). Revoke
    /// runs before the new mint so a same-generation
    /// re-registration cannot revoke its own fresh ticket.
    #[allow(dead_code)] // called via register_attachment (direct-mint/test seam)
    pub(crate) fn register(self: &Arc<Self>, binding: BrowserTicketBinding) -> Option<String> {
        self.register_with_options(binding, true)
    }

    /// Like [`Self::register`], snapshotting `stream_enabled`
    /// (`connection.ts:277-292`) onto the parked attachment.
    pub(crate) fn register_with_options(self: &Arc<Self>, binding: BrowserTicketBinding, stream_enabled: bool) -> Option<String> {
        let (Some(session_id), Some(connection_id)) = (binding.session_id.clone(), binding.connection_id.clone()) else {
            return None;
        };
        let attachment = Arc::new(BrowserAttachment::new(binding.clone(), stream_enabled));
        attachment.set_registry(self);
        let prior = {
            let mut guard = self.lock();
            guard.insert(browser_registry_key(&session_id, &connection_id), Arc::clone(&attachment))
        };
        if let Some(prior) = prior {
            if let (Some(session), Some(connection)) = (prior.binding.session_id.as_deref(), prior.binding.connection_id.as_deref()) {
                self.store.revoke_attachment(session, connection, prior.binding.generation);
            }
            prior.dispose_legacy_tunnels();
            prior.resolve_attach("replaced");
            if let Some(token) = prior.current_mux_token() {
                prior.signal_close(token, CLOSE_ATTACHMENT_REPLACED, "replaced");
            }
        }
        self.store.mint(binding)
    }

    /// Park an attachment for the `attach` RPC (`connection.ts:268-327`):
    /// like [`Self::register_with_options`] but **no ticket is
    /// minted** (upstream `tunnel.ticket` mints per live
    /// attachment; `attach` only registers + parks), and
    /// replacement is **per session** — upstream keeps one live
    /// attachment per session (`machine.ts:236-269`: a new
    /// `attach.started` closes the prior attempt `replaced`
    /// whatever its connectionID), so every parked attachment
    /// for `binding.session_id` is superseded: tickets revoked,
    /// legacy tunnels disposed, live mux closed `4002
    /// "replaced"`, parked `attach` resolved `"replaced"`, and
    /// that pair's pre-attachment command queue dropped.
    /// `None` only for an unbound binding (no session/connection).
    pub(crate) fn park_attachment(self: &Arc<Self>, binding: BrowserTicketBinding, stream_enabled: bool) -> Option<Arc<BrowserAttachment>> {
        let (session_id, connection_id) = (binding.session_id.clone()?, binding.connection_id.clone()?);
        let attachment = Arc::new(BrowserAttachment::new(binding, stream_enabled));
        attachment.set_registry(self);
        let priors: Vec<Arc<BrowserAttachment>> = {
            let mut guard = self.lock();
            let priors: Vec<Arc<BrowserAttachment>> = guard
                .values()
                .filter(|existing| existing.binding.session_id.as_deref() == Some(session_id.as_str()))
                .cloned()
                .collect();
            for prior in &priors {
                if let Some(connection) = prior.binding.connection_id.as_deref() {
                    guard.remove(&browser_registry_key(&session_id, connection));
                }
            }
            guard.insert(browser_registry_key(&session_id, &connection_id), Arc::clone(&attachment));
            priors
        };
        for prior in priors {
            if let (Some(session), Some(connection)) = (prior.binding.session_id.as_deref(), prior.binding.connection_id.as_deref()) {
                self.store.revoke_attachment(session, connection, prior.binding.generation);
                self.parked_commands
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&browser_registry_key(session, connection));
            }
            prior.dispose_legacy_tunnels();
            prior.resolve_attach("replaced");
            if let Some(token) = prior.current_mux_token() {
                prior.signal_close(token, CLOSE_ATTACHMENT_REPLACED, "replaced");
            }
        }
        Some(attachment)
    }

    /// Park `command` for `(session, connection)` **before** any
    /// attachment registered there (see field docs). `false`
    /// when the bounded per-pair queue is full.
    pub(crate) fn park_command(&self, session_id: &str, connection_id: &str, request_id: &str, command: Value) -> bool {
        const MAX_PARKED_PER_PAIR: usize = 64;
        let mut queue = self.parked_commands.lock().unwrap_or_else(|e| e.into_inner());
        let entry = queue.entry(browser_registry_key(session_id, connection_id)).or_default();
        if entry.len() >= MAX_PARKED_PER_PAIR {
            return false;
        }
        entry.insert(request_id.to_owned(), command);
        true
    }

    /// Drain the pre-attachment queue for `(session, connection)`
    /// (sorted by requestID for deterministic delivery).
    pub(crate) fn drain_parked_commands(&self, session_id: &str, connection_id: &str) -> Vec<(String, Value)> {
        let drained = self
            .parked_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&browser_registry_key(session_id, connection_id))
            .unwrap_or_default();
        let mut drained: Vec<(String, Value)> = drained.into_iter().collect();
        drained.sort_by(|a, b| a.0.cmp(&b.0));
        drained
    }

    /// Drop the attachment for `(session, connection, generation)`
    /// (no-op when absent or generation-stale), revoke its
    /// outstanding tickets, and close its live mux `4001 "closed"`
    /// (upstream close-attachment outcome `closed`,
    /// `connection.ts:168-173`).
    #[allow(dead_code)] // called via unregister_attachment (future RPC caller in bin)
    pub(crate) fn unregister(&self, session_id: &str, connection_id: &str, generation: u64) {
        let key = browser_registry_key(session_id, connection_id);
        let removed = {
            let mut guard = self.lock();
            match guard.get(&key) {
                Some(attachment) if attachment.binding.generation == generation => guard.remove(&key),
                _ => None,
            }
        };
        let Some(attachment) = removed else {
            return;
        };
        self.store.revoke_attachment(session_id, connection_id, generation);
        attachment.dispose_legacy_tunnels();
        attachment.resolve_attach("closed");
        self.parked_commands.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        if let Some(token) = attachment.current_mux_token() {
            attachment.signal_close(token, CLOSE_ATTACHMENT_CLOSED, "closed");
        }
    }

    /// The registered attachment a consumed ticket binding belongs
    /// to: session+connection+ generation must match a parked
    /// entry. `None` for unbound/loose bindings — those stay on
    /// the echo test seam (see module docs).
    #[must_use]
    pub(crate) fn lookup_for_binding(&self, binding: &BrowserTicketBinding) -> Option<Arc<BrowserAttachment>> {
        let (session_id, connection_id) = (binding.session_id.as_deref()?, binding.connection_id.as_deref()?);
        let attachment = self.lock().get(&browser_registry_key(session_id, connection_id))?.clone();
        (attachment.binding.generation == binding.generation).then_some(attachment)
    }

    /// The live parked attachment for `(session, connection)` at
    /// any generation (`liveAttachment`, `connection.ts:249-263`):
    /// the RPC grant/legacy lookup. `None` is the upstream
    /// no-attachment `unavailable` case.
    #[must_use]
    pub(crate) fn lookup(&self, session_id: &str, connection_id: &str) -> Option<Arc<BrowserAttachment>> {
        self.lock().get(&browser_registry_key(session_id, connection_id)).cloned()
    }

    /// Next monotonic generation for `(session, connection)`
    /// (upstream attempt allocation, `machine.ts:601-603`).
    #[must_use]
    pub(crate) fn next_generation(&self, session_id: &str, connection_id: &str) -> u64 {
        let mut generations = self.last_generation.lock().unwrap_or_else(|e| e.into_inner());
        let entry = generations.entry(browser_registry_key(session_id, connection_id)).or_insert(0);
        *entry += 1;
        *entry
    }

    /// A mux session on `attachment` ended (see
    /// [`BrowserAttachment::mux_detached`]).
    pub(crate) fn mux_detached(&self, attachment: &Arc<BrowserAttachment>, token: u64, natural: bool) {
        let was_current = attachment.detach_mux(token);
        if !natural || !was_current {
            return;
        }
        let (Some(session_id), Some(connection_id)) = (
            attachment.binding.session_id.as_deref(),
            attachment.binding.connection_id.as_deref(),
        ) else {
            return;
        };
        let key = browser_registry_key(session_id, connection_id);
        let removed = {
            let mut guard = self.lock();
            match guard.get(&key) {
                Some(stored) if Arc::ptr_eq(stored, attachment) => guard.remove(&key),
                _ => None,
            }
        };
        if removed.is_some() {
            self.store
                .revoke_attachment(session_id, connection_id, attachment.binding.generation);
            attachment.resolve_attach("closed");
        }
    }

    /// Number of parked attachments.
    #[allow(dead_code)] // exercised by tests / future RPC wiring
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether no attachments are parked.
    #[allow(dead_code)] // exercised by tests / future RPC wiring
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

static BROWSER_ATTACHMENTS: OnceLock<Arc<BrowserAttachmentRegistry>> = OnceLock::new();

/// The process-wide attachment registry (mints into
/// [`browser_ticket_store`]); bespoke registries are built with
/// [`BrowserAttachmentRegistry::new`] in tests.
#[must_use]
pub(crate) fn browser_attachment_registry() -> Arc<BrowserAttachmentRegistry> {
    BROWSER_ATTACHMENTS
        .get_or_init(|| Arc::new(BrowserAttachmentRegistry::new(browser_ticket_store())))
        .clone()
}

/// Park an attachment for `binding` in the process-wide registry
/// and mint its first ticket (see
/// [`BrowserAttachmentRegistry::register`]). `pub(crate)`: the
/// future plugin-RPC `attach`/`tunnel.ticket` caller is the mint
/// path (remaining work); there is no HTTP mint route upstream.
#[allow(dead_code)] // future plugin-RPC `attach`/`tunnel.ticket` caller
#[must_use]
pub(crate) fn register_attachment(binding: BrowserTicketBinding) -> Option<String> {
    browser_attachment_registry().register(binding)
}

/// Park an attachment snapshotting `stream_enabled` and mint its
/// first ticket (the `tunnel.ticket` RPC caller).
#[must_use]
pub(crate) fn register_attachment_with_options(binding: BrowserTicketBinding, stream_enabled: bool) -> Option<String> {
    browser_attachment_registry().register_with_options(binding, stream_enabled)
}

/// The live parked attachment for `(session, connection)`, if any
/// (upstream `liveAttachment` for grant/legacy RPCs).
#[must_use]
pub(crate) fn attachment_for_session_connection(session_id: &str, connection_id: &str) -> Option<Arc<BrowserAttachment>> {
    browser_attachment_registry().lookup(session_id, connection_id)
}

/// Next monotonic generation for `(session, connection)` in the
/// process-wide registry (RPC ticket allocation).
#[must_use]
pub(crate) fn next_browser_generation(session_id: &str, connection_id: &str) -> u64 {
    browser_attachment_registry().next_generation(session_id, connection_id)
}

/// Drop a parked attachment and revoke its tickets (see
/// [`BrowserAttachmentRegistry::unregister`]).
#[allow(dead_code)] // future plugin-RPC caller
pub(crate) fn unregister_attachment(session_id: &str, connection_id: &str, generation: u64) {
    browser_attachment_registry().unregister(session_id, connection_id, generation);
}

/// The process-wide parked attachment for a consumed binding, if
/// registered (see [`BrowserAttachmentRegistry::lookup_for_binding`]).
#[must_use]
pub(crate) fn attachment_for_binding(binding: &BrowserTicketBinding) -> Option<Arc<BrowserAttachment>> {
    browser_attachment_registry().lookup_for_binding(binding)
}

/// Management/infrastructure ports always refused as egress
/// targets on loopback/private addresses (upstream
/// `egress-policy.ts:63-77` `BLOCKED_MANAGEMENT_PORTS`, folded
/// into the attachment policy by `connection.ts:286-292` via
/// `makePolicy`; reserved check at `egress-policy.ts:117`).
pub(crate) const BLOCKED_MANAGEMENT_PORTS: &[u16] = &[22, 23, 25, 111, 135, 137, 138, 139, 445, 2375, 2376, 6443, 10250];

static RESERVED_LOCAL_PORTS: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();

fn reserved_ports_lock() -> std::sync::MutexGuard<'static, HashSet<u16>> {
    RESERVED_LOCAL_PORTS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Reserve a server-owned local port against egress targets
/// (upstream gateway `addReservedLocalPort`,
/// `core/.../browser-tunnel.ts:139-142`: integer ports 1..=65535;
/// boot registers its own listen port, `process.ts:232-236` —
/// wired at the `main.rs` bind site).
pub(crate) fn add_reserved_local_port(port: u16) {
    if port != 0 {
        reserved_ports_lock().insert(port);
    }
}

/// Drop a reservation (upstream `removeReservedLocalPort`,
/// `core/...:143-146`).
#[allow(dead_code)] // boot-wiring symmetry; exercised by tests
pub(crate) fn remove_reserved_local_port(port: u16) {
    reserved_ports_lock().remove(&port);
}

/// Snapshot of dynamically reserved local ports (upstream
/// `reservedLocalPorts`, `core/...:147`).
#[allow(dead_code)] // exercised by tests / future boot wiring
#[must_use]
pub(crate) fn reserved_local_ports() -> HashSet<u16> {
    reserved_ports_lock().clone()
}

/// Whether `port` is a protected egress port: a blocked
/// management port or a dynamically reserved local port
/// (`egress-policy.ts:117` `isReservedPort`).
#[must_use]
pub(crate) fn is_reserved_port(port: u16) -> bool {
    BLOCKED_MANAGEMENT_PORTS.contains(&port) || reserved_ports_lock().contains(&port)
}

/// Cloud-metadata hostnames refused before resolution
/// (`egress-policy.ts:79-88`, plus the
/// `.metadata.google.internal` suffix rule `:375-378`).
const METADATA_HOSTS: &[&str] = &[
    "metadata",
    "metadata.google.internal",
    "metadata.goog",
    "instance-data",
    "instance-data.ec2.internal",
    "metadata.azure.internal",
    "metadata.packet.net",
    "metadata.platformequinix.com",
];

/// Normalized egress host (upstream `normalizeHost`,
/// `egress-policy.ts:371-373`: trim, strip one surrounding
/// bracket pair, strip trailing dots, lowercase).
fn normalize_egress_host(host: &str) -> String {
    let trimmed = host.trim();
    let trimmed = trimmed.strip_prefix('[').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix(']').unwrap_or(trimmed);
    trimmed.trim_end_matches('.').to_lowercase()
}

fn is_metadata_host(normalized: &str) -> bool {
    METADATA_HOSTS.contains(&normalized) || normalized.ends_with(".metadata.google.internal")
}

/// Address classes for egress decisions (upstream
/// `AddressClass`, `egress-policy.ts:9`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EgressAddressClass {
    Public,
    Loopback,
    Private,
    Metadata,
    Reserved,
}

/// Why an OPEN target could not be connected: policy denial
/// (→ RESET `POLICY_DENIED`, `stream-mux.ts:521-525`) carries the
/// upstream `EgressDeniedError` reason verbatim; connect failure
/// (→ RESET `CONNECT_FAILED`) carries the connect/resolve error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EgressConnectError {
    Denied(String),
    Connect(String),
}

impl std::fmt::Display for EgressConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(reason) | Self::Connect(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for EgressConnectError {}

/// Whether private-LAN targets are allowed by server policy
/// (upstream `readAllowPrivateLanEnv`, `egress-policy.ts:105-108`:
/// `OPENCODE_BROWSER_ALLOW_PRIVATE_LAN` in {1,true,yes}).
fn egress_allow_private_lan() -> bool {
    std::env::var("OPENCODE_BROWSER_ALLOW_PRIVATE_LAN")
        .map(|value| {
            let value = value.trim().to_lowercase();
            value == "1" || value == "true" || value == "yes"
        })
        .unwrap_or(false)
}

/// IPv4 classification (upstream `classifyIpv4`,
/// `egress-policy.ts:585-603`).
fn classify_ipv4(ip: Ipv4Addr) -> EgressAddressClass {
    let [a, b, c, d] = ip.octets();
    if a == 0 || a >= 224 {
        return EgressAddressClass::Reserved;
    }
    if a == 127 {
        return EgressAddressClass::Loopback;
    }
    if a == 169 && b == 254 {
        return EgressAddressClass::Metadata;
    }
    if ip == Ipv4Addr::new(100, 100, 100, 200) {
        return EgressAddressClass::Metadata;
    }
    if a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168) || (a == 100 && (64..=127).contains(&b)) {
        let _ = (c, d);
        return EgressAddressClass::Private;
    }
    EgressAddressClass::Public
}

/// IPv6 classification (upstream `classifyIpv6`,
/// `egress-policy.ts:631-701`).
fn classify_ipv6(ip: Ipv6Addr) -> EgressAddressClass {
    let seg = ip.segments();
    if seg.iter().all(|&group| group == 0) {
        return EgressAddressClass::Reserved;
    }
    if seg == [0, 0, 0, 0, 0, 0, 0, 1] {
        return EgressAddressClass::Loopback;
    }
    if seg[0] & 0xff00 == 0xff00 {
        return EgressAddressClass::Reserved;
    }
    if seg[0] == 0x0100 && seg[1] == 0 {
        return EgressAddressClass::Reserved;
    }
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 1 {
        return EgressAddressClass::Reserved;
    }
    if seg[0] & 0xffc0 == 0xfe80 {
        return EgressAddressClass::Metadata;
    }
    if seg == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] {
        return EgressAddressClass::Metadata;
    }
    // IPv4-mapped / IPv4-translated and well-known NAT64 embed an
    // IPv4 in the low 32 bits (`:676-692`); 6to4 embeds it in
    // groups 1-2 (`:694-697`).
    let embedded = |hi: u16, lo: u16| Ipv4Addr::new((hi >> 8) as u8, (hi & 0xff) as u8, (lo >> 8) as u8, (lo & 0xff) as u8);
    let is_mapped = (seg[..5] == [0, 0, 0, 0, 0] && seg[5] == 0xffff) || (seg[..4] == [0, 0, 0, 0] && seg[4] == 0xffff && seg[5] == 0);
    let is_nat64 = seg[..6] == [0x0064, 0xff9b, 0, 0, 0, 0];
    if is_mapped || is_nat64 {
        return classify_ipv4(embedded(seg[6], seg[7]));
    }
    if seg[0] == 0x2002 {
        return classify_ipv4(embedded(seg[1], seg[2]));
    }
    if seg[0] & 0xfe00 == 0xfc00 {
        return EgressAddressClass::Private;
    }
    EgressAddressClass::Public
}

fn classify_ip(address: IpAddr) -> EgressAddressClass {
    match address {
        IpAddr::V4(ip) => classify_ipv4(ip),
        IpAddr::V6(ip) => classify_ipv6(ip),
    }
}

/// Strict direct-loopback test for positive authorization
/// (upstream `isDirectLoopbackAddress`, `egress-policy.ts:397-419`:
/// IPv4 127/8, `::1`, or mapped `::ffff:127/8` only).
fn is_direct_loopback(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => ip.octets()[0] == 127,
        IpAddr::V6(ip) => {
            let seg = ip.segments();
            seg == [0, 0, 0, 0, 0, 0, 0, 1] || (seg[..5] == [0, 0, 0, 0, 0] && seg[5] == 0xffff && seg[6] >> 8 == 127)
        }
    }
}

/// Parse an IP literal out of a normalized host, stripping any
/// IPv6 zone id (upstream `parseIpLiteral`,
/// `egress-policy.ts:548-563`, std-parse subset: canonical
/// literals only, no shorthand/hex forms).
fn parse_ip_literal(normalized: &str) -> Option<IpAddr> {
    let bare = normalized.split('%').next().unwrap_or(normalized);
    bare.parse::<IpAddr>().ok()
}

fn is_reserved_localhost_domain(normalized: &str) -> bool {
    normalized == "localhost" || normalized.ends_with(".localhost")
}

/// Whether the host name itself authorizes a loopback target
/// (upstream `isLoopbackHostName`, `egress-policy.ts:384-389`):
/// a `.localhost` name or a direct-loopback literal. Granted
/// hosts and OS-hosts-file loopback aliases are upstream's other
/// authorizations (`:160-161`) and are not implemented here
/// (the `tunnel.grant` RPC caller is remaining work).
fn is_loopback_host_name(normalized: &str) -> bool {
    is_reserved_localhost_domain(normalized) || parse_ip_literal(normalized).is_some_and(is_direct_loopback)
}

/// One resolved address against the attachment egress policy
/// (upstream `evaluateAddressInternal`, `egress-policy.ts:124-188`,
/// minus grants/hosts-file authorization and DNS pinning — see
/// [`is_loopback_host_name`]). `Err` carries the exact upstream
/// denial reason.
fn egress_evaluate(normalized: &str, port: u16, address: IpAddr) -> Result<EgressAddressClass, String> {
    if normalized.is_empty() || is_metadata_host(normalized) {
        return Err("Target blocked by egress policy: metadata target.".to_owned());
    }
    let cls = classify_ip(address);
    if matches!(cls, EgressAddressClass::Metadata | EgressAddressClass::Reserved) {
        return Err("Target blocked by egress policy: reserved target address.".to_owned());
    }
    if is_reserved_localhost_domain(normalized) && !is_direct_loopback(address) {
        return Err("Target blocked by egress policy: .localhost must resolve to loopback.".to_owned());
    }
    match cls {
        EgressAddressClass::Loopback => {
            if is_reserved_port(port) {
                return Err("Target blocked by egress policy: protected local port.".to_owned());
            }
            if is_loopback_host_name(normalized) {
                Ok(cls)
            } else {
                Err("Target blocked by egress policy: loopback target is not authorized.".to_owned())
            }
        }
        EgressAddressClass::Private => {
            if is_reserved_port(port) {
                return Err("Target blocked by egress policy: protected private port.".to_owned());
            }
            if egress_allow_private_lan() {
                Ok(cls)
            } else {
                Err("Target blocked by egress policy: private network target is not authorized.".to_owned())
            }
        }
        EgressAddressClass::Public => Ok(cls),
        EgressAddressClass::Metadata | EgressAddressClass::Reserved => {
            Err("Target blocked by egress policy: reserved target address.".to_owned())
        }
    }
}

/// Resolve `host` once and verify every address against the
/// egress policy, requiring one uniform address class (upstream
/// `resolveTarget`, `egress-policy.ts:230-296`, minus the sticky
/// DNS pin store and hosts-file check). Returns the verified
/// addresses to connect to — never re-resolves at connect time
/// (upstream `resolveAndConnect` lookup override, `:312-318`).
async fn resolve_egress_target(host: &str, port: u16) -> Result<Vec<IpAddr>, EgressConnectError> {
    let normalized = normalize_egress_host(host);
    if normalized.is_empty() {
        return Err(EgressConnectError::Denied(
            "Target blocked by egress policy: empty target host.".to_owned(),
        ));
    }
    if is_metadata_host(&normalized) {
        return Err(EgressConnectError::Denied(
            "Target blocked by egress policy: metadata target.".to_owned(),
        ));
    }
    let resolved: Vec<IpAddr> = match parse_ip_literal(&normalized) {
        Some(literal) => vec![literal],
        None => match tokio::net::lookup_host((normalized.as_str(), port)).await {
            Ok(iter) => iter.map(|addr| addr.ip()).collect(),
            Err(_) => {
                return Err(EgressConnectError::Connect(format!("Could not resolve target host: {normalized}")));
            }
        },
    };
    if resolved.is_empty() {
        return Err(EgressConnectError::Connect(format!("Could not resolve target host: {normalized}")));
    }
    let mut uniform: Option<EgressAddressClass> = None;
    let mut verified: Vec<IpAddr> = Vec::new();
    for address in resolved {
        let cls = egress_evaluate(&normalized, port, address).map_err(EgressConnectError::Denied)?;
        match uniform {
            None => uniform = Some(cls),
            Some(existing) if existing != cls => {
                return Err(EgressConnectError::Denied(
                    "Target blocked by egress policy: mixed address classes.".to_owned(),
                ));
            }
            _ => {}
        }
        if !verified.contains(&address) {
            verified.push(address);
        }
    }
    if uniform.is_none() {
        return Err(EgressConnectError::Denied(
            "Target blocked by egress policy: unclassified target.".to_owned(),
        ));
    }
    Ok(verified)
}

/// Resolve under policy, then connect to a verified IP (upstream
/// `EgressPolicy.resolveAndConnect`, `egress-policy.ts:303-361`:
/// 10s connect timeout, verified-address-only dialling). Tries
/// verified addresses in order; the last error is reported.
async fn egress_connect(host: &str, port: u16) -> Result<TcpStream, EgressConnectError> {
    let verified = resolve_egress_target(host, port).await?;
    let mut last_error: Option<String> = None;
    for address in verified {
        let target = SocketAddr::new(address, port);
        match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(target)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => last_error = Some(error.to_string()),
            Err(_) => last_error = Some("Browser tunnel target connection timed out.".to_owned()),
        }
    }
    Err(EgressConnectError::Connect(
        last_error.unwrap_or_else(|| "Browser tunnel target connection timed out.".to_owned()),
    ))
}

fn grants_allow(grants: &HashMap<String, HashSet<u16>>, host: &str, port: u16) -> bool {
    grants.get(&normalize_egress_host(host)).is_some_and(|ports| ports.contains(&port))
}

/// [`egress_connect`] plus attachment grants: a policy denial whose
/// reason is exactly the loopback/private authorization refusal
/// (`egress-policy.ts:161-185`, `isGranted` at `:161,178`) falls
/// back to verified-IP dialling when the attachment granted
/// `host:port`. Metadata/reserved/mixed-class denials never fall
/// back. Used by legacy tunnels only; the WS mux session keeps its
/// pre-grant evaluation (remaining wiring).
async fn egress_connect_with_grants(
    host: &str,
    port: u16,
    grants: &HashMap<String, HashSet<u16>>,
) -> Result<TcpStream, EgressConnectError> {
    match egress_connect(host, port).await {
        Ok(stream) => Ok(stream),
        Err(EgressConnectError::Denied(reason)) if grants_allow(grants, host, port) && reason.ends_with("is not authorized.") => {
            let denied = EgressConnectError::Denied(reason);
            if is_reserved_port(port) {
                return Err(denied);
            }
            let normalized = normalize_egress_host(host);
            if is_reserved_localhost_domain(&normalized) {
                // `.localhost` grants still require direct loopback
                // resolution (`egress-policy.ts:145-151`, before grants).
                let resolved: Vec<IpAddr> = match parse_ip_literal(&normalized) {
                    Some(literal) => vec![literal],
                    None => match tokio::net::lookup_host((normalized.as_str(), port)).await {
                        Ok(iter) => iter.map(|addr| addr.ip()).collect(),
                        Err(_) => return Err(denied),
                    },
                };
                if resolved.is_empty() || !resolved.iter().all(|ip| is_direct_loopback(*ip)) {
                    return Err(denied);
                }
            }
            let resolved: Vec<IpAddr> = match parse_ip_literal(&normalized) {
                Some(literal) => vec![literal],
                None => match tokio::net::lookup_host((normalized.as_str(), port)).await {
                    Ok(iter) => iter.map(|addr| addr.ip()).collect(),
                    Err(_) => return Err(EgressConnectError::Connect(format!("Could not resolve target host: {normalized}"))),
                },
            };
            let mut last_error: Option<String> = None;
            for address in resolved {
                if !matches!(classify_ip(address), EgressAddressClass::Loopback | EgressAddressClass::Private) {
                    return Err(EgressConnectError::Denied(
                        "Target blocked by egress policy: reserved target address.".to_owned(),
                    ));
                }
                let target = SocketAddr::new(address, port);
                match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(target)).await {
                    Ok(Ok(stream)) => return Ok(stream),
                    Ok(Err(error)) => last_error = Some(error.to_string()),
                    Err(_) => last_error = Some("Browser tunnel target connection timed out.".to_owned()),
                }
            }
            Err(EgressConnectError::Connect(
                last_error.unwrap_or_else(|| "Browser tunnel target connection timed out.".to_owned()),
            ))
        }
        Err(error) => Err(error),
    }
}

/// Random UUIDv4-shaped legacy tunnel id (`crypto.randomUUID()`,
/// `tunnel.ts:34`).
fn random_tunnel_id() -> String {
    let mut buf = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut buf))
        .is_ok();
    if !filled {
        let ticket = random_browser_ticket();
        let bytes = ticket.as_bytes();
        for (i, slot) in buf.iter_mut().enumerate() {
            *slot = bytes[i % bytes.len()];
        }
    }
    buf[6] = (buf[6] & 0x0f) | 0x40;
    buf[8] = (buf[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        buf[0],
        buf[1],
        buf[2],
        buf[3],
        buf[4],
        buf[5],
        buf[6],
        buf[7],
        buf[8],
        buf[9],
        buf[10],
        buf[11],
        buf[12],
        buf[13],
        buf[14],
        buf[15]
    )
}

/// Upstream RESET reasons are the error message sliced to 200
/// chars (`stream-mux.ts:503,525`).
fn egress_reason(message: &str) -> String {
    message.chars().take(200).collect()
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

/// Events from per-stream TCP reader tasks into the egress mux
/// loop, which solely owns the WebSocket, the demux accounting,
/// and every TCP write half.
pub(crate) enum EgressInternal {
    TcpData { stream_id: u32, data: Vec<u8> },
    TcpEof { stream_id: u32 },
    TcpError { stream_id: u32, message: String },
}

/// One bridged egress stream: TCP write half toward the target,
/// reader task pumping target bytes toward the loop, and the
/// target→peer queue awaiting the peer's send window (upstream
/// `outboundChunks`/`outboundFinPending`, `stream-mux.ts:291-295,425-451`).
struct EgressStream {
    write_half: tokio::net::tcp::OwnedWriteHalf,
    reader_task: tokio::task::JoinHandle<()>,
    queued: Vec<u8>,
    fin_pending: bool,
    fin_sent: bool,
}

/// Server-side `StreamWire` mux session for a registered
/// attachment: upstream `createServerMux(socket, {policy})`
/// (`stream-mux.ts:274-705`) over [`crate::tunnel_mux::Demux`].
/// OPEN resolves+connects real TCP under the egress policy
/// ([`egress_connect`]) and replies OPENED on success; policy
/// denial resets `POLICY_DENIED` with the upstream reason and
/// connect failure resets `CONNECT_FAILED` (`:518-526`), both
/// with the reason truncated to 200 chars. DATA is written to
/// the target (receive credit repaid via WINDOW_UPDATE after
/// the write completes, `:546-570`); target bytes queue back as
/// DATA frames chunked to 16 KiB under the peer's send window
/// (`:425-443`); peer FIN half-closes the target write side
/// (`target.end()`, `:592-599`) and target EOF queues our FIN
/// after the outbound queue drains. Target read errors reset
/// `INTERNAL_ERROR` (`:501-504`). All other frame rules mirror
/// [`StreamMuxEchoSession`] (duplicate OPEN / client OPENED /
/// text / undecodable → GOAWAY + close 1002; stream cap →
/// RESET LIMIT_EXCEEDED; peer GOAWAY → close 1000). Connects
/// are awaited inline (upstream connects concurrently under a
/// pending-connect cap, `:374-401,455-459`) and DNS pinning,
/// hosts-file authorization, connection grants, buffer/global
/// limits, and heartbeat are not implemented (see the policy
/// docs); sequential connects are unobservable to a client
/// that waits for OPENED, as the upstream test does.
pub(crate) struct StreamMuxEgressSession {
    demux: crate::tunnel_mux::Demux,
    streams: HashMap<u32, EgressStream>,
    closed: bool,
}

impl StreamMuxEgressSession {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            demux: crate::tunnel_mux::Demux::new(),
            streams: HashMap::new(),
            closed: false,
        }
    }

    #[allow(dead_code)] // exercised by tests / future attachment owner
    #[must_use]
    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }

    #[allow(dead_code)]
    #[must_use]
    pub(crate) fn active_streams(&self) -> usize {
        self.demux.active_streams()
    }

    /// Abort every TCP reader task and drop every target socket.
    fn abort_readers(&mut self) {
        for (_, stream) in self.streams.drain() {
            stream.reader_task.abort();
        }
        self.demux.close_all();
    }

    fn protocol_fail(&mut self, reason: &str) -> StreamMuxOutcome {
        self.closed = true;
        self.abort_readers();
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

    /// Drop one stream (abort its reader, drop its target) and
    /// optionally RESET it (`cleanupStream`, `stream-mux.ts:324-355`).
    fn cleanup_stream(&mut self, stream_id: u32, send_reset: Option<(crate::tunnel_mux::ResetCode, String)>, out: &mut Vec<Vec<u8>>) {
        let _ = self.demux.remove(stream_id);
        if let Some(stream) = self.streams.remove(&stream_id) {
            stream.reader_task.abort();
        }
        if let Some((code, reason)) = send_reset
            && !self.closed
            && let Some(bytes) = self.reset(stream_id, code, &reason)
        {
            out.push(bytes);
        }
    }

    /// Send queued target→peer DATA for one stream while the
    /// peer's send window allows, then the outbound FIN once the
    /// queue has drained (`nextOutboundFrame`, `:425-451`; FIN
    /// itself needs no window credit).
    fn flush_stream(&mut self, stream_id: u32, out: &mut Vec<Vec<u8>>) {
        loop {
            let send_window = match self.demux.stream(stream_id) {
                Some(state) => state.send_window() as usize,
                None => {
                    if let Some(stream) = self.streams.remove(&stream_id) {
                        stream.reader_task.abort();
                    }
                    return;
                }
            };
            if send_window == 0 {
                break;
            }
            let Some(stream) = self.streams.get_mut(&stream_id) else {
                return;
            };
            if stream.queued.is_empty() {
                break;
            }
            let take = stream.queued.len().min(crate::tunnel_mux::FRAME_DATA_CHUNK_BYTES).min(send_window);
            if take == 0 {
                return;
            }
            if self.demux.note_sent(stream_id, take).is_err() {
                return;
            }
            let stream = self.streams.get_mut(&stream_id).expect("checked above");
            let chunk: Vec<u8> = stream.queued.drain(..take).collect();
            if let Some(bytes) = encode_mux_frame(&crate::tunnel_mux::Frame::Data { stream_id, data: chunk }) {
                out.push(bytes);
            }
        }
        let fin_ready = self
            .streams
            .get(&stream_id)
            .is_some_and(|stream| stream.fin_pending && !stream.fin_sent && stream.queued.is_empty());
        if fin_ready {
            if let Some(bytes) = encode_mux_frame(&crate::tunnel_mux::Frame::Fin { stream_id }) {
                out.push(bytes);
            }
            if let Some(stream) = self.streams.get_mut(&stream_id) {
                stream.fin_sent = true;
            }
            if matches!(self.demux.mark_outbound_fin(stream_id), Ok(true)) {
                self.cleanup_stream(stream_id, None, out);
            }
        }
    }

    /// One inbound text frame: protocol failure (`stream-mux.ts:610-612`).
    pub(crate) fn handle_text(&mut self) -> StreamMuxOutcome {
        if self.closed {
            return StreamMuxOutcome::default();
        }
        self.protocol_fail("Text WebSocket frames are not permitted on browser stream tunnel.")
    }

    /// One inbound binary WS message: decode exactly one frame
    /// (`:614-620`) and dispatch it.
    pub(crate) async fn handle_binary(&mut self, bytes: &[u8], tx: &mpsc::Sender<EgressInternal>) -> StreamMuxOutcome {
        if self.closed {
            return StreamMuxOutcome::default();
        }
        match crate::tunnel_mux::decode_frame(bytes) {
            Ok(frame) => self.handle_frame(frame, tx).await,
            Err(error) => self.protocol_fail(&error.to_string()),
        }
    }

    /// Target bytes arrived: queue under the peer's windows.
    pub(crate) fn handle_tcp_data(&mut self, stream_id: u32, data: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if self.closed {
            return out;
        }
        let queued = {
            let Some(stream) = self.streams.get_mut(&stream_id) else {
                return out;
            };
            stream.queued.extend_from_slice(data);
            true
        };
        let _ = queued;
        self.flush_stream(stream_id, &mut out);
        out
    }

    /// Target EOF half-close: our FIN goes out once the queued
    /// DATA drains (`:495-499,444-449`).
    pub(crate) fn handle_tcp_eof(&mut self, stream_id: u32) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if self.closed {
            return out;
        }
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.fin_pending = true;
        }
        self.flush_stream(stream_id, &mut out);
        out
    }

    /// Target socket error: RESET INTERNAL_ERROR with the error
    /// message truncated to 200 chars (`:501-504`).
    pub(crate) fn handle_tcp_error(&mut self, stream_id: u32, message: &str) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if self.closed {
            return out;
        }
        self.cleanup_stream(
            stream_id,
            Some((crate::tunnel_mux::ResetCode::InternalError, egress_reason(message))),
            &mut out,
        );
        out
    }

    async fn handle_frame(&mut self, frame: crate::tunnel_mux::Frame, tx: &mpsc::Sender<EgressInternal>) -> StreamMuxOutcome {
        use crate::tunnel_mux::{DemuxError, Frame, ResetCode};
        let mut out: Vec<Vec<u8>> = Vec::new();
        match frame {
            Frame::Open {
                stream_id,
                host,
                port,
                initial_window,
            } => match self.demux.register_open(stream_id, initial_window) {
                Ok(()) => match egress_connect(&host, port).await {
                    Ok(tcp) => {
                        let _ = self.demux.complete_open(stream_id);
                        let (mut read_half, write_half) = tcp.into_split();
                        let sender = tx.clone();
                        let reader_task = tokio::spawn(async move {
                            let mut buf = [0u8; crate::tunnel_mux::FRAME_DATA_CHUNK_BYTES];
                            loop {
                                match read_half.read(&mut buf).await {
                                    Ok(0) => {
                                        let _ = sender.send(EgressInternal::TcpEof { stream_id }).await;
                                        break;
                                    }
                                    Ok(n) => {
                                        if sender
                                            .send(EgressInternal::TcpData {
                                                stream_id,
                                                data: buf[..n].to_vec(),
                                            })
                                            .await
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Err(error) => {
                                        let _ = sender
                                            .send(EgressInternal::TcpError {
                                                stream_id,
                                                message: error.to_string(),
                                            })
                                            .await;
                                        break;
                                    }
                                }
                            }
                        });
                        self.streams.insert(
                            stream_id,
                            EgressStream {
                                write_half,
                                reader_task,
                                queued: Vec::new(),
                                fin_pending: false,
                                fin_sent: false,
                            },
                        );
                        if let Some(bytes) = encode_mux_frame(&Frame::Opened {
                            stream_id,
                            initial_window: self.demux.recv_window(),
                        }) {
                            out.push(bytes);
                        }
                    }
                    Err(EgressConnectError::Denied(reason)) => {
                        let _ = self.demux.remove(stream_id);
                        if let Some(bytes) = self.reset(stream_id, ResetCode::PolicyDenied, &egress_reason(&reason)) {
                            out.push(bytes);
                        }
                    }
                    Err(EgressConnectError::Connect(message)) => {
                        let _ = self.demux.remove(stream_id);
                        if let Some(bytes) = self.reset(stream_id, ResetCode::ConnectFailed, &egress_reason(&message)) {
                            out.push(bytes);
                        }
                    }
                },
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
                    let write_result = match self.streams.get_mut(&stream_id) {
                        Some(stream) => stream.write_half.write_all(&data).await.map_err(|error| error.to_string()),
                        None => Err("stream target missing".to_owned()),
                    };
                    match write_result {
                        Ok(()) => {
                            if let Ok(delta) = self.demux.flush_credit(stream_id)
                                && delta > 0
                                && let Some(bytes) = encode_mux_frame(&Frame::WindowUpdate { stream_id, delta })
                            {
                                out.push(bytes);
                            }
                        }
                        Err(message) => {
                            self.cleanup_stream(stream_id, Some((ResetCode::InternalError, egress_reason(&message))), &mut out);
                        }
                    }
                }
                Err(DemuxError::UnknownStream { .. }) => {}
                Err(DemuxError::RecvWindowExceeded { .. }) => {
                    self.cleanup_stream(
                        stream_id,
                        Some((ResetCode::ProtocolError, "Stream receive window exceeded.".to_owned())),
                        &mut out,
                    );
                }
                Err(DemuxError::EmptyData { .. }) => {
                    self.cleanup_stream(
                        stream_id,
                        Some((ResetCode::ProtocolError, "DATA frame must carry at least 1 byte.".to_owned())),
                        &mut out,
                    );
                }
                Err(_) => {
                    self.cleanup_stream(
                        stream_id,
                        Some((ResetCode::ProtocolError, "DATA on non-writable stream.".to_owned())),
                        &mut out,
                    );
                }
            },
            Frame::WindowUpdate { stream_id, delta } => match self.demux.handle_window_update(stream_id, delta) {
                Ok(()) => self.flush_stream(stream_id, &mut out),
                Err(DemuxError::UnknownStream { .. }) => {}
                Err(_) => {
                    self.cleanup_stream(
                        stream_id,
                        Some((ResetCode::ProtocolError, "Send window overflow.".to_owned())),
                        &mut out,
                    );
                }
            },
            Frame::Fin { stream_id } => match self.demux.handle_fin(stream_id) {
                Ok(true) => self.cleanup_stream(stream_id, None, &mut out),
                Ok(false) => {
                    if let Some(stream) = self.streams.get_mut(&stream_id) {
                        let _ = stream.write_half.shutdown().await;
                    }
                    self.flush_stream(stream_id, &mut out);
                }
                Err(_) => {}
            },
            Frame::Reset { stream_id, .. } => {
                self.cleanup_stream(stream_id, None, &mut out);
            }
            Frame::Ping { token } => {
                if let Some(bytes) = encode_mux_frame(&Frame::Pong { token }) {
                    out.push(bytes);
                }
            }
            Frame::Pong { .. } => {}
            Frame::GoAway { reason, .. } => {
                self.closed = true;
                self.abort_readers();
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

/// Browser tunnel socket for a registered attachment: speaks
/// [`StreamMuxEgressSession`] over the upgraded socket until
/// either side ends or the attachment signals this mux closed
/// (replaced `4002`, superseded/closed `4001` — best-effort
/// GOAWAY(ATTACHMENT_CLOSED) first, `stream-mux.ts:687-703`).
/// Natural ends unregister the attachment (ticket revocation);
/// signalled ends only clear this mux's slot.
pub async fn browser_tunnel_ws_egress(ws: WebSocket, attachment: Arc<BrowserAttachment>, token: u64) {
    let mut ws = ws;
    let Some(mut close_rx) = attachment.attach_mux_with_token(token) else {
        // A newer mux won the slot before this handler ran: this
        // socket is the stale one and supersedes itself.
        let _ = ws
            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                code: CLOSE_ATTACHMENT_CLOSED,
                reason: "superseded".into(),
            })))
            .await;
        return;
    };
    let mut session = StreamMuxEgressSession::new();
    let (tx, mut rx) = mpsc::channel::<EgressInternal>(16);
    let mut signalled_close = false;
    'outer: loop {
        tokio::select! {
            message = ws.next() => {
                let Some(message) = message else { break 'outer };
                let Ok(message) = message else { break 'outer };
                let outcome = match message {
                    Message::Text(_) => session.handle_text(),
                    Message::Binary(bytes) => session.handle_binary(&bytes, &tx).await,
                    Message::Ping(_) | Message::Pong(_) => continue,
                    Message::Close(_) => break 'outer,
                };
                let mut send_failed = false;
                for frame in outcome.frames {
                    if ws.send(Message::Binary(frame.into())).await.is_err() {
                        send_failed = true;
                        break;
                    }
                }
                if send_failed {
                    break 'outer;
                }
                if let Some((code, reason)) = outcome.close {
                    let _ = ws.send(Message::Close(Some(CloseFrame { code, reason: reason.into() }))).await;
                    break 'outer;
                }
            }
            internal = rx.recv() => {
                let Some(internal) = internal else { continue 'outer };
                let frames = match internal {
                    EgressInternal::TcpData { stream_id, data } => session.handle_tcp_data(stream_id, &data),
                    EgressInternal::TcpEof { stream_id } => session.handle_tcp_eof(stream_id),
                    EgressInternal::TcpError { stream_id, message } => session.handle_tcp_error(stream_id, &message),
                };
                for frame in frames {
                    if ws.send(Message::Binary(frame.into())).await.is_err() {
                        break 'outer;
                    }
                }
            }
            changed = close_rx.changed() => {
                if changed.is_ok() {
                    let signal = (*close_rx.borrow()).clone();
                    if let Some(signal) = signal.filter(|signal| signal.token == token) {
                        signalled_close = true;
                        if let Some(bytes) = encode_mux_frame(&crate::tunnel_mux::Frame::GoAway {
                            code: crate::tunnel_mux::ResetCode::AttachmentClosed,
                            reason: signal.reason.clone(),
                        }) {
                            let _ = ws.send(Message::Binary(bytes.into())).await;
                        }
                        let _ = ws
                            .send(Message::Close(Some(CloseFrame {
                                code: signal.code,
                                reason: signal.reason.chars().take(120).collect::<String>().into(),
                            })))
                            .await;
                        break 'outer;
                    }
                }
            }
        }
    }
    session.abort_readers();
    if signalled_close {
        attachment.detach_mux(token);
    } else {
        attachment.mux_detached(token, true);
    }
}

/// Close code for every home-ended machine link: policy violation
/// (1008), no reason. Upstream `handlers/machine.ts` `CLOSE`
/// (`socket.close(CLOSE)` for refused handshakes, bad frames and
/// shutdown alike, so they are indistinguishable) and `iroh.ts`
/// `CLOSE = 1008n` for the Iroh carrier.
pub const LINK_CLOSE_CODE: u16 = 1008;

/// Concurrent link handshakes the home admits (upstream
/// `handlers/machine.ts` `MAX_HANDSHAKES`: "Handshakes in progress
/// across the server: what strangers can hold open at once, each for
/// at most ten seconds"). A place is taken before the upgrade and
/// given back when the handshake settles (hello accepted) or the
/// socket ends, whichever comes first; with none free the upgrade is
/// answered pre-upgrade as HTTP 503 (`makeMachineLink`'s
/// `withPermitsIfAvailable` none branch).
pub const LINK_MAX_HANDSHAKES: usize = 32;

static LINK_HANDSHAKES_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// One held handshake place ([`LINK_MAX_HANDSHAKES`]). RAII: dropping
/// (socket end, refusal, timeout) gives the place back; [`release`]
/// gives it back at handshake settle (hello accepted) while the
/// established socket keeps running permit-free, matching upstream's
/// semaphore, which wraps `Link.serve` returning at hello-open
/// (`machines.connect` then runs outside it).
pub struct LinkHandshakePermit {
    released: bool,
}

impl LinkHandshakePermit {
    /// Give the place back now; the socket may keep running. Idempotent.
    pub fn release(&mut self) {
        if !self.released {
            self.released = true;
            LINK_HANDSHAKES_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Drop for LinkHandshakePermit {
    fn drop(&mut self) {
        self.release();
    }
}

/// Take a handshake place if one is free.
#[must_use]
pub fn try_acquire_link_handshake() -> Option<LinkHandshakePermit> {
    let mut current = LINK_HANDSHAKES_IN_FLIGHT.load(Ordering::SeqCst);
    loop {
        if current >= LINK_MAX_HANDSHAKES {
            return None;
        }
        match LINK_HANDSHAKES_IN_FLIGHT.compare_exchange_weak(current, current + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Some(LinkHandshakePermit { released: false }),
            Err(actual) => current = actual,
        }
    }
}

/// Handshake places currently held, pre-hello (tests).
#[must_use]
#[allow(dead_code)]
pub fn link_handshakes_in_flight() -> usize {
    LINK_HANDSHAKES_IN_FLIGHT.load(Ordering::SeqCst)
}

/// One live machine-link socket's close signal plus the machine it
/// proved at hello (`None` until then): the claim key for
/// same-machine replacement (see [`claim_link_socket_machine`]).
/// `out_tx` queues application JSON for the socket task to encrypt
/// and send (the home→worker injection the machine driver uses).
/// The per-machine `req` counter and pending-RPC map live in
/// `crate::machine_driver` (keyed by machine, surviving socket
/// replacement), not here. A `draining` entry keeps its machine
/// claim (its RPC replies still route to the driver) while its
/// bare-1008 close waits out the driver's drain grace.
struct LinkSocketEntry {
    close_tx: mpsc::UnboundedSender<u16>,
    machine: Option<String>,
    hello: Option<LinkHello>,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
    draining: bool,
}

static LINK_SOCKETS: std::sync::LazyLock<Mutex<HashMap<u64, LinkSocketEntry>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static LINK_SOCKET_SEQ: AtomicU64 = AtomicU64::new(1);

/// Live Iroh connections by link socket id (the same id space as
/// [`LINK_SOCKETS`], so claim/supersede/drop parity comes free):
/// registered when an Iroh serve task accepts a connection, removed
/// when it ends. Lets [`close_live_machine_socket`] /
/// [`close_all_machine_links`] end Iroh links directly with a bare
/// `Connection::close(1008)` instead of waiting for the serve task
/// to notice its generic close signal. WebSocket sockets never
/// appear here.
static IROH_LINK_CONNS: std::sync::LazyLock<Mutex<HashMap<u64, iroh::endpoint::Connection>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn register_iroh_link_conn(socket_id: u64, conn: iroh::endpoint::Connection) {
    IROH_LINK_CONNS.lock().unwrap_or_else(|e| e.into_inner()).insert(socket_id, conn);
}

fn unregister_iroh_link_conn(socket_id: u64) {
    IROH_LINK_CONNS.lock().unwrap_or_else(|e| e.into_inner()).remove(&socket_id);
}

fn iroh_link_conn(socket_id: u64) -> Option<iroh::endpoint::Connection> {
    IROH_LINK_CONNS.lock().unwrap_or_else(|e| e.into_inner()).get(&socket_id).cloned()
}

fn iroh_link_conns_snapshot() -> Vec<(u64, iroh::endpoint::Connection)> {
    IROH_LINK_CONNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(id, conn)| (*id, conn.clone()))
        .collect()
}

/// Live Iroh-served link connections (tests).
#[must_use]
#[allow(dead_code)]
pub fn machine_iroh_link_conn_count() -> usize {
    IROH_LINK_CONNS.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Upstream Iroh route selection (`iroh.ts:137-150` `describe`):
/// the selected path wins; otherwise direct (`!isRelay`) before
/// relayed, then the lowest round trip. Inputs are
/// `(is_selected, is_relay, rtt)` per open path; the result is
/// `(path, rtt_ms)` with upstream's `"direct"`/`"relayed"`
/// literals (schema `Machine.Transport`) and the rtt truncated to
/// integer milliseconds exactly like the JS binding
/// (`rtt().as_millis() as i64`). `None` when no path is open yet
/// (upstream then omits `route`).
fn select_iroh_route(paths: &[(bool, bool, Duration)]) -> Option<(&'static str, u64)> {
    let chosen = paths
        .iter()
        .find(|(selected, _, _)| *selected)
        .or_else(|| paths.iter().min_by_key(|(_, is_relay, rtt)| (*is_relay, rtt.as_millis())))?;
    let path = if chosen.1 { "relayed" } else { "direct" };
    #[allow(clippy::cast_sign_loss)]
    let rtt_ms = chosen.2.as_millis() as u64;
    Some((path, rtt_ms))
}

/// The current route snapshot of one live Iroh connection
/// ([`select_iroh_route`] over `conn.paths()`), or `None` when the
/// socket id is not a live Iroh-served link (websocket sockets
/// never register here) or no path is open yet. Read at
/// hello-accept for the stored status overlay and again at
/// machine-list time for freshness (upstream reads `describe()`
/// on each status read).
#[must_use]
pub(crate) fn iroh_conn_paths(socket_id: u64) -> Option<(&'static str, u64)> {
    let conn = iroh_link_conn(socket_id)?;
    iroh_route_from_conn_snapshot(&conn)
}

/// [`select_iroh_route`] over one connection's current
/// `conn.paths()` snapshot.
fn iroh_route_from_conn_snapshot(conn: &iroh::endpoint::Connection) -> Option<(&'static str, u64)> {
    let snapshot: Vec<(bool, bool, Duration)> = conn
        .paths()
        .iter()
        .map(|path| (path.is_selected(), path.is_relay(), path.rtt()))
        .collect();
    select_iroh_route(&snapshot)
}

fn register_link_socket(sender: mpsc::UnboundedSender<u16>, out_sender: mpsc::UnboundedSender<Vec<u8>>) -> u64 {
    let id = LINK_SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
    LINK_SOCKETS.lock().unwrap_or_else(|e| e.into_inner()).insert(
        id,
        LinkSocketEntry {
            close_tx: sender,
            machine: None,
            hello: None,
            out_tx: out_sender,
            draining: false,
        },
    );
    id
}

/// Claim `machine` for socket `id` at hello-accept and supersede
/// every other live socket already serving that machine: signal
/// each to close with [`LINK_CLOSE_CODE`] (bare 1008, no reason),
/// upstream's served-connection replacement made wire-visible
/// (`Machines.connect` per machine, `machines.ts:560-572`; the
/// previous link is lost and its scope release closes the socket
/// with `CLOSE`, `driver.ts:427-437` + `machine.ts:210-218` — the
/// T13 "second connection in place of its first" leg). No mux
/// GOAWAY precedes it: the protocol-3 carrier has no mux frames,
/// and upstream's close is the bare WS close.
///
/// Drain (round44 S4, `driver.ts:431-436,507-518`): the driver
/// decides per replacement — a new hello `instance` loses every
/// prior at once (bare 1008 now, reconcile restarted); the same
/// instance with pending RPCs on the previous link drains for
/// `DRAIN_GRACE` instead: the prior socket keeps its claim (marked
/// `draining`, replies still routed socket-aware) and its 1008 is
/// deferred to a timer at the drain expiry, which also expires the
/// driver's draining entry. A zero-pending previous link closes at
/// once exactly as before (the T13 shape). Deferred slice:
/// upstream closes a drained socket early when its pending empties
/// (`race(drained, sleep)`, `:507-518`); here it closes at expiry.
/// Returns how many prior sockets were signalled *now*.
fn claim_link_socket_machine(id: u64, machine: &str, hello: LinkHello) -> usize {
    // Registration hooks (§4.2): the driver learns this hello's
    // capabilities (the spawn-to-file `output-file` gate depends on
    // it, `driver.ts:676-681`) and its listed processes (reconcile,
    // `driver.ts:462-484`) right after the conn is bound below.
    let capabilities = hello.capabilities.clone();
    let processes = hello.processes.clone();
    // Round44 P1: hello.links seeds the driver's peer-links set at
    // registration (`driver.ts:453-456`); previously parsed and
    // dropped here. Round45 P2: links this home ended while the
    // worker was away are excluded from the seed ("left out before
    // anything counts them", `driver.ts:437-439,453-456`) and
    // replayed as synthetic peer-closes once the connection is
    // served (`driver.ts:488-503`, spawn below).
    let ended_links = crate::machine_driver::ended_links(machine);
    let links: Vec<String> = hello.links.iter().filter(|link| !ended_links.contains(link)).cloned().collect();
    let instance = hello.instance.clone();
    let (priors, out_tx): (Vec<(u64, mpsc::UnboundedSender<u16>)>, mpsc::UnboundedSender<Vec<u8>>) = {
        let mut guard = LINK_SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(&id) else {
            return 0;
        };
        entry.machine = Some(machine.to_owned());
        entry.hello = Some(hello);
        entry.draining = false;
        let out_tx = entry.out_tx.clone();
        // Priors keep their claim until the driver decides each
        // one's disposition below (drain vs lose-now); a repeated
        // claim then cannot signal a loser twice (its claim is
        // cleared before signalling).
        let priors = guard
            .iter()
            .filter(|(other_id, other)| **other_id != id && other.machine.as_deref() == Some(machine))
            .map(|(other_id, other)| (*other_id, other.close_tx.clone()))
            .collect();
        (priors, out_tx)
    };
    // Bind the per-machine driver to this link (hello-accept) with
    // the hello instance: fs/update calls now ride this socket's
    // outbound channel, and the driver fails/drains the previous
    // link's pending per the instance comparison.
    let registration = crate::machine_driver::register_conn(machine, id, &instance, out_tx);
    let driver = crate::machine_driver::driver_for(machine);
    driver.set_capabilities(capabilities);
    driver.seed_links(links);
    if registration.restarted {
        driver.on_connected_restarted(&processes);
    } else {
        driver.on_connected(&processes);
    }
    // P2 replay, at the hello-accept claim point (upstream
    // `Machines.connect` passes `closeLinks` + `linkClosed` into
    // `driver.connect`, `machines.ts:566-570`): fire-and-forget
    // synthetic `peer-close` per ended link on the shared `req`
    // counter; any answer forgets it, link loss keeps it queued.
    // A home that never ended a link queues none, so a live link
    // the worker reconnects with is left alone.
    crate::machine_driver::spawn_peer_close_replays(machine, ended_links);
    // Dispose of priors: lose-now -> clear claim + bare 1008;
    // newly-draining -> keep claim marked draining, 1008 at expiry;
    // already-draining (same instance again) -> untouched, its
    // expiry timer is already running.
    let mut signal_now: Vec<mpsc::UnboundedSender<u16>> = Vec::new();
    let mut drain_timer: Option<(u64, Instant)> = None;
    {
        let mut guard = LINK_SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
        for (prior_id, close_tx) in &priors {
            let Some(entry) = guard.get_mut(prior_id) else {
                continue;
            };
            if entry.machine.as_deref() != Some(machine) {
                continue;
            }
            let newly = !registration.restarted && registration.newly_draining.is_some_and(|(drained_id, _)| drained_id == *prior_id);
            if entry.draining && !registration.restarted {
                // Already draining from an earlier same-instance
                // replacement: keep claim + running timer.
            } else if newly {
                entry.draining = true;
                drain_timer = registration.newly_draining;
            } else {
                entry.machine = None;
                entry.hello = None;
                entry.draining = false;
                signal_now.push(close_tx.clone());
            }
        }
    }
    let signalled = signal_now.iter().filter(|sender| sender.send(LINK_CLOSE_CODE).is_ok()).count();
    if let Some((drained_id, expires_at)) = drain_timer {
        let machine_owned = machine.to_owned();
        let remaining = expires_at.saturating_duration_since(Instant::now());
        tokio::spawn(async move {
            tokio::time::sleep(remaining).await;
            crate::machine_driver::driver_for(&machine_owned).expire_draining(drained_id);
            let close_tx = {
                let mut guard = LINK_SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
                match guard.get_mut(&drained_id) {
                    Some(entry) if entry.draining && entry.machine.as_deref() == Some(machine_owned.as_str()) => {
                        entry.machine = None;
                        entry.hello = None;
                        entry.draining = false;
                        Some(entry.close_tx.clone())
                    }
                    _ => None,
                }
            };
            if let Some(close_tx) = close_tx {
                let _ = close_tx.send(LINK_CLOSE_CODE);
            }
        });
    }
    signalled
}

fn unregister_link_socket(id: u64) {
    // The socket ended: when it is still the machine's current link,
    // its pending driver waiters fail `Lost`/`Unknown` (upstream
    // `lose`, `driver.ts`); a superseded socket's exit is a no-op
    // for its successor's calls (`machine_driver::conn_lost`).
    let machine = {
        let mut guard = LINK_SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&id).and_then(|entry| entry.machine)
    };
    if let Some(machine) = machine {
        crate::machine_driver::conn_lost(&machine, id);
    }
}

/// Machine the socket `id` currently serves (`None` until its hello
/// was accepted, after supersession, or once unregistered).
fn link_socket_machine(id: u64) -> Option<String> {
    LINK_SOCKETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .and_then(|entry| entry.machine.clone())
}

/// The hello of the socket currently serving `machine`, if any
/// (claimed at hello-accept; see [`claim_link_socket_machine`]).
/// A draining superseded socket never wins: the claimant's hello
/// is the live one.
#[must_use]
pub fn live_machine_hello(machine: &str) -> Option<LinkHello> {
    let found = LINK_SOCKETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .find(|entry| !entry.draining && entry.machine.as_deref() == Some(machine))
        .and_then(|entry| entry.hello.clone());
    if found.is_some() {
        return found;
    }
    #[cfg(test)]
    {
        TEST_LIVE_HELLOS.lock().unwrap_or_else(|e| e.into_inner()).get(machine).cloned()
    }
    #[cfg(not(test))]
    {
        None
    }
}

#[cfg(test)]
static TEST_LIVE_HELLOS: std::sync::LazyLock<Mutex<HashMap<String, LinkHello>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Test-only: record `hello` for `machine` so [`live_machine_hello`]
/// resolves in-crate (round46 P3 machine-tool path tests need the
/// hello `home` without a socket; the claim path itself is private).
/// Deliberately NOT a LINK_SOCKETS entry: a fake socket would
/// pollute the real registry counts other tests assert on.
#[cfg(test)]
pub(crate) fn seed_live_machine_hello_for_test(machine: &str, hello: LinkHello) {
    TEST_LIVE_HELLOS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(machine.to_owned(), hello);
}

/// Signal the socket currently serving `machine` (if any) to close
/// with [`LINK_CLOSE_CODE`] (bare 1008, no reason) and return how
/// many sockets were signalled. Used by machine removal (upstream
/// `Machines.remove` ends the machine and its live link at once).
/// An Iroh-served socket (see [`IROH_LINK_CONNS`]) is ended too: the
/// generic close signal wakes its serve task, and the registered
/// `Connection` is also closed directly (bare
/// `Connection::close(1008)`) so the end does not wait on that task.
#[must_use]
pub fn close_live_machine_socket(machine: &str) -> usize {
    let entries: Vec<(u64, mpsc::UnboundedSender<u16>)> = LINK_SOCKETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, entry)| entry.machine.as_deref() == Some(machine))
        .map(|(id, entry)| (*id, entry.close_tx.clone()))
        .collect();
    let mut ended: HashSet<u64> = HashSet::new();
    for (id, sender) in &entries {
        if sender.send(LINK_CLOSE_CODE).is_ok() {
            ended.insert(*id);
        }
    }
    for id in entries.iter().map(|(id, _)| *id) {
        if let Some(conn) = iroh_link_conn(id) {
            conn.close(u32::from(LINK_CLOSE_CODE).into(), b"");
            ended.insert(id);
        }
    }
    ended.len()
}

/// How long an update waits for the worker's first answer
/// (`driver.ts` `UPDATE_DEADLINE = "30 seconds"`).
pub const LINK_UPDATE_DEADLINE_SECS: u64 = 30;

/// Why a machine update request could not settle over the link:
/// the connection was lost before the worker answered (upstream
/// `Unknown`), or the deadline passed (`UpdateTimeout`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineUpdateError {
    Lost,
    Timeout,
}

/// Deliver one reassembled worker→home application message to the
/// serving machine's driver (`crate::machine_driver`), socket-aware
/// (`deliver_value_from`): `fs`, `update` and `peer` replies whose
/// `req` matches settle that waiter on the shared pending counter
/// (upstream `deliverPending` — replies on a draining socket, or on
/// the active socket for a draining waiter, still land),
/// spawn-leg replies (`started` / `failed` / `output` / `exit` /
/// `stdin`) settle only from the active socket (a draining socket's
/// process replies are ignored, `driver.ts:554-560`), and
/// unsolicited `peer-closed{link}` deletes the link from the
/// driver's links set (`deliver_peer_closed`, `:561-565`) from the
/// current or a draining socket. Echo suppression is type-based in
/// the responder (see `handle_frame`): every message of these
/// consumed families — `fs`/`update`/`peer`/`peer-closed` plus the
/// spawn family — is never echoed, including unmatched/unknown-id
/// process messages and malformed peer/process shapes (the driver
/// returns `false`, upstream drops them silently,
/// `driver.ts:530-558`; malformed shapes drop silently with the
/// link staying open — the spawn-family deviation noted here
/// applies to peer shapes too, no echo). Unknown other types
/// (`ping`, … — the peer remainder is gone in P1) keep the echo
/// stand-in and are not delivered here. Returns whether a
/// waiter/process/link settled.
fn deliver_machine_app(socket_id: u64, app: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(app) else {
        return false;
    };
    let Some(msg_type) = crate::machine_wire::message_type(&value) else {
        return false;
    };
    let is_rpc = matches!(msg_type, "fs" | "update" | "peer");
    let is_process = matches!(msg_type, "started" | "failed" | "output" | "exit" | "stdin");
    let is_peer_closed = msg_type == "peer-closed";
    if !is_rpc && !is_process && !is_peer_closed {
        return false;
    }
    let Some(machine) = link_socket_machine(socket_id) else {
        return false;
    };
    let driver = crate::machine_driver::driver_for(&machine);
    // Socket-aware: RPC replies may settle current+draining pending;
    // process replies require this socket to be the active one. A
    // malformed spawn-family message parses to no delivery inside
    // the driver (dropped silently, never echoed; see above).
    driver.deliver_value_from(Some(socket_id), &value)
}

/// Ask the worker currently serving `machine` to update to
/// `version` (`mode` as given) and wait for its first answer: the
/// minimal update leg (`driver.ts` `update` over `sendRequest`;
/// the full worker driver is deferred). Sends
/// `{type:"update", req, version, mode}` over the live link and
/// resolves with the worker's reply JSON (`{ok, state?, …}`).
///
/// # Errors
/// [`MachineUpdateError::Lost`] when no socket serves the machine,
/// the send fails, or the link dies before the answer;
/// [`MachineUpdateError::Timeout`] after
/// [`LINK_UPDATE_DEADLINE_SECS`].
pub async fn request_machine_update(machine: &str, version: &str, mode: &str) -> Result<Value, MachineUpdateError> {
    // The per-machine driver owns the req counter and pending map
    // (shared with fs); this is a thin deadline/mapping shim so the
    // route's pinned success/refusal shapes are unchanged.
    let Some(driver) = crate::machine_driver::live_driver(machine) else {
        return Err(MachineUpdateError::Lost);
    };
    match driver
        .call_update(version, mode, Duration::from_secs(LINK_UPDATE_DEADLINE_SECS))
        .await
    {
        Ok(value) => Ok(value),
        Err(crate::machine_driver::DriverCallError::Timeout) => Err(MachineUpdateError::Timeout),
        Err(crate::machine_driver::DriverCallError::Offline | crate::machine_driver::DriverCallError::Lost) => {
            Err(MachineUpdateError::Lost)
        }
    }
}

/// Number of live machine-link sockets (tests).
#[must_use]
#[allow(dead_code)]
pub fn machine_link_socket_count() -> usize {
    LINK_SOCKETS.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Signal every live machine-link socket to close with `code` and
/// return how many were signalled (mirrors
/// `pty_ws::close_all_client_mcp`): non-blocking unbounded sends; the
/// owning socket task sends the actual bare `Close` frame. Server
/// shutdown calls this with [`LINK_CLOSE_CODE`] (1008) before
/// graceful-draining, upstream's routes-scope release closing every
/// client with `CLOSE`.
pub fn close_all_machine_links(code: u16) -> usize {
    let entries: Vec<(u64, mpsc::UnboundedSender<u16>)> = LINK_SOCKETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(id, entry)| (*id, entry.close_tx.clone()))
        .collect();
    let mut ended: HashSet<u64> = HashSet::new();
    for (id, sender) in &entries {
        if sender.send(code).is_ok() {
            ended.insert(*id);
        }
    }
    // Iroh-served links (server shutdown closes them here too, via
    // the registry, bare `Connection::close(code)`): distinct socket
    // ids, so an Iroh socket counted via its generic signal above
    // is not double-counted.
    for (id, conn) in iroh_link_conns_snapshot() {
        conn.close(u32::from(code).into(), b"");
        ended.insert(id);
    }
    ended.len()
}

/// Wire protocol range this home speaks (`wire.ts` `PROTOCOL_MIN` /
/// `PROTOCOL_MAX`): upstream's `PROTOCOL` is the single literal 3,
/// so the `hello-refused` hint advertises min=max=3.
pub const LINK_PROTOCOL_MIN: i64 = 3;
/// See [`LINK_PROTOCOL_MIN`].
pub const LINK_PROTOCOL_MAX: i64 = 3;
/// Worker version recommended in a `hello-refused` hint to a worker
/// older than [`LINK_PROTOCOL_MIN`] (`wire.ts` `WORKER_VERSION`).
pub const LINK_WORKER_VERSION: &str = "0.2.0";
/// Per-read handshake deadline while hello is still pending
/// (upstream `Link.serve` bounds handshake + hello at 10 seconds:
/// `link.ts` `DEADLINE`). Applied per carrier read in this slice.
pub const LINK_HANDSHAKE_TIMEOUT_SECS: u64 = 10;
/// How often a served link is pinged (`handlers/machine.ts` `PING =
/// "30 seconds"`, `:62-63`): the WS-route keepalive sends a protocol
/// ping every interval and drops the socket (terminate, no close
/// frame) once a whole interval passes with nothing heard from the
/// peer (`keepalive`, `:278-294`; forked per admitted link at
/// `:377`). The Iroh route has no such ping — its QUIC keep-alive /
/// idle timeout take its place (`core/src/machine/iroh.ts:13-14`) —
/// so this applies to the WebSocket carrier served here only.
pub const LINK_PING_INTERVAL_SECS: u64 = 30;

/// Upstream carrier send-stall window (`handlers/machine.ts`
/// `STALL = "60 seconds"`): a carrier frame the peer has not taken
/// within one window with no buffer progress terminates the
/// socket (`transport.terminate()`).
pub const LINK_STALL_SECS: u64 = 60;

/// Upstream close grace (`handlers/machine.ts` `CLOSING = "5
/// seconds"`): after the home sends its close on an *admitted*
/// link it waits this long for the peer's close reply before
/// terminating the socket. Refused (stranger) closes are
/// immediate.
pub const LINK_CLOSE_GRACE_SECS: u64 = 5;

/// One keepalive tick verdict: send a protocol ping, or drop the
/// socket without a close frame (upstream `transport.terminate()`,
/// which the peer observes as an abnormal closure, code 1006).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKeepaliveAction {
    Ping,
    Terminate,
}

/// Upstream's served-link keepalive as a pure state machine
/// (`handlers/machine.ts` `keepalive`, `:278-294`): a peer heard
/// from (pong, ping or any message) since the last ping earns the
/// next one; a whole interval with nothing heard — and reading
/// paused at neither end of it, since nothing sent while paused
/// can be seen — terminates. `heard` starts true, so the first
/// ping goes out immediately when the link opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkKeepalive {
    heard: bool,
    paused_at_interval_start: bool,
    terminated: bool,
}

impl Default for LinkKeepalive {
    fn default() -> Self {
        Self::new()
    }
}

impl LinkKeepalive {
    /// Fresh keepalive for a newly opened link (upstream's
    /// `interval = { heard: true, paused: false }`).
    #[must_use]
    pub fn new() -> Self {
        Self {
            heard: true,
            paused_at_interval_start: false,
            terminated: false,
        }
    }

    /// Anything arrived from the peer (pong, ping, or a message).
    pub fn hear(&mut self) {
        self.heard = true;
    }

    /// Whether the socket has been terminated by a silent interval.
    #[must_use]
    pub fn terminated(&self) -> bool {
        self.terminated
    }

    /// Advance one interval: `is_paused` is whether reading is
    /// paused at this end of the interval. Mirrors upstream's loop
    /// condition `while (heard || paused || transport.isPaused)`
    /// evaluated at each iteration head.
    pub fn tick(&mut self, is_paused: bool) -> LinkKeepaliveAction {
        if self.terminated || (!self.heard && !self.paused_at_interval_start && !is_paused) {
            self.terminated = true;
            return LinkKeepaliveAction::Terminate;
        }
        self.heard = false;
        self.paused_at_interval_start = is_paused;
        LinkKeepaliveAction::Ping
    }
}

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

/// A worker hello that passed [`parse_link_hello`] (upstream
/// `Hello`, `wire.ts:75-105`, §4.2): `shell` absent defaults to
/// `"sh"` at the driver (`driver.ts:153-157`); `links` /
/// `capabilities` absent read as empty; `processes` is required by
/// the parser and every entry is validated (any malformed entry
/// refuses the whole hello, see [`parse_link_hello`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkHello {
    pub protocol: i64,
    pub os: String,
    pub arch: String,
    pub home: String,
    pub shell: Option<String>,
    pub instance: String,
    pub processes: Vec<crate::machine_wire::ListedProcess>,
    pub links: Vec<String>,
    pub version: Option<String>,
    pub capabilities: Vec<String>,
}

/// Outcome of parsing a worker's first Frames message
/// (`link.ts` `parseHello`).
#[derive(Debug, Clone, PartialEq)]
pub enum LinkHelloParse {
    Accepted(LinkHello),
    /// Decodable `{type:"hello", protocol}` outside [3, 3].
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
    // `optionalKey` fields (`wire.ts:88,99,101-103`): absent is fine,
    // present must carry exactly the declared type — a present `null`
    // (or any other wrong type) refuses the whole hello, it does not
    // read as absent.
    let optional_string = |key: &str| -> Option<Option<String>> {
        match value.get(key) {
            None => Some(None),
            Some(v) => v.as_str().map(|s| Some(s.to_owned())),
        }
    };
    let (Some(shell), Some(version)) = (optional_string("shell"), optional_string("version")) else {
        return LinkHelloParse::ProtocolError;
    };
    // Optional string arrays: absent reads empty (behaviorally the
    // gate/`links` default); present `null`, a non-array, or any
    // non-string entry refuses the whole hello.
    let string_list = |key: &str| -> Option<Vec<String>> {
        match value.get(key) {
            None => Some(Vec::new()),
            Some(Value::Array(items)) => items.iter().map(|item| item.as_str().map(str::to_owned)).collect(),
            Some(_) => None,
        }
    };
    let (Some(links), Some(capabilities)) = (string_list("links"), string_list("capabilities")) else {
        return LinkHelloParse::ProtocolError;
    };
    // `processes` was required to be an array above; every entry must
    // decode as one of the three `ListedProcess` variants
    // (`wire.ts:91-97`) — any malformed entry refuses the whole hello
    // (`decodeHello` whole-`Hello` decode, `link.ts:215-216`), never
    // a per-entry skip.
    let Some(processes) = value
        .get("processes")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().map(parse_listed_process).collect::<Option<Vec<_>>>())
    else {
        return LinkHelloParse::ProtocolError;
    };
    LinkHelloParse::Accepted(LinkHello {
        protocol: protocol_i,
        os,
        arch,
        home,
        shell,
        instance,
        processes,
        links,
        version,
        capabilities,
    })
}

/// Parse one hello `processes[]` entry
/// (`{id,pid,bytes,state:"running"} | {…,state:"exited",code:int} |
/// {…,state:"exited",code:null,signal}`, `wire.ts:91-97`) via the
/// wire layer's strict
/// [`crate::machine_wire::parse_listed_process`]; `None` when it
/// does not decode, which refuses the whole hello (no per-entry
/// skip).
fn parse_listed_process(entry: &Value) -> Option<crate::machine_wire::ListedProcess> {
    crate::machine_wire::parse_listed_process(entry)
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

/// Why a proven worker's hello was refused (upstream
/// `Machine.Refusal`, `schema/machine.ts:42-47`): the worker speaks
/// another protocol (`worker` as sent, `server` is this home's
/// [`LINK_PROTOCOL_MIN`]), or its first message could not be read.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkHelloRefusal {
    ProtocolMismatch { worker: f64 },
    ProtocolError,
}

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
/// 6. Frames loop: every further reassembled application payload
///    that is not a second hello is echoed back as one Frames
///    message (the stand-in's remainder, e.g. `ping`), except
///    `update`/`fs`/`peer` replies, unsolicited `peer-closed`, and
///    the spawn family (`started`/`failed`/`output`/`exit`/`stdin`),
///    which are captured for delivery in the run loop
///    ([`MachineLinkResponder::take_open_app`],
///    `crate::machine_driver`) and never echoed (upstream settles
///    the request with the first answer and logs later progress;
///    unmatched/malformed process or peer messages are dropped
///    silently — round44 P1 removed the `peer-*` echo remainder).
///
/// Rekeying at 2^20 messages per direction and snapshot/resume
/// (library-level, live-transport) are wired here; mux
/// (protocol 4) and the `Machines.connect` driver are not done
/// here: a protocol-4 hello is a mismatch like any other
/// non-3 protocol (hint, then close).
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
    hello_refusal: Option<LinkHelloRefusal>,
    /// Last reassembled open-phase application message, captured
    /// for the run loop's pending delivery (`update` replies).
    open_app: Option<Vec<u8>>,
    reassembly: Vec<u8>,
    rekey_interval: u64,
}

/// Library-level resumable snapshot of an open protocol-3 link:
/// the upstream `Link.Resumable` shape (`link.ts:77–88`) minus the
/// protocol-4 `mux` state. Produced only at a Frames message
/// boundary — upstream `persist` likewise reports `undefined`
/// while a message is half across in either direction
/// (`link.ts:98`, `open`'s `save` at `link.ts:292–308`), because
/// resuming then would splice its pieces. Carries both cipher keys,
/// nonces and counters so [`MachineLinkResponder::resume`] can
/// rebuild the transport in a new process (cold boot).
#[derive(Clone, PartialEq, Eq)]
pub struct LinkResumeSnapshot {
    /// Machine the handshake proved.
    pub machine: String,
    /// Hello the driver is given (protocol 3 only here).
    pub hello: LinkHello,
    /// Worker Ed25519 public key the handshake proved.
    pub worker_key: Option<[u8; 32]>,
    /// Outgoing transport CipherState key at snapshot time.
    pub send_key: [u8; 32],
    /// Incoming transport CipherState key at snapshot time.
    pub receive_key: [u8; 32],
    /// Send nonce of the live transport at snapshot time.
    pub send_nonce: u64,
    /// Receive nonce of the live transport at snapshot time.
    pub receive_nonce: u64,
    /// Successful encrypts at snapshot time (== `send_nonce`).
    pub sent_messages: u64,
    /// Successful decrypts at snapshot time (== `receive_nonce`).
    pub received_messages: u64,
    /// Per-direction rekey interval the link was served with.
    pub rekey_interval: u64,
}

impl std::fmt::Debug for LinkResumeSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkResumeSnapshot")
            .field("machine", &self.machine)
            .field("hello", &self.hello)
            .field("worker_key", &self.worker_key)
            .field("send_nonce", &self.send_nonce)
            .field("receive_nonce", &self.receive_nonce)
            .field("sent_messages", &self.sent_messages)
            .field("received_messages", &self.received_messages)
            .field("rekey_interval", &self.rekey_interval)
            .finish_non_exhaustive()
    }
}

impl LinkResumeSnapshot {
    /// Build the upstream `Link.Resumable` attachment JSON (the
    /// `Attachment` schema at `workerd-machine-link.ts:100`: `v: 1`
    /// plus the Resumable fields): hello with processes emptied and
    /// links omitted, optional `key` (worker key base64url), and
    /// `transport.send`/`receive` each carrying its key base64url plus
    /// a decimal nonce string (`CipherStateSnapshot`,
    /// `workerd-machine-link.ts:71–84`). Keys are never logged.
    #[must_use]
    pub fn to_attachment(&self) -> Value {
        let hello = &self.hello;
        let mut hello_json = json!({
            "type": "hello",
            "protocol": hello.protocol,
            "os": hello.os,
            "arch": hello.arch,
            "home": hello.home,
            "instance": hello.instance,
            "processes": [],
        });
        if let Some(shell) = &hello.shell {
            hello_json["shell"] = json!(shell);
        }
        if let Some(version) = &hello.version {
            hello_json["version"] = json!(version);
        }
        if !hello.capabilities.is_empty() {
            hello_json["capabilities"] = json!(hello.capabilities);
        }
        let mut attachment = json!({
            "v": 1,
            "machine": self.machine,
            "hello": hello_json,
            "transport": {
                "send": {
                    "key": crate::machine_noise::base64url_encode(&self.send_key),
                    "nonce": self.send_nonce.to_string(),
                },
                "receive": {
                    "key": crate::machine_noise::base64url_encode(&self.receive_key),
                    "nonce": self.receive_nonce.to_string(),
                },
            },
        });
        if let Some(key) = self.worker_key {
            attachment["key"] = json!(crate::machine_noise::base64url_encode(&key));
        }
        attachment
    }

    /// Decode a `Link.Resumable` attachment at `v: 1`; `None` for any
    /// malformed/foreign shape (wake closes that socket with 1008 and
    /// clears it). Nonce/restorability validation follows in
    /// [`MachineLinkResponder::resume`]. `rekey_interval` is the server's
    /// configured interval (upstream `Link.resume` caller's `fixed.rekeyInterval`).
    #[must_use]
    pub fn from_attachment_with_rekey_interval(value: &Value, rekey_interval: u64) -> Option<Self> {
        if value.get("v").and_then(Value::as_u64) != Some(1) {
            return None;
        }
        let machine = value
            .get("machine")
            .and_then(Value::as_str)
            .filter(|machine| !machine.is_empty())?
            .to_owned();
        let hello_value = value.get("hello")?;
        let hello = match parse_link_hello(&serde_json::to_vec(hello_value).ok()?) {
            LinkHelloParse::Accepted(hello) => hello,
            _ => return None,
        };
        let worker_key = match value.get("key") {
            None => None,
            Some(Value::String(key)) => Some(decode_link_secret_b64url(key)?),
            Some(_) => return None,
        };
        let direction = |field: &str| -> Option<([u8; 32], u64)> {
            let state = value.get("transport")?.get(field)?;
            let key = decode_link_secret_b64url(state.get("key")?.as_str()?)?;
            let nonce = state.get("nonce")?.as_str()?.parse::<u64>().ok()?;
            Some((key, nonce))
        };
        let (send_key, send_nonce) = direction("send")?;
        let (receive_key, receive_nonce) = direction("receive")?;
        Some(Self {
            machine,
            hello,
            worker_key,
            send_key,
            receive_key,
            send_nonce,
            receive_nonce,
            sent_messages: send_nonce,
            received_messages: receive_nonce,
            rekey_interval,
        })
    }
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
            hello_refusal: None,
            open_app: None,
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

    /// Why the worker's hello was refused, once [`Self::handle_hello`]
    /// rejected a proven worker's first Frames message (upstream
    /// records the refusal on the machine, `machines.ts:306`).
    #[must_use]
    pub fn hello_refusal(&self) -> Option<&LinkHelloRefusal> {
        self.hello_refusal.as_ref()
    }

    /// Take the last reassembled open-phase application message
    /// (see the `open_app` field); `None` at a message boundary the
    /// run loop has not been handed yet.
    pub fn take_open_app(&mut self) -> Option<Vec<u8>> {
        self.open_app.take()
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

    /// Consume an open session and take its live transport for a workerd
    /// hibernation resume (`WorkerdMachineLink` keeps the live transport
    /// in-process because snow cannot export live cipher keys).
    #[must_use]
    pub fn into_transport(self) -> Option<crate::machine_noise::Transport> {
        if self.phase != LINK_PHASE_OPEN {
            return None;
        }
        self.transport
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
    /// persists instead of clearing (`link.ts:292–308`). Carries
    /// both cipher keys and nonces; [`MachineLinkResponder::resume`]
    /// restores from it without the live transport.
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
            send_key: snap.send_key,
            receive_key: snap.receive_key,
            send_nonce: snap.send_nonce,
            receive_nonce: snap.receive_nonce,
            sent_messages: snap.sent_messages,
            received_messages: snap.received_messages,
            rekey_interval: snap.rekey_interval,
        })
    }

    /// Carry on an open link from a [`LinkResumeSnapshot`] with no
    /// handshake, no hello and no live transport (upstream `Link.resume`,
    /// `link.ts:400–430`): [`crate::machine_noise::Transport::restore`]
    /// rebuilds both AES-GCM cipher states from the carried keys and
    /// nonces, so a cold-booted process can resume from its attachment.
    /// The caller must have stopped the copy the snapshot was taken from —
    /// one live copy of each nonce. Rekey counters seed from the restored
    /// nonces (`nonce % interval`), matching upstream `Frames.rekeying`
    /// (`link.ts:411–414`).
    ///
    /// # Errors
    /// [`MachineLinkRefused`] on a spent/reserved nonce, a zero rekey
    /// interval, mismatched derived counters, a failed-cipher snapshot,
    /// or a protocol-4 snapshot (mux state is not carried here,
    /// mirroring upstream refusing resume without it, `link.ts:415`).
    pub fn resume(config: MachineLinkConfig, snapshot: LinkResumeSnapshot) -> Result<Self, MachineLinkRefused> {
        if snapshot.hello.protocol != 3
            || snapshot.rekey_interval == 0
            || snapshot.sent_messages != snapshot.send_nonce
            || snapshot.received_messages != snapshot.receive_nonce
        {
            return Err(MachineLinkRefused);
        }
        let transport = crate::machine_noise::Transport::restore(crate::machine_noise::TransportSnapshot {
            send_key: snapshot.send_key,
            receive_key: snapshot.receive_key,
            send_nonce: snapshot.send_nonce,
            receive_nonce: snapshot.receive_nonce,
            sent_messages: snapshot.sent_messages,
            received_messages: snapshot.received_messages,
            rekey_interval: snapshot.rekey_interval,
        })
        .map_err(|_| MachineLinkRefused)?;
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
            hello_refusal: None,
            open_app: None,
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

    /// Queue one application message for the worker: encrypt it as
    /// Frames pieces (the run loop sends the carrier messages).
    /// Home-initiated injection (the update leg); requires the
    /// transport (hello accepted).
    pub fn push_app(&mut self, message: &[u8]) -> Result<Vec<Vec<u8>>, MachineLinkRefused> {
        if self.phase != LINK_PHASE_OPEN {
            return self.refuse();
        }
        self.encrypt_frames(message)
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
        // stand-in, except `update`/`fs`/`peer` replies,
        // unsolicited `peer-closed` (round44 P1), and the spawn
        // family (`started`/`failed`/`output`/`exit`/`stdin`) —
        // captured for the run loop's delivery to the machine driver
        // and never echoed (echoing would also burn a send nonce the
        // worker never reads). Suppression is by `type` alone: an
        // unmatched/unknown-id process message and a malformed
        // spawn- or peer-family message (parse `None` downstream)
        // are dropped silently here too, not echoed (§1.6.1;
        // malformed-spawn deviation noted at `deliver_machine_app`
        // now also covers malformed peer shapes). Unknown other
        // types (`ping`, …) keep the echo verbatim.
        let parsed = serde_json::from_slice::<Value>(&app).ok();
        let msg_type = parsed
            .as_ref()
            .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_owned));
        if msg_type.as_deref() == Some("hello") {
            return self.refuse();
        }
        self.open_app = Some(app.clone());
        if matches!(
            msg_type.as_deref(),
            Some("update" | "fs" | "peer" | "peer-closed" | "started" | "failed" | "output" | "exit" | "stdin")
        ) {
            return Ok(MachineLinkReply {
                send: Vec::new(),
                close_after: false,
            });
        }
        let send = self.encrypt_frames(&app)?;
        Ok(MachineLinkReply { send, close_after: false })
    }

    #[allow(clippy::cast_precision_loss)] // 3 is exact in f64
    fn handle_hello(&mut self, app: &[u8]) -> Result<MachineLinkReply, MachineLinkRefused> {
        match parse_link_hello(app) {
            LinkHelloParse::Accepted(hello) => {
                self.hello = Some(hello);
                self.phase = LINK_PHASE_OPEN;
                Ok(MachineLinkReply {
                    send: Vec::new(),
                    close_after: false,
                })
            }
            LinkHelloParse::ProtocolMismatch { worker } => {
                self.hello_refusal = Some(LinkHelloRefusal::ProtocolMismatch { worker });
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
            LinkHelloParse::ProtocolError => {
                self.hello_refusal = Some(LinkHelloRefusal::ProtocolError);
                self.refuse()
            }
        }
    }
}

/// Outcome of one stall-guarded link send.
enum LinkSendOutcome {
    Sent,
    /// No progress within one stall window: upstream
    /// `transport.terminate()` — the caller drops the socket with
    /// no close frame.
    Stalled,
    /// Transport error: callers keep their former handling.
    Failed,
}

/// Count bytes accepted by the underlying stream so a slow-but-progressing
/// WebSocket send can be distinguished from a truly stalled peer
/// (`handlers/machine.ts` carrier `send`: re-checks `bufferedAmount`
/// progress across successive `STALL` windows). Wraps the tokio IO passed to
/// tokio-tungstenite for the production machine-link route.
struct CountingIo<T> {
    inner: T,
    written: Arc<AtomicU64>,
}

impl<T> CountingIo<T> {
    fn new(inner: T, written: Arc<AtomicU64>) -> Self {
        Self { inner, written }
    }
}

impl<T: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for CountingIo<T> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<T: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for CountingIo<T> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &result
            && *n > 0
        {
            this.written.fetch_add(u64::try_from(*n).unwrap_or(0), Ordering::Relaxed);
        }
        result
    }

    fn poll_write_vectored(self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = &result
            && *n > 0
        {
            this.written.fetch_add(u64::try_from(*n).unwrap_or(0), Ordering::Relaxed);
        }
        result
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// WebSocket stream over the production counted IO.
struct CountedLinkSocket {
    inner: tokio_tungstenite::WebSocketStream<CountingIo<hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>>>,
    written: Arc<AtomicU64>,
}

/// One link socket: the legacy axum WebSocket (unit harness/tests) or the
/// counted tokio-tungstenite stream used by the production upgrade route.
enum LinkSocket {
    Axum(WebSocket),
    Counted(CountedLinkSocket),
}

impl LinkSocket {
    async fn recv_link(&mut self) -> Option<Result<Message, ()>> {
        match self {
            Self::Axum(ws) => match ws.next().await {
                Some(Ok(message)) => Some(Ok(message)),
                Some(Err(_)) => Some(Err(())),
                None => None,
            },
            Self::Counted(ws) => loop {
                match ws.inner.next().await {
                    Some(Ok(message)) => {
                        if let Some(message) = tungstenite_message_to_axum(message) {
                            return Some(Ok(message));
                        }
                    }
                    Some(Err(_)) => return Some(Err(())),
                    None => return None,
                }
            },
        }
    }

    async fn send_link(&mut self, message: Message) -> Result<(), ()> {
        match self {
            Self::Axum(ws) => ws.send(message).await.map_err(|_| ()),
            Self::Counted(ws) => {
                let message = axum_message_to_tungstenite(message);
                futures_util::SinkExt::send(&mut ws.inner, message).await.map_err(|_| ())
            }
        }
    }

    fn write_progress(&self) -> Option<Arc<AtomicU64>> {
        match self {
            Self::Axum(_) => None,
            Self::Counted(ws) => Some(Arc::clone(&ws.written)),
        }
    }
}

type TsMessage = tokio_tungstenite::tungstenite::Message;
type TsCloseFrame = tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
type TsUtf8Bytes = tokio_tungstenite::tungstenite::protocol::frame::Utf8Bytes;
type TsCloseCode = tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

fn axum_message_to_tungstenite(message: Message) -> TsMessage {
    match message {
        Message::Text(text) => TsMessage::Text(TsUtf8Bytes::from(text.as_str())),
        Message::Binary(bytes) => TsMessage::Binary(bytes),
        Message::Ping(bytes) => TsMessage::Ping(bytes),
        Message::Pong(bytes) => TsMessage::Pong(bytes),
        Message::Close(None) => TsMessage::Close(None),
        Message::Close(Some(frame)) => TsMessage::Close(Some(TsCloseFrame {
            code: TsCloseCode::from(frame.code),
            reason: TsUtf8Bytes::from(frame.reason.as_str()),
        })),
    }
}

fn tungstenite_message_to_axum(message: TsMessage) -> Option<Message> {
    match message {
        TsMessage::Text(text) => Some(Message::Text(text.as_str().to_owned().into())),
        TsMessage::Binary(bytes) => Some(Message::Binary(bytes)),
        TsMessage::Ping(bytes) => Some(Message::Ping(bytes)),
        TsMessage::Pong(bytes) => Some(Message::Pong(bytes)),
        TsMessage::Close(None) => Some(Message::Close(None)),
        TsMessage::Close(Some(frame)) => Some(Message::Close(Some(CloseFrame {
            code: u16::from(frame.code),
            reason: frame.reason.as_str().to_owned().into(),
        }))),
        TsMessage::Frame(_) => None,
    }
}

/// RFC 6455 `Sec-WebSocket-Accept` for the server handshake: base64(SHA-1(key
/// + GUID)) (`ws`/axum equivalent for the manual counted upgrade response).
pub(crate) fn machine_link_websocket_accept(key: &str) -> String {
    use base64::Engine as _;
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(hasher.finalize())
}

/// Send one link frame under the stall watchdog (`handlers/machine.ts`
/// carrier `send`): the frame must complete within `stall`, or make write
/// progress (`bufferedAmount` decreasing) at each window boundary. No
/// progress for one whole window terminates the socket (upstream
/// `transport.terminate()`). When no progress counter is available (axum
/// fallback), a single send exceeding one window is terminal.
async fn link_send_with_progress<F>(send: F, progress: Option<Arc<AtomicU64>>, stall: Duration) -> LinkSendOutcome
where
    F: Future<Output = Result<(), ()>>,
{
    let Some(progress) = progress else {
        return match tokio::time::timeout(stall, send).await {
            Ok(Ok(())) => LinkSendOutcome::Sent,
            Ok(Err(())) => LinkSendOutcome::Failed,
            Err(_) => LinkSendOutcome::Stalled,
        };
    };
    tokio::pin!(send);
    let mut last = progress.load(Ordering::Relaxed);
    loop {
        tokio::select! {
            biased;
            result = &mut send => return match result {
                Ok(()) => LinkSendOutcome::Sent,
                Err(()) => LinkSendOutcome::Failed,
            },
            () = tokio::time::sleep(stall) => {
                let now = progress.load(Ordering::Relaxed);
                if now > last {
                    last = now;
                } else {
                    return LinkSendOutcome::Stalled;
                }
            }
        }
    }
}

async fn link_ws_send(ws: &mut LinkSocket, message: Message, stall: Duration) -> LinkSendOutcome {
    let progress = ws.write_progress();
    let send = ws.send_link(message);
    link_send_with_progress(send, progress, stall).await
}

/// Close with grace (r64): send the bare 1008 close, then wait
/// up to `grace` for the peer's close reply (or EOF) before the
/// caller drops the socket — upstream's release path
/// (`socket.close(CLOSE)`, wait `CLOSING`, then `terminate()`).
/// Zero grace is the former immediate close (stranger refusals).
async fn close_machine_link_grace(ws: &mut LinkSocket, grace: Duration) {
    close_machine_link(ws).await;
    if grace.is_zero() {
        return;
    }
    let _ = tokio::time::timeout(grace, async {
        while let Some(Ok(message)) = ws.recv_link().await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

async fn close_machine_link(ws: &mut LinkSocket) {
    // Bounded (upstream `terminate()` is immediate): a peer that
    // is not reading must not wedge refusal paths forever.
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        ws.send_link(Message::Close(Some(CloseFrame {
            code: LINK_CLOSE_CODE,
            reason: String::new().into(),
        }))),
    )
    .await;
}

/// Production machine-link socket from a hyper upgrade: wraps the upgraded
/// IO in write-progress accounting and speaks tokio-tungstenite with the
/// upstream `MAX_FRAME` incoming cap, then runs the shared link loop.
pub(crate) async fn machine_link_ws_upgraded(
    upgraded: hyper::upgrade::Upgraded,
    config: MachineLinkConfig,
    permit: Option<LinkHandshakePermit>,
) {
    let written = Arc::new(AtomicU64::new(0));
    let io = CountingIo::new(hyper_util::rt::TokioIo::new(upgraded), Arc::clone(&written));
    let ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default().max_message_size(Some(65_535));
    let inner =
        tokio_tungstenite::WebSocketStream::from_raw_socket(io, tokio_tungstenite::tungstenite::protocol::Role::Server, Some(ws_config))
            .await;
    let socket = LinkSocket::Counted(CountedLinkSocket { inner, written });
    machine_link_ws_with_timeouts_impl(
        socket,
        config,
        permit,
        Duration::from_secs(LINK_PING_INTERVAL_SECS),
        Duration::from_secs(LINK_STALL_SECS),
        Duration::from_secs(LINK_HANDSHAKE_TIMEOUT_SECS),
        Duration::from_secs(LINK_CLOSE_GRACE_SECS),
    )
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
    machine_link_ws_with_permit(ws, config, None).await;
}

/// [`machine_link_ws_with_config`] carrying the caller's handshake
/// place ([`try_acquire_link_handshake`], taken pre-upgrade by the
/// route so a full house is a pre-upgrade 503): released when the
/// hello is accepted or when the socket task ends, whichever first.
/// The keepalive runs at [`LINK_PING_INTERVAL_SECS`].
pub async fn machine_link_ws_with_permit(ws: WebSocket, config: MachineLinkConfig, permit: Option<LinkHandshakePermit>) {
    machine_link_ws_with_ping_interval(ws, config, permit, Duration::from_secs(LINK_PING_INTERVAL_SECS)).await;
}

/// [`machine_link_ws_with_permit`] with an explicit keepalive
/// interval (production callers pass [`LINK_PING_INTERVAL_SECS`];
/// tests shorten it exactly as upstream's TestClock legs shorten
/// 30 seconds).
pub async fn machine_link_ws_with_ping_interval(
    ws: WebSocket,
    config: MachineLinkConfig,
    permit: Option<LinkHandshakePermit>,
    ping_interval: Duration,
) {
    machine_link_ws_with_ping_and_stall(ws, config, permit, ping_interval, Duration::from_secs(LINK_STALL_SECS)).await;
}

/// [`machine_link_ws_with_ping_interval`] with an explicit
/// send-stall window (production: [`LINK_STALL_SECS`]; wire tests
/// shorten it as upstream's TestClock legs shorten 60 seconds).
pub async fn machine_link_ws_with_ping_and_stall(
    ws: WebSocket,
    config: MachineLinkConfig,
    permit: Option<LinkHandshakePermit>,
    ping_interval: Duration,
    stall_timeout: Duration,
) {
    machine_link_ws_with_timeouts(
        ws,
        config,
        permit,
        ping_interval,
        stall_timeout,
        Duration::from_secs(LINK_HANDSHAKE_TIMEOUT_SECS),
        Duration::from_secs(LINK_CLOSE_GRACE_SECS),
    )
    .await;
}

/// [`machine_link_ws_with_ping_and_stall`] with explicit total
/// handshake deadline and close grace (production:
/// [`LINK_HANDSHAKE_TIMEOUT_SECS`] / [`LINK_CLOSE_GRACE_SECS`];
/// wire tests shorten both exactly as upstream's TestClock legs
/// shorten 10s/5s).
pub async fn machine_link_ws_with_timeouts(
    ws: WebSocket,
    config: MachineLinkConfig,
    permit: Option<LinkHandshakePermit>,
    ping_interval: Duration,
    stall_timeout: Duration,
    handshake_timeout: Duration,
    close_grace_timeout: Duration,
) {
    machine_link_ws_with_timeouts_impl(
        LinkSocket::Axum(ws),
        config,
        permit,
        ping_interval,
        stall_timeout,
        handshake_timeout,
        close_grace_timeout,
    )
    .await;
}

async fn machine_link_ws_with_timeouts_impl(
    ws: LinkSocket,
    config: MachineLinkConfig,
    permit: Option<LinkHandshakePermit>,
    ping_interval: Duration,
    stall_timeout: Duration,
    handshake_timeout: Duration,
    close_grace_timeout: Duration,
) {
    let (close_tx, close_rx) = mpsc::unbounded_channel::<u16>();
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let socket_id = register_link_socket(close_tx, out_tx);
    machine_link_ws_run(
        ws,
        config,
        permit,
        close_rx,
        out_rx,
        socket_id,
        ping_interval,
        stall_timeout,
        handshake_timeout,
        close_grace_timeout,
    )
    .await;
    let claimed = link_socket_machine(socket_id);
    unregister_link_socket(socket_id);
    if let Some(machine) = claimed {
        // Socket ended: the machine's HTTP status falls back to
        // offline (paired) — see `routes_misc::machine_link_dropped`.
        crate::routes_misc::machine_link_dropped(socket_id, &machine);
    }
}

async fn machine_link_ws_run(
    ws: LinkSocket,
    config: MachineLinkConfig,
    mut permit: Option<LinkHandshakePermit>,
    mut close_rx: mpsc::UnboundedReceiver<u16>,
    mut out_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    socket_id: u64,
    ping_interval: Duration,
    stall_timeout: Duration,
    handshake_timeout: Duration,
    close_grace_timeout: Duration,
) {
    let mut ws = ws;
    let shutdown_code = Arc::new(AtomicU64::new(u64::MAX));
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
    // Served-link keepalive (upstream forks it once the link is
    // admitted, `machine.ts:377`): created at hello-accept below,
    // pinging on `ping_interval` cadence until a silent interval
    // terminates the socket. A zero interval falls back to the
    // production constant rather than busy-pinging.
    let ping_interval = if ping_interval.is_zero() {
        Duration::from_secs(LINK_PING_INTERVAL_SECS)
    } else {
        ping_interval
    };
    let stall_timeout = if stall_timeout.is_zero() {
        Duration::from_secs(LINK_STALL_SECS)
    } else {
        stall_timeout
    };
    let handshake_timeout = if handshake_timeout.is_zero() {
        Duration::from_secs(LINK_HANDSHAKE_TIMEOUT_SECS)
    } else {
        handshake_timeout
    };
    let close_grace_timeout = if close_grace_timeout.is_zero() {
        Duration::from_secs(LINK_CLOSE_GRACE_SECS)
    } else {
        close_grace_timeout
    };
    // Total handshake deadline (upstream `Effect.timeout` around
    // handshake + first Frames read): measured from serve start,
    // not reset by trickling partial progress.
    let handshake_deadline = tokio::time::Instant::now() + handshake_timeout;
    let mut keepalive: Option<LinkKeepalive> = None;
    let mut next_ping_at: Option<tokio::time::Instant> = None;
    enum Waited {
        Message(Option<Result<Message, ()>>),
        Tick,
        Signal,
        Outbound(Vec<u8>),
    }
    loop {
        if queue.is_empty() {
            // Wait for the next socket message, the per-read handshake
            // deadline (pre-hello only), or a shutdown close signal
            // (`close_all_machine_links`): biased to the signal so a
            // stopping server's close is not stuck behind a quiet peer.
            let waited = if session.is_open() {
                let signalled = shutdown_code.clone();
                let tick = async move {
                    match next_ping_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    biased;
                    code = close_rx.recv() => {
                        if let Some(code) = code {
                            signalled.store(u64::from(code), Ordering::Relaxed);
                        }
                        Waited::Signal
                    }
                    app = out_rx.recv() => match app {
                        Some(app) => Waited::Outbound(app),
                        // Every sender gone (registry entry dropped
                        // while this loop still runs): park forever.
                        None => Waited::Outbound(std::future::pending::<Vec<u8>>().await),
                    },
                    next = ws.recv_link() => Waited::Message(next),
                    () = tick => Waited::Tick,
                }
            } else {
                let signalled = shutdown_code.clone();
                match tokio::time::timeout_at(handshake_deadline, async {
                    tokio::select! {
                        biased;
                        code = close_rx.recv() => {
                            if let Some(code) = code {
                                signalled.store(u64::from(code), Ordering::Relaxed);
                            }
                            Waited::Signal
                        }
                        next = ws.recv_link() => Waited::Message(next),
                    }
                })
                .await
                {
                    Ok(waited) => waited,
                    Err(_) => {
                        close_machine_link(&mut ws).await;
                        return;
                    }
                }
            };
            if matches!(waited, Waited::Tick) {
                // Keepalive interval elapsed while reading (this
                // wait), so the peer is not paused at this end.
                // Terminate drops the socket with no close frame —
                // upstream `transport.terminate()` — and the peer
                // observes an abnormal closure.
                if let Some(keepalive) = keepalive.as_mut() {
                    match keepalive.tick(false) {
                        LinkKeepaliveAction::Ping => {
                            if !matches!(
                                link_ws_send(&mut ws, Message::Ping(Vec::new().into()), stall_timeout).await,
                                LinkSendOutcome::Sent
                            ) {
                                return;
                            }
                        }
                        LinkKeepaliveAction::Terminate => return,
                    }
                }
                next_ping_at = Some(tokio::time::Instant::now() + ping_interval);
                continue;
            }
            if let Waited::Outbound(app) = &waited {
                // Home-initiated application message (the update
                // leg): encrypt and send it on the carrier. An
                // empty payload is the closed-channel park above.
                if app.is_empty() {
                    continue;
                }
                match session.push_app(app.as_slice()) {
                    Ok(carriers) => {
                        let mut failed = false;
                        for out in carriers {
                            let wire = if mode == Mode::Framed {
                                match crate::machine_carrier::encode(&out) {
                                    Ok(wire) => wire,
                                    Err(_) => {
                                        failed = true;
                                        break;
                                    }
                                }
                            } else {
                                out
                            };
                            match link_ws_send(&mut ws, Message::Binary(wire.into()), stall_timeout).await {
                                LinkSendOutcome::Sent => {}
                                // Stalled: terminate the socket
                                // (drop, no close frame), upstream.
                                LinkSendOutcome::Stalled => return,
                                LinkSendOutcome::Failed => {
                                    failed = true;
                                    break;
                                }
                            }
                        }
                        if failed {
                            close_machine_link_grace(&mut ws, close_grace_timeout).await;
                            return;
                        }
                    }
                    Err(_) => {
                        close_machine_link_grace(&mut ws, close_grace_timeout).await;
                        return;
                    }
                }
                continue;
            }
            let Waited::Message(next) = waited else {
                // Shutdown signalled: bare close with the signalled
                // code (1008 on server stop), no reason.
                let code = shutdown_code.load(Ordering::Relaxed);
                if code != u64::MAX {
                    let _ = ws
                        .send_link(Message::Close(Some(CloseFrame {
                            code: u16::try_from(code).unwrap_or(LINK_CLOSE_CODE),
                            reason: String::new().into(),
                        })))
                        .await;
                    // Drain for the peer's close reply so the
                    // eventual drop is a FIN after our frame, not a
                    // reset racing it (client_mcp pattern). Admitted
                    // links get the full upstream close grace;
                    // pre-admission keeps the former brief drain.
                    let drain_window = if session.is_open() {
                        close_grace_timeout
                    } else {
                        std::time::Duration::from_millis(500)
                    };
                    let _ = tokio::time::timeout(drain_window, async {
                        while let Some(Ok(message)) = ws.recv_link().await {
                            if matches!(message, Message::Close(_)) {
                                break;
                            }
                        }
                    })
                    .await;
                }
                return;
            };
            let Some(Ok(message)) = next else {
                return;
            };
            match message {
                Message::Binary(bytes) => {
                    // Any message from the peer answers the keepalive
                    // ping (upstream listens on "message" too).
                    if let Some(keepalive) = keepalive.as_mut() {
                        keepalive.hear();
                    }
                    if mode == Mode::Raw {
                        queue.push_back(bytes.to_vec());
                    } else if mode == Mode::Framed {
                        match decoder.push(&bytes) {
                            Ok(messages) => queue.extend(messages),
                            Err(_) => {
                                let grace = if session.is_open() { close_grace_timeout } else { Duration::ZERO };
                                close_machine_link_grace(&mut ws, grace).await;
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
                                let grace = if session.is_open() { close_grace_timeout } else { Duration::ZERO };
                                close_machine_link_grace(&mut ws, grace).await;
                                return;
                            }
                        }
                    }
                }
                // A text message ends the carrier before anything
                // is decrypted (upstream WS `carrier`).
                Message::Text(_) => {
                    let grace = if session.is_open() { close_grace_timeout } else { Duration::ZERO };
                    close_machine_link_grace(&mut ws, grace).await;
                    return;
                }
                Message::Ping(payload) => {
                    if let Some(keepalive) = keepalive.as_mut() {
                        keepalive.hear();
                    }
                    // RFC 6455 §5.5.2: a ping is answered with a pong
                    // carrying the same payload (the `ws` library does
                    // this under upstream's transport, whose keepalive
                    // also counts the ping itself as the peer heard).
                    if !matches!(
                        link_ws_send(&mut ws, Message::Pong(payload), stall_timeout).await,
                        LinkSendOutcome::Sent
                    ) {
                        return;
                    }
                }
                Message::Pong(_) => {
                    if let Some(keepalive) = keepalive.as_mut() {
                        keepalive.hear();
                    }
                }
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
                    if !matches!(
                        link_ws_send(&mut ws, Message::Binary(wire.into()), stall_timeout).await,
                        LinkSendOutcome::Sent
                    ) {
                        return;
                    }
                }
                if let Some(app) = session.take_open_app() {
                    // Worker→home application message: settle a
                    // pending fs/update waiter, or deliver a spawn
                    // reply to the process table, in the machine
                    // driver when this is its message (everything
                    // else keeps the echo stand-in; consumed types
                    // never echo — see `deliver_machine_app`).
                    deliver_machine_app(socket_id, &app);
                }
                if reply.close_after {
                    // Hello refused (protocol mismatch): record the
                    // refusal on the machine's HTTP store before
                    // the bare close goes out.
                    if let (Some(machine), Some(key), Some(refusal)) = (
                        session.machine().map(str::to_owned),
                        session.worker_key(),
                        session.hello_refusal().cloned(),
                    ) {
                        crate::routes_misc::machine_link_refused(socket_id, &machine, key, refusal);
                    }
                    close_machine_link(&mut ws).await;
                    return;
                }
                // Handshake settled (hello accepted): the place goes
                // back while the open socket runs on permit-free.
                if session.is_open()
                    && let Some(permit) = permit.as_mut()
                {
                    permit.release();
                }
                // First open transition: this connection is now the
                // machine's served connection, so any prior socket
                // for the same machine is superseded (bare 1008 —
                // see `claim_link_socket_machine`), and the
                // keepalive starts with its immediate first ping.
                if session.is_open() && keepalive.is_none() {
                    if let (Some(machine), Some(hello), Some(key)) =
                        (session.machine().map(str::to_owned), session.hello().cloned(), session.worker_key())
                    {
                        claim_link_socket_machine(socket_id, &machine, hello.clone());
                        // Bind the HTTP machine store to this link:
                        // paired key persisted, invite spent on a
                        // fresh join, hello overlay live.
                        crate::routes_misc::machine_link_accepted(socket_id, &machine, &hello, key, "websocket", None);
                    }
                    let mut fresh = LinkKeepalive::new();
                    // `heard` starts true, so this first tick pings.
                    if fresh.tick(false) == LinkKeepaliveAction::Ping
                        && !matches!(
                            link_ws_send(&mut ws, Message::Ping(Vec::new().into()), stall_timeout).await,
                            LinkSendOutcome::Sent
                        )
                    {
                        return;
                    }
                    keepalive = Some(fresh);
                    next_ping_at = Some(tokio::time::Instant::now() + ping_interval);
                }
            }
            Err(_) => {
                // A refused hello that carries no hint (protocol
                // error) still records its refusal on the store.
                if let (Some(machine), Some(key), Some(refusal)) = (
                    session.machine().map(str::to_owned),
                    session.worker_key(),
                    session.hello_refusal().cloned(),
                ) {
                    crate::routes_misc::machine_link_refused(socket_id, &machine, key, refusal);
                }
                close_machine_link(&mut ws).await;
                return;
            }
        }
    }
}

/// Record a refused hello (if any) on the machine store, mirroring
/// the WS run loop's refusal recording.
fn record_machine_link_hello_refusal(session: &MachineLinkResponder, socket_id: u64) {
    if let (Some(machine), Some(key), Some(refusal)) = (
        session.machine().map(str::to_owned),
        session.worker_key(),
        session.hello_refusal().cloned(),
    ) {
        crate::routes_misc::machine_link_refused(socket_id, &machine, key, refusal);
    }
}

/// Spawn the Iroh machine-link serve loop on the process home
/// endpoint, at most once: `machine_iroh::home_endpoint()` is `None`
/// (bind failed) → no-op, leaving the WebSocket carrier as the only
/// way in (WS-only fallback). The caller (`main.rs` startup) gates
/// on the machines flag; the loop itself re-snapshots the responder
/// config per connection accept. Detached: runs until the endpoint
/// closes (process exit; live links are ended via
/// [`close_all_machine_links`] on graceful shutdown).
pub fn spawn_machine_iroh_serve() {
    static SPAWNED: AtomicBool = AtomicBool::new(false);
    if SPAWNED.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        let Some(endpoint) = crate::machine_iroh::home_endpoint().await else {
            return;
        };
        machine_iroh_serve_loop(endpoint.clone(), Arc::new(crate::routes_misc::machine_link_config_snapshot)).await;
    });
}

/// Accept loop over `endpoint`: one task per incoming connection,
/// each taking a fresh config snapshot and a shared handshake
/// place ([`try_acquire_link_handshake`] — the same 32-place counter
/// the WS route draws from). At the cap the incoming connection is
/// refused outright; otherwise the per-connection task bounds the
/// QUIC handshake + first bi-stream at the same 10 s deadline the
/// WS carrier applies to hello ([`LINK_HANDSHAKE_TIMEOUT_SECS`]).
async fn machine_iroh_serve_loop(endpoint: iroh::Endpoint, snapshot: Arc<dyn Fn() -> MachineLinkConfig + Send + Sync>) {
    while let Some(incoming) = endpoint.accept().await {
        let Some(permit) = try_acquire_link_handshake() else {
            incoming.refuse();
            continue;
        };
        // Snapshot refresh per connection accept, not per message.
        let config = snapshot();
        tokio::spawn(async move {
            let conn = match tokio::time::timeout(Duration::from_secs(LINK_HANDSHAKE_TIMEOUT_SECS), async move { incoming.await }).await {
                Ok(Ok(conn)) => conn,
                _ => return,
            };
            machine_iroh_conn_run(conn, config, Some(permit)).await;
        });
    }
}

/// One accepted Iroh connection: registers the unified link socket
/// (claim/drop/driver parity with the WS carrier) plus the Iroh
/// close registry, serves it, then unbinds exactly as the WS
/// wrapper does.
async fn machine_iroh_conn_run(conn: iroh::endpoint::Connection, config: MachineLinkConfig, permit: Option<LinkHandshakePermit>) {
    let (close_tx, close_rx) = mpsc::unbounded_channel::<u16>();
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let socket_id = register_link_socket(close_tx, out_tx);
    register_iroh_link_conn(socket_id, conn.clone());
    machine_iroh_conn_serve(conn, config, permit, close_rx, out_rx, socket_id).await;
    unregister_iroh_link_conn(socket_id);
    let claimed = link_socket_machine(socket_id);
    unregister_link_socket(socket_id);
    if let Some(machine) = claimed {
        // Socket ended: the machine's HTTP status falls back to
        // offline (paired) — see `routes_misc::machine_link_dropped`.
        crate::routes_misc::machine_link_dropped(socket_id, &machine);
    }
}

/// Serve one Iroh link: the single bi-stream carries the carrier
/// framing (`crate::machine_iroh::read_carrier` →
/// [`MachineLinkResponder::handle_carrier_message`] →
/// `pump_outgoing` on the send stream), with home-initiated driver
/// messages (`push_app`) selected alongside inbound carrier
/// messages and the generic close signal, mirroring the WS run
/// loop. Refusals flush (`finish_send`) before the bare
/// `close(1008)`. No keepalive ping runs here: QUIC keep-alive /
/// idle timeout take the WS ping's place on this carrier (see
/// [`LINK_PING_INTERVAL_SECS`]).
async fn machine_iroh_conn_serve(
    conn: iroh::endpoint::Connection,
    config: MachineLinkConfig,
    mut permit: Option<LinkHandshakePermit>,
    mut close_rx: mpsc::UnboundedReceiver<u16>,
    mut out_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    socket_id: u64,
) {
    let (mut send, mut recv) = match tokio::time::timeout(Duration::from_secs(LINK_HANDSHAKE_TIMEOUT_SECS), conn.accept_bi()).await {
        Ok(Ok(pair)) => pair,
        _ => {
            conn.close(u32::from(LINK_CLOSE_CODE).into(), b"");
            return;
        }
    };
    let mut session = match MachineLinkResponder::new(config, crate::types::now_ms()) {
        Ok(session) => session,
        Err(_) => {
            let _ = crate::machine_iroh::finish_send(&mut send).await;
            conn.close(u32::from(LINK_CLOSE_CODE).into(), b"");
            return;
        }
    };
    // Reader task: `read_carrier`'s callback is synchronous, so it
    // hands each carrier message to the serve loop over a channel
    // (the loop owns the responder and the send stream, and can
    // interleave driver outbound frames between inbound ones).
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let reader = tokio::spawn(async move {
        let _ = crate::machine_iroh::read_carrier(&mut recv, move |message| {
            let _ = in_tx.send(message);
        })
        .await;
    });
    enum Event {
        Continue,
        Signal(u16),
        Outbound(Vec<u8>),
        Inbound(Vec<u8>),
        InboundEnded,
        Deadline,
    }
    let mut claimed = false;
    let mut close_enabled = true;
    let mut out_enabled = true;
    let mut close_1008 = false;
    let mut close_code = LINK_CLOSE_CODE;
    'serve: loop {
        let event = tokio::select! {
            biased;
            code = close_rx.recv(), if close_enabled => match code {
                Some(code) => Event::Signal(code),
                None => {
                    close_enabled = false;
                    Event::Continue
                }
            },
            app = out_rx.recv(), if out_enabled && session.is_open() => match app {
                Some(app) => Event::Outbound(app),
                None => {
                    out_enabled = false;
                    Event::Continue
                }
            },
            message = in_rx.recv() => match message {
                Some(message) => Event::Inbound(message),
                None => Event::InboundEnded,
            },
            () = tokio::time::sleep(Duration::from_secs(LINK_HANDSHAKE_TIMEOUT_SECS)), if !session.is_open() => Event::Deadline,
        };
        match event {
            Event::Continue => continue,
            Event::Signal(code) => {
                close_code = code;
                close_1008 = true;
                break 'serve;
            }
            Event::Deadline => {
                close_1008 = true;
                break 'serve;
            }
            Event::InboundEnded => break 'serve,
            Event::Outbound(app) => {
                if app.is_empty() {
                    continue;
                }
                match session.push_app(app.as_slice()) {
                    Ok(carriers) => {
                        if crate::machine_iroh::pump_outgoing(&mut send, &carriers).await.is_err() {
                            close_1008 = true;
                            break 'serve;
                        }
                    }
                    Err(_) => {
                        close_1008 = true;
                        break 'serve;
                    }
                }
            }
            Event::Inbound(message) => match session.handle_carrier_message(&message) {
                Ok(reply) => {
                    if !reply.send.is_empty() && crate::machine_iroh::pump_outgoing(&mut send, &reply.send).await.is_err() {
                        close_1008 = true;
                        break 'serve;
                    }
                    if let Some(app) = session.take_open_app() {
                        // Worker→home application message: settle a
                        // pending waiter / deliver a spawn reply;
                        // consumed types never echo (see
                        // `deliver_machine_app`).
                        deliver_machine_app(socket_id, &app);
                    }
                    if reply.close_after {
                        // Hello refused (protocol mismatch): record
                        // the refusal, flush the hint, bare close.
                        record_machine_link_hello_refusal(&session, socket_id);
                        close_1008 = true;
                        break 'serve;
                    }
                    // First open transition: handshake place back,
                    // claim the machine (superseding any prior
                    // socket, WS or Iroh), bind the HTTP store with
                    // the `iroh` connection type. No keepalive ping
                    // is started on this carrier (see fn docs).
                    if session.is_open() && !claimed {
                        claimed = true;
                        if let Some(permit) = permit.as_mut() {
                            permit.release();
                        }
                        if let (Some(machine), Some(hello), Some(key)) =
                            (session.machine().map(str::to_owned), session.hello().cloned(), session.worker_key())
                        {
                            claim_link_socket_machine(socket_id, &machine, hello.clone());
                            // Route snapshot at accept (refreshed at
                            // list time via `iroh_conn_paths`).
                            let route = iroh_conn_paths(socket_id);
                            crate::routes_misc::machine_link_accepted(socket_id, &machine, &hello, key, "iroh", route);
                        }
                    }
                }
                Err(_) => {
                    record_machine_link_hello_refusal(&session, socket_id);
                    close_1008 = true;
                    break 'serve;
                }
            },
        }
    }
    reader.abort();
    if close_1008 {
        // Flush-before-close ordering (also on refusal): finish the
        // send stream and let the peer consume it, then the bare
        // 1008.
        let _ = crate::machine_iroh::finish_send(&mut send).await;
        conn.close(u32::from(close_code).into(), b"");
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

    // ---- attachment registry + egress mux (real WS duplex) ----

    fn attachment_binding(session_id: &str, connection_id: &str, generation: u64) -> BrowserTicketBinding {
        BrowserTicketBinding {
            session_id: Some(session_id.to_owned()),
            connection_id: Some(connection_id.to_owned()),
            location_directory: None,
            generation,
            protocol: Some(BROWSER_TUNNEL_PROTOCOL_VERSION),
        }
    }

    fn attachment_consume<'a>(session_id: &'a str, connection_id: &'a str) -> BrowserTicketConsume<'a> {
        BrowserTicketConsume {
            session_id: Some(session_id),
            connection_id: Some(connection_id),
            location_directory: None,
            protocol: Some(BROWSER_TUNNEL_PROTOCOL_VERSION),
        }
    }

    fn ticket_headers(ticket: &str, session_id: &str, connection_id: &str) -> Vec<String> {
        vec![
            format!("x-opencode-browser-ticket: {ticket}"),
            format!("x-opencode-browser-session: {session_id}"),
            format!("x-opencode-browser-connection: {connection_id}"),
            "x-opencode-browser-protocol: 1".to_owned(),
        ]
    }

    #[test]
    fn tunnel_attachment_register_replace_unregister_revokes() {
        let registry = Arc::new(BrowserAttachmentRegistry::new(Arc::new(BrowserTicketStore::new())));
        let first = attachment_binding("ses_registry", "conn_registry", 3);
        let ticket = registry.register(first.clone()).expect("register mints a ticket");
        assert_eq!(ticket.len(), 43, "32-byte base64url ticket: {ticket}");
        assert_eq!(registry.len(), 1);
        assert!(registry.lookup_for_binding(&first).is_some());

        // A second outstanding ticket for the same attachment.
        let unused = registry.ticket_store().mint(first.clone()).expect("mint unused");
        // Replacement (same session+connection, next generation):
        // prior tickets revoked, prior binding no longer resolves.
        let second = attachment_binding("ses_registry", "conn_registry", 4);
        let replacement_ticket = registry.register(second.clone()).expect("replacement mints");
        assert_eq!(
            registry
                .ticket_store()
                .consume(&unused, &attachment_consume("ses_registry", "conn_registry")),
            None
        );
        assert_eq!(
            registry
                .ticket_store()
                .consume(&ticket, &attachment_consume("ses_registry", "conn_registry")),
            None
        );
        assert!(registry.lookup_for_binding(&first).is_none());
        assert!(registry.lookup_for_binding(&second).is_some());
        assert_eq!(registry.len(), 1);

        // Unregister revokes the replacement's outstanding ticket.
        registry.unregister("ses_registry", "conn_registry", 4);
        assert!(registry.is_empty());
        assert!(registry.lookup_for_binding(&second).is_none());
        assert_eq!(
            registry
                .ticket_store()
                .consume(&replacement_ticket, &attachment_consume("ses_registry", "conn_registry")),
            None
        );

        // Unbound bindings cannot park.
        assert!(registry.register(BrowserTicketBinding::default()).is_none());
    }

    #[test]
    fn tunnel_attachment_process_wide_register_unregister() {
        let binding = attachment_binding("ses_process_wide", "conn_process_wide", 9);
        let ticket = register_attachment(binding.clone()).expect("process register mints");
        assert!(attachment_for_binding(&binding).is_some());
        unregister_attachment("ses_process_wide", "conn_process_wide", 9);
        assert!(attachment_for_binding(&binding).is_none());
        assert_eq!(
            browser_ticket_store().consume(&ticket, &attachment_consume("ses_process_wide", "conn_process_wide")),
            None,
            "unregister revokes the minted ticket"
        );
    }

    #[tokio::test]
    async fn tunnel_attachment_park_state_command_result_correlation() {
        let registry = Arc::new(BrowserAttachmentRegistry::new(Arc::new(BrowserTicketStore::new())));
        // Command parked before any attachment exists (bounded
        // pre-attachment queue), delivered at registration.
        let command = json!({"action": {"type": "tabs.list"}, "files": []});
        assert!(registry.park_command("ses_park", "conn_park", "req-early", command.clone()));
        let attachment = registry
            .park_attachment(attachment_binding("ses_park", "conn_park", 1), true)
            .expect("park attachment");
        assert!(attachment.attach_outcome().is_none(), "attach parks unresolved");
        let drained = registry.drain_parked_commands("ses_park", "conn_park");
        assert_eq!(drained, vec![("req-early".to_owned(), command.clone())]);
        assert!(
            registry.drain_parked_commands("ses_park", "conn_park").is_empty(),
            "queue drained once"
        );
        assert!(attachment.park_command(&drained[0].0, drained[0].1.clone()));
        assert_eq!(attachment.pending_command("req-early"), Some(command), "command fetchable (peek)");
        assert_eq!(
            attachment.pending_command("req-early"),
            Some(json!({"action": {"type": "tabs.list"}, "files": []}))
        );

        // State publish stored on the attachment.
        let state = json!({"tabs": [{"id": "tab_1"}], "focusedTabID": "tab_1"});
        attachment.set_browser_state(state.clone());
        assert_eq!(attachment.browser_state(), state);

        // Result correlates: pending drops, outcome parked.
        let outcome = json!({"type": "success", "result": {"value": {"tabs": []}, "files": []}});
        assert!(attachment.settle_command("req-early", outcome.clone()));
        assert_eq!(attachment.pending_command("req-early"), None);
        assert_eq!(attachment.settled_result("req-early"), Some(outcome));
        assert!(!attachment.settle_command("req-unknown", json!({"type": "failure", "code": "x", "message": "y"})));

        // Attach parking resolves exactly once (first outcome wins).
        attachment.resolve_attach("replaced");
        assert_eq!(attachment.wait_attach_closed().await, "replaced");
        attachment.resolve_attach("closed");
        assert_eq!(attachment.attach_outcome(), Some("replaced"));

        // Per-session replacement: a new connection for the same
        // session supersedes the prior attachment entirely.
        let first = registry
            .park_attachment(attachment_binding("ses_replace", "conn_a", 1), true)
            .expect("park first");
        let first_ticket = registry.ticket_store().mint(first.binding().clone()).expect("mint first");
        let second = registry
            .park_attachment(attachment_binding("ses_replace", "conn_b", 1), true)
            .expect("park replacement");
        assert_eq!(first.attach_outcome(), Some("replaced"));
        assert!(registry.lookup("ses_replace", "conn_a").is_none());
        assert!(Arc::ptr_eq(
            &registry.lookup("ses_replace", "conn_b").expect("second live"),
            &second
        ));
        assert_eq!(
            registry
                .ticket_store()
                .consume(&first_ticket, &attachment_consume("ses_replace", "conn_a")),
            None,
            "replacement revokes the prior attachment's tickets"
        );
    }

    #[test]
    fn tunnel_rpc_registry_lookup_generation_and_stream_snapshot() {
        let registry = Arc::new(BrowserAttachmentRegistry::new(Arc::new(BrowserTicketStore::new())));
        assert!(registry.lookup("ses_rpc_lookup", "conn_rpc_lookup").is_none());
        let generation = registry.next_generation("ses_rpc_lookup", "conn_rpc_lookup");
        let generation2 = registry.next_generation("ses_rpc_lookup", "conn_rpc_lookup");
        assert_eq!((generation, generation2), (1, 2), "monotonic per-(session,connection) generations");
        let binding = attachment_binding("ses_rpc_lookup", "conn_rpc_lookup", generation2);
        let ticket = registry.register_with_options(binding.clone(), false).expect("register mints");
        let live = registry
            .lookup("ses_rpc_lookup", "conn_rpc_lookup")
            .expect("live attachment by session+connection");
        assert!(!live.stream_enabled(), "stream_enabled snapshot=false");
        assert!(registry.lookup_for_binding(&binding).is_some());
        assert!(
            registry
                .ticket_store()
                .consume(&ticket, &attachment_consume("ses_rpc_lookup", "conn_rpc_lookup"))
                .is_some()
        );
    }

    #[test]
    fn tunnel_attachment_grant_validation_and_allowlist() {
        let registry = Arc::new(BrowserAttachmentRegistry::new(Arc::new(BrowserTicketStore::new())));
        registry.register_with_options(attachment_binding("ses_grant", "conn_grant", 1), true);
        let attachment = registry.lookup("ses_grant", "conn_grant").expect("attachment");
        attachment
            .grant("Dev.Example.COM.", 5173, &[5174])
            .expect("grant stores normalized host+ports");
        assert!(attachment.is_granted("dev.example.com", 5173));
        assert!(attachment.is_granted("dev.example.com", 5174));
        assert!(!attachment.is_granted("dev.example.com", 9999));
        assert_eq!(
            attachment.grant("metadata.google.internal", 80, &[]).unwrap_err(),
            "Cannot grant reserved metadata host: metadata.google.internal"
        );
        assert_eq!(
            attachment.grant("169.254.169.254", 80, &[]).unwrap_err(),
            "Cannot grant reserved address: 169.254.169.254"
        );
        assert_eq!(
            attachment.grant("127.0.0.1", 22, &[]).unwrap_err(),
            "Cannot grant protected management port 22."
        );
        assert!(!attachment.is_granted("127.0.0.1", 22), "refused grants store nothing");
    }

    /// Local TCP echo target for legacy-tunnel unit tests.
    async fn spawn_legacy_echo() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("echo listener");
        let port = listener.local_addr().expect("echo addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    loop {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if stream.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn tunnel_legacy_open_read_write_close_roundtrip_and_policy() {
        let echo_port = spawn_legacy_echo().await;
        let registry = Arc::new(BrowserAttachmentRegistry::new(Arc::new(BrowserTicketStore::new())));
        registry.register_with_options(attachment_binding("ses_legacy", "conn_legacy", 1), true);
        let attachment = registry.lookup("ses_legacy", "conn_legacy").expect("attachment");

        let tunnel_id = attachment
            .open_legacy_tunnel("127.0.0.1", echo_port)
            .await
            .expect("legacy open echoes");
        assert_eq!(tunnel_id.len(), 36, "uuid-shaped tunnel id: {tunnel_id}");
        attachment.write_legacy_tunnel(&tunnel_id, b"x", false).await.expect("legacy write");
        let (data, eof) = attachment.read_legacy_tunnel(&tunnel_id).await.expect("legacy read");
        assert_eq!((data.as_slice(), eof), (b"x".as_slice(), false));

        // Policy-checked when stream-enabled: management port denial
        // carries upstream's blocked reason verbatim.
        let denied = attachment.open_legacy_tunnel("127.0.0.1", 22).await.unwrap_err();
        assert!(denied.contains("protected local port"), "policy denial: {denied}");

        attachment.close_legacy_tunnel(&tunnel_id);
        assert_eq!(
            attachment.read_legacy_tunnel(&tunnel_id).await.unwrap_err(),
            "Browser tunnel is closed or unknown."
        );
        assert_eq!(
            attachment.write_legacy_tunnel(&tunnel_id, b"x", false).await.unwrap_err(),
            "Browser tunnel is not writable."
        );

        // Stream-disabled attachment: plain connect, no policy check.
        registry.register_with_options(attachment_binding("ses_legacy_plain", "conn_plain", 1), false);
        let plain = registry.lookup("ses_legacy_plain", "conn_plain").expect("plain attachment");
        let plain_id = plain.open_legacy_tunnel("127.0.0.1", echo_port).await.expect("plain legacy open");
        plain.write_legacy_tunnel(&plain_id, b"y", true).await.expect("plain write+end");
        let (data, eof) = plain.read_legacy_tunnel(&plain_id).await.expect("plain read");
        assert_eq!((data.as_slice(), eof), (b"y".as_slice(), false));
        plain.close_legacy_tunnel(&plain_id);
    }

    #[test]
    fn tunnel_browser_control_attached_payload_and_constants() {
        assert_eq!(STREAM_CAPABILITY, "tunnel.ws.v1");
        assert_eq!(BROWSER_TUNNEL_PATH, "/api/experimental/browser/tunnel");
        assert_eq!(CLOSE_ATTACHMENT_CLOSED, 4001);
        assert_eq!(CLOSE_ATTACHMENT_REPLACED, 4002);
        assert_eq!(BROWSER_CONTROL_EVENT_TYPE, "rpc.experimental.browser.control");
        assert_eq!(
            browser_control_attached_data("conn_1", true),
            json!({"type": "attached", "connectionID": "conn_1", "version": 4, "capabilities": ["tunnel.ws.v1"]})
        );
        assert_eq!(
            browser_control_attached_data("conn_1", false),
            json!({"type": "attached", "connectionID": "conn_1", "version": 4}),
            "capabilities omitted when the stream tunnel is disabled"
        );
        // The envelope type is a public `rpc.*` SSE type.
        let bus = crate::events::EventBus::new();
        let event = bus.envelope(BROWSER_CONTROL_EVENT_TYPE, None, browser_control_attached_data("conn_1", true));
        assert!(
            crate::events::is_public_event(&event),
            "attached control must reach SSE subscribers: {event}"
        );
    }

    #[tokio::test]
    async fn tunnel_egress_policy_classification_and_reserved_ports() {
        use EgressAddressClass::{Loopback, Metadata, Private, Public, Reserved};
        assert_eq!(
            BLOCKED_MANAGEMENT_PORTS,
            &[22, 23, 25, 111, 135, 137, 138, 139, 445, 2375, 2376, 6443, 10250]
        );
        assert!(is_reserved_port(22) && is_reserved_port(2375) && is_reserved_port(6443));
        assert!(!is_reserved_port(8080));

        assert_eq!(classify_ip("127.0.0.1".parse().unwrap()), Loopback);
        assert_eq!(classify_ip("10.0.0.9".parse().unwrap()), Private);
        assert_eq!(classify_ip("172.20.1.1".parse().unwrap()), Private);
        assert_eq!(classify_ip("100.64.0.1".parse().unwrap()), Private);
        assert_eq!(classify_ip("8.8.8.8".parse().unwrap()), Public);
        assert_eq!(classify_ip("169.254.1.1".parse().unwrap()), Metadata);
        assert_eq!(classify_ip("100.100.100.200".parse().unwrap()), Metadata);
        assert_eq!(classify_ip("0.0.0.0".parse().unwrap()), Reserved);
        assert_eq!(classify_ip("224.0.0.1".parse().unwrap()), Reserved);
        assert_eq!(classify_ip("::1".parse().unwrap()), Loopback);
        assert_eq!(classify_ip("::ffff:127.0.0.1".parse().unwrap()), Loopback);
        assert_eq!(classify_ip("fe80::1".parse().unwrap()), Metadata);
        assert_eq!(classify_ip("fd00::1".parse().unwrap()), Private);
        assert_eq!(classify_ip("::".parse().unwrap()), Reserved);

        // Reserved management port on loopback and private targets.
        assert_eq!(
            egress_evaluate("127.0.0.1", 22, "127.0.0.1".parse().unwrap()),
            Err("Target blocked by egress policy: protected local port.".to_owned())
        );
        assert_eq!(
            egress_evaluate("10.0.0.9", 2375, "10.0.0.9".parse().unwrap()),
            Err("Target blocked by egress policy: protected private port.".to_owned())
        );
        // A non-loopback hostname resolving to loopback is not authorized.
        assert_eq!(
            egress_evaluate("example.com", 8080, "127.0.0.1".parse().unwrap()),
            Err("Target blocked by egress policy: loopback target is not authorized.".to_owned())
        );
        assert_eq!(
            egress_evaluate("metadata", 8080, "8.8.8.8".parse().unwrap()),
            Err("Target blocked by egress policy: metadata target.".to_owned())
        );

        // Dynamically reserved ports (own-listen-port reservation).
        add_reserved_local_port(44931);
        assert!(is_reserved_port(44931));
        assert!(reserved_local_ports().contains(&44931));
        assert_eq!(
            egress_connect("127.0.0.1", 44931).await.unwrap_err(),
            EgressConnectError::Denied("Target blocked by egress policy: protected local port.".to_owned())
        );
        remove_reserved_local_port(44931);
        assert!(!is_reserved_port(44931));

        // Metadata hostnames denied before resolution.
        assert_eq!(
            egress_connect("metadata.google.internal", 8080).await.unwrap_err(),
            EgressConnectError::Denied("Target blocked by egress policy: metadata target.".to_owned())
        );
        assert_eq!(
            egress_connect("metadata", 8080).await.unwrap_err(),
            EgressConnectError::Denied("Target blocked by egress policy: metadata target.".to_owned())
        );
    }

    /// Minimal masked-frame WebSocket client for the egress duplex
    /// tests (no tungstenite dependency in this crate).
    struct RawWsClient {
        stream: TcpStream,
        buf: Vec<u8>,
    }

    impl RawWsClient {
        async fn fill(&mut self) -> bool {
            let mut tmp = [0u8; 8192];
            match self.stream.read(&mut tmp).await {
                Ok(0) => false,
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    true
                }
                Err(_) => false,
            }
        }

        async fn recv_frame(&mut self) -> Option<(u8, Vec<u8>)> {
            loop {
                if self.buf.len() >= 2 {
                    let first = self.buf[0];
                    let second = self.buf[1];
                    let mut len = (second & 0x7f) as usize;
                    let mut header = 2usize;
                    let mut ready = true;
                    if len == 126 {
                        if self.buf.len() >= 4 {
                            len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
                            header = 4;
                        } else {
                            ready = false;
                        }
                    } else if len == 127 {
                        if self.buf.len() >= 10 {
                            len = u64::from_be_bytes(self.buf[2..10].try_into().unwrap()) as usize;
                            header = 10;
                        } else {
                            ready = false;
                        }
                    }
                    let masked = second & 0x80 != 0;
                    if masked {
                        header += 4;
                    }
                    if ready && self.buf.len() >= header + len {
                        let raw: Vec<u8> = self.buf[header..header + len].to_vec();
                        let payload = if masked {
                            let mask: [u8; 4] = self.buf[header - 4..header].try_into().unwrap();
                            raw.iter().enumerate().map(|(i, byte)| byte ^ mask[i % 4]).collect()
                        } else {
                            raw
                        };
                        self.buf.drain(..header + len);
                        return Some((first & 0x0f, payload));
                    }
                }
                if !self.fill().await {
                    return None;
                }
            }
        }

        async fn send_frame(&mut self, opcode: u8, payload: &[u8]) {
            let mask = [0x37, 0xfa, 0x21, 0x3d];
            let mut frame = vec![0x80 | opcode];
            if payload.len() < 126 {
                #[allow(clippy::cast_possible_truncation)]
                frame.push(0x80 | payload.len() as u8);
            } else if payload.len() <= u16::MAX as usize {
                frame.push(0x80 | 126);
                #[allow(clippy::cast_possible_truncation)]
                frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            } else {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
            }
            frame.extend_from_slice(&mask);
            frame.extend(payload.iter().enumerate().map(|(i, byte)| byte ^ mask[i % 4]));
            self.stream.write_all(&frame).await.expect("raw ws send");
        }

        async fn send_mux(&mut self, frame: &crate::tunnel_mux::Frame) {
            let bytes = crate::tunnel_mux::encode_frame(frame).expect("test frame encodes");
            self.send_frame(2, &bytes).await;
        }

        async fn next_mux(&mut self) -> crate::tunnel_mux::Frame {
            loop {
                let (opcode, payload) = tokio::time::timeout(Duration::from_secs(5), self.recv_frame())
                    .await
                    .expect("mux frame timed out")
                    .expect("ws closed awaiting mux frame");
                match opcode {
                    2 => return crate::tunnel_mux::decode_frame(&payload).expect("server mux frame decodes"),
                    9 => self.send_frame(10, &payload).await,
                    other => panic!("unexpected ws opcode {other} awaiting mux frame: {payload:?}"),
                }
            }
        }

        async fn next_close(&mut self) -> (Vec<crate::tunnel_mux::Frame>, u16, String) {
            let mut frames = Vec::new();
            loop {
                let (opcode, payload) = tokio::time::timeout(Duration::from_secs(5), self.recv_frame())
                    .await
                    .expect("close timed out")
                    .expect("ws closed awaiting close frame");
                match opcode {
                    2 => frames.push(crate::tunnel_mux::decode_frame(&payload).expect("server mux frame decodes")),
                    8 => {
                        if payload.len() < 2 {
                            return (frames, 1005, String::new());
                        }
                        let code = u16::from_be_bytes([payload[0], payload[1]]);
                        return (frames, code, String::from_utf8_lossy(&payload[2..]).into_owned());
                    }
                    9 => self.send_frame(10, &payload).await,
                    other => panic!("unexpected ws opcode {other} awaiting close"),
                }
            }
        }

        async fn close(&mut self) {
            self.send_frame(8, &1000u16.to_be_bytes()).await;
        }
    }

    /// Raw WS handshake; `Err(status)` for a non-101 reply.
    async fn raw_ws_handshake(port: u16, headers: &[String]) -> Result<RawWsClient, u16> {
        raw_ws_handshake_at(port, "/api/experimental/browser/tunnel", headers).await
    }

    /// [`raw_ws_handshake`] at an explicit path (machine-link tests).
    async fn raw_ws_handshake_at(port: u16, path: &str, headers: &[String]) -> Result<RawWsClient, u16> {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.expect("raw ws connect");
        let mut request = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
        );
        for header in headers {
            request.push_str(header);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.expect("raw ws handshake send");
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
                let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
                let rest = buf[pos + 4..].to_vec();
                return if status == 101 {
                    Ok(RawWsClient { stream, buf: rest })
                } else {
                    Err(status)
                };
            }
            match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return Err(0),
                Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
            }
        }
    }

    /// Test harness handler mirroring the `routes_misc` gate:
    /// consume the ticket, resolve the attachment, egress-upgrade.
    async fn tunnel_harness_handler(
        axum::extract::State(registry): axum::extract::State<Arc<BrowserAttachmentRegistry>>,
        headers: axum::http::HeaderMap,
        ws: axum::extract::ws::WebSocketUpgrade,
    ) -> impl axum::response::IntoResponse {
        use axum::response::IntoResponse;
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let ticket = header("x-opencode-browser-ticket");
        let protocol = header("x-opencode-browser-protocol").and_then(|value| value.parse::<u32>().ok());
        let session_id = header("x-opencode-browser-session");
        let connection_id = header("x-opencode-browser-connection");
        let consumed = ticket.as_deref().and_then(|ticket| {
            registry.ticket_store().consume(
                ticket,
                &BrowserTicketConsume {
                    session_id: session_id.as_deref(),
                    connection_id: connection_id.as_deref(),
                    location_directory: None,
                    protocol,
                },
            )
        });
        let Some(binding) = consumed else {
            return axum::http::StatusCode::FORBIDDEN.into_response();
        };
        let Some(attachment) = registry.lookup_for_binding(&binding) else {
            return axum::http::StatusCode::FORBIDDEN.into_response();
        };
        let token = attachment.next_mux_token();
        ws.on_upgrade(move |socket| browser_tunnel_ws_egress(socket, attachment, token))
            .into_response()
    }

    async fn spawn_tunnel_harness(registry: Arc<BrowserAttachmentRegistry>) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind tunnel harness");
        let port = listener.local_addr().expect("harness addr").port();
        let app: axum::Router<Arc<BrowserAttachmentRegistry>> =
            axum::Router::new().route("/api/experimental/browser/tunnel", axum::routing::get(tunnel_harness_handler));
        let app = app.with_state(registry);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        port
    }

    async fn spawn_echo_tcp() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind echo tcp");
        let port = listener.local_addr().expect("echo addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (mut read_half, mut write_half) = stream.into_split();
                    let _ = tokio::io::copy(&mut read_half, &mut write_half).await;
                    let _ = write_half.shutdown().await;
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn tunnel_egress_ws_duplex_loopback_echo() {
        use crate::tunnel_mux::{DEFAULT_STREAM_WINDOW_BYTES, Frame};
        let registry = Arc::new(BrowserAttachmentRegistry::new(Arc::new(BrowserTicketStore::new())));
        let echo_port = spawn_echo_tcp().await;
        let ticket = registry
            .register(attachment_binding("ses_egress_duplex", "conn_duplex", 1))
            .expect("register mints ticket");
        let port = spawn_tunnel_harness(registry.clone()).await;
        let mut client = raw_ws_handshake(port, &ticket_headers(&ticket, "ses_egress_duplex", "conn_duplex"))
            .await
            .unwrap_or_else(|status| panic!("upgrade must succeed (101), got {status}"));

        client
            .send_mux(&Frame::Open {
                stream_id: 1,
                host: "127.0.0.1".to_owned(),
                port: echo_port,
                initial_window: 4096,
            })
            .await;
        assert_eq!(
            client.next_mux().await,
            Frame::Opened {
                stream_id: 1,
                initial_window: DEFAULT_STREAM_WINDOW_BYTES,
            }
        );

        // DATA 'x' (120) round-trips through the real TCP echo server.
        client
            .send_mux(&Frame::Data {
                stream_id: 1,
                data: vec![120],
            })
            .await;
        assert_eq!(
            client.next_mux().await,
            Frame::Data {
                stream_id: 1,
                data: vec![120]
            }
        );

        client
            .send_mux(&Frame::Data {
                stream_id: 1,
                data: b"hello tunnel".to_vec(),
            })
            .await;
        assert_eq!(
            client.next_mux().await,
            Frame::Data {
                stream_id: 1,
                data: b"hello tunnel".to_vec(),
            }
        );

        // FIN half-closes the target; the echo server EOFs and the
        // mux answers FIN after the queued echo drains.
        client.send_mux(&Frame::Fin { stream_id: 1 }).await;
        assert_eq!(client.next_mux().await, Frame::Fin { stream_id: 1 });

        client.close().await;
        registry.unregister("ses_egress_duplex", "conn_duplex", 1);
        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn tunnel_attachment_replacement_closes_prior_4002_and_revokes() {
        use crate::tunnel_mux::{Frame, ResetCode};
        let registry = Arc::new(BrowserAttachmentRegistry::new(Arc::new(BrowserTicketStore::new())));
        let first = attachment_binding("ses_replace", "conn_replace", 1);
        let ticket = registry.register(first.clone()).expect("register mints ticket");
        let port = spawn_tunnel_harness(registry.clone()).await;
        let mut client = raw_ws_handshake(port, &ticket_headers(&ticket, "ses_replace", "conn_replace"))
            .await
            .unwrap_or_else(|status| panic!("first upgrade must succeed, got {status}"));

        // An unused second ticket for the first attachment.
        let unused = registry.ticket_store().mint(first.clone()).expect("mint unused");

        // Replacement: same session+connection, next generation.
        let second = attachment_binding("ses_replace", "conn_replace", 2);
        let replacement_ticket = registry.register(second.clone()).expect("replacement mints ticket");

        // Prior socket: GOAWAY(ATTACHMENT_CLOSED, "replaced") then
        // WS close 4002 "replaced" (upstream mux close()).
        let (frames, code, reason) = client.next_close().await;
        assert_eq!(code, CLOSE_ATTACHMENT_REPLACED, "prior mux closes 4002");
        assert_eq!(code, 4002);
        assert_eq!(reason, "replaced");
        assert!(
            frames.contains(&Frame::GoAway {
                code: ResetCode::AttachmentClosed,
                reason: "replaced".to_owned(),
            }),
            "GOAWAY precedes the close: {frames:?}"
        );

        // The unused prior ticket is revoked: consume misses and a
        // fresh upgrade attempt with it is refused 403.
        assert_eq!(
            registry
                .ticket_store()
                .consume(&unused, &attachment_consume("ses_replace", "conn_replace")),
            None,
            "replacement revokes prior outstanding tickets"
        );
        match raw_ws_handshake(port, &ticket_headers(&unused, "ses_replace", "conn_replace")).await {
            Ok(_) => panic!("revoked ticket must not upgrade"),
            Err(status) => assert_eq!(status, 403, "revoked ticket upgrade refused"),
        }

        // The replacement ticket consumes against generation 2.
        assert_eq!(
            registry
                .ticket_store()
                .consume(&replacement_ticket, &attachment_consume("ses_replace", "conn_replace")),
            Some(second)
        );
        registry.unregister("ses_replace", "conn_replace", 2);
        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn tunnel_egress_ws_reserved_port_reset_and_connect_failure() {
        use crate::tunnel_mux::{Frame, ResetCode};
        let registry = Arc::new(BrowserAttachmentRegistry::new(Arc::new(BrowserTicketStore::new())));
        let ticket = registry
            .register(attachment_binding("ses_reserved", "conn_reserved", 1))
            .expect("register mints ticket");
        let port = spawn_tunnel_harness(registry.clone()).await;
        let mut client = raw_ws_handshake(port, &ticket_headers(&ticket, "ses_reserved", "conn_reserved"))
            .await
            .unwrap_or_else(|status| panic!("upgrade must succeed, got {status}"));

        // Blocked management port on loopback: POLICY_DENIED with
        // the exact upstream reason, no OPENED.
        client
            .send_mux(&Frame::Open {
                stream_id: 1,
                host: "127.0.0.1".to_owned(),
                port: 22,
                initial_window: 4096,
            })
            .await;
        assert_eq!(
            client.next_mux().await,
            Frame::Reset {
                stream_id: 1,
                code: ResetCode::PolicyDenied,
                reason: "Target blocked by egress policy: protected local port.".to_owned(),
            }
        );

        // Metadata hostname: denied before resolution.
        client
            .send_mux(&Frame::Open {
                stream_id: 2,
                host: "metadata".to_owned(),
                port: 8080,
                initial_window: 4096,
            })
            .await;
        assert_eq!(
            client.next_mux().await,
            Frame::Reset {
                stream_id: 2,
                code: ResetCode::PolicyDenied,
                reason: "Target blocked by egress policy: metadata target.".to_owned(),
            }
        );

        // Closed loopback port: CONNECT_FAILED.
        let closed_port = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind closed probe");
            listener.local_addr().expect("closed probe addr").port()
        };
        client
            .send_mux(&Frame::Open {
                stream_id: 3,
                host: "127.0.0.1".to_owned(),
                port: closed_port,
                initial_window: 4096,
            })
            .await;
        match client.next_mux().await {
            Frame::Reset {
                stream_id: 3,
                code: ResetCode::ConnectFailed,
                reason,
            } => assert!(!reason.is_empty(), "connect failure carries a reason"),
            other => panic!("expected CONNECT_FAILED reset, got {other:?}"),
        }

        client.close().await;
        registry.unregister("ses_reserved", "conn_reserved", 1);
    }

    // ---- machine link (Noise XX responder) duplex tests ----

    use crate::machine_noise::{Handshake, Identity, Transport, X25519KeyPair};

    const LINK_TEST_NOW: i64 = 1_700_000_000_000;

    /// Serializes tests that touch the process-wide link socket
    /// registry (claim / close-all / duplex sockets), whose
    /// relative-count assertions would otherwise race each other.
    static LINK_REGISTRY_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

    #[test]
    fn link_handshake_cap_32_refuses_33rd() {
        assert_eq!(LINK_MAX_HANDSHAKES, 32, "upstream MAX_HANDSHAKES");
        let baseline = link_handshakes_in_flight();
        let mut permits = Vec::new();
        for _ in 0..(LINK_MAX_HANDSHAKES - baseline) {
            permits.push(try_acquire_link_handshake().expect("place free below cap"));
        }
        assert_eq!(link_handshakes_in_flight(), LINK_MAX_HANDSHAKES);
        assert!(
            try_acquire_link_handshake().is_none(),
            "33rd concurrent handshake refused (route answers 503)"
        );
        // Settle frees a place without the socket ending.
        permits[0].release();
        permits[0].release();
        assert_eq!(link_handshakes_in_flight(), LINK_MAX_HANDSHAKES - 1, "double release is a no-op");
        permits.push(try_acquire_link_handshake().expect("settled place reusable"));
        drop(permits);
        assert_eq!(link_handshakes_in_flight(), baseline, "RAII drop returns every place");
    }

    #[tokio::test]
    async fn link_socket_registry_close_all_signals_1008() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let before = machine_link_socket_count();
        let (tx1, mut rx1) = mpsc::unbounded_channel::<u16>();
        let (tx2, mut rx2) = mpsc::unbounded_channel::<u16>();
        let id1 = register_link_socket(tx1, mpsc::unbounded_channel::<Vec<u8>>().0);
        let id2 = register_link_socket(tx2, mpsc::unbounded_channel::<Vec<u8>>().0);
        assert_eq!(machine_link_socket_count(), before + 2);
        assert_eq!(close_all_machine_links(LINK_CLOSE_CODE), before + 2);
        assert_eq!(rx1.try_recv(), Ok(LINK_CLOSE_CODE));
        assert_eq!(rx2.try_recv(), Ok(LINK_CLOSE_CODE));
        assert_eq!(LINK_CLOSE_CODE, 1008);
        unregister_link_socket(id1);
        unregister_link_socket(id2);
        assert_eq!(machine_link_socket_count(), before);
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
    fn link_hello_extension_fields_strict_entries() {
        // §4.2 / audit §H: shell/links/capabilities/processes captured;
        // every `processes[]` entry must decode as one of the three
        // `ListedProcess` variants and every `optionalKey` present
        // must carry its declared type — any malformed entry, present
        // `null`, or non-string array element refuses the whole hello
        // (upstream whole-`Hello` decode, `link.ts:215-216`).
        let bytes: &[u8] = br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","shell":"pwsh","instance":"inst-9","processes":[{"id":"p-run","pid":4242,"bytes":17,"state":"running"},{"id":"p-done","pid":4243,"bytes":9,"state":"exited","code":3},{"id":"p-sig","pid":4244,"bytes":4,"state":"exited","code":null,"signal":"SIGINT"}],"links":["l1","l2"],"capabilities":["output-file","future-cap"],"version":"0.2.0"}"#;
        let LinkHelloParse::Accepted(hello) = parse_link_hello(bytes) else {
            panic!("extended hello must be accepted");
        };
        assert_eq!(hello.shell.as_deref(), Some("pwsh"));
        assert_eq!(hello.links, ["l1", "l2"]);
        // Unknown capability strings are stored and ignored, never an error.
        assert_eq!(hello.capabilities, ["output-file", "future-cap"]);
        assert_eq!(hello.version.as_deref(), Some("0.2.0"));
        assert_eq!(
            hello.processes,
            [
                crate::machine_wire::ListedProcess::Running {
                    id: "p-run".to_owned(),
                    pid: 4242,
                    bytes: 17
                },
                crate::machine_wire::ListedProcess::ExitedCode {
                    id: "p-done".to_owned(),
                    pid: 4243,
                    bytes: 9,
                    code: 3
                },
                crate::machine_wire::ListedProcess::ExitedSignal {
                    id: "p-sig".to_owned(),
                    pid: 4244,
                    bytes: 4,
                    signal: "SIGINT".to_owned()
                },
            ]
        );
        assert_eq!(hello.processes[0].id(), "p-run");
        assert!(hello.processes[0].is_running());
        assert_eq!(hello.processes[1].code(), Some(3));
        assert_eq!(hello.processes[2].signal(), Some("SIGINT"));

        // Absent optionals (the pre-extension generator shape) default empty.
        let LinkHelloParse::Accepted(hello) = parse_link_hello(&link_hello_json(3)) else {
            panic!("legacy hello must still be accepted");
        };
        assert_eq!(hello.shell, None);
        assert!(hello.links.is_empty() && hello.capabilities.is_empty() && hello.processes.is_empty());

        // Wrong-typed or present-null optionals, non-string array
        // elements, and any malformed `processes[]` entry each refuse
        // the whole hello.
        for bad in [
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","shell":123,"instance":"i","processes":[]}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","shell":null,"instance":"i","processes":[]}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[],"version":null}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[],"version":3}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[],"capabilities":"output-file"}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[],"capabilities":null}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[],"capabilities":["output-file",9]}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[],"links":"l1"}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[],"links":null}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[],"links":["l1",7]}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[{"id":"p-bad","pid":"nope","bytes":1,"state":"running"}]}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[{"id":"p-run","pid":1,"bytes":0,"state":"running"},42]}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[{"id":"p1","pid":1,"bytes":0,"state":"running","code":0}]}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":[{"id":"p1","pid":1,"bytes":0,"state":"exited","code":null}]}"#.as_slice(),
            br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"i","processes":null}"#.as_slice(),
        ] {
            assert_eq!(parse_link_hello(bad), LinkHelloParse::ProtocolError, "malformed hello must refuse: {}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn link_spawn_family_never_echoed_and_link_stays_open() {
        let (mut responder, mut transport) = link_admitted(link_test_config(), Some([42u8; 32]));
        let sealed = frames_encrypt(&mut transport, &link_hello_json(3));
        responder.handle_carrier_message(&sealed).unwrap();
        assert!(responder.is_open());
        // Every spawn-family type is consumed for driver delivery and
        // never echoed — valid-but-unknown here (no process is
        // registered on this responder's machine), and malformed:
        // dropped silently by type, link stays open (deviation from
        // upstream codec-fail link-end, see `deliver_machine_app`).
        // Round44 P1 flips the former peer echo pin: `peer` replies
        // and unsolicited `peer-closed` (valid or malformed) are
        // likewise consumed by type, never echoed.
        for payload in [
            br#"{"type":"started","id":"nope","pid":1000}"#.as_slice(),
            br#"{"type":"failed","id":"nope","request":"start","message":"boom"}"#.as_slice(),
            br#"{"type":"output","id":"nope","offset":0,"stream":"stdout","data":"aGk="}"#.as_slice(),
            br#"{"type":"stdin","id":"nope","req":99,"ok":true}"#.as_slice(),
            br#"{"type":"exit","id":"nope","bytes":0,"code":0}"#.as_slice(),
            br#"{"type":"started","id":123}"#.as_slice(),
            br#"{"type":"peer","req":99,"ok":true}"#.as_slice(),
            br#"{"type":"peer","req":99,"ok":false,"message":"boom"}"#.as_slice(),
            br#"{"type":"peer-closed","link":"l1"}"#.as_slice(),
            br#"{"type":"peer-closed"}"#.as_slice(),
            br#"{"type":"peer","ok":true}"#.as_slice(),
        ] {
            let sealed = frames_encrypt(&mut transport, payload);
            let reply = responder.handle_carrier_message(&sealed).unwrap();
            assert!(
                reply.send.is_empty() && !reply.close_after,
                "spawn/peer family must not echo: {}",
                String::from_utf8_lossy(payload)
            );
            assert!(responder.is_open(), "link stays open after dropped spawn/peer message");
            assert_eq!(responder.take_open_app().as_deref(), Some(payload), "captured for driver delivery");
        }
        // Unknown other types keep the echo remainder (`ping` only —
        // the peer remainder is gone).
        for payload in [br#"{"type":"ping"}"#.as_slice()] {
            let sealed = frames_encrypt(&mut transport, payload);
            let reply = responder.handle_carrier_message(&sealed).unwrap();
            assert_eq!(reply.send.len(), 1, "echo remainder: {}", String::from_utf8_lossy(payload));
            assert_eq!(frames_decrypt(&mut transport, &reply.send[0]), payload);
            let _ = responder.take_open_app();
        }
    }

    #[tokio::test]
    async fn link_deliver_machine_app_drops_unknown_spawn_ids() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let (close_tx, _close_rx) = mpsc::unbounded_channel::<u16>();
        let (out_tx, _out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let socket_id = register_link_socket(close_tx, out_tx);
        let hello = LinkHello {
            protocol: 3,
            os: "linux".to_owned(),
            arch: "x64".to_owned(),
            home: "/home/worker".to_owned(),
            shell: None,
            instance: "inst-dispatch".to_owned(),
            processes: Vec::new(),
            links: Vec::new(),
            version: None,
            capabilities: vec!["output-file".to_owned()],
        };
        claim_link_socket_machine(socket_id, "tape-dispatch", hello);
        // Unknown-id spawn replies settle nothing (driver returns
        // false) yet are consumed — the responder already suppressed
        // the echo by type; malformed spawn JSON likewise drops.
        assert!(!deliver_machine_app(socket_id, br#"{"type":"started","id":"ghost","pid":1}"#));
        assert!(!deliver_machine_app(
            socket_id,
            br#"{"type":"exit","id":"ghost","bytes":0,"code":0}"#
        ));
        assert!(!deliver_machine_app(socket_id, br#"{"type":"started","id":123}"#));
        assert!(!deliver_machine_app(
            socket_id,
            br#"{"type":"fs","req":99,"ok":true,"result":null}"#
        ));
        assert!(!deliver_machine_app(socket_id, br#"{"type":"ping"}"#));
        assert!(!deliver_machine_app(socket_id, b"not json"));
        // Peer family (P1): unknown-req replies and malformed shapes
        // drop (false here; echo suppression is by type in the
        // responder), while a well-formed unsolicited peer-closed is
        // consumed even for an unseeded link.
        assert!(!deliver_machine_app(socket_id, br#"{"type":"peer","req":99,"ok":true}"#));
        assert!(!deliver_machine_app(socket_id, br#"{"type":"peer-closed"}"#));
        assert!(!deliver_machine_app(socket_id, br#"{"type":"peer","ok":true}"#));
        assert!(deliver_machine_app(socket_id, br#"{"type":"peer-closed","link":"ghost"}"#));
        unregister_link_socket(socket_id);
    }

    #[tokio::test]
    async fn link_peer_call_lands_on_current_conn_after_replacement_and_peer_closed_dispatches() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let machine = "tape-peer";
        let hello = |links: Vec<String>| LinkHello {
            protocol: 3,
            os: "linux".to_owned(),
            arch: "x64".to_owned(),
            home: "/home/worker".to_owned(),
            shell: None,
            instance: "inst-peer".to_owned(),
            processes: Vec::new(),
            links,
            version: None,
            capabilities: Vec::new(),
        };
        let (close_tx1, _close_rx1) = mpsc::unbounded_channel::<u16>();
        let (out_tx1, mut rx1) = mpsc::unbounded_channel::<Vec<u8>>();
        let sock1 = register_link_socket(close_tx1, out_tx1);
        claim_link_socket_machine(sock1, machine, hello(vec!["seed1".to_owned()]));
        let driver = crate::machine_driver::driver_for(machine);
        assert_eq!(driver.links(), HashSet::from(["seed1".to_owned()]), "claim seeds hello.links");
        // Same-instance replacement: sock2 becomes the current conn.
        let (close_tx2, _close_rx2) = mpsc::unbounded_channel::<u16>();
        let (out_tx2, mut rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        let sock2 = register_link_socket(close_tx2, out_tx2);
        claim_link_socket_machine(sock2, machine, hello(vec!["seed1".to_owned()]));
        // peer_call lands on the current conn only.
        let pending = std::sync::Arc::clone(&driver);
        let task = tokio::spawn(async move {
            pending
                .peer_call(crate::machine_wire::PeerCall::Accept {
                    link: "l-new".to_owned(),
                    key: "k-other".to_owned(),
                })
                .await
        });
        let frame: Value = serde_json::from_slice(&rx2.recv().await.expect("peer frame on current conn")).expect("parses");
        assert_eq!(frame["type"], "peer-accept");
        assert_eq!(frame["link"], "l-new");
        assert!(rx1.try_recv().is_err(), "superseded conn gets no peer frame");
        let req = frame["req"].as_u64().expect("req");
        // Unknown-req peer reply on the current conn matches nothing.
        assert!(!deliver_machine_app(sock2, br#"{"type":"peer","req":9999,"ok":true}"#));
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        // Correct reply dispatched by req settles; accept-ok adds the link.
        let reply = format!(r#"{{"type":"peer","req":{req},"ok":true}}"#);
        assert!(deliver_machine_app(sock2, reply.as_bytes()));
        assert_eq!(
            task.await.expect("task"),
            Ok(crate::machine_wire::PeerReply {
                req,
                ok: true,
                message: None
            })
        );
        assert!(driver.links().contains("l-new") && driver.links().contains("seed1"));
        // Unsolicited peer-closed on the current conn deletes its link.
        assert!(deliver_machine_app(sock2, br#"{"type":"peer-closed","link":"seed1"}"#));
        assert!(!driver.links().contains("seed1"));
        // Malformed peer shapes drop silently, set untouched.
        assert!(!deliver_machine_app(sock2, br#"{"type":"peer-closed"}"#));
        assert!(!deliver_machine_app(sock2, br#"{"type":"peer","ok":true}"#));
        assert!(driver.links().contains("l-new"));
        // A stale socket's peer-closed must not delete (no longer serving).
        assert!(!deliver_machine_app(sock1, br#"{"type":"peer-closed","link":"l-new"}"#));
        assert!(driver.links().contains("l-new"));
        unregister_link_socket(sock2);
        unregister_link_socket(sock1);
    }

    #[tokio::test]
    async fn link_claim_replays_ended_peer_close_and_excludes_it_from_seed() {
        // Round45 P2 (driver.ts:488-503): at hello-accept the claim
        // seeds hello.links minus links queued ended for this
        // machine, and spawns synthetic peer-close replays whose
        // answer forgets the queued link.
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let machine = "tape-peer-replay";
        crate::machine_driver::record_ended_link(machine, "ended-1");
        let (close_tx, _close_rx) = mpsc::unbounded_channel::<u16>();
        let (out_tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let socket_id = register_link_socket(close_tx, out_tx);
        let hello = LinkHello {
            protocol: 3,
            os: "linux".to_owned(),
            arch: "x64".to_owned(),
            home: "/home/worker".to_owned(),
            shell: None,
            instance: "inst-peer-replay".to_owned(),
            processes: Vec::new(),
            links: vec!["ended-1".to_owned(), "live-1".to_owned()],
            version: None,
            capabilities: Vec::new(),
        };
        claim_link_socket_machine(socket_id, machine, hello);
        let driver = crate::machine_driver::driver_for(machine);
        assert_eq!(
            driver.links(),
            HashSet::from(["live-1".to_owned()]),
            "ended link excluded from the hello seed"
        );
        // The replay frame arrives on the new conn: synthetic
        // peer-close on the shared counter (fresh driver: req 1).
        let frame: Value = serde_json::from_slice(
            &tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("replay frame within 5s")
                .expect("replay frame sent"),
        )
        .expect("frame parses");
        assert_eq!(frame["type"], "peer-close");
        assert_eq!(frame["link"], "ended-1");
        assert_eq!(frame["req"], 1);
        let reply = format!(r#"{{"type":"peer","req":{},"ok":true}}"#, frame["req"].as_u64().expect("req"));
        assert!(deliver_machine_app(socket_id, reply.as_bytes()), "replay answer settles");
        // The spawned replay forgets the ended link once answered.
        for _ in 0..200 {
            if crate::machine_driver::ended_links(machine).is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(crate::machine_driver::ended_links(machine).is_empty(), "answered replay forgets");
        assert_eq!(driver.links(), HashSet::from(["live-1".to_owned()]));
        unregister_link_socket(socket_id);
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
        assert_eq!(hint["minProtocol"], 3);
        assert_eq!(hint["maxProtocol"], 3);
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
    fn link_resume_snapshot_boundary_and_key_carry_resume() {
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

        // Drop the live transport entirely: resume restores both cipher
        // states from the carried keys/nonces.
        drop(responder);
        let mut resumed = MachineLinkResponder::resume(link_test_config(), snapshot).unwrap();
        assert!(resumed.is_open());
        assert_eq!(resumed.machine(), Some("ws1"));
        assert_eq!(resumed.hello().map(|h| h.protocol), Some(3));
        let sealed = frames_encrypt(&mut transport, br#"{"type":"ping2"}"#);
        let reply = resumed.handle_carrier_message(&sealed).unwrap();
        assert_eq!(frames_decrypt(&mut transport, &reply.send[0]), br#"{"type":"ping2"}"#);
        let after = resumed.resume_snapshot().unwrap();
        assert_eq!((after.sent_messages, after.received_messages), (3, 3));

        // Tamper check on a fresh admitted pair: a spent/reserved nonce
        // cannot be restored (`BadNonce` upstream) and refuses resume.
        let (mut responder2, mut transport2) = link_admitted(link_test_config(), Some([42u8; 32]));
        let sealed = frames_encrypt(&mut transport2, &link_hello_json(3));
        responder2.handle_carrier_message(&sealed).unwrap();
        let mut bad = responder2.resume_snapshot().unwrap();
        bad.send_nonce = u64::MAX;
        assert_eq!(
            MachineLinkResponder::resume(link_test_config(), bad).map(|_| ()),
            Err(MachineLinkRefused)
        );
    }

    // ---- machine link keepalive (upstream `keepalive`) + replacement ----

    #[test]
    fn link_keepalive_pings_each_interval_and_terminates_after_silent_one() {
        // Mirrors upstream's controlled-transport leg
        // (`machine-link.test.ts:1271-1306`) step for step, with the
        // 30s TestClock adjustments as explicit ticks.
        assert_eq!(LINK_PING_INTERVAL_SECS, 30, "upstream PING = \"30 seconds\"");
        fn tick(keepalive: &mut LinkKeepalive, paused: bool, pings: &mut usize) -> LinkKeepaliveAction {
            let action = keepalive.tick(paused);
            if action == LinkKeepaliveAction::Ping {
                *pings += 1;
            }
            action
        }
        let mut keepalive = LinkKeepalive::new();
        let mut pings = 0usize;
        assert_eq!(
            tick(&mut keepalive, false, &mut pings),
            LinkKeepaliveAction::Ping,
            "first ping is immediate"
        );
        keepalive.hear(); // pong answers it
        assert_eq!(tick(&mut keepalive, false, &mut pings), LinkKeepaliveAction::Ping);
        // Anything else from the peer counts as its answer does.
        for _ in 0..2 {
            keepalive.hear(); // a message, then a ping
            assert_eq!(tick(&mut keepalive, false, &mut pings), LinkKeepaliveAction::Ping);
        }
        assert_eq!((pings, keepalive.terminated()), (4, false));
        // An interval ending paused is not held against the peer…
        assert_eq!(tick(&mut keepalive, true, &mut pings), LinkKeepaliveAction::Ping);
        // …nor is one that began paused (reading resumes just before
        // this tick, too late for the answer to have been read).
        assert_eq!(tick(&mut keepalive, false, &mut pings), LinkKeepaliveAction::Ping);
        assert_eq!((pings, keepalive.terminated()), (6, false));
        // The next interval is read start-to-end and silent: terminate.
        assert_eq!(tick(&mut keepalive, false, &mut pings), LinkKeepaliveAction::Terminate);
        assert_eq!((pings, keepalive.terminated()), (6, true));
        assert_eq!(
            tick(&mut keepalive, false, &mut pings),
            LinkKeepaliveAction::Terminate,
            "terminate is sticky"
        );
    }

    #[tokio::test]
    async fn link_socket_claim_supersedes_prior_same_machine_only() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let before = machine_link_socket_count();
        let (tx1, mut rx1) = mpsc::unbounded_channel::<u16>();
        let (tx2, mut rx2) = mpsc::unbounded_channel::<u16>();
        let (tx3, mut rx3) = mpsc::unbounded_channel::<u16>();
        let id1 = register_link_socket(tx1, mpsc::unbounded_channel::<Vec<u8>>().0);
        let id2 = register_link_socket(tx2, mpsc::unbounded_channel::<Vec<u8>>().0);
        let id3 = register_link_socket(tx3, mpsc::unbounded_channel::<Vec<u8>>().0);
        let hello = || LinkHello {
            protocol: 3,
            os: "linux".to_owned(),
            arch: "x64".to_owned(),
            home: "/home/worker".to_owned(),
            shell: None,
            instance: "inst-1".to_owned(),
            processes: Vec::new(),
            links: Vec::new(),
            version: Some("0.2.0".to_owned()),
            capabilities: Vec::new(),
        };
        assert_eq!(machine_link_socket_count(), before + 3);
        assert_eq!(
            claim_link_socket_machine(id1, "tape-one", hello()),
            0,
            "first claim supersedes nobody"
        );
        assert_eq!(
            claim_link_socket_machine(id3, "tape-two", hello()),
            0,
            "a different machine supersedes nobody"
        );
        assert_eq!(
            claim_link_socket_machine(id2, "tape-one", hello()),
            1,
            "same machine: prior socket superseded"
        );
        assert_eq!(rx1.try_recv(), Ok(LINK_CLOSE_CODE), "prior socket signalled bare 1008");
        assert_eq!(rx2.try_recv(), Err(mpsc::error::TryRecvError::Empty), "claimant is not signalled");
        assert_eq!(
            rx3.try_recv(),
            Err(mpsc::error::TryRecvError::Empty),
            "other machine is not signalled"
        );
        assert_eq!(
            claim_link_socket_machine(id2, "tape-one", hello()),
            0,
            "re-claim never supersedes itself"
        );
        assert_eq!(
            rx1.try_recv(),
            Err(mpsc::error::TryRecvError::Empty),
            "no second signal to the prior socket"
        );
        unregister_link_socket(id1);
        unregister_link_socket(id2);
        unregister_link_socket(id3);
        assert_eq!(machine_link_socket_count(), before);
    }

    #[tokio::test]
    async fn link_claim_new_instance_restarts_processes_and_closes_prior_now() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let before = machine_link_socket_count();
        let machine = "tape-restart-claim";
        let hello = |instance: &str| LinkHello {
            protocol: 3,
            os: "linux".to_owned(),
            arch: "x64".to_owned(),
            home: "/home/worker".to_owned(),
            shell: None,
            instance: instance.to_owned(),
            processes: Vec::new(),
            links: Vec::new(),
            version: Some("0.2.0".to_owned()),
            capabilities: Vec::new(),
        };
        let (close1_tx, mut close1_rx) = mpsc::unbounded_channel::<u16>();
        let (out1_tx, mut out1_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sock1 = register_link_socket(close1_tx, out1_tx);
        assert_eq!(claim_link_socket_machine(sock1, machine, hello("inst-a")), 0);
        // A started process on link 1.
        let driver = crate::machine_driver::driver_for(machine);
        let spawn_driver = Arc::clone(&driver);
        let spec = crate::machine_wire::SpawnSpec {
            argv: vec!["/bin/echo".to_owned()],
            cwd: "/work".to_owned(),
            env: std::collections::BTreeMap::new(),
            stdin: false,
            output_file: None,
        };
        let spawn_task = tokio::spawn(async move { spawn_driver.spawn(spec).await });
        let start: Value = serde_json::from_slice(&out1_rx.recv().await.expect("start frame")).expect("start parses");
        let pid_id = start.get("id").and_then(Value::as_str).expect("start id").to_owned();
        let started = serde_json::to_vec(&json!({"type": "started", "id": pid_id, "pid": 777})).unwrap();
        assert!(deliver_machine_app(sock1, &started), "started settles on link 1");
        let handle = spawn_task.await.expect("spawn task").expect("spawn ok");
        assert!(handle.is_running());
        // Link 2 with a NEW instance: claim restarts (driver.ts:431) —
        // prior closes bare 1008 now and the process is lost Restarted.
        let (close2_tx, _close2_rx) = mpsc::unbounded_channel::<u16>();
        let sock2 = register_link_socket(close2_tx, mpsc::unbounded_channel::<Vec<u8>>().0);
        assert_eq!(
            claim_link_socket_machine(sock2, machine, hello("inst-b")),
            1,
            "new-instance prior signalled now"
        );
        assert_eq!(close1_rx.try_recv(), Ok(LINK_CLOSE_CODE), "prior socket bare 1008");
        assert_eq!(
            handle.wait_exit().await,
            Err(crate::machine_driver::SpawnError::ProcessLost(
                crate::machine_driver::ProcessLostReason::Restarted
            )),
            "instance-change claim took the restarted reconcile path"
        );
        assert_eq!(
            live_machine_hello(machine).map(|h| h.instance),
            Some("inst-b".to_owned()),
            "claimant hello is live"
        );
        unregister_link_socket(sock1);
        unregister_link_socket(sock2);
        assert_eq!(machine_link_socket_count(), before);
    }

    #[tokio::test]
    async fn link_claim_same_instance_pending_defers_prior_close_and_delivers_via_old_socket() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let before = machine_link_socket_count();
        let machine = "tape-drain-claim";
        let hello = |instance: &str| LinkHello {
            protocol: 3,
            os: "linux".to_owned(),
            arch: "x64".to_owned(),
            home: "/home/worker".to_owned(),
            shell: None,
            instance: instance.to_owned(),
            processes: Vec::new(),
            links: Vec::new(),
            version: Some("0.2.0".to_owned()),
            capabilities: Vec::new(),
        };
        let (close1_tx, mut close1_rx) = mpsc::unbounded_channel::<u16>();
        let (out1_tx, mut out1_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sock1 = register_link_socket(close1_tx, out1_tx);
        assert_eq!(claim_link_socket_machine(sock1, machine, hello("inst-a")), 0);
        // An fs call in flight on link 1 (pending at replacement).
        let driver = crate::machine_driver::driver_for(machine);
        let call_driver = Arc::clone(&driver);
        let task = tokio::spawn(async move { call_driver.fs_call(crate::machine_wire::FileCall::Stat { path: "/a".into() }).await });
        let frame: Value = serde_json::from_slice(&out1_rx.recv().await.expect("fs frame")).expect("fs parses");
        let req = frame.get("req").and_then(Value::as_u64).expect("fs req");
        // Link 2 same instance: prior drains — no 1008 now.
        let (close2_tx, _close2_rx) = mpsc::unbounded_channel::<u16>();
        let sock2 = register_link_socket(close2_tx, mpsc::unbounded_channel::<Vec<u8>>().0);
        assert_eq!(
            claim_link_socket_machine(sock2, machine, hello("inst-a")),
            0,
            "same-instance pending prior is not signalled now (drain)"
        );
        assert_eq!(
            close1_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty),
            "draining socket stays open during the grace window"
        );
        // Its RPC reply arriving on the OLD socket still settles the waiter.
        let reply = serde_json::to_vec(&json!({"type": "fs", "req": req, "ok": true, "result": {"type": "file", "size": 4, "mtimeMs": 1}}))
            .unwrap();
        assert!(deliver_machine_app(sock1, &reply), "draining-socket RPC reply delivers");
        assert!(task.await.expect("fs task").is_ok(), "waiter settles during drain");
        assert_eq!(
            live_machine_hello(machine).map(|h| h.instance),
            Some("inst-a".to_owned()),
            "claimant hello wins over the draining one"
        );
        unregister_link_socket(sock1);
        unregister_link_socket(sock2);
        assert_eq!(machine_link_socket_count(), before);
    }

    /// Admitted responder+initiator pair for an arbitrary machine name
    /// (`link_admitted` pins `"ws1"`; the spawn duplex test needs a
    /// machine unique to its driver so parallel registry tests cannot
    /// hijack the conn).
    fn link_admitted_machine(machine: &str) -> (MachineLinkResponder, Transport) {
        let config = MachineLinkConfig {
            home_seed: [9u8; 32],
            invites: vec![LinkInviteSecret {
                machine: machine.to_owned(),
                secret: [42u8; 32],
                expires_ms: LINK_TEST_NOW + 300_000,
            }],
            paired: Vec::new(),
        };
        let home_pub = config.home_public_key();
        let mut responder = MachineLinkResponder::new(config, LINK_TEST_NOW).unwrap();
        let worker_static = crate::machine_noise::generate_key_pair().unwrap();
        let identity = Identity::from_seed_array([7u8; 32]);
        let mut initiator = link_start(&mut responder, &worker_static, home_pub);
        let reply = link_finish(&mut responder, &mut initiator, &identity, &worker_static, 1, [42u8; 32], false).unwrap();
        assert_eq!(reply.send.len(), 1, "welcome is the first transport message");
        let mut transport = initiator.into_transport().unwrap();
        assert_eq!(transport.decrypt(&reply.send[0]).unwrap(), machine.as_bytes());
        assert_eq!(responder.machine(), Some(machine));
        (responder, transport)
    }

    /// Capture one home→worker app frame: it arrives on the driver's
    /// outbound channel, is encrypted by the responder exactly as the
    /// run loop does (`push_app`), and must decrypt at the scripted
    /// worker to the identical JSON bytes.
    async fn link_recv_app_wire(
        rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
        responder: &mut MachineLinkResponder,
        transport: &mut Transport,
    ) -> Value {
        let app = rx.recv().await.expect("driver outbound frame");
        let carrier = responder.push_app(&app).expect("push_app on open link");
        assert_eq!(carrier.len(), 1, "small app message is one frames piece");
        assert_eq!(
            frames_decrypt(transport, &carrier[0]),
            app,
            "encrypted wire carries the app JSON verbatim"
        );
        serde_json::from_slice(&app).expect("app frame parses")
    }

    /// Feed one scripted worker→home reply through the encrypted
    /// carrier: the responder must never echo it, the run loop's
    /// capture (`take_open_app`) hands it to `deliver_machine_app`.
    /// Returns whether the driver settled anything for it.
    fn link_worker_reply(responder: &mut MachineLinkResponder, transport: &mut Transport, socket_id: u64, payload: &[u8]) -> bool {
        let sealed = frames_encrypt(transport, payload);
        let reply = responder.handle_carrier_message(&sealed).unwrap();
        assert!(
            reply.send.is_empty() && !reply.close_after,
            "worker reply must never echo: {}",
            String::from_utf8_lossy(payload)
        );
        assert_eq!(
            responder.take_open_app().as_deref(),
            Some(payload),
            "run loop captures for delivery"
        );
        deliver_machine_app(socket_id, payload)
    }

    #[tokio::test]
    async fn link_spawn_duplex_wire_start_stdin_kill_and_second_link() {
        use crate::machine_driver::{ExitOutcome, OutputView};
        use crate::machine_wire::{Signal, SpawnSpec};
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let machine = "tape-spawn-wire";
        let hello: &[u8] = br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","shell":"sh","instance":"inst-spawn-1","processes":[],"links":[],"capabilities":["output-file"],"version":"0.2.0"}"#;

        // Link 1: handshake + extended hello, then the hello-accept
        // claim (register_conn + set_capabilities + on_connected).
        let (mut responder, mut transport) = link_admitted_machine(machine);
        let sealed = frames_encrypt(&mut transport, hello);
        responder.handle_carrier_message(&sealed).unwrap();
        assert!(responder.is_open());
        assert_eq!(
            responder.hello().map(|h| h.capabilities.clone()),
            Some(vec!["output-file".to_owned()])
        );
        let (close1_tx, mut close1_rx) = mpsc::unbounded_channel::<u16>();
        let (out1_tx, mut out1_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sock1 = register_link_socket(close1_tx, out1_tx);
        claim_link_socket_machine(sock1, machine, responder.hello().cloned().expect("hello"));
        let driver = crate::machine_driver::live_driver(machine).expect("driver live after claim");
        assert_eq!(
            driver.capabilities(),
            ["output-file"],
            "claim pushed hello capabilities to the driver"
        );

        // Spawn: the start frame rides the registered conn and matches
        // `driver.ts:657-668` exactly (outputFile omitted when unset).
        let spec = SpawnSpec {
            argv: vec!["/bin/echo".to_owned(), "hello".to_owned()],
            cwd: "/work/dir".to_owned(),
            env: std::collections::BTreeMap::from([("A".to_owned(), "1".to_owned()), ("B".to_owned(), "two".to_owned())]),
            stdin: true,
            output_file: None,
        };
        let spawn_driver = Arc::clone(&driver);
        let spawn_task = tokio::spawn(async move { spawn_driver.spawn(spec).await });
        let start = link_recv_app_wire(&mut out1_rx, &mut responder, &mut transport).await;
        let id = start.get("id").and_then(Value::as_str).expect("start carries id").to_owned();
        assert_eq!(
            start,
            json!({"type": "start", "id": id, "argv": ["/bin/echo", "hello"], "cwd": "/work/dir", "env": {"A": "1", "B": "two"}, "stdin": true}),
            "start frame exact vs driver.ts:657-668"
        );
        assert!(start.get("outputFile").is_none(), "outputFile omitted when unset");

        // started settles the spawn; handle pid reads back.
        let started = serde_json::to_vec(&json!({"type": "started", "id": id, "pid": 424242})).unwrap();
        assert!(link_worker_reply(&mut responder, &mut transport, sock1, &started));
        let handle = tokio::time::timeout(Duration::from_secs(5), spawn_task)
            .await
            .expect("spawn settles promptly")
            .expect("spawn task")
            .expect("spawn ok");
        assert_eq!(handle.id(), id);
        assert_eq!(handle.pid().await.expect("pid settles"), 424242);
        assert!(handle.is_running());

        // Output: second chunk overlaps at offset 3 and dedups to fresh bytes.
        for payload in [
            json!({"type": "output", "id": id, "offset": 0, "stream": "stdout", "data": crate::pty_ws::base64_encode(b"hello ")}),
            json!({"type": "output", "id": id, "offset": 3, "stream": "stdout", "data": crate::pty_ws::base64_encode(b"lo world")}),
        ] {
            let bytes = serde_json::to_vec(&payload).unwrap();
            assert!(link_worker_reply(&mut responder, &mut transport, sock1, &bytes));
        }
        assert_eq!(handle.output_so_far(OutputView::All).expect("merged view"), b"hello world".to_vec());

        // Stdin write: one RPC frame (req from the shared counter), reply ok settles it.
        let stdin_handle = handle.clone();
        let write_task = tokio::spawn(async move { stdin_handle.write_stdin(b"hi\n").await });
        let stdin_frame = link_recv_app_wire(&mut out1_rx, &mut responder, &mut transport).await;
        let req = stdin_frame.get("req").and_then(Value::as_u64).expect("stdin frame carries req");
        assert_eq!(req, 1, "first req on a fresh machine driver");
        assert_eq!(
            stdin_frame,
            json!({"type": "stdin", "id": id, "req": req, "data": crate::pty_ws::base64_encode(b"hi\n")})
        );
        let stdin_ok = serde_json::to_vec(&json!({"type": "stdin", "id": id, "req": req, "ok": true})).unwrap();
        assert!(link_worker_reply(&mut responder, &mut transport, sock1, &stdin_ok));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), write_task)
                .await
                .expect("stdin settles")
                .expect("stdin task")
                .expect("stdin ok"),
            ()
        );

        // EOF: a single null-data stdin frame.
        let eof_handle = handle.clone();
        let eof_task = tokio::spawn(async move { eof_handle.write_eof().await });
        let eof_frame = link_recv_app_wire(&mut out1_rx, &mut responder, &mut transport).await;
        let eof_req = eof_frame.get("req").and_then(Value::as_u64).expect("eof frame carries req");
        assert_eq!(eof_req, 2, "req counter advances across stdin frames");
        assert_eq!(eof_frame, json!({"type": "stdin", "id": id, "req": eof_req, "data": null}));
        let eof_ok = serde_json::to_vec(&json!({"type": "stdin", "id": id, "req": eof_req, "ok": true})).unwrap();
        assert!(link_worker_reply(&mut responder, &mut transport, sock1, &eof_ok));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), eof_task)
                .await
                .expect("eof settles")
                .expect("eof task")
                .expect("eof ok"),
            ()
        );

        // Kill frame, then the exit reply settles the handle (exitCode analogue).
        handle.kill(Signal::Sigterm);
        let kill_frame = link_recv_app_wire(&mut out1_rx, &mut responder, &mut transport).await;
        assert_eq!(kill_frame, json!({"type": "kill", "id": id, "signal": "SIGTERM"}));
        let exit_payload = serde_json::to_vec(&json!({"type": "exit", "id": id, "bytes": 11, "code": null, "signal": "SIGTERM"})).unwrap();
        assert!(link_worker_reply(&mut responder, &mut transport, sock1, &exit_payload));
        let exit = handle.wait_exit().await.expect("exit settles ok");
        assert_eq!(exit.bytes, 11);
        assert_eq!(exit.outcome, ExitOutcome::Killed("SIGTERM".to_owned()));
        assert!(!handle.is_running());
        assert_eq!(
            handle.output_so_far(OutputView::All).expect("output readable after exit"),
            b"hello world".to_vec()
        );
        let release = link_recv_app_wire(&mut out1_rx, &mut responder, &mut transport).await;
        assert_eq!(release, json!({"type": "release", "id": id}), "exit settles with a release");

        // Second link: re-register supersedes link 1 (bare 1008) and a
        // new spawn lands on conn2's channel only.
        let (mut responder2, mut transport2) = link_admitted_machine(machine);
        let sealed = frames_encrypt(&mut transport2, hello);
        responder2.handle_carrier_message(&sealed).unwrap();
        assert!(responder2.is_open());
        let (close2_tx, _close2_rx) = mpsc::unbounded_channel::<u16>();
        let (out2_tx, mut out2_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sock2 = register_link_socket(close2_tx, out2_tx);
        claim_link_socket_machine(sock2, machine, responder2.hello().cloned().expect("hello2"));
        assert_eq!(close1_rx.recv().await.expect("prior socket signalled"), LINK_CLOSE_CODE);
        let driver2 = crate::machine_driver::live_driver(machine).expect("driver live on second link");
        let spec2 = SpawnSpec {
            argv: vec!["/bin/echo".to_owned(), "second".to_owned()],
            cwd: "/work/dir".to_owned(),
            env: std::collections::BTreeMap::new(),
            stdin: false,
            output_file: None,
        };
        let spawn2_driver = Arc::clone(&driver2);
        let spawn2_task = tokio::spawn(async move { spawn2_driver.spawn(spec2).await });
        let start2 = link_recv_app_wire(&mut out2_rx, &mut responder2, &mut transport2).await;
        let id2 = start2.get("id").and_then(Value::as_str).expect("start2 carries id").to_owned();
        assert_ne!(id2, id);
        assert_eq!(start2.get("argv"), Some(&json!(["/bin/echo", "second"])));
        assert_eq!(
            out1_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty),
            "spawn after re-register lands on conn2 only"
        );
        let started2 = serde_json::to_vec(&json!({"type": "started", "id": id2, "pid": 555})).unwrap();
        assert!(link_worker_reply(&mut responder2, &mut transport2, sock2, &started2));
        let handle2 = tokio::time::timeout(Duration::from_secs(5), spawn2_task)
            .await
            .expect("spawn2 settles promptly")
            .expect("spawn2 task")
            .expect("spawn2 ok");
        assert_eq!(handle2.pid().await.expect("pid2 settles"), 555);
        let exit2 = serde_json::to_vec(&json!({"type": "exit", "id": id2, "bytes": 0, "code": 0})).unwrap();
        assert!(link_worker_reply(&mut responder2, &mut transport2, sock2, &exit2));
        let release2 = link_recv_app_wire(&mut out2_rx, &mut responder2, &mut transport2).await;
        assert_eq!(release2, json!({"type": "release", "id": id2}));

        unregister_link_socket(sock1);
        unregister_link_socket(sock2);
    }

    // ---- machine link over Iroh (serve loop, loopback endpoints) ----

    /// Dial the loopback `home` endpoint from `worker`, run Noise
    /// messages 1–2 (verifying the home proof against `home_pub`),
    /// and send message 3 with `(flag, secret)` — the caller then
    /// reads the welcome (good proof) or observes the refusal
    /// (bad proof). Returns the connection, send stream, initiator,
    /// and the carrier-message receiver fed by a reader task.
    async fn iroh_test_dial(
        home: &iroh::Endpoint,
        worker: &iroh::Endpoint,
        home_pub: [u8; 32],
        identity: &Identity,
        worker_static: &X25519KeyPair,
        flag: u8,
        secret: [u8; 32],
    ) -> (
        iroh::endpoint::Connection,
        crate::machine_iroh::SendStream,
        Handshake,
        mpsc::UnboundedReceiver<Vec<u8>>,
    ) {
        let sock = home
            .bound_sockets()
            .into_iter()
            .find(|s| s.is_ipv4())
            .expect("ipv4 loopback socket");
        let addr = iroh::EndpointAddr::new(home.id()).with_ip_addr(sock);
        let conn = tokio::time::timeout(Duration::from_secs(10), worker.connect(addr, crate::machine_iroh::ALPN))
            .await
            .expect("iroh connect within deadline")
            .expect("iroh connect");
        let (mut send, mut recv) = conn.open_bi().await.expect("open_bi");
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            let _ = crate::machine_iroh::read_carrier(&mut recv, move |message| {
                let _ = tx.send(message);
            })
            .await;
        });
        let mut initiator = Handshake::new_initiator(&worker_static.private_key).unwrap();
        let first = initiator.write_message(b"").unwrap();
        crate::machine_iroh::pump_outgoing(&mut send, &[first])
            .await
            .expect("pump message 1");
        let h1 = initiator.handshake_hash();
        let second = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("message 2 within deadline")
            .expect("carrier stream open");
        let payload = initiator.read_message(&second).unwrap();
        assert_eq!(payload.len(), 96);
        assert_eq!(payload[..32], home_pub);
        let mut signed = Vec::new();
        signed.extend_from_slice(crate::machine_noise::HOME_PREFIX);
        signed.extend_from_slice(&initiator.remote_static().unwrap());
        signed.extend_from_slice(&h1);
        assert!(Identity::verify(&home_pub, &signed, &payload[32..]), "home proof must verify");
        let mut signed = Vec::new();
        signed.extend_from_slice(crate::machine_noise::MACHINE_PREFIX);
        signed.extend_from_slice(&worker_static.public_key);
        signed.extend_from_slice(&initiator.handshake_hash());
        let mut proof = identity.public_key().to_vec();
        proof.extend_from_slice(&identity.sign(&signed));
        proof.push(flag);
        proof.extend_from_slice(&secret);
        let third = initiator.write_message(&proof).unwrap();
        crate::machine_iroh::pump_outgoing(&mut send, &[third])
            .await
            .expect("pump message 3");
        (conn, send, initiator, rx)
    }

    /// Next carrier message from the worker-side reader task.
    async fn iroh_test_recv(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<u8> {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("carrier message within deadline")
            .expect("carrier stream open")
    }

    /// Fixed responder config for the Iroh serve tests (home seed
    /// `[9; 32]`, one invite for `machine`).
    fn iroh_test_config(machine: &str) -> MachineLinkConfig {
        MachineLinkConfig {
            home_seed: [9u8; 32],
            invites: vec![LinkInviteSecret {
                machine: machine.to_owned(),
                secret: [42u8; 32],
                expires_ms: crate::types::now_ms() + 300_000,
            }],
            paired: Vec::new(),
        }
    }

    #[test]
    fn iroh_route_selection_upstream_order() {
        use std::time::Duration as D;
        // No open path: upstream omits `route`.
        assert_eq!(select_iroh_route(&[]), None);
        // Selected wins even when relayed/slower than a direct path.
        assert_eq!(
            select_iroh_route(&[(false, false, D::from_millis(1)), (true, true, D::from_millis(90))]),
            Some(("relayed", 90))
        );
        // No selected: direct before relayed regardless of rtt.
        assert_eq!(
            select_iroh_route(&[(false, true, D::from_millis(1)), (false, false, D::from_millis(50))]),
            Some(("direct", 50))
        );
        // Among directs: lowest rtt; sub-ms truncation like the binding.
        assert_eq!(
            select_iroh_route(&[
                (false, false, D::from_micros(900)),
                (false, false, D::from_micros(300)),
                (false, true, D::from_micros(100)),
            ]),
            Some(("direct", 0))
        );
        // Relay-only: lowest relay rtt, integer ms.
        assert_eq!(
            select_iroh_route(&[(false, true, D::from_millis(12)), (false, true, D::from_millis(7))]),
            Some(("relayed", 7))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_serve_loopback_duplex_spawn_and_close_live() {
        use crate::machine_driver::ExitOutcome;
        use crate::machine_wire::SpawnSpec;
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let machine = "iroh-tape-1";
        // The HTTP store record `machine_add` would have created:
        // hello-accept binds its stored status overlay there.
        crate::routes_misc::seed_machine_record_for_test(machine);
        let sockets_before = machine_link_socket_count();
        let config = iroh_test_config(machine);
        let home_pub = config.home_public_key();
        let home = crate::machine_iroh::bind_loopback(&[11u8; 32]).await.expect("home loopback binds");
        let serve_cfg = config.clone();
        let serve = tokio::spawn(machine_iroh_serve_loop(home.clone(), Arc::new(move || serve_cfg.clone())));
        let worker_ep = crate::machine_iroh::bind_loopback(&[13u8; 32])
            .await
            .expect("worker loopback binds");
        let identity = Identity::from_seed_array([7u8; 32]);
        let worker_static = crate::machine_noise::generate_key_pair().unwrap();
        let (conn, mut send, initiator, mut rx) =
            iroh_test_dial(&home, &worker_ep, home_pub, &identity, &worker_static, 1, [42u8; 32]).await;
        let mut transport = initiator
            .into_transport_with_rekey_interval(crate::machine_noise::REKEY_INTERVAL)
            .unwrap();
        let welcome = iroh_test_recv(&mut rx).await;
        assert_eq!(transport.decrypt(&welcome).unwrap(), machine.as_bytes(), "welcome over iroh");

        // Hello accepted over iroh: claim registry + driver live.
        let hello: &[u8] = br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","shell":"sh","instance":"inst-iroh-1","processes":[],"links":[],"capabilities":["output-file"],"version":"0.2.0"}"#;
        let sealed = frames_encrypt(&mut transport, hello);
        crate::machine_iroh::pump_outgoing(&mut send, &[sealed]).await.expect("pump hello");
        let mut claimed = false;
        for _ in 0..100 {
            if live_machine_hello(machine).is_some() {
                claimed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(claimed, "hello-accept claims the socket registry over iroh");
        assert!(machine_iroh_link_conn_count() >= 1, "iroh close registry holds the conn");
        // Route/rtt (r44 blocker 2): the live conn yields a paths
        // snapshot a moment after accept at the latest, and the
        // list-time overlay over the stored status carries
        // route.path ∈ {direct, relayed} with a numeric rtt ≥ 0.
        let mut route: Option<(&str, u64)> = None;
        for _ in 0..100 {
            for (socket_id, _conn) in iroh_link_conns_snapshot() {
                if let Some(found) = iroh_conn_paths(socket_id) {
                    route = Some(found);
                    break;
                }
            }
            if route.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (route_path, route_rtt) = route.expect("iroh conn paths yield a route after accept");
        assert!(matches!(route_path, "direct" | "relayed"), "route path literal: {route_path}");
        let stored = crate::routes_misc::machine_live_status(machine).expect("stored online status after iroh accept");
        let overlaid = crate::routes_misc::machine_route_overlay(&stored, Some((route_path, route_rtt)));
        assert_eq!(overlaid.pointer("/connection/type"), Some(&json!("iroh")));
        assert_eq!(overlaid.pointer("/connection/route/path"), Some(&json!(route_path)));
        let rtt = overlaid
            .pointer("/connection/route/rtt")
            .and_then(Value::as_i64)
            .expect("route rtt is an integer number");
        assert!(rtt >= 0, "route rtt non-negative: {rtt}");
        let driver = crate::machine_driver::live_driver(machine).expect("driver live after iroh claim");
        assert_eq!(driver.capabilities(), ["output-file"]);

        // Frames ping echoes over the iroh carrier (dispatch path).
        let ping: &[u8] = br#"{"type":"ping","round":7}"#;
        let sealed = frames_encrypt(&mut transport, ping);
        crate::machine_iroh::pump_outgoing(&mut send, &[sealed]).await.expect("pump ping");
        let echo = iroh_test_recv(&mut rx).await;
        assert_eq!(frames_decrypt(&mut transport, &echo), ping, "ping echo over iroh");

        // Spawn via the driver lands on the iroh conn; started/exit
        // replies from the worker settle the handle.
        let spec = SpawnSpec {
            argv: vec!["/bin/echo".to_owned(), "hello".to_owned()],
            cwd: "/work/dir".to_owned(),
            env: std::collections::BTreeMap::new(),
            stdin: false,
            output_file: None,
        };
        let spawn_driver = Arc::clone(&driver);
        let spawn_task = tokio::spawn(async move { spawn_driver.spawn(spec).await });
        let start_carrier = iroh_test_recv(&mut rx).await;
        let start_plain = frames_decrypt(&mut transport, &start_carrier);
        let start: Value = serde_json::from_slice(&start_plain).expect("start frame parses");
        let id = start.get("id").and_then(Value::as_str).expect("start carries id").to_owned();
        assert_eq!(start.get("type"), Some(&json!("start")));
        assert_eq!(start.get("argv"), Some(&json!(["/bin/echo", "hello"])));
        let started = serde_json::to_vec(&json!({"type": "started", "id": id, "pid": 424242})).unwrap();
        let sealed = frames_encrypt(&mut transport, &started);
        crate::machine_iroh::pump_outgoing(&mut send, &[sealed])
            .await
            .expect("pump started");
        let handle = tokio::time::timeout(Duration::from_secs(10), spawn_task)
            .await
            .expect("spawn settles promptly")
            .expect("spawn task")
            .expect("spawn ok");
        assert_eq!(handle.pid().await.expect("pid settles"), 424242);
        let exit_payload = serde_json::to_vec(&json!({"type": "exit", "id": id, "bytes": 0, "code": 0})).unwrap();
        let sealed = frames_encrypt(&mut transport, &exit_payload);
        crate::machine_iroh::pump_outgoing(&mut send, &[sealed]).await.expect("pump exit");
        let exit = tokio::time::timeout(Duration::from_secs(10), handle.wait_exit())
            .await
            .expect("exit settles promptly")
            .expect("exit ok");
        assert_eq!(exit.bytes, 0);
        assert_eq!(exit.outcome, ExitOutcome::Exited(0));
        // Drain the driver's release frame off the iroh conn.
        let release_carrier = iroh_test_recv(&mut rx).await;
        let release_plain = frames_decrypt(&mut transport, &release_carrier);
        let release: Value = serde_json::from_slice(&release_plain).expect("release parses");
        assert_eq!(release, json!({"type": "release", "id": id}));

        // close_live ends the iroh conn (bare 1008 via the registry)
        // and the serve task unbinds the claim.
        assert_eq!(close_live_machine_socket(machine), 1, "one live iroh socket ended");
        let closed = tokio::time::timeout(Duration::from_secs(15), conn.closed())
            .await
            .expect("worker conn closes within deadline");
        let closed_text = format!("{closed:?}");
        assert!(closed_text.contains("1008"), "bare 1008 close observed, got: {closed_text}");
        let mut unbound = false;
        for _ in 0..100 {
            if live_machine_hello(machine).is_none() && machine_link_socket_count() == sockets_before {
                unbound = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(unbound, "serve task unregisters after close_live");
        serve.abort();
        worker_ep.close().await;
        home.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_serve_bad_proof_refused_1008_no_claim() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let machine = "iroh-tape-bad";
        let config = iroh_test_config(machine);
        let home_pub = config.home_public_key();
        let home = crate::machine_iroh::bind_loopback(&[17u8; 32]).await.expect("home loopback binds");
        let serve_cfg = config.clone();
        let serve = tokio::spawn(machine_iroh_serve_loop(home.clone(), Arc::new(move || serve_cfg.clone())));
        let worker_ep = crate::machine_iroh::bind_loopback(&[19u8; 32])
            .await
            .expect("worker loopback binds");
        let identity = Identity::from_seed_array([7u8; 32]);
        let worker_static = crate::machine_noise::generate_key_pair().unwrap();
        // Wrong invite secret: the responder refuses message 3.
        let (conn, _send, _initiator, _rx) = iroh_test_dial(&home, &worker_ep, home_pub, &identity, &worker_static, 1, [1u8; 32]).await;
        let closed = tokio::time::timeout(Duration::from_secs(15), conn.closed())
            .await
            .expect("refused conn closes within deadline");
        let closed_text = format!("{closed:?}");
        assert!(closed_text.contains("1008"), "refusal closes bare 1008, got: {closed_text}");
        assert!(live_machine_hello(machine).is_none(), "bad proof claims nothing");
        let mut drained = false;
        for _ in 0..100 {
            if machine_iroh_link_conn_count() == 0 {
                drained = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(drained, "serve task drops the refused conn from the registry");
        serve.abort();
        worker_ep.close().await;
        home.close().await;
    }

    /// Axum harness serving the raw machine link at `ping_interval`
    /// (30s stall default via zero normalization in the run loop is
    /// NOT used here: stall is passed through explicitly).
    async fn spawn_link_harness(config: MachineLinkConfig, ping_interval: Duration) -> u16 {
        spawn_link_harness_with_stall(config, ping_interval, Duration::ZERO).await
    }

    async fn spawn_link_harness_with_stall(config: MachineLinkConfig, ping_interval: Duration, stall_timeout: Duration) -> u16 {
        spawn_link_harness_with_timeouts(config, ping_interval, stall_timeout, Duration::ZERO, Duration::ZERO).await
    }

    async fn spawn_link_harness_with_timeouts(
        config: MachineLinkConfig,
        ping_interval: Duration,
        stall_timeout: Duration,
        handshake_timeout: Duration,
        close_grace_timeout: Duration,
    ) -> u16 {
        use axum::response::IntoResponse;
        async fn handler(
            axum::extract::State(state): axum::extract::State<(MachineLinkConfig, Duration, Duration, Duration, Duration)>,
            ws: axum::extract::ws::WebSocketUpgrade,
        ) -> impl axum::response::IntoResponse {
            let (config, ping_interval, stall_timeout, handshake_timeout, close_grace_timeout) = state;
            ws.on_upgrade(move |socket| {
                machine_link_ws_with_timeouts(
                    socket,
                    config,
                    None,
                    ping_interval,
                    stall_timeout,
                    handshake_timeout,
                    close_grace_timeout,
                )
            })
            .into_response()
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("link harness bind");
        let port = listener.local_addr().expect("link harness addr").port();
        let app = axum::Router::new()
            .route("/api/experimental/machine/link", axum::routing::get(handler))
            .with_state((config, ping_interval, stall_timeout, handshake_timeout, close_grace_timeout));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        port
    }

    /// Raw-socket link client mid-handshake: Noise initiator over
    /// binary frames (raw carrier shape), pong only when told to.
    struct LinkRawClient {
        ws: RawWsClient,
        transport: Transport,
    }

    impl LinkRawClient {
        async fn next_frame(&mut self) -> Option<(u8, Vec<u8>)> {
            tokio::time::timeout(Duration::from_secs(5), self.ws.recv_frame())
                .await
                .expect("link frame timed out")
        }

        /// Next binary payload, answering server pings with pongs.
        async fn next_binary(&mut self) -> Vec<u8> {
            loop {
                let (opcode, payload) = self.next_frame().await.expect("ws closed awaiting binary");
                match opcode {
                    2 => return payload,
                    9 => self.ws.send_frame(10, &payload).await,
                    other => panic!("unexpected ws opcode {other} awaiting binary: {payload:?}"),
                }
            }
        }

        /// Next server ping payload (`autoPong` off, as upstream's
        /// keepalive legs dial: `machine-link.test.ts:1002,1037`).
        async fn next_ping(&mut self) -> Vec<u8> {
            loop {
                let (opcode, payload) = self.next_frame().await.expect("ws closed awaiting ping");
                match opcode {
                    9 => return payload,
                    2 => {}
                    other => panic!("unexpected ws opcode {other} awaiting ping: {payload:?}"),
                }
            }
        }
    }

    /// Drive message 1/3 + hello over a raw socket, mirroring
    /// `Link.dial` + the worker's hello send.
    async fn link_raw_open(port: u16, config: &MachineLinkConfig, identity: &Identity, flag: u8, secret: [u8; 32]) -> LinkRawClient {
        let home_pub = config.home_public_key();
        let worker_static = crate::machine_noise::generate_key_pair().unwrap();
        let mut initiator = Handshake::new_initiator(&worker_static.private_key).unwrap();
        let mut ws = raw_ws_handshake_at(port, "/api/experimental/machine/link", &[])
            .await
            .unwrap_or_else(|status| panic!("link upgrade must succeed, got {status}"));
        async fn next_binary(ws: &mut RawWsClient) -> Vec<u8> {
            loop {
                let (opcode, payload) = tokio::time::timeout(Duration::from_secs(5), ws.recv_frame())
                    .await
                    .expect("link binary timed out")
                    .expect("ws closed awaiting binary");
                match opcode {
                    2 => return payload,
                    9 => ws.send_frame(10, &payload).await,
                    other => panic!("unexpected ws opcode {other} awaiting binary: {payload:?}"),
                }
            }
        }
        let first = initiator.write_message(b"").unwrap();
        assert_eq!(first.len(), crate::machine_noise::LINK_FIRST_LEN);
        ws.send_frame(2, &first).await;
        let second = next_binary(&mut ws).await;
        assert_eq!(second.len(), crate::machine_noise::LINK_SECOND_LEN);
        let h1 = initiator.handshake_hash();
        let payload = initiator.read_message(&second).unwrap();
        assert_eq!(payload[..32], home_pub);
        let mut signed = Vec::new();
        signed.extend_from_slice(crate::machine_noise::HOME_PREFIX);
        signed.extend_from_slice(&initiator.remote_static().unwrap());
        signed.extend_from_slice(&h1);
        assert!(Identity::verify(&home_pub, &signed, &payload[32..]), "home proof must verify");
        let mut third_payload = identity.public_key().to_vec();
        signed.clear();
        signed.extend_from_slice(crate::machine_noise::MACHINE_PREFIX);
        signed.extend_from_slice(&worker_static.public_key);
        signed.extend_from_slice(&initiator.handshake_hash());
        third_payload.extend_from_slice(&identity.sign(&signed));
        third_payload.push(flag);
        third_payload.extend_from_slice(&secret);
        let third = initiator.write_message(&third_payload).unwrap();
        ws.send_frame(2, &third).await;
        let welcome = next_binary(&mut ws).await;
        let mut transport = initiator
            .into_transport_with_rekey_interval(crate::machine_noise::REKEY_INTERVAL)
            .unwrap();
        assert!(!transport.decrypt(&welcome).unwrap().is_empty(), "welcome names the machine");
        let hello = frames_encrypt(&mut transport, &link_hello_json(3));
        ws.send_frame(2, &hello).await;
        LinkRawClient { ws, transport }
    }

    /// Wait until every socket a duplex test opened has unregistered
    /// (server tasks unregister asynchronously on exit), so the
    /// next registry test's relative baseline is exact.
    async fn wait_link_sockets_drained(before: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while machine_link_socket_count() != before {
            assert!(
                tokio::time::Instant::now() < deadline,
                "link sockets did not drain to {before}: {} left",
                machine_link_socket_count()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn link_keepalive_pings_and_drops_silent_peer_on_wire() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let sockets_before = machine_link_socket_count();
        let worker_pub = Identity::from_seed_array([7u8; 32]).public_key();
        let mut config = link_test_config();
        config.paired = vec![(worker_pub, "ws1".to_owned())];
        config.invites.clear();
        let port = spawn_link_harness(config.clone(), Duration::from_millis(200)).await;
        let identity = Identity::from_seed_array([7u8; 32]);
        let mut client = link_raw_open(port, &config, &identity, 0, [0u8; 32]).await;

        // First ping arrives with the opened link; answering it (and
        // the next) keeps the link up across further intervals.
        let ping = client.next_ping().await;
        assert!(ping.is_empty(), "keepalive ping carries no payload");
        client.ws.send_frame(10, &ping).await;
        let ping = client.next_ping().await;
        client.ws.send_frame(10, &ping).await;
        let _third = client.next_ping().await;

        // Silence from here: the socket is dropped with no close
        // frame and no further ping (peer observes 1006 upstream).
        loop {
            match client.next_frame().await {
                None => break,
                Some((9, _)) => panic!("pinged again after a silent interval"),
                Some((8, payload)) => panic!("close frame {payload:?} sent instead of a drop"),
                Some((2, _)) => {}
                Some((opcode, payload)) => panic!("unexpected ws opcode {opcode} while silent: {payload:?}"),
            }
        }
        wait_link_sockets_drained(sockets_before).await;
    }

    /// R63 mirror (machine-link.test.ts:1063/:1239 stall legs,
    /// wire half): a carrier frame the peer never takes terminates
    /// the socket within one stall window (upstream `STALL` 60s;
    /// shortened to 200ms here). The echo stand-in replies to one
    /// huge inbound Frames piece with the same payload; never
    /// reading lets the server send block once kernel buffers
    /// fill, and the socket must drop (no close frame) long before
    /// the full echo is relayed.
    #[tokio::test]
    async fn link_stalled_send_terminates_socket_on_wire() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let sockets_before = machine_link_socket_count();
        let worker_pub = Identity::from_seed_array([7u8; 32]).public_key();
        let mut config = link_test_config();
        config.paired = vec![(worker_pub, "ws1".to_owned())];
        config.invites.clear();
        let port = spawn_link_harness_with_stall(config.clone(), Duration::from_secs(30), Duration::from_millis(200)).await;
        let identity = Identity::from_seed_array([7u8; 32]);
        let mut client = link_raw_open(port, &config, &identity, 0, [0u8; 32]).await;

        // Flood: a writer task pumps complete single-piece Frames
        // messages (each echoed by the stand-in) without anyone
        // reading the echoes. Loopback buffers absorb tens of MiB,
        // so the flood is unbounded (memory-light) rather than one
        // huge message: the server send must eventually block, the
        // stall window fires, and the socket drops — which also
        // errors the writer out.
        let LinkRawClient { ws: mut raw_ws, transport } = client;
        let mut write_stream = {
            use std::os::fd::AsFd;
            let fd = raw_ws.stream.as_fd().try_clone_to_owned().expect("dup client fd");
            tokio::net::TcpStream::from_std(std::net::TcpStream::from(fd)).expect("writer stream from dup fd")
        };
        let sent_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sent_writer = Arc::clone(&sent_bytes);
        let writer = tokio::spawn(async move {
            let mut transport = transport;
            let chunk = vec![b'x'; 60_000];
            let mask = [0x37, 0xfa, 0x21, 0x3d];
            loop {
                let mut piece = vec![0u8];
                piece.extend_from_slice(&chunk);
                let sealed = match transport.encrypt(&piece) {
                    Ok(sealed) => sealed,
                    Err(_) => break,
                };
                let mut frame = Vec::with_capacity(sealed.len() + 14);
                frame.push(0x82);
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(sealed.len() as u64).to_be_bytes());
                frame.extend_from_slice(&mask);
                frame.extend(sealed.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
                if write_stream.write_all(&frame).await.is_err() {
                    break;
                }
                sent_writer.fetch_add(sealed.len() as u64, std::sync::atomic::Ordering::Relaxed);
            }
        });
        tokio::time::sleep(Duration::from_secs(3)).await;
        let mut drained = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "stalled link socket terminated within deadline (drained {drained} bytes)"
            );
            match tokio::time::timeout(Duration::from_millis(500), raw_ws.recv_frame()).await {
                Ok(Some((2, payload))) => drained += payload.len(),
                Ok(Some((8, payload))) => panic!("close frame {payload:?} sent on stall instead of a drop"),
                // No pong duty while draining: the socket is being
                // terminated, and a pong write would race the drop.
                Ok(Some((9, _))) => {}
                Ok(Some((other, payload))) => panic!("unexpected ws opcode {other} while draining stall ({} bytes)", payload.len()),
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        // The writer errors out once the dropped socket resets it;
        // every echoed byte it ever caused exceeds what drained.
        let _ = tokio::time::timeout(Duration::from_secs(5), writer).await;
        let flooded = sent_bytes.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            (drained as u64) < flooded,
            "stall terminated before echoes caught up: drained {drained} of {flooded} flooded bytes"
        );
        wait_link_sockets_drained(sockets_before).await;
    }

    #[test]
    fn machine_link_websocket_accept_matches_rfc6455_example() {
        assert_eq!(
            machine_link_websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    /// R88 mirror (`handlers/machine.ts` carrier `send`: re-checks
    /// `bufferedAmount` progress across `STALL` windows): a send that
    /// exceeds one stall window but keeps writing bytes survives.
    #[tokio::test]
    async fn link_send_progress_extends_across_stall_windows() {
        let progress = Arc::new(AtomicU64::new(0));
        let writer = Arc::clone(&progress);
        let send = async move {
            for _ in 0..4 {
                tokio::time::sleep(Duration::from_millis(25)).await;
                writer.fetch_add(4096, Ordering::Relaxed);
            }
            Ok(())
        };
        let outcome = link_send_with_progress(send, Some(progress), Duration::from_millis(60)).await;
        assert!(
            matches!(outcome, LinkSendOutcome::Sent),
            "progressing send must survive past one stall window"
        );
    }

    #[tokio::test]
    async fn link_send_progress_stalls_after_progressless_window() {
        let progress = Arc::new(AtomicU64::new(0));
        let writer = Arc::clone(&progress);
        let send = async move {
            writer.fetch_add(1024, Ordering::Relaxed);
            std::future::pending::<Result<(), ()>>().await
        };
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            link_send_with_progress(send, Some(progress), Duration::from_millis(40)),
        )
        .await
        .expect("stalled send watchdog bounded");
        assert!(
            matches!(outcome, LinkSendOutcome::Stalled),
            "one progressless window terminates after progress ceases"
        );
    }

    #[tokio::test]
    async fn link_send_without_progress_keeps_single_window_fallback() {
        let send = async {
            tokio::time::sleep(Duration::from_millis(120)).await;
            Ok(())
        };
        let outcome = link_send_with_progress(send, None, Duration::from_millis(30)).await;
        assert!(matches!(outcome, LinkSendOutcome::Stalled));
        let failed = link_send_with_progress(async { Err(()) }, Some(Arc::new(AtomicU64::new(0))), Duration::from_millis(30)).await;
        assert!(matches!(failed, LinkSendOutcome::Failed));
    }

    #[tokio::test]
    async fn counting_io_accounts_written_bytes() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (mut client, server) = tokio::io::duplex(64);
        let written = Arc::new(AtomicU64::new(0));
        let mut counted = CountingIo::new(server, Arc::clone(&written));
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 11];
            client.read_exact(&mut buf).await.unwrap();
            buf
        });
        counted.write_all(b"hello world").await.unwrap();
        counted.flush().await.unwrap();
        assert_eq!(written.load(Ordering::Relaxed), 11);
        assert_eq!(&reader.await.unwrap(), b"hello world");
    }

    /// R64 mirror (machine-link.test.ts:671 total-deadline leg,
    /// wire half): the handshake deadline is TOTAL from serve
    /// start (upstream `Effect.timeout(DEADLINE)` around handshake
    /// + first read), not per-read. Two sub-deadline gaps
    /// (350ms + 350ms against a 600ms total) must still refuse —
    /// a per-read timer would admit the trickled handshake.
    #[tokio::test]
    async fn link_total_handshake_deadline_refuses_trickled_peer_on_wire() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let sockets_before = machine_link_socket_count();
        let worker_pub = Identity::from_seed_array([7u8; 32]).public_key();
        let mut config = link_test_config();
        config.paired = vec![(worker_pub, "ws1".to_owned())];
        config.invites.clear();
        let port = spawn_link_harness_with_timeouts(
            config.clone(),
            Duration::from_secs(30),
            Duration::ZERO,
            Duration::from_millis(600),
            Duration::ZERO,
        )
        .await;
        let identity = Identity::from_seed_array([7u8; 32]);
        let home_pub = config.home_public_key();
        let worker_static = crate::machine_noise::generate_key_pair().unwrap();
        let mut initiator = Handshake::new_initiator(&worker_static.private_key).unwrap();
        let mut ws = raw_ws_handshake_at(port, "/api/experimental/machine/link", &[])
            .await
            .unwrap_or_else(|status| panic!("link upgrade must succeed, got {status}"));
        async fn next_binary(ws: &mut RawWsClient) -> Vec<u8> {
            loop {
                let (opcode, payload) = tokio::time::timeout(Duration::from_secs(5), ws.recv_frame())
                    .await
                    .expect("link binary timed out")
                    .expect("ws closed awaiting binary");
                match opcode {
                    2 => return payload,
                    9 => ws.send_frame(10, &payload).await,
                    other => panic!("unexpected ws opcode {other} awaiting binary: {payload:?}"),
                }
            }
        }
        // Gap 1: delay before message 1 (each gap < the 600ms total).
        tokio::time::sleep(Duration::from_millis(350)).await;
        let first = initiator.write_message(b"").unwrap();
        ws.send_frame(2, &first).await;
        let second = next_binary(&mut ws).await;
        assert_eq!(second.len(), crate::machine_noise::LINK_SECOND_LEN);
        let h1 = initiator.handshake_hash();
        let payload = initiator.read_message(&second).unwrap();
        assert_eq!(payload[..32], home_pub);
        let mut signed = Vec::new();
        signed.extend_from_slice(crate::machine_noise::HOME_PREFIX);
        signed.extend_from_slice(&initiator.remote_static().unwrap());
        signed.extend_from_slice(&h1);
        assert!(Identity::verify(&home_pub, &signed, &payload[32..]), "home proof must verify");
        let mut third_payload = identity.public_key().to_vec();
        signed.clear();
        signed.extend_from_slice(crate::machine_noise::MACHINE_PREFIX);
        signed.extend_from_slice(&worker_static.public_key);
        signed.extend_from_slice(&initiator.handshake_hash());
        third_payload.extend_from_slice(&identity.sign(&signed));
        third_payload.push(0);
        third_payload.extend_from_slice(&[0u8; 32]);
        let third = initiator.write_message(&third_payload).unwrap();
        // Gap 2: total elapsed now exceeds the 600ms deadline even
        // though each individual gap was under it.
        tokio::time::sleep(Duration::from_millis(350)).await;
        ws.send_frame(2, &third).await;
        // Refused at the deadline: bare close 1008, no welcome.
        let (opcode, payload) = tokio::time::timeout(Duration::from_secs(3), ws.recv_frame())
            .await
            .expect("close frame timed out")
            .expect("deadline close must arrive as a frame");
        assert_eq!(opcode, 8, "deadline refusal is a close frame, got opcode {opcode}");
        assert_eq!(
            u16::from_be_bytes([payload[0], payload[1]]),
            LINK_CLOSE_CODE,
            "total-deadline refusal closes 1008"
        );
        wait_link_sockets_drained(sockets_before).await;
    }

    /// R64 mirror (machine-link.test.ts:826 close-grace legs, wire
    /// half): on an admitted link the home's close waits out the
    /// grace window for the peer's close reply before dropping
    /// (upstream `CLOSING` 5s; 1.5s here, past the former fixed
    /// 500ms drain). Withholding the reply past 800ms must find
    /// the socket still open; replying completes it promptly.
    #[tokio::test]
    async fn link_close_grace_waits_for_peer_close_reply_on_wire() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let sockets_before = machine_link_socket_count();
        let worker_pub = Identity::from_seed_array([7u8; 32]).public_key();
        let mut config = link_test_config();
        config.paired = vec![(worker_pub, "ws1".to_owned())];
        config.invites.clear();
        let port = spawn_link_harness_with_timeouts(
            config.clone(),
            Duration::from_secs(30),
            Duration::ZERO,
            Duration::ZERO,
            Duration::from_millis(1500),
        )
        .await;
        let identity = Identity::from_seed_array([7u8; 32]);
        let mut first = link_raw_open(port, &config, &identity, 0, [0u8; 32]).await;
        // Second connection supersedes the first: the home signals
        // its socket closed (1008) and drains for the reply.
        let mut second = link_raw_open(port, &config, &identity, 0, [0u8; 32]).await;

        // The first-ping queued at open may precede the close;
        // skip pings (answering them) until the close arrives.
        let payload = loop {
            let (opcode, frame) = first.next_frame().await.expect("supersede close frame from home");
            match opcode {
                8 => break frame,
                9 => first.ws.send_frame(10, &frame).await,
                2 => {}
                other => panic!("unexpected opcode {other} awaiting supersede close"),
            }
        };
        assert_eq!(
            u16::from_be_bytes([payload[0], payload[1]]),
            LINK_CLOSE_CODE,
            "supersede close code 1008"
        );
        // Withhold the close reply past the former 500ms drain:
        // the socket must still be open inside the grace window.
        match tokio::time::timeout(Duration::from_millis(800), first.ws.recv_frame()).await {
            Err(_) => {}
            Ok(Some((8, _))) => panic!("duplicate close frame during grace window"),
            Ok(Some((other, _))) => panic!("unexpected opcode {other} during grace window"),
            Ok(None) => panic!("socket dropped before the close grace elapsed"),
        }
        // Replying completes the close promptly: EOF follows.
        first.ws.send_frame(8, &LINK_CLOSE_CODE.to_be_bytes()).await;
        match tokio::time::timeout(Duration::from_secs(2), first.ws.recv_frame()).await {
            Ok(None) => {}
            Ok(Some((other, payload))) => panic!("expected EOF after close reply, got opcode {other} ({payload:?})"),
            Err(_) => panic!("socket did not end promptly after close reply inside grace"),
        }
        drop(second);
        wait_link_sockets_drained(sockets_before).await;
    }

    #[tokio::test]
    async fn link_second_connection_replaces_first_same_machine_on_wire() {
        let _guard = LINK_REGISTRY_TEST_LOCK.lock().await;
        let sockets_before = machine_link_socket_count();
        let worker_pub = Identity::from_seed_array([7u8; 32]).public_key();
        let mut config = link_test_config();
        config.paired = vec![(worker_pub, "ws1".to_owned())];
        config.invites.clear();
        let port = spawn_link_harness(config.clone(), Duration::from_secs(30)).await;
        let identity = Identity::from_seed_array([7u8; 32]);
        let mut first = link_raw_open(port, &config, &identity, 0, [0u8; 32]).await;
        let mut second = link_raw_open(port, &config, &identity, 0, [0u8; 32]).await;

        // The first socket is closed bare 1008, no reason, nothing
        // before it (upstream T13 `CLOSED = { code: 1008, reason: "" }`).
        loop {
            match first.next_frame().await.expect("first socket closed without a close frame") {
                (9, payload) => first.ws.send_frame(10, &payload).await,
                (8, payload) => {
                    assert_eq!(&payload[..2], &LINK_CLOSE_CODE.to_be_bytes(), "replaced close code");
                    assert_eq!(&payload[2..], b"", "replaced close carries no reason");
                    first.ws.send_frame(8, &payload).await;
                    break;
                }
                (opcode, payload) => panic!("unexpected ws opcode {opcode} before replaced close: {payload:?}"),
            }
        }

        // The second connection is the served one: frames still echo.
        let sealed = frames_encrypt(&mut second.transport, br#"{"type":"ping"}"#);
        second.ws.send_frame(2, &sealed).await;
        let reply = second.next_binary().await;
        assert_eq!(frames_decrypt(&mut second.transport, &reply), br#"{"type":"ping"}"#);
        second.ws.close().await;
        wait_link_sockets_drained(sockets_before).await;
    }
}
