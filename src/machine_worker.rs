//! In-repo worker protocol + worker↔worker peer data plane slice.
//!
//! Upstream's worker program (`opencode-worker`) is a separate binary.
//! This module implements a bounded, executable worker slice in this
//! binary so paired workers can actually copy files and forward ports:
//!
//! - **stdio framing**: the 4-byte big-endian length-prefixed JSON
//!   contract used by upstream `WorkerClient.stdio` (and
//!   `opencode-worker stdio`), including the 160 MiB `MAX_MESSAGE`
//!   bound and zero-length refusal (`worker-client.ts:23-67`).
//! - **worker runtime**: processes home→worker wire messages (`hello`,
//!   `fs` 8 ops, `update`, and the 8 `peer-*` calls). File paths touch
//!   the local filesystem; process spawning is intentionally outside
//!   this slice.
//! - **peer data plane**: direct worker↔worker Iroh connections (ALPN
//!   `opencode-worker-peer/1`) for the `peer-accept`/`peer-connect`
//!   rendezvous, atomic file receive (`peer-receive`/`peer-send`), and
//!   TCP loopback forwarding (`peer-allow`/`peer-forward`), plus
//!   `peer-revoke`/`peer-close` and unsolicited `peer-closed`.
//!
//! CLI: `opencode-rust worker stdio [--seed <hex|b64url>] [--home <dir>]
//! [--loopback] [--production]`.

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use iroh::endpoint::presets;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use crate::machine_wire::MAX_MESSAGE;

/// ALPN for the direct worker↔worker peer data plane. Separate from the
/// home link ALPN (`opencode-link/1`): peer bytes never travel the home.
pub const PEER_ALPN: &[u8] = b"opencode-worker-peer/1";

/// 4-byte big-endian length prefix of upstream `opencode-worker stdio`.
pub const STDIO_HEADER_LEN: usize = 4;

/// Default worker-side `peer-accept` wait (`wire.ts:194`).
pub const PEER_ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);

const PEER_FRAME_JSON: u8 = 0;
const PEER_FRAME_RAW: u8 = 1;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// Why a stdio worker frame could not be encoded/decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerFrameError {
    /// Payload empty (upstream refuses zero-length frames).
    Empty,
    /// Payload exceeds [`MAX_MESSAGE`].
    TooLarge { len: usize },
    /// Stream ended in the middle of a frame.
    Truncated,
}

impl std::fmt::Display for WorkerFrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "worker frame payload is empty"),
            Self::TooLarge { len } => write!(f, "worker frame of {len} bytes exceeds {MAX_MESSAGE}-byte maximum"),
            Self::Truncated => write!(f, "worker stream ended with a partial frame"),
        }
    }
}

impl std::error::Error for WorkerFrameError {}

/// Encode one payload as a 4-byte big-endian length prefix + payload,
/// matching upstream `WorkerClient.encodeStdioFrame`.
///
/// # Errors
/// [`WorkerFrameError::Empty`] for empty payloads and
/// [`WorkerFrameError::TooLarge`] above [`MAX_MESSAGE`].
pub fn encode_stdio_frame(payload: &[u8]) -> Result<Vec<u8>, WorkerFrameError> {
    if payload.is_empty() {
        return Err(WorkerFrameError::Empty);
    }
    if payload.len() > MAX_MESSAGE {
        return Err(WorkerFrameError::TooLarge { len: payload.len() });
    }
    let Ok(len) = u32::try_from(payload.len()) else {
        return Err(WorkerFrameError::TooLarge { len: payload.len() });
    };
    let mut frame = Vec::with_capacity(STDIO_HEADER_LEN + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

/// Incremental parser for 4-byte big-endian length-prefixed worker
/// frames. Mirrors upstream `WorkerClient.createStdioFrameDecoder`:
/// split headers/chunks are buffered, each payload is returned once,
/// zero-length and oversized headers fail.
#[derive(Debug)]
pub struct StdioFrameDecoder {
    header: [u8; STDIO_HEADER_LEN],
    header_written: usize,
    payload: Option<Vec<u8>>,
    payload_written: usize,
}

impl Default for StdioFrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl StdioFrameDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            header: [0u8; STDIO_HEADER_LEN],
            header_written: 0,
            payload: None,
            payload_written: 0,
        }
    }

    /// Whether a partially read frame is buffered (`hasPartial`).
    #[must_use]
    pub fn has_partial(&self) -> bool {
        self.header_written > 0 || self.payload.is_some()
    }

    /// Feed one chunk; returns all complete payloads in order.
    ///
    /// # Errors
    /// [`WorkerFrameError::Empty`] / [`WorkerFrameError::TooLarge`]
    /// for an invalid length header.
    pub fn push(&mut self, mut chunk: &[u8]) -> Result<Vec<Vec<u8>>, WorkerFrameError> {
        let mut frames = Vec::new();
        while !chunk.is_empty() {
            if let Some(payload) = self.payload.as_mut() {
                let take = (payload.len() - self.payload_written).min(chunk.len());
                payload[self.payload_written..self.payload_written + take].copy_from_slice(&chunk[..take]);
                self.payload_written += take;
                chunk = &chunk[take..];
                if self.payload_written == payload.len() {
                    let done = self.payload.take().expect("checked Some");
                    self.payload_written = 0;
                    frames.push(done);
                }
                continue;
            }
            let take = (STDIO_HEADER_LEN - self.header_written).min(chunk.len());
            self.header[self.header_written..self.header_written + take].copy_from_slice(&chunk[..take]);
            self.header_written += take;
            chunk = &chunk[take..];
            if self.header_written < STDIO_HEADER_LEN {
                break;
            }
            self.header_written = 0;
            let len = u32::from_be_bytes(self.header) as usize;
            if len == 0 {
                return Err(WorkerFrameError::Empty);
            }
            if len > MAX_MESSAGE {
                return Err(WorkerFrameError::TooLarge { len });
            }
            self.payload = Some(vec![0u8; len]);
            self.payload_written = 0;
        }
        Ok(frames)
    }

    /// Validate the stream ended on a frame boundary.
    ///
    /// # Errors
    /// [`WorkerFrameError::Truncated`] when bytes were buffered.
    pub fn finish(&self) -> Result<(), WorkerFrameError> {
        if self.has_partial() {
            Err(WorkerFrameError::Truncated)
        } else {
            Ok(())
        }
    }
}

fn decode_endpoint_key(text: &str) -> Option<EndpointId> {
    let bytes = crate::machine::base64url_decode(text)?;
    let key: [u8; 32] = bytes.try_into().ok()?;
    EndpointId::from_bytes(&key).ok()
}

/// Base64url Ed25519 public key text for an endpoint id (the `key`
/// field of `peer-accept`/`peer-connect`).
#[must_use]
#[allow(dead_code)]
pub fn endpoint_key_b64(id: EndpointId) -> String {
    crate::machine::base64url_encode(id.as_bytes())
}

/// Test/loopback address registry: maps endpoint ids to known loopback
/// sockets so two in-process workers can dial by id without pkarr or
/// relays. Production runtimes leave this empty and use N0 discovery.
#[derive(Debug, Clone, Default)]
pub struct WorkerNet {
    addresses: Arc<Mutex<HashMap<EndpointId, std::net::SocketAddr>>>,
}

impl WorkerNet {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn register(&self, endpoint: &Endpoint) {
        if let Some(sock) = endpoint.bound_sockets().into_iter().find(|sock| sock.is_ipv4()) {
            lock(&self.addresses).insert(endpoint.id(), sock);
        }
    }

    fn address(&self, id: EndpointId) -> EndpointAddr {
        match lock(&self.addresses).get(&id).copied() {
            Some(sock) => EndpointAddr::new(id).with_ip_addr(sock),
            None => EndpointAddr::new(id),
        }
    }
}

/// How the worker binds its peer data-plane endpoint.
#[derive(Debug, Clone)]
pub enum WorkerBind {
    /// Production N0 preset: discovery + relays, dial by endpoint id.
    Production,
    /// Loopback-only minimal endpoint with an explicit address registry.
    Loopback(WorkerNet),
    /// No peer endpoint; all peer calls answer `ok:false`.
    Disabled,
}

/// Worker runtime configuration.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub os: String,
    pub arch: String,
    pub home: String,
    pub shell: Option<String>,
    pub version: String,
    pub capabilities: Vec<String>,
    pub seed: [u8; 32],
    pub instance: String,
    pub accept_timeout: Duration,
    pub bind: WorkerBind,
}

impl WorkerConfig {
    /// Hello facts for this process (`os`/`arch` Node-style names, home
    /// from `$HOME`, shell from `$SHELL`, version from the crate).
    #[must_use]
    pub fn for_process(seed: [u8; 32], bind: WorkerBind) -> Self {
        let home = std::env::var("HOME")
            .ok()
            .filter(|v| v.starts_with('/'))
            .or_else(|| std::env::current_dir().ok().map(|p| p.display().to_string()))
            .filter(|v| v.starts_with('/'))
            .unwrap_or_else(|| "/".to_owned());
        let shell = std::env::var("SHELL").ok().filter(|v| !v.is_empty());
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            other => other,
        };
        Self {
            os: std::env::consts::OS.to_owned(),
            arch: arch.to_owned(),
            home,
            shell,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            capabilities: Vec::new(),
            seed,
            instance: crate::events::stream_id(),
            accept_timeout: PEER_ACCEPT_TIMEOUT,
            bind,
        }
    }
}

