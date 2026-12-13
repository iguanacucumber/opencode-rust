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
/// two protocols can diverge when real `Link` framing lands.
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

/// Machine link socket: sends nothing on connect, then echoes via
/// [`machine_link_respond`] / [`respond_binary`] until either side
/// ends. No `Link` handshake is performed in this slice.
pub async fn machine_link_ws(ws: WebSocket) {
    serve(ws, machine_link_respond).await;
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
}