struct LinkEntry {
    conn: Connection,
    link_gen: u64,
}

struct PendingAccept {
    expected: EndpointId,
    id: u64,
    tx: oneshot::Sender<()>,
}

struct WaitingIncoming {
    remote: EndpointId,
    id: u64,
    conn: Connection,
    ack: oneshot::Sender<bool>,
}

struct ReceiveGrant {
    link: String,
    path: String,
    req: u64,
}

struct AllowGrant {
    link: String,
    port: u16,
}

struct ForwardGrant {
    link: String,
    stop: oneshot::Sender<()>,
}

#[derive(Default)]
struct PeerState {
    links: HashMap<String, LinkEntry>,
    accepts: HashMap<String, PendingAccept>,
    waiting: HashMap<String, WaitingIncoming>,
    receives: HashMap<String, ReceiveGrant>,
    allows: HashMap<String, AllowGrant>,
    forwards: HashMap<String, ForwardGrant>,
    next_id: u64,
}

impl PeerState {
    fn next_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        self.next_id
    }

    /// Remove grants tied to `link`: returns pending receive
    /// `(req, message)` replies to fail and stops forward listeners.
    fn cleanup_link_grants(&mut self, link: &str, message: &str) -> Vec<(u64, String)> {
        let failed: Vec<(u64, String)> = self
            .receives
            .iter()
            .filter(|(_, grant)| grant.link == link)
            .map(|(_, grant)| (grant.req, message.to_owned()))
            .collect();
        self.receives.retain(|_, grant| grant.link != link);
        self.allows.retain(|_, grant| grant.link != link);
        let tokens: Vec<String> = self
            .forwards
            .iter()
            .filter(|(_, grant)| grant.link == link)
            .map(|(token, _)| token.clone())
            .collect();
        for token in tokens {
            if let Some(grant) = self.forwards.remove(&token) {
                let _ = grant.stop.send(());
            }
        }
        failed
    }
}

/// One worker runtime: wire handler + direct Iroh peer data plane.
pub struct WorkerRuntime {
    config: WorkerConfig,
    endpoint: Option<Endpoint>,
    net: Option<WorkerNet>,
    out_tx: mpsc::UnboundedSender<Value>,
    peer: Mutex<PeerState>,
}

impl WorkerRuntime {
    /// Bind the peer endpoint and spawn its accept loop + initial hello.
    ///
    /// # Errors
    /// Returns a message when binding the configured endpoint fails.
    pub async fn start(config: WorkerConfig) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Value>), String> {
        let endpoint = match &config.bind {
            WorkerBind::Disabled => None,
            WorkerBind::Loopback(net) => {
                let endpoint = Endpoint::builder(presets::Minimal)
                    .bind_addr("127.0.0.1:0")
                    .map_err(|err| format!("worker peer bind_addr: {err}"))?
                    .secret_key(SecretKey::from_bytes(&config.seed))
                    .alpns(vec![PEER_ALPN.to_vec()])
                    .bind()
                    .await
                    .map_err(|err| format!("worker peer bind: {err}"))?;
                net.register(&endpoint);
                Some(endpoint)
            }
            WorkerBind::Production => {
                let endpoint = Endpoint::builder(presets::N0)
                    .secret_key(SecretKey::from_bytes(&config.seed))
                    .alpns(vec![PEER_ALPN.to_vec()])
                    .bind()
                    .await
                    .map_err(|err| format!("worker peer bind: {err}"))?;
                Some(endpoint)
            }
        };
        let net = match &config.bind {
            WorkerBind::Loopback(net) => Some(net.clone()),
            _ => None,
        };
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let runtime = Arc::new(Self {
            config,
            endpoint: endpoint.clone(),
            net,
            out_tx,
            peer: Mutex::new(PeerState::default()),
        });
        if let Some(endpoint) = endpoint {
            let rt = Arc::clone(&runtime);
            tokio::spawn(async move {
                while let Some(incoming) = endpoint.accept().await {
                    let rt = Arc::clone(&rt);
                    tokio::spawn(async move {
                        let Ok(conn) = incoming.await else {
                            return;
                        };
                        handle_incoming_connection(rt, conn).await;
                    });
                }
            });
        }
        runtime.emit(runtime.hello_value());
        Ok((runtime, out_rx))
    }

    /// This worker's peer endpoint id (also its paired Ed25519 key).
    #[must_use]
    pub fn endpoint_id(&self) -> Option<EndpointId> {
        self.endpoint.as_ref().map(Endpoint::id)
    }

    /// This worker's paired key as base64url text, if it has an endpoint.
    #[must_use]
    pub fn endpoint_key_b64(&self) -> Option<String> {
        self.endpoint_id().map(endpoint_key_b64)
    }

    /// Peer links currently up (sorted).
    #[must_use]
    pub fn links(&self) -> Vec<String> {
        let mut links: Vec<String> = lock(&self.peer).links.keys().cloned().collect();
        links.sort();
        links
    }

    /// The worker hello wire value (protocol 3; `links` reflects the
    /// current peer links so reconnects list them).
    #[must_use]
    pub fn hello_value(&self) -> Value {
        let links = self.links();
        let mut hello = json!({
            "type": "hello",
            "protocol": 3,
            "os": self.config.os,
            "arch": self.config.arch,
            "home": self.config.home,
            "instance": self.config.instance,
            "processes": [],
            "version": self.config.version,
        });
        if let Some(map) = hello.as_object_mut() {
            if let Some(shell) = &self.config.shell {
                map.insert("shell".to_owned(), json!(shell));
            }
            if !links.is_empty() {
                map.insert("links".to_owned(), json!(links));
            }
            if !self.config.capabilities.is_empty() {
                map.insert("capabilities".to_owned(), json!(self.config.capabilities));
            }
        }
        hello
    }

    /// Close the peer endpoint (ends the accept loop).
    pub async fn close(&self) {
        if let Some(endpoint) = &self.endpoint {
            endpoint.close().await;
        }
    }

    fn emit(&self, value: Value) {
        let _ = self.out_tx.send(value);
    }

    fn emit_peer_reply(&self, req: u64, result: Result<(), String>) {
        match result {
            Ok(()) => self.emit(json!({"type": "peer", "req": req, "ok": true})),
            Err(message) => self.emit(json!({"type": "peer", "req": req, "ok": false, "message": message})),
        }
    }

    /// Process one home→worker wire message. Worker→home replies are
    /// emitted on the runtime's outbound channel.
    pub fn handle_message(self: &Arc<Self>, value: Value) {
        let Some(msg_type) = value.get("type").and_then(Value::as_str) else {
            return;
        };
        match msg_type {
            "fs" => self.handle_fs(&value),
            "update" => self.handle_update(&value),
            "peer-accept" | "peer-connect" | "peer-receive" | "peer-send" | "peer-allow" | "peer-forward" | "peer-revoke"
            | "peer-close" => self.handle_peer_message(&value),
            "hello-refused" => {}
            "start" => {
                if let Some(id) = value.get("id").and_then(Value::as_str) {
                    self.emit(json!({
                        "type": "failed",
                        "id": id,
                        "request": "start",
                        "message": "process spawning is not supported by the in-repo worker slice"
                    }));
                }
            }
            "attach" | "kill" => {
                if let Some(id) = value.get("id").and_then(Value::as_str) {
                    self.emit(json!({
                        "type": "failed",
                        "id": id,
                        "request": msg_type,
                        "message": "unknown process"
                    }));
                }
            }
            "stdin" => {
                if let (Some(id), Some(req)) = (value.get("id").and_then(Value::as_str), value.get("req").and_then(Value::as_u64)) {
                    self.emit(json!({
                        "type": "stdin",
                        "id": id,
                        "req": req,
                        "ok": false,
                        "message": "unknown process"
                    }));
                }
            }
            "release" => {}
            _ => {}
        }
    }

    fn handle_update(&self, value: &Value) {
        let version = value.get("version").and_then(Value::as_str).unwrap_or_default();
        let state = if version == self.config.version {
            "up-to-date"
        } else {
            "downloading"
        };
        let active_forwards = lock(&self.peer).forwards.len();
        let mut reply = json!({
            "type": "update",
            "ok": true,
            "state": state,
            "runningProcesses": 0,
            "activeForwards": active_forwards,
        });
        if let Some(req) = value.get("req").and_then(Value::as_u64)
            && let Some(map) = reply.as_object_mut()
        {
            map.insert("req".to_owned(), json!(req));
        }
        self.emit(reply);
    }

    fn handle_fs(&self, value: &Value) {
        let Some(req) = value.get("req").and_then(Value::as_u64) else {
            return;
        };
        let result = dispatch_fs_call(value);
        let reply = match result {
            Ok(result) => json!({"type": "fs", "req": req, "ok": true, "result": result}),
            Err(error) => json!({"type": "fs", "req": req, "ok": false, "error": error}),
        };
        self.emit(reply);
    }

    fn handle_peer_message(self: &Arc<Self>, value: &Value) {
        let Some(req) = value.get("req").and_then(Value::as_u64) else {
            return;
        };
        let Some(msg_type) = value.get("type").and_then(Value::as_str) else {
            return;
        };
        let string_field = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        let port_field = || {
            value
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|port| u16::try_from(port).ok())
                .filter(|port| *port >= 1)
        };
        match msg_type {
            "peer-accept" => {
                let (Some(link), Some(key_text)) = (string_field("link"), string_field("key")) else {
                    self.emit_peer_reply(req, Err("invalid peer-accept".to_owned()));
                    return;
                };
                let Some(key) = decode_endpoint_key(&key_text) else {
                    self.emit_peer_reply(req, Err("invalid key".to_owned()));
                    return;
                };
                let rt = Arc::clone(self);
                tokio::spawn(async move {
                    let result = Arc::clone(&rt).peer_accept(link, key).await;
                    rt.emit_peer_reply(req, result);
                });
            }
            "peer-connect" => {
                let (Some(link), Some(key_text)) = (string_field("link"), string_field("key")) else {
                    self.emit_peer_reply(req, Err("invalid peer-connect".to_owned()));
                    return;
                };
                let Some(key) = decode_endpoint_key(&key_text) else {
                    self.emit_peer_reply(req, Err("invalid key".to_owned()));
                    return;
                };
                let rt = Arc::clone(self);
                tokio::spawn(async move {
                    let result = Arc::clone(&rt).peer_connect(link, key).await;
                    rt.emit_peer_reply(req, result);
                });
            }
            "peer-receive" => {
                let (Some(link), Some(token), Some(path)) = (string_field("link"), string_field("token"), string_field("path")) else {
                    self.emit_peer_reply(req, Err("invalid peer-receive".to_owned()));
                    return;
                };
                let mut state = lock(&self.peer);
                if !state.links.contains_key(&link) {
                    drop(state);
                    self.emit_peer_reply(req, Err("link closed".to_owned()));
                    return;
                }
                state.receives.insert(token, ReceiveGrant { link, path, req });
            }
            "peer-send" => {
                let (Some(link), Some(token), Some(path)) = (string_field("link"), string_field("token"), string_field("path")) else {
                    self.emit_peer_reply(req, Err("invalid peer-send".to_owned()));
                    return;
                };
                let rt = Arc::clone(self);
                tokio::spawn(async move {
                    let result = rt.peer_send(&link, &token, &path).await;
                    rt.emit_peer_reply(req, result);
                });
            }
            "peer-allow" => {
                let (Some(link), Some(token), Some(port)) = (string_field("link"), string_field("token"), port_field()) else {
                    self.emit_peer_reply(req, Err("invalid peer-allow".to_owned()));
                    return;
                };
                let mut state = lock(&self.peer);
                if !state.links.contains_key(&link) {
                    drop(state);
                    self.emit_peer_reply(req, Err("link closed".to_owned()));
                    return;
                }
                state.allows.insert(token, AllowGrant { link, port });
                drop(state);
                self.emit_peer_reply(req, Ok(()));
            }
            "peer-forward" => {
                let (Some(link), Some(token), Some(port)) = (string_field("link"), string_field("token"), port_field()) else {
                    self.emit_peer_reply(req, Err("invalid peer-forward".to_owned()));
                    return;
                };
                let rt = Arc::clone(self);
                tokio::spawn(async move {
                    let result = Arc::clone(&rt).peer_forward(req, link, token, port).await;
                    rt.emit_peer_reply(req, result);
                });
            }
            "peer-revoke" => {
                let Some(token) = string_field("token") else {
                    self.emit_peer_reply(req, Err("invalid peer-revoke".to_owned()));
                    return;
                };
                let (failed, stop) = {
                    let mut state = lock(&self.peer);
                    let failed = state.receives.remove(&token).map(|grant| (grant.req, "revoked".to_owned()));
                    state.allows.remove(&token);
                    let stop = state.forwards.remove(&token).map(|grant| grant.stop);
                    (failed, stop)
                };
                if let Some((pending_req, message)) = failed {
                    self.emit_peer_reply(pending_req, Err(message));
                }
                if let Some(stop) = stop {
                    let _ = stop.send(());
                }
                self.emit_peer_reply(req, Ok(()));
            }
            "peer-close" => {
                let Some(link) = string_field("link") else {
                    self.emit_peer_reply(req, Err("invalid peer-close".to_owned()));
                    return;
                };
                let (failed, conn) = {
                    let mut state = lock(&self.peer);
                    let failed = state.cleanup_link_grants(&link, "link closed");
                    let conn = state.links.remove(&link).map(|entry| entry.conn);
                    (failed, conn)
                };
                for (pending_req, message) in failed {
                    self.emit_peer_reply(pending_req, Err(message));
                }
                self.emit_peer_reply(req, Ok(()));
                self.emit(json!({"type": "peer-closed", "link": link}));
                if let Some(conn) = conn {
                    conn.close(0u32.into(), b"peer-close");
                }
            }
            _ => {}
        }
    }

    fn endpoint_addr(&self, id: EndpointId) -> EndpointAddr {
        match &self.net {
            Some(net) => net.address(id),
            None => EndpointAddr::new(id),
        }
    }

    async fn peer_accept(self: Arc<Self>, link: String, expected: EndpointId) -> Result<(), String> {
        // Clear any stale entry for this link first (remove under lock,
        // then close/emit outside the lock).
        let stale = {
            let mut state = lock(&self.peer);
            let old = state.links.remove(&link);
            let failed = if old.is_some() {
                state.cleanup_link_grants(&link, "link closed")
            } else {
                Vec::new()
            };
            (old, failed)
        };
        let (old, failed) = stale;
        if old.is_some() || !failed.is_empty() {
            for (pending_req, message) in failed {
                self.emit_peer_reply(pending_req, Err(message));
            }
            if let Some(old) = old {
                self.emit(json!({"type": "peer-closed", "link": link}));
                old.conn.close(0u32.into(), b"replaced");
            }
        }

        enum Accepted {
            Waiting {
                conn: Connection,
                link_gen: u64,
                ack: oneshot::Sender<bool>,
            },
            Mismatch,
            Pending {
                id: u64,
                rx: oneshot::Receiver<()>,
            },
        }
        let accepted = {
            let mut state = lock(&self.peer);
            if let Some(waiting) = state.waiting.remove(&link) {
                if waiting.remote != expected {
                    state.waiting.insert(link.clone(), waiting);
                    Accepted::Mismatch
                } else {
                    let link_gen = state.next_id();
                    state.links.insert(
                        link.clone(),
                        LinkEntry {
                            conn: waiting.conn.clone(),
                            link_gen,
                        },
                    );
                    Accepted::Waiting {
                        conn: waiting.conn,
                        link_gen,
                        ack: waiting.ack,
                    }
                }
            } else {
                let id = state.next_id();
                let (tx, rx) = oneshot::channel();
                state.accepts.insert(link.clone(), PendingAccept { expected, id, tx });
                Accepted::Pending { id, rx }
            }
        };
        match accepted {
            Accepted::Waiting { conn, link_gen, ack } => {
                spawn_link_tasks(&self, link, conn, link_gen);
                let _ = ack.send(true);
                Ok(())
            }
            Accepted::Mismatch => Err("peer key mismatch".to_owned()),
            Accepted::Pending { id, rx } => {
                let timeout = self.config.accept_timeout;
                match tokio::time::timeout(timeout, rx).await {
                    Ok(Ok(())) => Ok(()),
                    _ => {
                        let mut state = lock(&self.peer);
                        if state.accepts.get(&link).is_some_and(|pending| pending.id == id) {
                            state.accepts.remove(&link);
                            drop(state);
                            Err("timed out waiting for peer".to_owned())
                        } else {
                            drop(state);
                            Ok(())
                        }
                    }
                }
            }
        }
    }

    async fn peer_connect(self: Arc<Self>, link: String, key: EndpointId) -> Result<(), String> {
        let endpoint = self.endpoint.as_ref().ok_or_else(|| "peer endpoint unavailable".to_owned())?;
        let addr = self.endpoint_addr(key);
        let conn = endpoint
            .connect(addr, PEER_ALPN)
            .await
            .map_err(|err| format!("peer connect failed: {err}"))?;
        let (mut send, mut recv) = conn.open_bi().await.map_err(|err| format!("peer stream failed: {err}"))?;
        let handshake = json!({"op": "link", "link": link}).to_string();
        if let Err(err) = write_peer_frame(&mut send, PEER_FRAME_JSON, handshake.as_bytes()).await {
            conn.close(0u32.into(), b"handshake");
            return Err(err);
        }
        let ack = match read_peer_frame(&mut recv).await {
            Ok((PEER_FRAME_JSON, payload)) => serde_json::from_slice::<Value>(&payload).ok(),
            _ => None,
        };
        let _ = send.finish();
        let Some(ack) = ack else {
            conn.close(0u32.into(), b"bad-ack");
            return Err("invalid peer handshake reply".to_owned());
        };
        if ack.get("ok").and_then(Value::as_bool) != Some(true) {
            let message = ack.get("message").and_then(Value::as_str).unwrap_or("peer refused link").to_owned();
            conn.close(0u32.into(), b"refused");
            return Err(message);
        }
        let link_gen = {
            let mut state = lock(&self.peer);
            let link_gen = state.next_id();
            state.links.insert(
                link.clone(),
                LinkEntry {
                    conn: conn.clone(),
                    link_gen,
                },
            );
            link_gen
        };
        spawn_link_tasks(&self, link, conn, link_gen);
        Ok(())
    }

    async fn peer_send(&self, link: &str, token: &str, path: &str) -> Result<(), String> {
        let conn = {
            let state = lock(&self.peer);
            state.links.get(link).map(|entry| entry.conn.clone())
        }
        .ok_or_else(|| "link closed".to_owned())?;
        let (mut send, mut recv) = conn.open_bi().await.map_err(|err| format!("peer stream failed: {err}"))?;
        let request = json!({"op": "send", "link": link, "token": token}).to_string();
        write_peer_frame(&mut send, PEER_FRAME_JSON, request.as_bytes()).await?;
        let ready = read_json_frame(&mut recv).await?;
        if ready.get("ok").and_then(Value::as_bool) != Some(true) {
            let message = ready.get("message").and_then(Value::as_str).unwrap_or("send refused").to_owned();
            let _ = send.finish();
            return Err(message);
        }
        let bytes = match tokio::fs::read(path).await {
            Ok(bytes) => bytes,
            Err(err) => {
                let message = format!("could not read {path}: {err}");
                let failure = json!({"op": "fail", "message": message}).to_string();
                let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, failure.as_bytes()).await;
                let _ = send.finish();
                return Err(message);
            }
        };
        if let Err(err) = write_peer_frame(&mut send, PEER_FRAME_RAW, &bytes).await {
            let _ = send.finish();
            return Err(err);
        }
        let ack = read_json_frame(&mut recv).await?;
        let _ = send.finish();
        if ack.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(())
        } else {
            Err(ack.get("message").and_then(Value::as_str).unwrap_or("receive failed").to_owned())
        }
    }

    async fn peer_forward(self: Arc<Self>, _req: u64, link: String, token: String, port: u16) -> Result<(), String> {
        {
            let state = lock(&self.peer);
            if !state.links.contains_key(&link) {
                return Err("link closed".to_owned());
            }
        }
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|err| format!("could not listen on 127.0.0.1:{port}: {err}"))?;
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        {
            let mut state = lock(&self.peer);
            if !state.links.contains_key(&link) {
                return Err("link closed".to_owned());
            }
            if let Some(old) = state.forwards.insert(
                token.clone(),
                ForwardGrant {
                    link: link.clone(),
                    stop: stop_tx,
                },
            ) {
                let _ = old.stop.send(());
            }
        }
        let rt = Arc::clone(&self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        let rt2 = Arc::clone(&rt);
                        let link2 = link.clone();
                        let token2 = token.clone();
                        tokio::spawn(async move {
                            let _ = forward_connection(rt2, link2, token2, stream).await;
                        });
                    }
                }
            }
        });
        Ok(())
    }
}

fn spawn_link_tasks(rt: &Arc<WorkerRuntime>, link: String, conn: Connection, link_gen: u64) {
    // Monitor the connection: remote close ends the link with
    // unsolicited `peer-closed` unless local peer-close already removed it.
    {
        let rt = Arc::downgrade(rt);
        let conn = conn.clone();
        let link = link.clone();
        tokio::spawn(async move {
            let _ = conn.closed().await;
            if let Some(rt) = rt.upgrade() {
                let (failed, removed) = {
                    let mut state = lock(&rt.peer);
                    let removed = state.links.get(&link).is_some_and(|entry| entry.link_gen == link_gen);
                    if removed {
                        state.links.remove(&link);
                    }
                    let failed = if removed {
                        state.cleanup_link_grants(&link, "link closed")
                    } else {
                        Vec::new()
                    };
                    (failed, removed)
                };
                if removed {
                    for (pending_req, message) in failed {
                        rt.emit_peer_reply(pending_req, Err(message));
                    }
                    rt.emit(json!({"type": "peer-closed", "link": link}));
                }
            }
        });
    }
    // Accept operation streams opened by the peer on this link.
    let rt_streams = Arc::clone(rt);
    tokio::spawn(async move {
        loop {
            let Ok((send, recv)) = conn.accept_bi().await else {
                break;
            };
            let rt = Arc::clone(&rt_streams);
            let link = link.clone();
            tokio::spawn(async move {
                handle_incoming_peer_stream(rt, link, send, recv).await;
            });
        }
    });
}

async fn handle_incoming_connection(rt: Arc<WorkerRuntime>, conn: Connection) {
    let Ok(Ok((mut send, mut recv))) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi()).await else {
        conn.close(0u32.into(), b"no-stream");
        return;
    };
    let Ok((PEER_FRAME_JSON, payload)) = read_peer_frame(&mut recv).await else {
        conn.close(0u32.into(), b"bad-handshake");
        return;
    };
    let Some(link) = serde_json::from_slice::<Value>(&payload)
        .ok()
        .and_then(|value| value.get("link").and_then(Value::as_str).map(str::to_owned))
    else {
        conn.close(0u32.into(), b"bad-handshake");
        return;
    };
    let remote = conn.remote_id();

    enum Action {
        Reject { message: &'static str, reason: &'static [u8] },
        Accepted { accept_tx: oneshot::Sender<()>, link_gen: u64 },
        Wait { id: u64, ack_rx: oneshot::Receiver<bool> },
    }

    let action = {
        let mut state = lock(&rt.peer);
        if let Some(pending) = state.accepts.remove(&link) {
            if pending.expected != remote {
                state.accepts.insert(link.clone(), pending);
                Action::Reject {
                    message: "peer key mismatch",
                    reason: b"wrong-key",
                }
            } else {
                let link_gen = state.next_id();
                state.links.insert(
                    link.clone(),
                    LinkEntry {
                        conn: conn.clone(),
                        link_gen,
                    },
                );
                Action::Accepted {
                    accept_tx: pending.tx,
                    link_gen,
                }
            }
        } else if state.waiting.contains_key(&link) {
            Action::Reject {
                message: "duplicate incoming connection",
                reason: b"duplicate",
            }
        } else {
            let id = state.next_id();
            let (ack_tx, ack_rx) = oneshot::channel::<bool>();
            state.waiting.insert(
                link.clone(),
                WaitingIncoming {
                    remote,
                    id,
                    conn: conn.clone(),
                    ack: ack_tx,
                },
            );
            Action::Wait { id, ack_rx }
        }
    };

    match action {
        Action::Reject { message, reason } => {
            let body = json!({"ok": false, "message": message}).to_string();
            let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
            let _ = send.finish();
            conn.close(0u32.into(), reason);
        }
        Action::Accepted { accept_tx, link_gen } => {
            spawn_link_tasks(&rt, link.clone(), conn.clone(), link_gen);
            let _ = accept_tx.send(());
            let body = json!({"ok": true}).to_string();
            let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
            let _ = send.finish();
        }
        Action::Wait { id, ack_rx } => {
            let timeout = rt.config.accept_timeout;
            match tokio::time::timeout(timeout, ack_rx).await {
                Ok(Ok(true)) => {
                    let body = json!({"ok": true}).to_string();
                    let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
                    let _ = send.finish();
                }
                _ => {
                    {
                        let mut state = lock(&rt.peer);
                        if state.waiting.get(&link).is_some_and(|waiting| waiting.id == id) {
                            state.waiting.remove(&link);
                        }
                    }
                    let body = json!({"ok": false, "message": "no pending accept"}).to_string();
                    let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
                    let _ = send.finish();
                    conn.close(0u32.into(), b"no-accept");
                }
            }
        }
    }
}

async fn handle_incoming_peer_stream(rt: Arc<WorkerRuntime>, link: String, mut send: SendStream, mut recv: RecvStream) {
    let Ok((PEER_FRAME_JSON, payload)) = read_peer_frame(&mut recv).await else {
        let body = json!({"ok": false, "message": "invalid peer request"}).to_string();
        let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
        let _ = send.finish();
        return;
    };
    let Some(request) = serde_json::from_slice::<Value>(&payload).ok() else {
        let body = json!({"ok": false, "message": "invalid peer request"}).to_string();
        let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
        let _ = send.finish();
        return;
    };
    let op = request.get("op").and_then(Value::as_str).unwrap_or_default();
    match op {
        "send" => {
            let token = request.get("token").and_then(Value::as_str).unwrap_or_default();
            if request.get("link").and_then(Value::as_str) != Some(link.as_str()) {
                let body = json!({"ok": false, "message": "link mismatch"}).to_string();
                let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
                let _ = send.finish();
                return;
            }
            let grant = {
                let mut state = lock(&rt.peer);
                let matches = state.receives.get(token).is_some_and(|grant| grant.link == link);
                if matches { state.receives.remove(token) } else { None }
            };
            let Some(grant) = grant else {
                let body = json!({"ok": false, "message": "unknown token"}).to_string();
                let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
                let _ = send.finish();
                return;
            };
            let ready = json!({"ok": true}).to_string();
            if write_peer_frame(&mut send, PEER_FRAME_JSON, ready.as_bytes()).await.is_err() {
                return;
            }
            match read_peer_frame(&mut recv).await {
                Ok((PEER_FRAME_JSON, payload)) => {
                    let message = serde_json::from_slice::<Value>(&payload)
                        .ok()
                        .and_then(|value| value.get("message").and_then(Value::as_str).map(str::to_owned))
                        .unwrap_or_else(|| "send failed".to_owned());
                    rt.emit_peer_reply(grant.req, Err(message));
                }
                Ok((PEER_FRAME_RAW, bytes)) => match write_file_atomic(Path::new(&grant.path), &bytes) {
                    Ok(()) => {
                        rt.emit_peer_reply(grant.req, Ok(()));
                        let body = json!({"ok": true}).to_string();
                        let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
                    }
                    Err(err) => {
                        let message = format!("could not write {}: {err}", grant.path);
                        rt.emit_peer_reply(grant.req, Err(message.clone()));
                        let body = json!({"ok": false, "message": message}).to_string();
                        let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
                    }
                },
                _ => {
                    let message = "invalid transfer frame".to_owned();
                    rt.emit_peer_reply(grant.req, Err(message.clone()));
                    let body = json!({"ok": false, "message": message}).to_string();
                    let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
                }
            }
            let _ = send.finish();
        }
        "forward" => {
            let token = request.get("token").and_then(Value::as_str).unwrap_or_default();
            let allow = {
                let state = lock(&rt.peer);
                if request.get("link").and_then(Value::as_str) != Some(link.as_str()) {
                    None
                } else {
                    state.allows.get(token).filter(|grant| grant.link == link).map(|grant| grant.port)
                }
            };
            let Some(port) = allow else {
                let body = json!({"ok": false, "message": "unknown token"}).to_string();
                let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
                let _ = send.finish();
                return;
            };
            let tcp = match TcpStream::connect(("127.0.0.1", port)).await {
                Ok(tcp) => tcp,
                Err(err) => {
                    let body = json!({"ok": false, "message": format!("could not connect 127.0.0.1:{port}: {err}")}).to_string();
                    let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
                    let _ = send.finish();
                    return;
                }
            };
            let body = json!({"ok": true}).to_string();
            if write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await.is_err() {
                return;
            }
            splice_tcp_stream(tcp, send, recv).await;
        }
        _ => {
            let body = json!({"ok": false, "message": "unknown peer operation"}).to_string();
            let _ = write_peer_frame(&mut send, PEER_FRAME_JSON, body.as_bytes()).await;
            let _ = send.finish();
        }
    }
}

async fn forward_connection(rt: Arc<WorkerRuntime>, link: String, token: String, tcp: TcpStream) -> Result<(), String> {
    let conn = {
        let state = lock(&rt.peer);
        state.links.get(&link).map(|entry| entry.conn.clone())
    }
    .ok_or_else(|| "link closed".to_owned())?;
    let (mut send, mut recv) = conn.open_bi().await.map_err(|err| format!("peer stream failed: {err}"))?;
    let request = json!({"op": "forward", "link": link, "token": token}).to_string();
    write_peer_frame(&mut send, PEER_FRAME_JSON, request.as_bytes()).await?;
    let ack = read_json_frame(&mut recv).await?;
    if ack.get("ok").and_then(Value::as_bool) != Some(true) {
        let _ = send.finish();
        return Err(ack.get("message").and_then(Value::as_str).unwrap_or("forward refused").to_owned());
    }
    splice_tcp_stream(tcp, send, recv).await;
    Ok(())
}

async fn splice_tcp_stream(tcp: TcpStream, mut send: SendStream, mut recv: RecvStream) {
    let (mut tcp_r, mut tcp_w) = tcp.into_split();
    let up = async {
        let _ = tokio::io::copy(&mut tcp_r, &mut send).await;
        let _ = send.finish();
    };
    let down = async {
        let _ = tokio::io::copy(&mut recv, &mut tcp_w).await;
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut tcp_w).await;
    };
    tokio::join!(up, down);
}

async fn write_peer_frame(send: &mut SendStream, kind: u8, payload: &[u8]) -> Result<(), String> {
    if payload.len() > MAX_MESSAGE {
        return Err(format!("peer frame of {} bytes exceeds {MAX_MESSAGE}-byte maximum", payload.len()));
    }
    let Ok(len) = u32::try_from(payload.len()) else {
        return Err("peer frame too large".to_owned());
    };
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(kind);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(payload);
    tokio::io::AsyncWriteExt::write_all(send, &frame)
        .await
        .map_err(|err| format!("peer write failed: {err}"))
}

async fn read_peer_frame(recv: &mut RecvStream) -> Result<(u8, Vec<u8>), String> {
    let mut header = [0u8; 5];
    recv.read_exact(&mut header)
        .await
        .map_err(|err| format!("peer read failed: {err}"))?;
    let kind = header[0];
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_MESSAGE {
        return Err(format!("peer frame of {len} bytes exceeds {MAX_MESSAGE}-byte maximum"));
    }
    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload)
        .await
        .map_err(|err| format!("peer read failed: {err}"))?;
    Ok((kind, payload))
}

async fn read_json_frame(recv: &mut RecvStream) -> Result<Value, String> {
    let (kind, payload) = read_peer_frame(recv).await?;
    if kind != PEER_FRAME_JSON {
        return Err("invalid peer reply frame".to_owned());
    }
    serde_json::from_slice(&payload).map_err(|err| format!("invalid peer reply: {err}"))
}

fn temp_sibling(path: &Path) -> PathBuf {
    let seq = temp_seq();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!(".{name}.opencode-recv-{}-{seq}.tmp", std::process::id()))
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_seq() -> u64 {
    TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temp = temp_sibling(path);
    let result = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

// ---- worker files leg (`fs` 8 ops) ----

enum FsCall {
    Stat { path: String },
    List { path: String },
    Remove { path: String },
    Mkdir { path: String },
    Read { path: String, range: Option<(u64, u64)> },
    Write { path: String, bytes: Vec<u8> },
    Append { path: String, bytes: Vec<u8> },
    Move { from: String, to: String },
}

enum FsWorkerError {
    NotFound(String),
    Failed(String),
    WrongKind(String, &'static str),
}

impl FsWorkerError {
    fn to_value(&self) -> Value {
        match self {
            Self::NotFound(message) => json!({"kind": "not_found", "message": message}),
            Self::Failed(message) => json!({"kind": "failed", "message": message}),
            Self::WrongKind(message, actual) => json!({"kind": "wrong_kind", "message": message, "actual": actual}),
        }
    }
}

fn file_type_str(meta: &std::fs::Metadata) -> &'static str {
    let ft = meta.file_type();
    if ft.is_symlink() {
        "symlink"
    } else if ft.is_dir() {
        "directory"
    } else if ft.is_file() {
        "file"
    } else {
        "other"
    }
}

fn file_info_wire(meta: &std::fs::Metadata, kind: &'static str) -> Value {
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |duration| duration.as_secs_f64() * 1000.0);
    json!({"type": kind, "size": meta.len(), "mtimeMs": mtime_ms})
}

fn parse_fs_call(value: &Value) -> Result<FsCall, String> {
    let call = value.get("call").and_then(Value::as_str).ok_or("missing fs call")?;
    let path = || {
        value
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "missing path".to_owned())
    };
    match call {
        "stat" => Ok(FsCall::Stat { path: path()? }),
        "list" => Ok(FsCall::List { path: path()? }),
        "remove" => Ok(FsCall::Remove { path: path()? }),
        "mkdir" => Ok(FsCall::Mkdir { path: path()? }),
        "read" => {
            let range = match value.get("range") {
                None | Some(Value::Null) => None,
                Some(range) => {
                    let offset = range.get("offset").and_then(Value::as_u64).ok_or("invalid range offset")?;
                    let length = range.get("length").and_then(Value::as_u64).ok_or("invalid range length")?;
                    Some((offset, length))
                }
            };
            Ok(FsCall::Read { path: path()?, range })
        }
        "write" | "append" => {
            let bytes_b64 = value.get("bytes").and_then(Value::as_str).ok_or("missing bytes")?;
            let bytes = crate::pty_ws::base64_decode(bytes_b64).ok_or("invalid base64 bytes")?;
            let path = path()?;
            if call == "write" {
                Ok(FsCall::Write { path, bytes })
            } else {
                Ok(FsCall::Append { path, bytes })
            }
        }
        "move" => {
            let from = value.get("from").and_then(Value::as_str).map(str::to_owned).ok_or("missing from")?;
            let to = value.get("to").and_then(Value::as_str).map(str::to_owned).ok_or("missing to")?;
            Ok(FsCall::Move { from, to })
        }
        other => Err(format!("unknown fs call: {other}")),
    }
}

fn io_error_to_fs(err: &std::io::Error, path: &str) -> FsWorkerError {
    match err.kind() {
        std::io::ErrorKind::NotFound => FsWorkerError::NotFound(format!("File not found: {path}")),
        _ => FsWorkerError::Failed(format!("{path}: {err}")),
    }
}

fn dispatch_fs_call(value: &Value) -> Result<Value, Value> {
    let call = match parse_fs_call(value) {
        Ok(call) => call,
        Err(message) => return Err(FsWorkerError::Failed(message).to_value()),
    };
    run_fs_call(call).map_err(|err| err.to_value())
}

fn run_fs_call(call: FsCall) -> Result<Value, FsWorkerError> {
    match call {
        FsCall::Stat { path } => {
            let meta = std::fs::symlink_metadata(&path).map_err(|err| io_error_to_fs(&err, &path))?;
            Ok(file_info_wire(&meta, file_type_str(&meta)))
        }
        FsCall::List { path } => {
            let meta = std::fs::metadata(&path).map_err(|err| io_error_to_fs(&err, &path))?;
            if !meta.is_dir() {
                return Err(FsWorkerError::WrongKind(format!("Not a directory: {path}"), file_type_str(&meta)));
            }
            let entries = std::fs::read_dir(&path).map_err(|err| io_error_to_fs(&err, &path))?;
            let mut out = Vec::new();
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                let kind = if ft.is_symlink() {
                    "symlink"
                } else if ft.is_dir() {
                    "directory"
                } else if ft.is_file() {
                    "file"
                } else {
                    "other"
                };
                out.push(json!({"name": entry.file_name().to_string_lossy(), "type": kind}));
            }
            out.sort_by(|left, right| {
                left.get("name")
                    .and_then(Value::as_str)
                    .cmp(&right.get("name").and_then(Value::as_str))
            });
            Ok(Value::Array(out))
        }
        FsCall::Read { path, range } => {
            let meta = std::fs::metadata(&path).map_err(|err| io_error_to_fs(&err, &path))?;
            if meta.is_dir() {
                return Err(FsWorkerError::WrongKind(format!("Is a directory: {path}"), "directory"));
            }
            let bytes = std::fs::read(&path).map_err(|err| io_error_to_fs(&err, &path))?;
            let bytes = match range {
                Some((offset, length)) => {
                    let start = usize::try_from(offset).unwrap_or(usize::MAX).min(bytes.len());
                    let end = usize::try_from(offset.saturating_add(length))
                        .unwrap_or(usize::MAX)
                        .min(bytes.len());
                    bytes[start..end].to_vec()
                }
                None => bytes,
            };
            Ok(json!({
                "info": file_info_wire(&meta, "file"),
                "bytes": crate::pty_ws::base64_encode(&bytes),
            }))
        }
        FsCall::Write { path, bytes } => {
            std::fs::write(&path, &bytes).map_err(|err| io_error_to_fs(&err, &path))?;
            Ok(Value::Null)
        }
        FsCall::Append { path, bytes } => {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|err| io_error_to_fs(&err, &path))?;
            file.write_all(&bytes).map_err(|err| io_error_to_fs(&err, &path))?;
            Ok(Value::Null)
        }
        FsCall::Remove { path } => {
            let meta = std::fs::symlink_metadata(&path).map_err(|err| io_error_to_fs(&err, &path))?;
            if meta.is_dir() {
                std::fs::remove_dir_all(&path).map_err(|err| io_error_to_fs(&err, &path))?;
            } else {
                std::fs::remove_file(&path).map_err(|err| io_error_to_fs(&err, &path))?;
            }
            Ok(Value::Null)
        }
        FsCall::Mkdir { path } => {
            std::fs::create_dir_all(&path).map_err(|err| io_error_to_fs(&err, &path))?;
            Ok(Value::Null)
        }
        FsCall::Move { from, to } => {
            std::fs::rename(&from, &to).map_err(|err| io_error_to_fs(&err, &from))?;
            Ok(Value::Null)
        }
    }
}

// ---- stdio CLI mode ----

fn parse_worker_seed(args: &[String]) -> Option<[u8; 32]> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--seed" {
            let value = iter.next()?;
            return crate::machine::parse_home_seed_value(value);
        }
        if let Some(value) = arg.strip_prefix("--seed=") {
            return crate::machine::parse_home_seed_value(value);
        }
    }
    std::env::var("OPENCODE_RUST_WORKER_SEED")
        .ok()
        .and_then(|value| crate::machine::parse_home_seed_value(&value))
}

fn parse_worker_home(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--home" {
            return iter.next().cloned();
        }
        if let Some(value) = arg.strip_prefix("--home=") {
            return Some(value.to_owned());
        }
    }
    None
}

fn random_seed_32() -> [u8; 32] {
    let mut seed = [0u8; 32];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        let _ = file.read_exact(&mut seed);
    }
    seed
}

/// Run `opencode-rust worker <args>` (stdio frame contract). Returns the
/// process exit code.
pub async fn run_worker_cli(args: &[String]) -> i32 {
    let usage = "usage: opencode-rust worker stdio [--seed <hex|b64url>] [--home <dir>] [--loopback] [--production] [--no-peer]";
    let Some(mode) = args.first() else {
        eprintln!("opencode-rust: {usage}");
        return 2;
    };
    if mode != "stdio" {
        // Accept `opencode-rust worker` with flags but no explicit `stdio`.
        if mode.starts_with("--") {
            // fall through with empty rest below
        } else {
            eprintln!("opencode-rust: unknown worker mode {mode:?}; {usage}");
            return 2;
        }
    }
    let rest: Vec<String> = if mode == "stdio" { args[1..].to_vec() } else { args.to_vec() };
    let seed = match parse_worker_seed(&rest) {
        Some(seed) => seed,
        None => {
            if rest.iter().any(|arg| arg == "--seed" || arg.starts_with("--seed=")) {
                eprintln!("opencode-rust: invalid --seed (expected 32 bytes as hex or base64url)");
                return 2;
            }
            random_seed_32()
        }
    };
    let bind = if rest.iter().any(|arg| arg == "--loopback") {
        WorkerBind::Loopback(WorkerNet::new())
    } else if rest.iter().any(|arg| arg == "--no-peer") {
        WorkerBind::Disabled
    } else {
        WorkerBind::Production
    };
    let mut config = WorkerConfig::for_process(seed, bind);
    if let Some(home) = parse_worker_home(&rest) {
        config.home = home;
    }
    let (runtime, mut out_rx) = match WorkerRuntime::start(config).await {
        Ok(started) => started,
        Err(error) => {
            eprintln!("opencode-rust worker: {error}");
            return 1;
        }
    };
    // Writer task: encode every worker→home message as a stdio frame.
    let writer = tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            let Ok(payload) = serde_json::to_vec(&message) else {
                continue;
            };
            let Ok(frame) = encode_stdio_frame(&payload) else {
                continue;
            };
            let mut stdout = std::io::stdout().lock();
            if stdout.write_all(&frame).is_err() || stdout.flush().is_err() {
                break;
            }
        }
    });
    // Reader thread: stdio frames → worker runtime messages.
    let reader_runtime = Arc::clone(&runtime);
    let reader = tokio::task::spawn_blocking(move || {
        let mut stdin = std::io::stdin().lock();
        let mut decoder = StdioFrameDecoder::new();
        let mut buf = [0u8; 8192];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => match decoder.push(&buf[..n]) {
                    Ok(frames) => {
                        for payload in frames {
                            if let Ok(value) = serde_json::from_slice::<Value>(&payload) {
                                reader_runtime.handle_message(value);
                            }
                        }
                    }
                    Err(_) => break,
                },
                Err(_) => break,
            }
        }
        if decoder.finish().is_err() {
            // Truncated frame at EOF ends the worker cleanly (upstream
            // stdio decode fails the stream).
        }
    });
    let _ = reader.await;
    runtime.close().await;
    drop(runtime);
    let _ = tokio::time::timeout(Duration::from_millis(100), writer).await;
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn b64(bytes: &[u8]) -> String {
        crate::pty_ws::base64_encode(bytes)
    }

    #[test]
    fn stdio_frame_codec_matches_upstream_contract() {
        let f1 = encode_stdio_frame(b"alpha").unwrap();
        let f2 = encode_stdio_frame(b"beta").unwrap();
        assert_eq!(&f1[..4], &5u32.to_be_bytes());
        assert_eq!(&f1[4..], b"alpha");
        let mut combined = f1.clone();
        combined.extend_from_slice(&f2);
        let mut batch = StdioFrameDecoder::new();
        assert_eq!(batch.push(&combined).unwrap(), vec![b"alpha".to_vec(), b"beta".to_vec()]);
        assert!(!batch.has_partial());
        let mut bytewise = StdioFrameDecoder::new();
        let mut collected = Vec::new();
        for byte in &combined {
            collected.extend(bytewise.push(std::slice::from_ref(byte)).unwrap());
        }
        assert_eq!(collected, vec![b"alpha".to_vec(), b"beta".to_vec()]);
        assert!(!bytewise.has_partial());
        assert_eq!(encode_stdio_frame(b""), Err(WorkerFrameError::Empty));
        let mut too_big = vec![0u8; 4];
        too_big.copy_from_slice(&u32::try_from(MAX_MESSAGE + 1).unwrap().to_be_bytes());
        assert!(matches!(
            StdioFrameDecoder::new().push(&too_big),
            Err(WorkerFrameError::TooLarge { .. })
        ));
        let mut partial = StdioFrameDecoder::new();
        partial.push(&f1[..2]).unwrap();
        assert!(partial.has_partial());
        assert_eq!(partial.finish(), Err(WorkerFrameError::Truncated));
    }

    async fn next_matching(rx: &mut mpsc::UnboundedReceiver<Value>, pred: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(value) = rx.recv().await {
                if pred(&value) {
                    return value;
                }
            }
            panic!("outbound channel closed before matching message");
        })
        .await
        .expect("message within deadline")
    }

    fn loopback_config(seed: [u8; 32], net: &WorkerNet) -> WorkerConfig {
        let mut config = WorkerConfig::for_process(seed, WorkerBind::Loopback(net.clone()));
        config.accept_timeout = Duration::from_secs(5);
        config
    }

    async fn link_pair(
        a: &Arc<WorkerRuntime>,
        a_rx: &mut mpsc::UnboundedReceiver<Value>,
        b: &Arc<WorkerRuntime>,
        b_rx: &mut mpsc::UnboundedReceiver<Value>,
        link: &str,
    ) {
        let key_a = a.endpoint_key_b64().unwrap();
        let key_b = b.endpoint_key_b64().unwrap();
        // Send connect first so the receiver path exercises the
        // waiting-incoming handshake as well.
        a.handle_message(json!({"type": "peer-connect", "req": 1, "link": link, "key": key_b}));
        b.handle_message(json!({"type": "peer-accept", "req": 1, "link": link, "key": key_a}));
        let reply_a = next_matching(a_rx, |v| v["type"] == "peer" && v["req"] == 1).await;
        let reply_b = next_matching(b_rx, |v| v["type"] == "peer" && v["req"] == 1).await;
        assert_eq!(reply_a["ok"], true, "connect reply: {reply_a}");
        assert_eq!(reply_b["ok"], true, "accept reply: {reply_b}");
        assert!(a.links().contains(&link.to_owned()));
        assert!(b.links().contains(&link.to_owned()));
    }

    #[tokio::test]
    async fn worker_fs_messages_roundtrip() {
        let dir = std::env::temp_dir().join(format!("opencode-worker-fs-{}-{}", std::process::id(), crate::events::stream_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = loopback_config([31u8; 32], &WorkerNet::new());
        config.home = dir.display().to_string();
        let (rt, mut rx) = WorkerRuntime::start(config).await.unwrap();
        let hello = next_matching(&mut rx, |v| v["type"] == "hello").await;
        assert_eq!(hello["protocol"], 3);
        assert_eq!(hello["processes"], json!([]));
        assert_eq!(hello["home"], dir.display().to_string());

        let path = dir.join("note.txt").to_string_lossy().into_owned();
        rt.handle_message(json!({"type": "fs", "req": 1, "call": "write", "path": path, "bytes": b64(b"hello")}));
        let reply = next_matching(&mut rx, |v| v["req"] == 1).await;
        assert_eq!(reply, json!({"type": "fs", "req": 1, "ok": true, "result": null}));
        rt.handle_message(json!({"type": "fs", "req": 2, "call": "append", "path": path, "bytes": b64(b" world")}));
        assert_eq!(next_matching(&mut rx, |v| v["req"] == 2).await["ok"], true);
        rt.handle_message(json!({"type": "fs", "req": 3, "call": "read", "path": path, "range": {"offset": 6, "length": 5}}));
        let read = next_matching(&mut rx, |v| v["req"] == 3).await;
        assert_eq!(read["result"]["bytes"], json!(b64(b"world")));
        assert_eq!(read["result"]["info"]["type"], "file");
        rt.handle_message(json!({"type": "fs", "req": 4, "call": "stat", "path": path}));
        let stat = next_matching(&mut rx, |v| v["req"] == 4).await;
        assert_eq!(stat["result"]["type"], "file");
        assert_eq!(stat["result"]["size"], 11);
        rt.handle_message(json!({"type": "fs", "req": 5, "call": "list", "path": dir.display().to_string()}));
        let listed = next_matching(&mut rx, |v| v["req"] == 5).await;
        let entries = listed["result"].as_array().unwrap();
        assert!(entries.iter().any(|entry| entry["name"] == "note.txt" && entry["type"] == "file"));
        let moved = dir.join("moved.txt").to_string_lossy().into_owned();
        rt.handle_message(json!({"type": "fs", "req": 6, "call": "move", "from": path, "to": moved}));
        assert_eq!(next_matching(&mut rx, |v| v["req"] == 6).await["ok"], true);
        rt.handle_message(json!({"type": "fs", "req": 7, "call": "remove", "path": moved}));
        assert_eq!(next_matching(&mut rx, |v| v["req"] == 7).await["ok"], true);
        rt.handle_message(json!({"type": "fs", "req": 8, "call": "stat", "path": moved}));
        let missing = next_matching(&mut rx, |v| v["req"] == 8).await;
        assert_eq!(missing["ok"], false);
        assert_eq!(missing["error"]["kind"], "not_found");
        rt.handle_message(json!({"type": "update", "req": 9, "version": rt.config.version}));
        let update = next_matching(&mut rx, |v| v["req"] == 9).await;
        assert_eq!(update["state"], "up-to-date");
        rt.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_workers_copy_file_over_peer_link() {
        let net = WorkerNet::new();
        let (a, mut a_rx) = WorkerRuntime::start(loopback_config([41u8; 32], &net)).await.unwrap();
        let (b, mut b_rx) = WorkerRuntime::start(loopback_config([42u8; 32], &net)).await.unwrap();
        next_matching(&mut a_rx, |v| v["type"] == "hello").await;
        next_matching(&mut b_rx, |v| v["type"] == "hello").await;

        let dir = std::env::temp_dir().join(format!(
            "opencode-worker-peer-copy-{}-{}",
            std::process::id(),
            crate::events::stream_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.bin");
        let target = dir.join("target.bin");
        let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&source, &payload).unwrap();

        link_pair(&a, &mut a_rx, &b, &mut b_rx, "link-copy").await;

        b.handle_message(json!({
            "type": "peer-receive",
            "req": 2,
            "link": "link-copy",
            "token": "tok-copy",
            "path": target.display().to_string(),
        }));
        a.handle_message(json!({
            "type": "peer-send",
            "req": 2,
            "link": "link-copy",
            "token": "tok-copy",
            "path": source.display().to_string(),
        }));
        let send_reply = next_matching(&mut a_rx, |v| v["type"] == "peer" && v["req"] == 2).await;
        let recv_reply = next_matching(&mut b_rx, |v| v["type"] == "peer" && v["req"] == 2).await;
        assert_eq!(send_reply["ok"], true, "send reply: {send_reply}");
        assert_eq!(recv_reply["ok"], true, "receive reply: {recv_reply}");
        assert_eq!(std::fs::read(&target).unwrap(), payload);

        // Single-use token: a second send with the consumed token fails.
        // Also revoke fails a pending receive with "revoked".
        b.handle_message(json!({
            "type": "peer-receive",
            "req": 3,
            "link": "link-copy",
            "token": "tok-revoked",
            "path": dir.join("never.bin").display().to_string(),
        }));
        b.handle_message(json!({"type": "peer-revoke", "req": 4, "token": "tok-revoked"}));
        let revoked_receive = next_matching(&mut b_rx, |v| v["type"] == "peer" && v["req"] == 3).await;
        assert_eq!(revoked_receive["ok"], false);
        assert_eq!(revoked_receive["message"], "revoked");
        let revoke_reply = next_matching(&mut b_rx, |v| v["type"] == "peer" && v["req"] == 4).await;
        assert_eq!(revoke_reply["ok"], true);
        assert!(!dir.join("never.bin").exists());

        a.handle_message(json!({
            "type": "peer-send",
            "req": 5,
            "link": "link-copy",
            "token": "tok-missing",
            "path": source.display().to_string(),
        }));
        let missing = next_matching(&mut a_rx, |v| v["type"] == "peer" && v["req"] == 5).await;
        assert_eq!(missing["ok"], false);

        // Local close answers, emits peer-closed locally, and the remote
        // side observes the link ending with its own peer-closed.
        a.handle_message(json!({"type": "peer-close", "req": 6, "link": "link-copy"}));
        let close_reply = next_matching(&mut a_rx, |v| v["type"] == "peer" && v["req"] == 6).await;
        assert_eq!(close_reply["ok"], true);
        let closed_a = next_matching(&mut a_rx, |v| v["type"] == "peer-closed").await;
        assert_eq!(closed_a["link"], "link-copy");
        let closed_b = next_matching(&mut b_rx, |v| v["type"] == "peer-closed").await;
        assert_eq!(closed_b["link"], "link-copy");
        assert!(a.links().is_empty());
        assert!(b.links().is_empty());
        a.handle_message(json!({
            "type": "peer-send",
            "req": 7,
            "link": "link-copy",
            "token": "tok-copy",
            "path": source.display().to_string(),
        }));
        let closed_send = next_matching(&mut a_rx, |v| v["type"] == "peer" && v["req"] == 7).await;
        assert_eq!(closed_send["ok"], false);

        a.close().await;
        b.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_workers_forward_tcp_port_over_peer_link() {
        let net = WorkerNet::new();
        let (a, mut a_rx) = WorkerRuntime::start(loopback_config([51u8; 32], &net)).await.unwrap();
        let (b, mut b_rx) = WorkerRuntime::start(loopback_config([52u8; 32], &net)).await.unwrap();
        next_matching(&mut a_rx, |v| v["type"] == "hello").await;
        next_matching(&mut b_rx, |v| v["type"] == "hello").await;
        link_pair(&a, &mut a_rx, &b, &mut b_rx, "link-fwd").await;

        // Echo server on B's loopback (the allow target).
        let echo = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let echo_port = echo.local_addr().unwrap().port();
        let echo_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = echo.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let mut buf = [0u8; 1024];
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

        // Free port for A's forward listener.
        let probe = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let listen_port = probe.local_addr().unwrap().port();
        drop(probe);

        b.handle_message(json!({
            "type": "peer-allow", "req": 2, "link": "link-fwd", "token": "tok-fwd", "port": echo_port,
        }));
        assert_eq!(next_matching(&mut b_rx, |v| v["type"] == "peer" && v["req"] == 2).await["ok"], true);
        a.handle_message(json!({
            "type": "peer-forward", "req": 2, "link": "link-fwd", "token": "tok-fwd", "port": listen_port,
        }));
        let forward_reply = next_matching(&mut a_rx, |v| v["type"] == "peer" && v["req"] == 2).await;
        assert_eq!(forward_reply["ok"], true, "forward reply: {forward_reply}");

        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut client = TcpStream::connect(("127.0.0.1", listen_port)).await.unwrap();
        client.write_all(b"ping-through-peer").await.unwrap();
        let mut got = vec![0u8; b"ping-through-peer".len()];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(got, b"ping-through-peer");
        drop(client);

        // Revoke stops both listener and allows; a fresh connection fails.
        a.handle_message(json!({"type": "peer-revoke", "req": 3, "token": "tok-fwd"}));
        assert_eq!(next_matching(&mut a_rx, |v| v["type"] == "peer" && v["req"] == 3).await["ok"], true);
        b.handle_message(json!({"type": "peer-revoke", "req": 3, "token": "tok-fwd"}));
        assert_eq!(next_matching(&mut b_rx, |v| v["type"] == "peer" && v["req"] == 3).await["ok"], true);
        let mut stopped = false;
        for _ in 0..50 {
            if TcpStream::connect(("127.0.0.1", listen_port)).await.is_err() {
                stopped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(stopped, "revoked forward listener must stop accepting");

        a.close().await;
        b.close().await;
        echo_task.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn home_peer_copy_and_forward_drive_in_repo_workers() {
        // End-to-end: unified store + home peer orchestration
        // (`machine_driver::peer_copy` / `peer_forward`) + two in-repo
        // worker runtimes speaking the real peer data plane.
        let net = WorkerNet::new();
        let (a, mut a_rx) = WorkerRuntime::start(loopback_config([71u8; 32], &net)).await.unwrap();
        let (b, mut b_rx) = WorkerRuntime::start(loopback_config([72u8; 32], &net)).await.unwrap();
        next_matching(&mut a_rx, |v| v["type"] == "hello").await;
        next_matching(&mut b_rx, |v| v["type"] == "hello").await;

        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let name_a = format!("wka-{}-{seq}", std::process::id());
        let name_b = format!("wkb-{}-{seq}", std::process::id());
        let key_a = a.endpoint_key_b64().unwrap();
        let key_b = b.endpoint_key_b64().unwrap();
        let reach = vec![json!({"type": "url", "url": "ws://127.0.0.1:4096"})];
        for (name, key) in [(&name_a, &key_a), (&name_b, &key_b)] {
            let _ = crate::machine::global()
                .invite_at(name, &reach, false, crate::types::now_ms())
                .unwrap();
            crate::machine::global()
                .with_record_mut(name, |rec| {
                    rec.worker_key = Some(key.clone());
                    rec.invite_secret.clear();
                })
                .unwrap();
        }
        let (a_driver_out_tx, mut a_driver_out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (b_driver_out_tx, mut b_driver_out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let socket_base = 90_000 + seq * 4;
        let a_socket = socket_base + 1;
        let b_socket = socket_base + 2;
        crate::machine_driver::register_conn(&name_a, a_socket, "inst-a", a_driver_out_tx);
        crate::machine_driver::register_conn(&name_b, b_socket, "inst-b", b_driver_out_tx);

        // Wire the home drivers to the worker runtimes both ways.
        let a_driver = crate::machine_driver::driver_for(&name_a);
        let b_driver = crate::machine_driver::driver_for(&name_b);
        let bridges = [
            {
                let driver = Arc::clone(&a_driver);
                let runtime = Arc::clone(&a);
                tokio::spawn(async move {
                    while let Some(message) = a_rx.recv().await {
                        driver.deliver_value_from(Some(a_socket), &message);
                    }
                })
            },
            {
                let runtime = Arc::clone(&a);
                tokio::spawn(async move {
                    while let Some(bytes) = a_driver_out_rx.recv().await {
                        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                            runtime.handle_message(value);
                        }
                    }
                })
            },
            {
                let driver = Arc::clone(&b_driver);
                tokio::spawn(async move {
                    while let Some(message) = b_rx.recv().await {
                        driver.deliver_value_from(Some(b_socket), &message);
                    }
                })
            },
            {
                let runtime = Arc::clone(&b);
                tokio::spawn(async move {
                    while let Some(bytes) = b_driver_out_rx.recv().await {
                        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                            runtime.handle_message(value);
                        }
                    }
                })
            },
        ];

        let dir = std::env::temp_dir().join(format!("opencode-worker-home-peer-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("from-a.bin");
        let target = dir.join("to-b.bin");
        let bytes: Vec<u8> = (0..2048u32).map(|i| (i % 239) as u8).collect();
        std::fs::write(&source, &bytes).unwrap();

        crate::machine_driver::peer_copy(&name_a, &source.display().to_string(), &name_b, &target.display().to_string())
            .await
            .expect("home peer_copy over worker data plane");
        assert_eq!(std::fs::read(&target).unwrap(), bytes);

        // Reuse the same live peer link for a forward through home
        // `peer_forward` and revoke it with `peer_unforward`.
        let echo = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let echo_port = echo.local_addr().unwrap().port();
        let echo_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = echo.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let mut buf = [0u8; 256];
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
        let probe = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let listen_port = probe.local_addr().unwrap().port();
        drop(probe);
        let forward_id = crate::machine_driver::peer_forward(&name_a, listen_port, &name_b, echo_port)
            .await
            .expect("home peer_forward over worker data plane");
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut client = TcpStream::connect(("127.0.0.1", listen_port)).await.unwrap();
        client.write_all(b"home-peer-fwd").await.unwrap();
        let mut got = vec![0u8; b"home-peer-fwd".len()];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(got, b"home-peer-fwd");
        drop(client);
        assert!(crate::machine_driver::peer_unforward(&forward_id).await.unwrap());
        let mut stopped = false;
        for _ in 0..50 {
            if TcpStream::connect(("127.0.0.1", listen_port)).await.is_err() {
                stopped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(stopped, "unforward must stop the listener");

        // Cleanup the shared registries/store/drivers.
        for bridge in bridges {
            bridge.abort();
        }
        crate::routes_misc::machine_removed_record_ended_links(&name_a);
        crate::routes_misc::machine_removed_record_ended_links(&name_b);
        crate::machine_driver::conn_lost(&name_a, a_socket);
        crate::machine_driver::conn_lost(&name_b, b_socket);
        let _ = crate::machine::global().remove(&name_a);
        let _ = crate::machine::global().remove(&name_b);
        a.close().await;
        b.close().await;
        echo_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn peer_accept_times_out_when_no_peer_connects() {
        let mut config = loopback_config([61u8; 32], &WorkerNet::new());
        config.accept_timeout = Duration::from_millis(80);
        let (rt, mut rx) = WorkerRuntime::start(config).await.unwrap();
        next_matching(&mut rx, |v| v["type"] == "hello").await;
        let key_other = endpoint_key_b64(iroh::SecretKey::from_bytes(&[62u8; 32]).public());
        rt.handle_message(json!({
            "type": "peer-accept", "req": 1, "link": "link-timeout", "key": key_other,
        }));
        let reply = next_matching(&mut rx, |v| v["type"] == "peer" && v["req"] == 1).await;
        assert_eq!(reply["ok"], false);
        assert!(reply["message"].as_str().unwrap().contains("timed out"));
        rt.close().await;
    }
}
