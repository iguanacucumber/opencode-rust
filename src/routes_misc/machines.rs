use super::*;

// --- machines: unified store (`src/machine.rs::MachineStore`) ---
// The process-wide `machine::global()` singleton is the single source
// of truth: HTTP routes, the machine-link accept/refusal/drop binding
// in `tunnel_ws`, the `machine_driver` peer/tool accessors and the
// workspace/file paths all see the same records and one canonical join
// shape. Registered machine names alias this server's directory for
// confined file reads when no live worker serves them.

use crate::machine::{MachineRecord, global as machine_store};

/// The proven worker key for `machine` (outer `None` = no such record,
/// `Some(None)` = known but never paired, `Some(Some(key))` = paired).
#[must_use]
pub(crate) fn machine_worker_key(name: &str) -> Option<Option<String>> {
    machine_store().worker_key(name)
}

/// Snapshot the responder config for one machine-link connection
/// (WS upgrade in `machine_link_upgrade`, Iroh serve loop in
/// `tunnel_ws::spawn_machine_iroh_serve`): the home seed plus every
/// pending invite secret and paired worker key copied out of the
/// unified machine store, so no store lock is held across a socket's
/// life and admission is identical on both transports — an unknown
/// worker key is admitted only with a live invite secret byte-equal to
/// one whose invite has not expired; a paired key reconnects whatever
/// secret it carries (`identify` first). Refreshed per connection
/// accept, never per message.
pub(crate) fn machine_link_config_snapshot() -> crate::tunnel_ws::MachineLinkConfig {
    let records = machine_store().snapshot_records();
    let invites = records
        .iter()
        .filter_map(|rec| {
            let secret = crate::tunnel_ws::decode_link_secret_b64url(&rec.invite_secret)?;
            Some(crate::tunnel_ws::LinkInviteSecret {
                machine: rec.name.clone(),
                secret,
                expires_ms: rec.invite_expires_ms,
            })
        })
        .collect::<Vec<_>>();
    let paired = records
        .iter()
        .filter_map(|rec| {
            let key = crate::tunnel_ws::decode_link_secret_b64url(rec.worker_key.as_deref()?)?;
            Some((key, rec.name.clone()))
        })
        .collect::<Vec<_>>();
    crate::tunnel_ws::MachineLinkConfig {
        home_seed: crate::tunnel_ws::process_machine_link_seed(),
        invites,
        paired,
    }
}

pub(crate) fn machine_registered(name: &str) -> bool {
    machine_store().registered(name)
}

/// Persist a proven worker key on `rec`, spending the pending invite
/// when this proof is a fresh join (or a replace re-pair under a new
/// key): upstream `Machines.join` writes the key and removes the invite
/// on the try. Returns `true` when an existing different key was
/// replaced (the caller performs peer-link cleanup after dropping the
/// store lock). A reconnect under the already stored key is a paired
/// reconnect (`identify` first) and leaves any pending invite untouched.
pub(crate) fn record_proven_worker_key(rec: &mut MachineRecord, key_b64: &str) -> bool {
    if rec.worker_key.as_deref() != Some(key_b64) {
        let replaced = rec.worker_key.is_some();
        rec.invite_secret.clear();
        rec.worker_key = Some(key_b64.to_owned());
        replaced
    } else {
        false
    }
}

/// Re-pairing under a *different* key (round45 P2, upstream `join`
/// :638-646): the old key's worker is another worker, so peer links
/// involving this machine are taken out of the pair map and recorded
/// ended for each survivor BEFORE any close is sent, and its forwards
/// are forgotten. Runs outside the store lock.
pub(crate) fn finish_repaired_peer_links(machine: &str) {
    let ending = crate::machine_driver::take_peer_links_for_machine(machine);
    crate::machine_driver::forget_peer_forwards_for_machine(machine);
    for (survivor, link) in &ending {
        crate::machine_driver::record_ended_link(survivor, link);
    }
    if !ending.is_empty()
        && let Ok(handle) = tokio::runtime::Handle::try_current()
    {
        handle.spawn(async move {
            crate::machine_driver::end_peer_links(&ending).await;
        });
    }
}

/// Bind a hello-accepted link socket into the unified store: the
/// machine is paired under the proven key, any refusal clears, and the
/// hello overlay (os/arch/version?, `{type: connection_type}` — `"websocket"`
/// on the WS carrier, `"iroh"` on the Iroh carrier) goes live until the
/// socket drops. Called from the link run loop at hello-accept
/// (`tunnel_ws::machine_link_ws_run` / the Iroh serve loop).
///
/// `route` is the Iroh path snapshot at accept time (`(path, rtt_ms)`
/// with upstream's `"direct"`/`"relayed"` literals, schema
/// `Machine.Transport`) for the Iroh carrier and `None` on WebSocket.
pub(crate) fn machine_link_accepted(
    socket_id: u64,
    machine: &str,
    hello: &crate::tunnel_ws::LinkHello,
    worker_key: [u8; 32],
    connection_type: &str,
    route: Option<(&str, u64)>,
) {
    let mut status = json!({
        "type": "online",
        "os": hello.os,
        "arch": hello.arch,
    });
    if let (Some(version), Some(map)) = (&hello.version, status.as_object_mut()) {
        map.insert("version".to_owned(), json!(version));
    }
    if let Some(map) = status.as_object_mut() {
        let mut connection = json!({"type": connection_type});
        if let Some((path, rtt_ms)) = route
            && let Some(conn_map) = connection.as_object_mut()
        {
            conn_map.insert("route".to_owned(), json!({"path": path, "rtt": rtt_ms}));
        }
        map.insert("connection".to_owned(), connection);
    }
    let key_b64 = base64url(&worker_key);
    let replaced = machine_store().with_record_mut(machine, |rec| {
        let replaced = record_proven_worker_key(rec, &key_b64);
        rec.refusal = None;
        rec.online_status = Some(status);
        rec.live_socket = Some(socket_id);
        replaced
    });
    if replaced == Some(true) {
        finish_repaired_peer_links(machine);
    }
}

/// Record a refused hello (protocol mismatch / unreadable first message)
/// from a proven worker key: the key is paired (the join spent its
/// invite during the handshake), and — unless another socket is live
/// serving this machine (upstream `refuse` only fires off-`Connected`)
/// — the machine reads `incompatible` until its next accepted hello.
pub(crate) fn machine_link_refused(_socket_id: u64, machine: &str, worker_key: [u8; 32], refusal: crate::tunnel_ws::LinkHelloRefusal) {
    let reason = match &refusal {
        crate::tunnel_ws::LinkHelloRefusal::ProtocolMismatch { worker } => {
            let worker_json = if worker.fract() == 0.0 && worker.is_finite() {
                json!(*worker as i64)
            } else {
                json!(*worker)
            };
            json!({
                "type": "protocol-mismatch",
                "worker": worker_json,
                "server": crate::tunnel_ws::LINK_PROTOCOL_MIN,
            })
        }
        crate::tunnel_ws::LinkHelloRefusal::ProtocolError => json!({"type": "protocol-error"}),
    };
    let key_b64 = base64url(&worker_key);
    let replaced = machine_store().with_record_mut(machine, |rec| {
        let replaced = record_proven_worker_key(rec, &key_b64);
        if rec.live_socket.is_none() {
            rec.refusal = Some(reason);
            rec.online_status = None;
        }
        replaced
    });
    if replaced == Some(true) {
        finish_repaired_peer_links(machine);
    }
}

/// Unbind a dropped link socket: the hello overlay ends (the machine
/// falls back to `offline` when paired, upstream `keys.has(id)`), but a
/// superseded socket must not clear its replacement's claim.
pub(crate) fn machine_link_dropped(socket_id: u64, machine: &str) {
    let _ = machine_store().with_record_mut(machine, |rec| {
        if rec.live_socket == Some(socket_id) {
            rec.live_socket = None;
            rec.online_status = None;
        }
    });
}

/// The stored live `online` status overlay for `machine`, if any
/// (in-crate tests / diagnostics; list reads apply the fresh-route
/// overlay on top of this snapshot, see [`machine_route_overlay`]).
#[allow(dead_code)]
#[must_use]
pub(crate) fn machine_live_status(name: &str) -> Option<Value> {
    machine_store().get_record(name).and_then(|rec| rec.online_status)
}

/// Test-only: insert an empty machine record so a tunnel_ws loopback
/// serve test's hello-accept binds a stored status
/// (`machine_link_accepted` no-ops for unknown names, as in production
/// where `machine_add` creates the record first).
#[cfg(test)]
pub(crate) fn seed_machine_record_for_test(name: &str) {
    machine_store().seed_record(name);
}

/// List-time Iroh route freshness (upstream `describe()` is read on
/// each status read, `iroh.ts:137-150`): when `route` is a live
/// `conn.paths()` snapshot for this machine's iroh connection, the
/// returned status carries it as `connection.route`; anything else
/// (websocket carrier, paths momentarily empty, no live conn)
/// returns the stored status unchanged.
pub(crate) fn machine_route_overlay(status: &Value, route: Option<(&str, u64)>) -> Value {
    let Some((path, rtt_ms)) = route else {
        return status.clone();
    };
    if status.pointer("/connection/type").and_then(Value::as_str) != Some("iroh") {
        return status.clone();
    }
    let mut out = status.clone();
    if let Some(conn) = out.pointer_mut("/connection").and_then(Value::as_object_mut) {
        conn.insert("route".to_owned(), json!({"path": path, "rtt": rtt_ms}));
    }
    out
}

#[cfg(test)]
mod machine_route_tests {
    use super::*;

    fn hello() -> crate::tunnel_ws::LinkHello {
        crate::tunnel_ws::LinkHello {
            protocol: 3,
            os: "linux".to_owned(),
            arch: "x64".to_owned(),
            home: "/home/worker".to_owned(),
            shell: Some("sh".to_owned()),
            instance: "inst-route-test".to_owned(),
            processes: Vec::new(),
            links: Vec::new(),
            version: Some("0.2.0".to_owned()),
            capabilities: Vec::new(),
        }
    }

    fn seed_record(name: &str) {
        machine_store().seed_record(name);
    }

    #[test]
    fn accepted_iroh_overlay_carries_route_and_websocket_does_not() {
        // Iroh accept with a route snapshot: connection.route set
        // with upstream literals and integer-ms rtt.
        seed_record("route-iroh");
        machine_link_accepted(991, "route-iroh", &hello(), [9u8; 32], "iroh", Some(("direct", 3)));
        let status = machine_live_status("route-iroh").expect("iroh status stored");
        assert_eq!(status.pointer("/connection/type"), Some(&json!("iroh")));
        assert_eq!(status.pointer("/connection/route/path"), Some(&json!("direct")));
        assert_eq!(status.pointer("/connection/route/rtt"), Some(&json!(3)));
        // Websocket accept passes no route: no route key at all.
        seed_record("route-ws");
        machine_link_accepted(992, "route-ws", &hello(), [9u8; 32], "websocket", None);
        let status = machine_live_status("route-ws").expect("ws status stored");
        assert_eq!(status.pointer("/connection/type"), Some(&json!("websocket")));
        assert!(status.pointer("/connection/route").is_none(), "ws must carry no route: {status}");
    }

    #[test]
    fn list_overlay_refreshes_route_only_for_iroh() {
        let stored = json!({"type": "online", "os": "linux", "arch": "x64", "connection": {"type": "iroh"}});
        let refreshed = machine_route_overlay(&stored, Some(("relayed", 42)));
        assert_eq!(refreshed.pointer("/connection/route/path"), Some(&json!("relayed")));
        assert_eq!(refreshed.pointer("/connection/route/rtt"), Some(&json!(42)));
        // No live snapshot: stored status unchanged.
        assert_eq!(machine_route_overlay(&stored, None), stored);
        // Websocket statuses never gain a route.
        let ws = json!({"type": "online", "os": "linux", "arch": "x64", "connection": {"type": "websocket"}});
        assert_eq!(machine_route_overlay(&ws, Some(("direct", 1))), ws);
    }

    // ---- round45 P2: ended-links recording on remove / re-pair ----

    #[test]
    fn replaced_worker_key_records_survivor_ended_link_and_forgets_pair() {
        seed_record("rm-p2-old");
        seed_record("rm-p2-survivor");
        machine_link_accepted(1, "rm-p2-old", &hello(), [1u8; 32], "websocket", None);
        machine_link_accepted(2, "rm-p2-survivor", &hello(), [2u8; 32], "websocket", None);
        assert_eq!(
            machine_worker_key("rm-p2-old"),
            Some(Some(base64url(&[1u8; 32]))),
            "accessor reads the proven key"
        );
        assert_eq!(machine_worker_key("rm-p2-unknown"), None, "accessor outer None for unknown names");
        crate::machine_driver::seed_peer_link_for_test("rm-p2-old", "rm-p2-survivor", "link-rm-p2-1");
        crate::machine_driver::seed_peer_forward_for_test("fwd-rm-p2-1", "rm-p2-old", "rm-p2-survivor", "tok");
        // Re-pair under a new key (upstream join :638-646): the
        // survivor's link is recorded ended BEFORE any close, the
        // pair entry is taken, the forward is forgotten. This
        // synchronous context has no runtime, so the best-effort
        // closes stay queued for reconnect replay.
        machine_link_accepted(3, "rm-p2-old", &hello(), [3u8; 32], "websocket", None);
        assert_eq!(
            crate::machine_driver::ended_links("rm-p2-survivor"),
            vec!["link-rm-p2-1".to_owned()]
        );
        assert_eq!(crate::machine_driver::peer_pair_link("rm-p2-old", "rm-p2-survivor"), None);
        assert_eq!(machine_worker_key("rm-p2-old"), Some(Some(base64url(&[3u8; 32]))), "new key stored");
        // Same-key re-pair (the same worker again) leaves a fresh
        // link and the queued record untouched (:638 early return).
        crate::machine_driver::seed_peer_link_for_test("rm-p2-old", "rm-p2-survivor", "link-rm-p2-2");
        machine_link_accepted(4, "rm-p2-old", &hello(), [3u8; 32], "websocket", None);
        assert_eq!(
            crate::machine_driver::peer_pair_link("rm-p2-old", "rm-p2-survivor").as_deref(),
            Some("link-rm-p2-2")
        );
        assert_eq!(
            crate::machine_driver::ended_links("rm-p2-survivor"),
            vec!["link-rm-p2-1".to_owned()]
        );
    }

    #[test]
    fn machine_removed_records_survivor_ended_links_before_close() {
        seed_record("rm-p2-gone");
        seed_record("rm-p2-stays");
        machine_link_accepted(11, "rm-p2-gone", &hello(), [4u8; 32], "websocket", None);
        machine_link_accepted(12, "rm-p2-stays", &hello(), [5u8; 32], "websocket", None);
        crate::machine_driver::seed_peer_link_for_test("rm-p2-gone", "rm-p2-stays", "link-rm-p2-gone");
        crate::machine_driver::record_ended_link("rm-p2-gone", "stale-ended");
        // The handler's record step (machines.ts:514-515): take +
        // record for the survivor, forget the removed machine's
        // own ended queue; closes run afterwards in the handler.
        let ending = machine_removed_record_ended_links("rm-p2-gone");
        assert_eq!(ending, vec![("rm-p2-stays".to_owned(), "link-rm-p2-gone".to_owned())]);
        assert_eq!(
            crate::machine_driver::ended_links("rm-p2-stays"),
            vec!["link-rm-p2-gone".to_owned()]
        );
        assert_eq!(crate::machine_driver::peer_pair_link("rm-p2-gone", "rm-p2-stays"), None);
        assert!(
            crate::machine_driver::ended_links("rm-p2-gone").is_empty(),
            "removed machine's own ended queue is dropped (:510)"
        );
    }

    // ---- unified MachineStore regression: one record seen by every path ----

    #[test]
    fn unified_store_add_via_store_visible_in_list_link_peer_and_delete() {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("uni-{}-{seq}", std::process::id());
        let reach = vec![json!({"type": "url", "url": "ws://127.0.0.1:4096"})];

        // Add through the unified MachineStore path (formerly the
        // standalone store): canonical join + one record.
        let now = crate::types::now_ms();
        let invite = machine_store().invite_at(&name, &reach, false, now).expect("invite via store");
        assert_eq!(invite["name"], name);
        let join = invite["join"].as_str().unwrap();
        let payload: Value = serde_json::from_slice(&crate::machine::base64url_decode(join.strip_prefix("ocjoin_").unwrap()).unwrap())
            .expect("canonical join payload");
        assert_eq!(payload["v"], 1);
        let secret = payload["secret"].as_str().unwrap().to_owned();

        // Route registration + list + peer key accessor all read it.
        assert!(machine_registered(&name));
        assert_eq!(machine_worker_key(&name), Some(None));
        let list = machine_list_data();
        let entry = list.iter().find(|entry| entry["id"] == name).expect("listed");
        assert_eq!(entry["status"]["type"], "unpaired");
        let config = machine_link_config_snapshot();
        assert!(
            config.invites.iter().any(|invite| {
                invite.machine == name && invite.secret.as_slice() == crate::machine::base64url_decode(&secret).unwrap().as_slice()
            }),
            "link snapshot sees the same invite secret"
        );

        // Link accept/refuse/drop update the same record visible through
        // both route list and store get/list, and pair the peer key.
        machine_link_accepted(7, &name, &hello(), [7u8; 32], "websocket", None);
        let key_b64 = base64url(&[7u8; 32]);
        assert_eq!(machine_worker_key(&name), Some(Some(key_b64.clone())));
        assert_eq!(machine_store().get(&name).unwrap()["status"]["type"], json!("online"));
        assert_eq!(
            machine_list_data().iter().find(|entry| entry["id"] == name).unwrap()["status"]["type"],
            json!("online")
        );
        assert!(
            machine_link_config_snapshot()
                .paired
                .iter()
                .any(|(key, machine)| *key == [7u8; 32] && machine == &name)
        );
        machine_link_dropped(7, &name);
        assert_eq!(machine_store().get(&name).unwrap()["status"]["type"], json!("offline"));
        machine_link_refused(8, &name, [7u8; 32], crate::tunnel_ws::LinkHelloRefusal::ProtocolError);
        assert_eq!(machine_store().get(&name).unwrap()["status"]["type"], json!("incompatible"));
        // A fresh accepted link clears the refusal again.
        machine_link_accepted(9, &name, &hello(), [7u8; 32], "websocket", None);
        assert_eq!(machine_store().get(&name).unwrap()["status"]["type"], json!("online"));

        // Delete path: record ended links then remove via the shared store.
        assert!(machine_removed_record_ended_links(&name).is_empty());
        assert!(machine_store().remove(&name));
        assert!(!machine_registered(&name));
        assert_eq!(machine_worker_key(&name), None);
        assert!(machine_list_data().iter().all(|entry| entry["id"] != name));
        assert_eq!(machine_store().get_entry(&name), None);
    }

    // ---- round47: Windows share/device rests (machine-routes.test.ts
    // "refuses Windows network shares and device paths with 400 before
    // asking the machine") ----

    #[tokio::test]
    async fn machine_path_windows_share_refusals_carry_specific_400() {
        // The exact nine paths from the upstream leg: share/device
        // forms get the WindowsShareNotAllowed message; the `//`
        // forms get upstream's generic parse refusal (both are 400
        // InvalidRequestError{field:"path"}).
        let share_refused = [
            r"win:\\attacker\share\a.png",
            r"win:/\attacker\share\a.png",
            r"win:\/attacker/share/a.png",
            r"win:\\?\UNC\attacker\share\a.png",
            r"win:\\?\C:\a.png",
            r"win:\\.\C:\a.png",
        ];
        for text in share_refused {
            let resp = parse_machine_path(text).expect_err("share/device rest must be refused");
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{text}");
            let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.expect("error body bytes");
            let body = String::from_utf8_lossy(&body);
            assert!(body.contains("InvalidRequestError"), "{text}: {body}");
            assert!(body.contains("\"field\":\"path\""), "{text}: {body}");
            assert!(
                body.contains("Windows network shares and device paths are not read on machines:"),
                "{text}: {body}"
            );
            assert!(body.contains("Write win:C:"), "{text}: {body}");
        }
        let generic_refused = [
            "win://attacker/share/a.png",
            "win://./C:/a.png",
            "win://?/C:/a.png",
            r"win:\a.png",
            "win:C:a.png",
            "win:relative/a.png",
        ];
        for text in generic_refused {
            let resp = parse_machine_path(text).expect_err("rest must be refused");
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{text}");
            let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.expect("error body bytes");
            let body = String::from_utf8_lossy(&body);
            assert!(body.contains("InvalidRequestError"), "{text}: {body}");
            assert!(body.contains("\"field\":\"path\""), "{text}: {body}");
            assert!(
                !body.contains("Windows network shares and device paths are not read"),
                "{text} keeps the generic parse refusal: {body}"
            );
        }
    }

    #[test]
    fn machine_path_drive_and_tilde_rests_parse_verbatim() {
        // Drive-absolute and `~\` rests parse for machine prefixes
        // (upstream rootedness) and keep their separators untouched;
        // workspace prefixes take neither.
        for (text, want_rest) in [
            (r"win:C:\a.png", r"C:\a.png"),
            ("win:C:/a.png", "C:/a.png"),
            (r"win:~\a.png", r"~\a.png"),
            ("win:~/a.png", "~/a.png"),
            ("win:~", "~"),
            ("win:/a.png", "/a.png"),
            (r"win:/dir/a\b.png", r"/dir/a\b.png"),
        ] {
            let (kind, rest) = parse_machine_path(text).unwrap_or_else(|_| panic!("{text} must parse"));
            assert!(matches!(kind, MachinePrefix::Machine(_)), "{text}");
            assert_eq!(rest, want_rest, "{text}");
        }
        let resp = parse_machine_path(r"wrk_abc123:C:\a.png").expect_err("workspace takes no drive rest");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // Share predicate table (any two-separator mix).
        for (rest, want) in [
            (r"\\host\share", true),
            ("/\\host", true),
            ("\\/host", true),
            ("//host", true),
            (r"\host", false),
            ("/host", false),
            ("~", false),
            ("", false),
        ] {
            assert_eq!(windows_share_rest(rest), want, "{rest:?}");
        }
        assert!(is_windows_drive_rest(r"C:\a.png"));
        assert!(is_windows_drive_rest("C:/a.png"));
        assert!(!is_windows_drive_rest("C:a.png"));
        assert!(!is_windows_drive_rest("/a.png"));
    }
}

/// Dial a stored machine over iroh: resolves the machine's stored
/// `reach` and, iff it carries an iroh entry (appended by
/// `machine_add` when this home's endpoint bound), opens one
/// carrier bi-stream to the join `home` endpoint id
/// (`crate::machine_iroh::dial_reach`; records minted here share this
/// home, so that id is this node's own). `None` for unknown machines,
/// url-only reach, or a failed dial. The inbound serve side is
/// `tunnel_ws::spawn_machine_iroh_serve`; this remains the bounded
/// dial entry only — no HTTP surface.
#[allow(dead_code)]
pub(crate) async fn dial_machine_by_reach(name: &str) -> Option<(crate::machine_iroh::SendStream, crate::machine_iroh::RecvStream)> {
    let reach = machine_store().get_record(name)?.reach;
    crate::machine_iroh::dial_reach(&reach, crate::machine_iroh::home_endpoint_id()).await
}

/// `experimental.machines` resolution (config.rs `resolve_feature_flags` is
/// not exposed for this key): OPENCODE_FLAGS explicit/all, then config
/// `experimental.machines`/`all_flags` (dir chain, then global file), then
/// channel default (dev/local/unset on). `pub(crate)` for the `main.rs`
/// startup gate of the Iroh serve loop (same flag as the WS link route).
pub(crate) fn machines_enabled(directory: &str) -> bool {
    if let Ok(flags) = std::env::var("OPENCODE_FLAGS") {
        let (mut explicit, mut all) = (None::<bool>, false);
        for item in flags.split(',') {
            match item.trim() {
                "machines" => explicit = Some(true),
                "-machines" => explicit = Some(false),
                "all" => all = true,
                "-all" => all = false,
                _ => {}
            }
        }
        if let Some(v) = explicit {
            return v;
        }
        if all {
            return true;
        }
    }
    let raw = dir_config_shared(directory);
    if let Some(v) = raw.pointer("/experimental/machines").and_then(|v| v.as_bool()) {
        return v;
    }
    if raw.pointer("/experimental/all_flags").and_then(|v| v.as_bool()) == Some(true) {
        return true;
    }
    let global_file = pick_global_config_file();
    if let Ok(text) = std::fs::read_to_string(&global_file) {
        let config_dir = std::path::Path::new(&global_file)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let parsed = crate::config::parse_config_text(&text, config_dir);
        if let Some(v) = parsed.pointer("/experimental/machines").and_then(|v| v.as_bool()) {
            return v;
        }
        if parsed.pointer("/experimental/all_flags").and_then(|v| v.as_bool()) == Some(true) {
            return true;
        }
    }
    let channel = crate::types::env_var_compat("OPENCODE_RUST_CHANNEL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("RUST_SHIM_CHANNEL").ok().filter(|v| !v.trim().is_empty()));
    match channel {
        None => true,
        Some(c) => matches!(c.trim(), "local" | "dev"),
    }
}

pub(crate) fn machines_gate(s: &crate::AppState) -> Option<axum::response::Response> {
    if machines_enabled(&s.directory) {
        None
    } else {
        Some(err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Machines are disabled; enable experimental.machines", Vec::new()),
        ))
    }
}

/// First non-empty server-password env var; empty/unset = no password
/// (deliberately no heap shim `"secret"` default here).
pub(crate) fn server_password() -> Option<String> {
    for var in ["OPENCODE_PASSWORD", "OPENCODE_SERVER_PASSWORD", "OPENCODE_RUST_PASSWORD"] {
        if let Ok(pw) = std::env::var(var) {
            return if pw.is_empty() { None } else { Some(pw) };
        }
    }
    None
}

/// Machine-management auth gate: when a server password is configured
/// (any `server_password` env var), require `Basic opencode:<password>`
/// or a signed session token as `<password>` (`credential_authorized`
/// parity with `src/main.rs`). No password configured -> open.
/// Checked before `machines_gate` (auth precedes the flag gate).
pub(crate) fn machines_auth_gate(_s: &crate::AppState, headers: &HeaderMap) -> Option<axum::response::Response> {
    let password = server_password()?;
    if basic_auth_matches(headers, &password) {
        return None;
    }
    let paired = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Basic ").or_else(|| h.strip_prefix("basic ")))
        .and_then(|enc| base64_decode(enc.trim()))
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|decoded| decoded.split_once(':').map(|(u, p)| (u.to_owned(), p.to_owned())))
        .is_some_and(|(u, p)| u == "opencode" && crate::pairing::verify_session(&p, &password));
    if paired {
        None
    } else {
        Some(err_status(
            StatusCode::UNAUTHORIZED,
            crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
        ))
    }
}

pub(crate) fn valid_machine_name(name: &str) -> bool {
    if name == "local" || !(2..=63).contains(&name.len()) {
        return false;
    }
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase()) && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub(crate) fn valid_workspace_prefix(prefix: &str) -> bool {
    prefix
        .strip_prefix("wrk_")
        .is_some_and(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

/// Upstream driver `atLeast`: numeric `major.minor.patch`
/// comparison; a version that does not parse as three safe
/// integers is never at least the minimum.
pub(crate) fn machine_version_at_least(version: &str, minimum: &str) -> bool {
    fn parse3(v: &str) -> Option<(i64, i64, i64)> {
        let mut parts = v.split('.');
        let nums: Option<Vec<i64>> = (0..3).map(|_| parts.next().and_then(|p| p.parse::<i64>().ok())).collect();
        match (nums, parts.next()) {
            (Some(nums), None) => Some((nums[0], nums[1], nums[2])),
            _ => None,
        }
    }
    match (parse3(version), parse3(minimum)) {
        (Some(left), Some(right)) => left >= right,
        _ => false,
    }
}

pub(crate) fn valid_machine_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && (p.len() == 1 || !p.starts_with('0')) && p.chars().all(|c| c.is_ascii_digit()))
}

pub(crate) fn base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b[2] & 63) as usize] as char);
        }
    }
    out
}

pub(crate) fn machine_not_found(name: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "MachineNotFoundError",
            &format!("No machine named \"{name}\"."),
            vec![("machine", json!(name))],
        ),
    )
}

/// The machine list entries (`[{id, status}]`, sorted by name) shared
/// by the HTTP list route and the `machine_list` agent tool
/// (round46 P3): one data path, statuses including online (hello
/// overlay + live Iroh route freshness), incompatible (refusal),
/// offline (paired, no connection) and unpaired (known, never joined).
#[must_use]
pub(crate) fn machine_list_data() -> Vec<Value> {
    machine_store()
        .snapshot_records()
        .into_iter()
        .map(|rec| {
            // Iroh route freshness: override the accept-time snapshot
            // with the live conn's current selected path when the
            // connection is still registered.
            let fresh_route = rec.live_socket.and_then(crate::tunnel_ws::iroh_conn_paths);
            let status = match &rec.online_status {
                Some(online) => machine_route_overlay(online, fresh_route),
                None => rec.status_wire(),
            };
            json!({"id": rec.name, "status": status})
        })
        .collect()
}

pub(crate) async fn machine_list(State(s): State<crate::AppState>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    Json(json!({"data": machine_list_data()})).into_response()
}

pub(crate) async fn machine_add(State(s): State<crate::AppState>, headers: HeaderMap, body: axum::body::Bytes) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return bad_request("request body must be a JSON object"),
    };
    let obj = parsed.as_object().unwrap();
    for key in obj.keys() {
        if !matches!(key.as_str(), "name" | "reach" | "replace") {
            return bad_request(&format!("unknown field: {key}"));
        }
    }
    let Some(name) = obj.get("name").and_then(|v| v.as_str()).map(str::to_owned) else {
        return bad_request("name is required and must be a string");
    };
    let Some(reach) = obj.get("reach") else {
        return bad_request("reach is required");
    };
    let Some(reach_arr) = reach.as_array() else {
        return bad_request("reach must be an array");
    };
    for item in reach_arr {
        let ok = item.as_object().is_some_and(|o| {
            o.len() == 2 && o.get("type").and_then(|v| v.as_str()) == Some("url") && o.get("url").and_then(|v| v.as_str()).is_some()
        });
        if !ok {
            return bad_request("reach items must be {type: \"url\", url: string}");
        }
    }
    let replace = match obj.get("replace") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return bad_request("replace must be a boolean"),
    };
    if !valid_machine_name(&name) {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!(
                    "\"{name}\" is not a machine name. Use lowercase letters, digits and hyphens, starting with a letter, 2 to 63 characters, and not \"local\"."
                ),
                vec![("kind", json!("invalid_name")), ("field", json!("name"))],
            ),
        );
    }
    // Already paired (upstream `Machines.invite`): a second invite
    // for a joined machine conflicts unless `replace` re-pairs it —
    // no fresh secret is stored, so the live pairing is untouched.
    // The store enforces the same rule atomically; this early check
    // keeps the pre-bind ordering.
    if !replace && machine_store().worker_key(&name).is_some_and(|key| key.is_some()) {
        return err_status(
            StatusCode::CONFLICT,
            crate::types::err_body(
                "ConflictError",
                &format!("\"{name}\" is already paired. Use replace to pair it again."),
                vec![("resource", json!(name))],
            ),
        )
        .into_response();
    }
    // Iroh reach append (upstream `handlers/machine.ts:684-688`:
    // validate payload reach → maybe-bind → append
    // `{type:"iroh"}` after caller URLs → join-length recheck below).
    // Record this directory's `experimental.machine_relays` before the
    // first bind attempt (idempotent; ignored once bound) so the
    // endpoint preset and the appended entry agree — the entry gains
    // `"relays":[…]` only under a non-empty custom config. The append
    // happens only when this node's home endpoint binds (bounded
    // wait); bind failure/timeout keeps the WS-only reach, upstream's
    // fallback. The appended list is what the join carries, what the
    // store keeps, and what the response returns.
    let mut reach_with_iroh = reach_arr.clone();
    let bound = if s.workerd.is_some() {
        false
    } else {
        crate::machine_iroh::init_home_relays(&s.directory);
        // The endpoint serves lazily now; minting the first invite is what
        // starts the inbound accept loop (idempotent; no-op once spawned).
        crate::tunnel_ws::spawn_machine_iroh_serve();
        tokio::time::timeout(std::time::Duration::from_secs(5), crate::machine_iroh::home_endpoint())
            .await
            .ok()
            .flatten()
            .is_some()
    };
    if bound {
        reach_with_iroh.push(crate::machine_iroh::iroh_reach_entry());
    }
    // One canonical invite path through the unified store: generates the
    // 32-byte secret, canonical join payload (persistent home key) and
    // records reach/expiry/pairing fields on the shared record.
    match machine_store().invite_at(&name, &reach_with_iroh, replace, crate::types::now_ms()) {
        Ok(invite) => Json(json!({"data": invite})).into_response(),
        Err(kind) if kind == crate::machine::ERR_ALREADY_PAIRED => err_status(
            StatusCode::CONFLICT,
            crate::types::err_body(
                "ConflictError",
                &format!("\"{name}\" is already paired. Use replace to pair it again."),
                vec![("resource", json!(name))],
            ),
        )
        .into_response(),
        Err(kind) if kind == crate::machine::ERR_JOIN_TOO_LONG => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                "\"reach\" join string exceeds 4096 characters",
                vec![("kind", json!("join_too_long")), ("field", json!("reach"))],
            ),
        )
        .into_response(),
        Err(kind) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!("invalid machine invite request: {kind}"),
                vec![("field", json!("reach"))],
            ),
        )
        .into_response(),
    }
}

/// Upstream registers no GET on `/api/experimental/machine/{name}`
/// (spec: DELETE + POST update only); without this handler axum's
/// template match answers 405 where upstream answers a bare 404.
pub(crate) async fn machine_name_get_no_route() -> StatusCode {
    StatusCode::NOT_FOUND
}

/// Record-before-close step of machine removal (round45 P2,
/// upstream `Machines.remove` `:514-522`): take this machine's
/// peer links out of the pair map, record each survivor's link
/// ended (queued for replay if the survivor is away), forget
/// forwards involving the machine and the machine's own ended
/// queue (`endedLinks.delete(machine)`, `:510`). The handler
/// then deletes the record, closes the removed machine's socket,
/// and runs the best-effort survivor closes (`endLinks`,
/// upstream `ensuring` `:522`) — recording strictly precedes
/// every close/unlink frame.
pub(crate) fn machine_removed_record_ended_links(name: &str) -> Vec<(String, String)> {
    let ending = crate::machine_driver::take_peer_links_for_machine(name);
    for (survivor, link) in &ending {
        crate::machine_driver::record_ended_link(survivor, link);
    }
    crate::machine_driver::forget_peer_forwards_for_machine(name);
    crate::machine_driver::forget_ended_links_for_machine(name);
    ending
}

pub(crate) async fn machine_remove(State(s): State<crate::AppState>, Path(name): Path<String>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    // Record ended links for survivors BEFORE closing/unlinking
    // anything (upstream :514-515 records inside the lock; the
    // closes run after, `ensuring endLinks` :522).
    let ending = machine_removed_record_ended_links(&name);
    let existed = machine_store().remove(&name);
    if existed {
        // Removal ends the machine and its live link at once
        // (upstream `Machines.remove`): bare 1008 close. The
        // survivor's peer close is best-effort and bounded
        // (`PEER_CLOSE_WAIT`); answers forget the ended link,
        // silence leaves it queued for reconnect replay.
        let _ = crate::tunnel_ws::close_live_machine_socket(&name);
        crate::machine_driver::end_peer_links(&ending).await;
        StatusCode::NO_CONTENT.into_response()
    } else {
        machine_not_found(&name)
    }
}

pub(crate) async fn machine_update(
    State(s): State<crate::AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let parsed: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return bad_request("request body must be a JSON object"),
        }
    };
    for key in parsed.as_object().unwrap().keys() {
        if !matches!(key.as_str(), "version" | "mode") {
            return bad_request(&format!("unknown field: {key}"));
        }
    }
    let mode_ok = match parsed.get("mode") {
        None | Some(Value::Null) => true,
        Some(Value::String(m)) => matches!(m.as_str(), "drain" | "force"),
        Some(_) => false,
    };
    if !mode_ok {
        return bad_request("mode must be one of: drain, force");
    }
    if !machine_registered(&name) {
        return machine_not_found(&name);
    }
    if let Some(version) = parsed.get("version").filter(|v| !v.is_null()) {
        let Some(version) = version.as_str() else {
            return bad_request("version must be a string");
        };
        if !valid_machine_version(version) {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body(
                    "InvalidRequestError",
                    &format!("\"{version}\" is not a valid version. Use MAJOR.MINOR.PATCH."),
                    vec![("kind", json!("invalid_version")), ("field", json!("version"))],
                ),
            );
        }
    }
    // No live link: the offline 503 (`NotSent`), worded by why
    // there is no connection (upstream handler + `describeRefusal`).
    let Some(hello) = crate::tunnel_ws::live_machine_hello(&name) else {
        let refusal = machine_store().get_record(&name).and_then(|rec| rec.refusal);
        let message = match refusal {
            Some(reason) if reason.get("type").and_then(Value::as_str) == Some("protocol-mismatch") => {
                let worker = reason.pointer("/worker").map(Value::to_string).unwrap_or_default();
                #[allow(clippy::cast_possible_truncation)] // protocol ints are small
                let worker_num = reason.pointer("/worker").and_then(Value::as_f64).unwrap_or(0.0) as i64;
                let hint = if worker_num < crate::tunnel_ws::LINK_PROTOCOL_MIN {
                    "update opencode-worker on that machine"
                } else {
                    "update OpenCode on this server"
                };
                format!(
                    "{name} is offline: worker speaks protocol {worker}, this server needs {}; {hint}",
                    crate::tunnel_ws::LINK_PROTOCOL_MIN
                )
            }
            Some(_) => {
                format!("{name} is offline: worker sent a first message this server can't read; update opencode-worker on that machine")
            }
            None => format!("{name} is offline; its worker updates once it reconnects and is asked again."),
        };
        return err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body("ServiceUnavailableError", &message, vec![("service", json!(name))]),
        )
        .into_response();
    };
    // Live link without a hello version predates remote updates
    // (driver `update`): 409 without sending anything, link kept.
    let Some(hello_version) = hello.version.clone() else {
        return err_status(
            StatusCode::CONFLICT,
            crate::types::err_body(
                "ConflictError",
                &format!(
                    "{name}'s worker did not update: worker predates remote updates; update opencode-worker on that machine manually once"
                ),
                vec![("resource", json!(name))],
            ),
        )
        .into_response();
    };
    let requested = parsed.get("version").and_then(Value::as_str).map(str::to_owned);
    // No version asked and already current: `up-to-date` at once,
    // without asking the worker (driver `update`).
    if requested.is_none() && machine_version_at_least(&hello_version, crate::tunnel_ws::LINK_WORKER_VERSION) {
        return Json(json!({"data": {"machine": name, "version": hello_version, "state": "up-to-date"}})).into_response();
    }
    let version = requested.unwrap_or_else(|| crate::tunnel_ws::LINK_WORKER_VERSION.to_owned());
    let mode = parsed.get("mode").and_then(Value::as_str).unwrap_or("drain");
    match crate::tunnel_ws::request_machine_update(&name, &version, mode).await {
        Ok(answer) => {
            if answer.get("ok").and_then(Value::as_bool) != Some(true) {
                let detail = answer
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| answer.get("reason").and_then(Value::as_str))
                    .unwrap_or("refused");
                return err_status(
                    StatusCode::CONFLICT,
                    crate::types::err_body(
                        "ConflictError",
                        &format!("{name}'s worker did not update: {detail}"),
                        vec![("resource", json!(name))],
                    ),
                )
                .into_response();
            }
            let mut data = json!({
                "machine": name,
                "version": version,
                "state": answer.get("state").and_then(Value::as_str).unwrap_or("downloading"),
            });
            if let Some(map) = data.as_object_mut() {
                if let Some(n) = answer.get("runningProcesses").and_then(Value::as_u64) {
                    map.insert("runningProcesses".to_owned(), json!(n));
                }
                if let Some(n) = answer.get("activeForwards").and_then(Value::as_u64) {
                    map.insert("activeForwards".to_owned(), json!(n));
                }
            }
            Json(json!({"data": data})).into_response()
        }
        Err(crate::tunnel_ws::MachineUpdateError::Lost) => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                &format!("Lost connection to {name}; the update may or may not have started."),
                vec![("service", json!(name))],
            ),
        )
        .into_response(),
        Err(crate::tunnel_ws::MachineUpdateError::Timeout) => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                &format!(
                    "{name}'s worker did not answer the update within {} seconds.",
                    crate::tunnel_ws::LINK_UPDATE_DEADLINE_SECS
                ),
                vec![("service", json!(name))],
            ),
        )
        .into_response(),
    }
}

// --- machine workspaces (disk registry in `src/machine_workspace.rs`) ---

pub(crate) fn machine_workspace_response(status: u16, value: Value) -> axum::response::Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(value)).into_response()
}

pub(crate) async fn machine_workspace_list(State(s): State<crate::AppState>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let (status, list) = crate::machine_workspace::global().list();
    machine_workspace_response(status, json!({"data": list}))
}

pub(crate) async fn machine_workspace_create(
    State(s): State<crate::AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    // A malformed body is a non-object value: the registry answers it with
    // the same 400 InvalidRequestError as a JSON-typed wrong shape.
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (status, value) = crate::machine_workspace::global().create(&parsed);
    if status == 200 {
        // workerd profile: a newly attached workspace arms the DO idle
        // suspension alarm (20 minutes; W7, workerd.test.ts:164).
        if let Some(profile) = &s.workerd
            && let Some(id) = value.get("id").and_then(Value::as_str)
            && let Err(err) = profile.touch_workspace_idle(id, crate::types::now_ms())
        {
            tracing::warn!(workspace = id, error = %err, "workerd workspace idle schedule failed");
        }
        machine_workspace_response(status, json!({"data": value}))
    } else {
        machine_workspace_response(status, value)
    }
}

pub(crate) async fn machine_workspace_get(
    State(s): State<crate::AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(resp) = machines_auth_gate(&s, &headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let (status, value) = crate::machine_workspace::global().get(&name);
    machine_workspace_response(status, value)
}

#[derive(Debug)]
pub(crate) enum MachinePrefix {
    Workspace(String),
    Machine(String),
}

pub(crate) fn machine_path_invalid(text: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body(
            "InvalidRequestError",
            &format!("Not a machine path: {text:?}. Write <machine>:/… or <machine>:~/…"),
            vec![("field", json!("path"))],
        ),
    )
}

/// Whether a machine rest starts with two separators in any mix
/// (`\\`, `\/`, `/\`, `//`): a Windows network share or device path
/// (`\\server\share`, `\\?\…`, `\\.\…`) — upstream
/// `EnvironmentPath.resolvePrefixed` `rejectWindowsShare` regex
/// (`environment/path.ts`) as the server's file routes apply it
/// (`handlers/machine.ts` `locate`).
pub(crate) fn windows_share_rest(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    bytes.len() >= 2 && matches!(bytes[..2], [b'/', b'/'] | [b'/', b'\\'] | [b'\\', b'/'] | [b'\\', b'\\'])
}

/// Upstream `WindowsShareNotAllowed` → `InvalidRequestError{field:"path"}`
/// (`machine-routes.test.ts` "refuses Windows network shares and device
/// paths with 400 before asking the machine").
pub(crate) fn machine_windows_share_invalid(text: &str, machine: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body(
            "InvalidRequestError",
            &format!("Windows network shares and device paths are not read on machines: {text:?}. Write {machine}:C:\\… or {machine}:~/…"),
            vec![("field", json!("path"))],
        ),
    )
}

/// Windows drive-absolute rest (`C:\…`, `C:/…`): upstream machine parse
/// rootedness (`[A-Za-z]:[\\/]`); a bare drive (`C:sub`) stays refused.
pub(crate) fn is_windows_drive_rest(rest: &str) -> bool {
    rest.len() >= 3 && rest.as_bytes()[0].is_ascii_alphabetic() && rest.as_bytes()[1] == b':' && matches!(rest.as_bytes()[2], b'/' | b'\\')
}

pub(crate) fn parse_machine_path(text: &str) -> Result<(MachinePrefix, String), axum::response::Response> {
    if text.contains('\0') {
        return Err(machine_path_invalid(text));
    }
    let Some((prefix, rest)) = text.split_once(':') else {
        return Err(machine_path_invalid(text));
    };
    if prefix.len() < 2 || rest.starts_with("//") {
        return Err(machine_path_invalid(text));
    }
    let kind = if valid_workspace_prefix(prefix) {
        MachinePrefix::Workspace(prefix.to_owned())
    } else if valid_machine_name(prefix) {
        MachinePrefix::Machine(prefix.to_owned())
    } else {
        return Err(machine_path_invalid(text));
    };
    // Share/device rests are refused with upstream's specific 400
    // before the machine is ever asked. (`//` stays on the generic
    // parse refusal above, exactly as upstream
    // `EnvironmentPath.parse` rejects it before `resolvePrefixed`
    // runs.) Machine prefixes only: a workspace sandbox resolves
    // rests by POSIX rules upstream, where the share check never
    // fires.
    if matches!(kind, MachinePrefix::Machine(_)) && windows_share_rest(rest) {
        return Err(machine_windows_share_invalid(text, prefix));
    }
    let drive_ok = matches!(kind, MachinePrefix::Machine(_)) && is_windows_drive_rest(rest);
    if !(rest.starts_with('/') || rest.starts_with('~') || drive_ok) {
        return Err(machine_path_invalid(text));
    }
    Ok((kind, rest.to_owned()))
}

/// Spec form is `?path=<machine>:<rest>`; also accept `?machine=&path=<rest>`.
pub(crate) fn machine_path_text(q: &HashMap<String, String>) -> Option<String> {
    let path = q.get("path")?;
    if let Some(machine) = q.get("machine") {
        if path.starts_with('/') || path.starts_with('~') {
            return Some(format!("{machine}:{path}"));
        }
    }
    Some(path.clone())
}

pub(crate) fn machine_resolve(
    s: &crate::AppState,
    kind: &MachinePrefix,
    rest: &str,
    text: &str,
) -> Result<(String, PathBuf), axum::response::Response> {
    let prefix_name = match kind {
        MachinePrefix::Workspace(workspace) => {
            return match crate::machine_workspace::global().resolve(&workspace, rest) {
                Ok(target) => Ok((workspace.to_string(), target)),
                Err((status, body)) => Err(err_status(
                    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    body,
                )),
            };
        }
        MachinePrefix::Machine(name) => name.clone(),
    };
    if !machine_registered(&prefix_name) {
        return Err(machine_not_found(&prefix_name));
    }
    let home = base_path(&s.directory);
    let abs = if rest == "~" {
        home.clone()
    } else if let Some(joined) = rest.strip_prefix("~/") {
        home.join(joined)
    } else if rest.starts_with('/') {
        PathBuf::from(rest)
    } else {
        home.join(rest)
    };
    let target = match confine(&s.directory, &abs.display().to_string()) {
        Ok(p) => p,
        Err(_) => return Err(file_not_found(text)),
    };
    Ok((prefix_name, target))
}

/// Upstream `FILE_TICKET_TTL_SECONDS` (server/src/auth.ts).
pub(crate) const MACHINE_FILE_TICKET_TTL_SECONDS: i64 = 3600;

/// Signature-domain separation label (upstream `FILE_TICKET_KEY`).
pub(crate) const MACHINE_FILE_TICKET_KEY: &[u8] = b"opencode-machine-file-v1";

pub(crate) fn machine_file_hmac(key: &[u8], payload: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(payload);
    mac.finalize().into_bytes().into()
}

/// Upstream `ServerAuth.sign`: `HMAC(key = HMAC(password, label), payload)`,
/// base64url without padding.
pub(crate) fn machine_file_sign(password: &str, expires: &str, path: &str) -> String {
    let key = machine_file_hmac(password.as_bytes(), MACHINE_FILE_TICKET_KEY);
    let payload = format!("{expires}\n{path}");
    base64url(&machine_file_hmac(&key, payload.as_bytes()))
}

/// Constant-time byte comparison (length is not secret: both HMAC outputs are
/// fixed-size base64url text).
pub(crate) fn machine_file_ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// Stateless upstream ticket `<expires-seconds>.<mac>` plus the expiry in
/// milliseconds for the response body (`expires * 1000`).
pub(crate) fn machine_file_ticket_mint(password: &str, path: &str, now_ms: i64) -> (String, i64) {
    let expires = now_ms / 1000 + MACHINE_FILE_TICKET_TTL_SECONDS;
    let stamp = expires.to_string();
    let ticket = format!("{stamp}.{}", machine_file_sign(password, &stamp, path));
    (ticket, expires * 1000)
}

/// Upstream `verifyFileTicket`: exactly two dot parts, digit-only expiry,
/// constant-time signature, `expiry * 1000 > now`, and the HMAC binds the
/// exact path text. Password rotation revokes every outstanding ticket.
pub(crate) fn machine_ticket_valid(ticket: &str, path: &str, password: &str, now_ms: i64) -> bool {
    let mut parts = ticket.split('.');
    let (Some(stamp), Some(mac), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if stamp.is_empty() || !stamp.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let expected = machine_file_sign(password, stamp, path);
    if !machine_file_ct_eq(mac.as_bytes(), expected.as_bytes()) {
        return false;
    }
    let Ok(expires) = stamp.parse::<i64>() else {
        return false;
    };
    expires.saturating_mul(1000) > now_ms
}

pub(crate) fn machine_serve_error(machine: &str, text: &str, e: &std::io::Error) -> axum::response::Response {
    let message = format!("{machine} could not serve {text}: {e}");
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", &message, Vec::new()),
        )
    } else {
        err_status(
            StatusCode::CONFLICT,
            crate::types::err_body("ConflictError", &message, vec![("resource", json!(text))]),
        )
    }
}

/// WHATWG `application/x-www-form-urlencoded` serializer (upstream
/// `new URLSearchParams({path, ticket})`, handlers/machine.ts
/// fileTicket): alphanumerics and `* - . _` verbatim, space -> `+`,
/// every other byte -> `%XX` (so `~` -> `%7E`). Distinct from
/// `percent_encode_component` (`encodeURIComponent` semantics, for
/// content headers): either encoding round-trips through the query
/// decoder, but the emitted ticket URL string must match upstream.
pub(crate) fn form_urlencode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b' ' => out.push('+'),
            b if b.is_ascii_alphanumeric() || matches!(b, b'*' | b'-' | b'.' | b'_') => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub(crate) async fn machine_file_ticket(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let mut text = machine_path_text(&q);
    if text.is_none() && !body.is_empty() {
        if let Ok(value) = serde_json::from_slice::<Value>(&body) {
            if let Some(path) = value.get("path").and_then(|v| v.as_str()) {
                text = Some(match value.get("machine").and_then(|v| v.as_str()) {
                    Some(machine) if path.starts_with('/') || path.starts_with('~') => format!("{machine}:{path}"),
                    _ => path.to_owned(),
                });
            }
        }
    }
    let Some(text) = text else {
        return bad_request("path is required and must be a string");
    };
    if let Err(resp) = parse_machine_path(&text) {
        return resp;
    }
    let mut url = format!("/api/experimental/machine/file/read?path={}", form_urlencode_component(&text));
    if let Some(password) = server_password() {
        let (ticket, expires) = machine_file_ticket_mint(&password, &text, crate::types::now_ms());
        url.push_str(&format!("&ticket={}", form_urlencode_component(&ticket)));
        return Json(json!({"data": {"url": url, "expires": expires}})).into_response();
    }
    Json(json!({"data": {"url": url}})).into_response()
}

/// The worker-side absolute path for a `<machine>:<rest>` file path
/// (round42 F3): `~`/`~/...` expand against the live hello's `home`
/// (`driver.ts:1051`); absolute rests pass through verbatim. `None`
/// when no live hello is known (caller keeps the local alias path).
pub(crate) fn machine_worker_path(name: &str, rest: &str) -> Option<String> {
    let home = crate::tunnel_ws::live_machine_hello(name)?.home;
    if rest == "~" {
        Some(home)
    } else if let Some(joined) = rest.strip_prefix("~/") {
        let home = home.trim_end_matches('/');
        Some(format!("{home}/{joined}"))
    } else if let Some(joined) = rest.strip_prefix("~\\") {
        let home = home.trim_end_matches(['/', '\\']);
        Some(format!("{home}/{joined}"))
    } else if rest.starts_with('/') || is_windows_drive_rest(rest) {
        Some(rest.to_owned())
    } else {
        None
    }
}

/// §1.5 HTTP translation of a worker `FileError`
/// (`handlers/machine.ts:517-547` `fileErrors`): NotFound/WrongKind →
/// 404 `FileNotFoundError` (`{kind} not found: {text}`); transient
/// `Failed` → 503 offline; other `Failed` → 403 `ForbiddenError` when
/// the cause matches `/EACCES|EPERM|permission denied|access is denied/i`,
/// else 409 `ConflictError{resource:text}` — the same bodies the local
/// handlers emit (`file_not_found`, `machine_serve_error` shapes).
pub(crate) fn machine_worker_error(
    name: &str,
    text: &str,
    kind: &str,
    error: crate::machine_driver::FileError,
) -> axum::response::Response {
    use crate::machine_driver::FileError;
    match error {
        FileError::NotFound { .. } | FileError::WrongKind { .. } => err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("{kind} not found: {text}"),
                vec![("path", json!(text))],
            ),
        ),
        FileError::Failed { transient: true, .. } => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                &format!("machine {name} is offline"),
                vec![("service", json!(name))],
            ),
        )
        .into_response(),
        FileError::Failed { cause, .. } => {
            let message = format!("{name} could not serve {text}: {cause}");
            let lower = cause.to_ascii_lowercase();
            if lower.contains("eacces")
                || lower.contains("eperm")
                || lower.contains("permission denied")
                || lower.contains("access is denied")
            {
                err_status(
                    StatusCode::FORBIDDEN,
                    crate::types::err_body("ForbiddenError", &message, Vec::new()),
                )
            } else {
                err_status(
                    StatusCode::CONFLICT,
                    crate::types::err_body("ConflictError", &message, vec![("resource", json!(text))]),
                )
            }
            .into_response()
        }
    }
}

/// F3 reroute gate: the driver for `kind`'s machine when the prefix
/// is a machine name (not a workspace) with a live link.
pub(crate) fn machine_worker_driver(kind: &MachinePrefix) -> Option<(String, std::sync::Arc<crate::machine_driver::MachineDriver>)> {
    let MachinePrefix::Machine(name) = kind else {
        return None;
    };
    crate::machine_driver::live_driver(name).map(|driver| (name.clone(), driver))
}

/// Serve one worker `read` via the driver with upstream `serveFile`
/// semantics: a one-byte probe read establishes type/size/mtime and
/// catches refusals before headers, conditional validators answer 304,
/// and a valid `Range` reads only the requested slice and answers 206.
pub(crate) async fn machine_worker_file_read(
    driver: &std::sync::Arc<crate::machine_driver::MachineDriver>,
    name: &str,
    rest: &str,
    text: &str,
    headers: &HeaderMap,
) -> axum::response::Response {
    use crate::machine_driver::FsOutcome;
    let Some(path) = machine_worker_path(name, rest) else {
        return file_not_found(text);
    };
    // A one-byte read follows symlinks, checks the kind, and opens the
    // file, so refusals surface before any header is sent (upstream probe).
    let probe = driver
        .fs_call(crate::machine_wire::FileCall::Read {
            path: path.clone(),
            range: Some(crate::machine_wire::ReadRange { offset: 0, length: 1 }),
        })
        .await;
    let info = match probe {
        Ok(FsOutcome::Read { info, .. }) => info,
        Ok(_) => return file_not_found(text),
        Err(e) => return machine_worker_error(name, text, "File", e),
    };
    let size = info.size;
    let mtime_ms = info.mtime_ms.max(0.0) as i64;
    let etag = format!("W/\"{:x}-{:x}\"", size, mtime_ms);
    let mut validator_headers: Vec<(String, String)> = vec![
        ("cache-control".to_string(), "private, no-cache, no-transform".to_string()),
        ("etag".to_string(), etag.clone()),
    ];
    let last_modified = if mtime_ms > 0 { Some(format_http_date(mtime_ms)) } else { None };
    if let Some(lm) = &last_modified {
        validator_headers.push(("last-modified".to_string(), lm.clone()));
    }
    let not_modified = if let Some(inm) = header_str(headers, "if-none-match") {
        inm.split(',').any(|tag| tag.trim() == "*" || strip_weak(tag) == strip_weak(&etag))
    } else if let Some(ims) = header_str(headers, "if-modified-since") {
        match (&last_modified, parse_http_date(&ims)) {
            (Some(lm), Some(ims_ms)) => parse_http_date(lm).is_some_and(|lm_ms| lm_ms <= ims_ms),
            _ => false,
        }
    } else {
        false
    };
    if not_modified {
        let mut hs = validator_headers;
        hs.extend(download_headers(text));
        return bytes_response(StatusCode::NOT_MODIFIED, hs, Vec::new());
    }

    // Range is gated by If-Range just as upstream `serveFile`.
    let mut range: Option<(u64, u64)> = None;
    if let Some(range_header) = header_str(headers, "range") {
        let if_range_ok = match header_str(headers, "if-range") {
            None => true,
            Some(v) => {
                let t = v.trim_start();
                if t.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("w/")) || t.starts_with('"') {
                    strip_weak(&v) == strip_weak(&etag)
                } else {
                    match (&last_modified, parse_http_date(&v)) {
                        (Some(lm), Some(d)) => parse_http_date(lm) == Some(d),
                        _ => false,
                    }
                }
            }
        };
        if if_range_ok {
            match parse_byte_range(&range_header, size) {
                ByteRange::Range { start, end } => range = Some((start, end)),
                ByteRange::Unsatisfiable => {
                    return bytes_response(
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        vec![
                            ("accept-ranges".to_string(), "bytes".to_string()),
                            ("cache-control".to_string(), "private, no-store".to_string()),
                            ("content-range".to_string(), format!("bytes */{size}")),
                        ],
                        Vec::new(),
                    );
                }
                ByteRange::Undefined => {}
            }
        }
    }
    let (start, len) = match range {
        Some((st, en)) => (st, en - st + 1),
        None => (0, size),
    };
    let bytes = if len == 0 {
        Vec::new()
    } else {
        match driver
            .fs_call(crate::machine_wire::FileCall::Read {
                path,
                range: Some(crate::machine_wire::ReadRange {
                    offset: start,
                    length: len,
                }),
            })
            .await
        {
            Ok(FsOutcome::Read { info: read_info, bytes }) => {
                if read_info.size != info.size || read_info.mtime_ms != info.mtime_ms {
                    return err_status(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        crate::types::err_body("UnknownError", &format!("{text} changed while it was read"), Vec::new()),
                    );
                }
                bytes
            }
            Ok(_) => return file_not_found(text),
            Err(e) => return machine_worker_error(name, text, "File", e),
        }
    };
    let mut hs = validator_headers;
    hs.extend(download_headers(text));
    hs.push(("accept-ranges".to_string(), "bytes".to_string()));
    let status = if range.is_some() {
        let (st, en) = range.unwrap();
        hs.push(("content-range".to_string(), format!("bytes {st}-{en}/{size}")));
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    hs.push(("content-length".to_string(), len.to_string()));
    bytes_response(status, hs, bytes)
}

/// Serve one worker `list` via the driver (upstream
/// `handlers/machine.ts:613-634`): a symlink is probed with a zero-byte
/// read so it lists as what it points to; a dangling link or one whose
/// target the worker refuses is left out, while `wrong_kind` reports
/// the actual target type.
pub(crate) async fn machine_worker_file_list(
    driver: &std::sync::Arc<crate::machine_driver::MachineDriver>,
    name: &str,
    rest: &str,
    text: &str,
) -> axum::response::Response {
    use crate::machine_driver::{FileError, FsOutcome};
    use crate::machine_wire::{FileCall, FileType, ReadRange};
    let Some(path) = machine_worker_path(name, rest) else {
        return err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("Directory not found: {text}"),
                vec![("path", json!(text))],
            ),
        );
    };
    let outcome = driver.fs_call(FileCall::List { path: path.clone() }).await;
    let entries = match outcome {
        Ok(FsOutcome::List(entries)) => entries,
        Ok(_) => Vec::new(),
        Err(e) => return machine_worker_error(name, text, "Directory", e),
    };
    let base = path.trim_end_matches('/');
    let mut items: Vec<Value> = Vec::new();
    for entry in entries {
        let join = if base.is_empty() {
            format!("/{}", entry.name)
        } else {
            format!("{base}/{}", entry.name)
        };
        let entry_type = match entry.file_type {
            FileType::File => "file",
            FileType::Directory => "directory",
            FileType::Symlink => {
                let probe = driver
                    .fs_call(FileCall::Read {
                        path: join,
                        range: Some(ReadRange { offset: 0, length: 0 }),
                    })
                    .await;
                match probe {
                    Ok(FsOutcome::Read { info, .. }) => match info.file_type {
                        FileType::File => "file",
                        FileType::Directory => "directory",
                        FileType::Symlink | FileType::Other => continue,
                    },
                    Err(FileError::WrongKind { actual, .. }) => match actual {
                        FileType::File => "file",
                        FileType::Directory => "directory",
                        FileType::Symlink | FileType::Other => continue,
                    },
                    Err(FileError::NotFound { .. }) => continue,
                    Err(FileError::Failed { transient: false, .. }) => continue,
                    Err(e @ FileError::Failed { transient: true, .. }) => {
                        return machine_worker_error(name, text, "Directory", e);
                    }
                    Ok(_) => continue,
                }
            }
            FileType::Other => continue,
        };
        items.push(json!({
            "path": format!("{name}:{base}/{}", entry.name),
            "type": entry_type,
            "_dir": entry_type == "directory",
        }));
    }
    items.sort_by(|a, b| {
        let a_dir = a.get("_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        let b_dir = b.get("_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        let a_path = a.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let b_path = b.get("path").and_then(|v| v.as_str()).unwrap_or("");
        (!a_dir).cmp(&(!b_dir)).then_with(|| a_path.cmp(b_path))
    });
    for entry in &mut items {
        if let Some(obj) = entry.as_object_mut() {
            obj.remove("_dir");
        }
    }
    Json(json!({"data": items})).into_response()
}

pub(crate) async fn machine_file_read(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let Some(text) = machine_path_text(&q) else {
        return bad_request("path is required and must be a string");
    };
    // Ticket/auth first (upstream order), then flag gate and parse.
    // An empty `ticket=` counts as absent, so Basic credentials still serve.
    if let Some(password) = server_password() {
        if let Some(ticket) = q.get("ticket").filter(|t| !t.is_empty()) {
            if !machine_ticket_valid(ticket, &text, &password, crate::types::now_ms()) {
                return err_status(
                    StatusCode::UNAUTHORIZED,
                    crate::types::err_body(
                        "UnauthorizedError",
                        "File ticket is invalid, expired or for another path",
                        Vec::new(),
                    ),
                );
            }
        } else if !basic_auth_matches(&headers, &password) {
            return err_status(
                StatusCode::UNAUTHORIZED,
                crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
            );
        }
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let (kind, rest) = match parse_machine_path(&text) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    // F3: a bound+online machine's file is served by its worker over
    // the driver (ticket gate above already applied, exactly as
    // before); offline/unbound keeps the local-alias behavior below.
    if let Some((name, driver)) = machine_worker_driver(&kind) {
        return machine_worker_file_read(&driver, &name, &rest, &text, &headers).await;
    }
    let (machine, target) = match machine_resolve(&s, &kind, &rest, &text) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match std::fs::File::open(&target) {
        Ok(file) => drop(file),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return machine_serve_error(&machine, &text, &e),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return file_not_found(&text),
        Err(e) => return machine_serve_error(&machine, &text, &e),
    }
    serve_file(&target, &text, &headers, &Method::GET)
}

pub(crate) async fn machine_file_list(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    if let Some(password) = server_password() {
        if !basic_auth_matches(&headers, &password) {
            return err_status(
                StatusCode::UNAUTHORIZED,
                crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
            );
        }
    }
    let Some(text) = machine_path_text(&q) else {
        return bad_request("path is required and must be a string");
    };
    let (kind, rest) = match parse_machine_path(&text) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    // F3: live worker serves the listing over the driver; offline /
    // unbound keeps the local-alias behavior below.
    if let Some((name, driver)) = machine_worker_driver(&kind) {
        return machine_worker_file_list(&driver, &name, &rest, &text).await;
    }
    let (machine, target) = match machine_resolve(&s, &kind, &rest, &text) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let dir_not_found = || {
        err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("Directory not found: {text}"),
                vec![("path", json!(text))],
            ),
        )
    };
    match std::fs::metadata(&target) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return dir_not_found(),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return machine_serve_error(&machine, &text, &e),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return dir_not_found(),
        Err(e) => return machine_serve_error(&machine, &text, &e),
    }
    let read_dir = match std::fs::read_dir(&target) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return machine_serve_error(&machine, &text, &e),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return dir_not_found(),
        Err(e) => return machine_serve_error(&machine, &text, &e),
    };
    let mut entries: Vec<Value> = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        let symlink_meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let meta = if symlink_meta.file_type().is_symlink() {
            match std::fs::metadata(&path) {
                Ok(meta) => meta,
                Err(_) => continue,
            }
        } else {
            symlink_meta
        };
        let entry_type = if meta.is_dir() {
            "directory"
        } else if meta.is_file() {
            "file"
        } else {
            continue;
        };
        entries.push(json!({
            "path": format!("{machine}:{}", path.display()),
            "type": entry_type,
            "_dir": meta.is_dir(),
        }));
    }
    entries.sort_by(|a, b| {
        let a_dir = a.get("_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        let b_dir = b.get("_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        let a_path = a.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let b_path = b.get("path").and_then(|v| v.as_str()).unwrap_or("");
        (!a_dir).cmp(&(!b_dir)).then_with(|| a_path.cmp(b_path))
    });
    for entry in &mut entries {
        if let Some(obj) = entry.as_object_mut() {
            obj.remove("_dir");
        }
    }
    Json(json!({"data": entries})).into_response()
}

/// Lenient base64 for the write body's `bytes` field: standard
/// alphabet via [`base64_decode`], also accepting the base64url
/// alphabet (`-`/`_`) a JSON shim may emit instead.
pub(crate) fn machine_write_bytes_decode(text: &str) -> Option<Vec<u8>> {
    let translated: String = text
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    base64_decode(&translated)
}

/// `POST /api/experimental/machine/file/write` (r44 blocker 1):
/// Rust-only bridge endpoint — upstream has NO HTTP file-write
/// route (`handlers/machine.ts` serves ticket/read/list only;
/// `files.write` is the in-process `Machines.get().files` surface),
/// so the machine-iroh shim proxies that surface here. Shape
/// mirrors the read/list routes: the machine path as
/// `?path=<machine>:<rest>` (or a JSON body `path`, optionally
/// split `machine` + `/absolute|~/…` path) and the bytes as a
/// JSON `{"bytes": "<base64>"}` body (a non-JSON body is taken as
/// the raw bytes). Ticket/auth gating is exactly
/// `machine_file_read`'s (stateless `?ticket=` for the exact path
/// text, else Basic; both 401s verbatim), then the machines flag
/// gate. A live machine's write goes over the driver
/// (`fs_call(FileCall::Write)`, whose `MAX_MESSAGE` precheck bounds
/// the size); §1.5 errors map via [`machine_worker_error`] exactly
/// as read/list (write-class refusals never surface as
/// NotFound/WrongKind — the driver maps them to `Failed`). No
/// local-alias fallback for machines: registered-but-offline is
/// the 503 offline body, an unknown name the 404
/// `MachineNotFoundError`. Workspace paths keep the read/list
/// local confined behaviour (the workspace registry is local
/// disk), writing via `machine_resolve` + `fs::write`.
/// Success is `200 {"data": null}` (the void write result).
pub(crate) async fn machine_file_write(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    // Body first only to locate the path text (the ticket HMAC
    // binds it) and the bytes; auth/gate/parse order below then
    // mirrors `machine_file_read` exactly.
    let parsed = serde_json::from_slice::<Value>(&body).ok().filter(|v| v.is_object());
    let body_text = parsed.as_ref().and_then(|v| {
        let path = v.get("path").and_then(Value::as_str)?;
        Some(match v.get("machine").and_then(Value::as_str) {
            Some(machine) if path.starts_with('/') || path.starts_with('~') => format!("{machine}:{path}"),
            _ => path.to_owned(),
        })
    });
    let bytes: Result<Vec<u8>, &'static str> = if let Some(obj) = &parsed {
        match obj.get("bytes") {
            Some(Value::String(text)) => machine_write_bytes_decode(text).ok_or("bytes must be a base64 string"),
            Some(_) => Err("bytes must be a base64 string"),
            None => Err("bytes is required and must be a base64 string"),
        }
    } else {
        Ok(body.to_vec())
    };
    let Some(text) = machine_path_text(&q).or(body_text) else {
        return bad_request("path is required and must be a string");
    };
    // Ticket/auth first (upstream read order), then flag gate. An empty
    // `ticket=` counts as absent, so Basic credentials still serve.
    if let Some(password) = server_password() {
        if let Some(ticket) = q.get("ticket").filter(|t| !t.is_empty()) {
            if !machine_ticket_valid(ticket, &text, &password, crate::types::now_ms()) {
                return err_status(
                    StatusCode::UNAUTHORIZED,
                    crate::types::err_body(
                        "UnauthorizedError",
                        "File ticket is invalid, expired or for another path",
                        Vec::new(),
                    ),
                );
            }
        } else if !basic_auth_matches(&headers, &password) {
            return err_status(
                StatusCode::UNAUTHORIZED,
                crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
            );
        }
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let (kind, rest) = match parse_machine_path(&text) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(message) => return bad_request(message),
    };
    let offline = |name: &str| {
        err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                &format!("machine {name} is offline"),
                vec![("service", json!(name))],
            ),
        )
    };
    match &kind {
        MachinePrefix::Workspace(_) => {
            let (machine, target) = match machine_resolve(&s, &kind, &rest, &text) {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            match std::fs::write(&target, &bytes) {
                Ok(()) => Json(json!({"data": null})).into_response(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => file_not_found(&text),
                Err(e) => machine_serve_error(&machine, &text, &e),
            }
        }
        MachinePrefix::Machine(name) => {
            if !machine_registered(name) {
                return machine_not_found(name);
            }
            let Some((name, driver)) = machine_worker_driver(&kind) else {
                return offline(name);
            };
            let Some(path) = machine_worker_path(&name, &rest) else {
                return offline(&name);
            };
            use crate::machine_driver::FsOutcome;
            match driver.fs_call(crate::machine_wire::FileCall::Write { path, bytes }).await {
                Ok(FsOutcome::Unit) => Json(json!({"data": null})).into_response(),
                Ok(_) => err_status(
                    StatusCode::CONFLICT,
                    crate::types::err_body(
                        "ConflictError",
                        &format!("{name} could not serve {text}: unexpected write result"),
                        vec![("resource", json!(text))],
                    ),
                ),
                Err(e) => machine_worker_error(&name, &text, "File", e),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Round45 generic spawn HTTP bridge (r45 machine-link probe item 1):
// `POST /api/experimental/machine/spawn` + output/stdin/delete polling
// legs. Rust-only bridge surface — upstream has NO such HTTP route
// (upstream spawning is the in-process `ChildProcessSpawner` over
// `driver.ts`; the only HTTP machine surface is
// ticket/read/list/update), so this mirrors the r44 `file/write`
// precedent exactly: Basic auth like the file handlers' fallback
// branch (NO ticket exemption — the shim calls with Basic), the
// machines-flag gate, `{data: …}` envelopes, and the §1.5-style
// error bodies. It exists because the /api/shell route maps
// argv→`sh -c` string, which loses argv fidelity over the link
// (probe T1 `:390`); these legs hand the argv array to
// `MachineDriver::spawn` untouched.
//
// `SpawnError` → HTTP mapping (spawn leg):
//   NotSent        → 503 `ServiceUnavailableError{service:name}`
//                    "machine {name} is offline" (never sent)
//   Unknown        → 503 `ServiceUnavailableError{service:name}`
//                    (link lost mid-start; may have started)
//   ProcessLost(_) → 503 `ServiceUnavailableError{service:name}`
//   Failed(msg)    → 409 `ConflictError{resource:name}` with the
//                    worker's message, or 403 `ForbiddenError` when
//                    it matches the permission regex the file legs
//                    use (`machine_worker_error`)
//   Unsupported(m) → 400 `InvalidRequestError` (incl. the
//                    `output-file` capability gate inside the driver)
//
// `StdinError` → HTTP mapping (stdin leg):
//   NotSent/Unknown → 503 `ServiceUnavailableError{service:name}`
//   Failed(msg)     → 409 `ConflictError{resource:id}`
//   Unsupported(m)  → 400 `InvalidRequestError`
//
// `ViewError` → HTTP mapping (output leg):
//   ViewConflict(m) → 409 `ConflictError{resource:id}`
//   Unsupported(m)  → 400 `InvalidRequestError` (outputFile runs)
//   ProcessLost(e)  → the `SpawnError` mapping above
// ---------------------------------------------------------------------------

/// Handles spawned through the HTTP bridge, keyed by driver process
/// id. Retained past exit (unlike the driver's own table, which
/// drops a process when its exit settles) so output polling can
/// still report buffered bytes + the settled exit afterwards; the
/// value carries the owning machine so a `?machine=` mismatch reads
/// as not-found. Mirrors `SHELL_MACHINE_HANDLES`.
pub(crate) static MACHINE_SPAWN_HANDLES: std::sync::LazyLock<Mutex<HashMap<String, (String, crate::machine_driver::ProcessHandle)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn lock_machine_spawn_handles() -> MutexGuard<'static, HashMap<String, (String, crate::machine_driver::ProcessHandle)>> {
    MACHINE_SPAWN_HANDLES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Basic gate for the spawn bridge: the file handlers' fallback
/// branch verbatim (password set → `Basic opencode:<password>` or
/// 401 `UnauthorizedError` "Authentication required"; no ticket
/// exemption, no pairing-token path).
pub(crate) fn machine_spawn_basic_gate(headers: &HeaderMap) -> Option<axum::response::Response> {
    let password = server_password()?;
    if basic_auth_matches(headers, &password) {
        return None;
    }
    Some(err_status(
        StatusCode::UNAUTHORIZED,
        crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
    ))
}

pub(crate) fn machine_spawn_offline(name: &str) -> axum::response::Response {
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body(
            "ServiceUnavailableError",
            &format!("machine {name} is offline"),
            vec![("service", json!(name))],
        ),
    )
}

pub(crate) fn machine_spawn_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "NotFoundError",
            &format!("Machine process not found: {id}"),
            vec![("resource", json!(id))],
        ),
    )
}

/// §1.5-style mapping of a driver [`crate::machine_driver::SpawnError`]
/// (table in the section comment above).
pub(crate) fn machine_spawn_error(name: &str, error: crate::machine_driver::SpawnError) -> axum::response::Response {
    use crate::machine_driver::SpawnError;
    let message = error.to_string();
    match error {
        SpawnError::NotSent => machine_spawn_offline(name),
        SpawnError::Unknown | SpawnError::ProcessLost(_) => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body("ServiceUnavailableError", &message, vec![("service", json!(name))]),
        ),
        SpawnError::Failed(message) => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("eacces")
                || lower.contains("eperm")
                || lower.contains("permission denied")
                || lower.contains("access is denied")
            {
                err_status(
                    StatusCode::FORBIDDEN,
                    crate::types::err_body("ForbiddenError", &message, Vec::new()),
                )
            } else {
                err_status(
                    StatusCode::CONFLICT,
                    crate::types::err_body("ConflictError", &message, vec![("resource", json!(name))]),
                )
            }
        }
        SpawnError::Unsupported(message) => bad_request(&message),
    }
}

/// Mapping of a driver [`crate::machine_driver::StdinError`] (table
/// in the section comment above).
pub(crate) fn machine_spawn_stdin_error(name: &str, id: &str, error: crate::machine_driver::StdinError) -> axum::response::Response {
    use crate::machine_driver::StdinError;
    let message = error.to_string();
    match error {
        StdinError::NotSent => machine_spawn_offline(name),
        StdinError::Unknown => err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body("ServiceUnavailableError", &message, vec![("service", json!(name))]),
        ),
        StdinError::Failed(message) => err_status(
            StatusCode::CONFLICT,
            crate::types::err_body("ConflictError", &message, vec![("resource", json!(id))]),
        ),
        StdinError::Unsupported(message) => bad_request(&message),
    }
}

/// Shared gate chain for the id-addressed spawn legs: Basic auth,
/// machines flag, explicit `?machine=` (400 when missing, 404
/// `MachineNotFoundError` when unregistered), then the process
/// handle — the bridge registry first (retains exited processes),
/// then the live driver's table ([`crate::machine_driver::MachineDriver::process`],
/// adopted into the registry so its exit stays pollable). Unknown
/// id (or a machine mismatch) is the 404 spawn-not-found body.
pub(crate) fn machine_spawn_lookup(
    s: &crate::AppState,
    headers: &HeaderMap,
    q: &HashMap<String, String>,
    id: &str,
) -> Result<(String, crate::machine_driver::ProcessHandle), axum::response::Response> {
    if let Some(resp) = machine_spawn_basic_gate(headers) {
        return Err(resp);
    }
    if let Some(resp) = machines_gate(s) {
        return Err(resp);
    }
    let Some(name) = q.get("machine") else {
        return Err(bad_request("machine is required and must be a string"));
    };
    if !machine_registered(name) {
        return Err(machine_not_found(name));
    }
    if let Some((owner, handle)) = lock_machine_spawn_handles().get(id) {
        if owner == name {
            return Ok((name.clone(), handle.clone()));
        }
        return Err(machine_spawn_not_found(id));
    }
    if let Some(driver) = crate::machine_driver::live_driver(name)
        && let Some(handle) = driver.process(id)
    {
        lock_machine_spawn_handles().insert(id.to_owned(), (name.clone(), handle.clone()));
        return Ok((name.clone(), handle));
    }
    Err(machine_spawn_not_found(id))
}

/// `POST /api/experimental/machine/spawn` — generic argv-preserving
/// spawn (see the section comment). Body:
/// `{machine, argv[], cwd, env?{str:str}, stdin?:bool, outputFile?:string}`;
/// the machine is named in the body only (no query variant). Unknown
/// fields are ignored (bridge forward-compat). Awaits the driver's
/// `started` (grace semantics in `MachineDriver::spawn`) and answers
/// `200 {"data":{"id":…,"pid":…}}`.
pub(crate) async fn machine_spawn_create(
    State(s): State<crate::AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = machine_spawn_basic_gate(&headers) {
        return resp;
    }
    if let Some(resp) = machines_gate(&s) {
        return resp;
    }
    let parsed = match serde_json::from_slice::<Value>(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return bad_request("request body must be a JSON object"),
    };
    let obj = parsed.as_object().unwrap();
    let Some(name) = obj.get("machine").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
        return bad_request("machine is required and must be a string");
    };
    let Some(argv_values) = obj.get("argv").and_then(Value::as_array) else {
        return bad_request("argv is required and must be a non-empty array of strings");
    };
    if argv_values.is_empty() {
        return bad_request("argv is required and must be a non-empty array of strings");
    }
    let mut argv: Vec<String> = Vec::with_capacity(argv_values.len());
    for value in argv_values {
        let Some(arg) = value.as_str() else {
            return bad_request("argv is required and must be a non-empty array of strings");
        };
        argv.push(arg.to_owned());
    }
    let Some(cwd) = obj.get("cwd").and_then(Value::as_str) else {
        return bad_request("cwd is required and must be a string");
    };
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    match obj.get("env") {
        None | Some(Value::Null) => {}
        Some(Value::Object(fields)) => {
            for (key, value) in fields {
                let Some(text) = value.as_str() else {
                    return bad_request("env must be an object of string values");
                };
                env.insert(key.clone(), text.to_owned());
            }
        }
        Some(_) => return bad_request("env must be an object of string values"),
    }
    let stdin = match obj.get("stdin") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return bad_request("stdin must be a boolean"),
    };
    let output_file = match obj.get("outputFile") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return bad_request("outputFile must be a string"),
    };
    if !machine_registered(name) {
        return machine_not_found(name);
    }
    let Some(driver) = crate::machine_driver::live_driver(name).map(|d| (name.to_owned(), d)) else {
        return machine_spawn_offline(name);
    };
    let (name, driver) = driver;
    let spec = crate::machine_wire::SpawnSpec {
        argv,
        cwd: cwd.to_owned(),
        env,
        stdin,
        output_file,
    };
    let handle = match driver.spawn(spec).await {
        Ok(handle) => handle,
        Err(error) => return machine_spawn_error(&name, error),
    };
    let pid = match handle.pid().await {
        Ok(pid) => pid,
        Err(error) => return machine_spawn_error(&name, error),
    };
    let id = handle.id().to_owned();
    lock_machine_spawn_handles().insert(id.clone(), (name, handle));
    Json(json!({"data": {"id": id, "pid": pid}})).into_response()
}

/// `GET /api/experimental/machine/spawn/{id}/output?machine=<name>&stream=all|stdout|stderr`
/// — whole-buffer snapshot so far (the bridge is poll-based; there
/// is no cursor: buffered bytes stay readable after exit). The
/// driver's view-choice lock applies per process: the first read
/// locks `all` vs separate halves, and a conflicting later read is
/// a 409 (the shim polls `all` only). `delivered` is the merged
/// byte offset regardless of view. `exit` appears only once settled:
/// `{"code":N}` or `{"signal":"…"}`.
pub(crate) async fn machine_spawn_output(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    use crate::machine_driver::{ExitOutcome, OutputView, ViewError};
    let (name, handle) = match machine_spawn_lookup(&s, &headers, &q, &id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let view = match q.get("stream").map(String::as_str) {
        None | Some("all") => OutputView::All,
        Some("stdout") => OutputView::Stdout,
        Some("stderr") => OutputView::Stderr,
        Some(_) => return bad_request("stream must be one of: all, stdout, stderr"),
    };
    let bytes = match handle.output_so_far(view) {
        Ok(bytes) => bytes,
        Err(ViewError::ViewConflict(message)) => {
            return err_status(
                StatusCode::CONFLICT,
                crate::types::err_body("ConflictError", &message, vec![("resource", json!(id))]),
            );
        }
        Err(ViewError::Unsupported(message)) => return bad_request(&message),
        Err(ViewError::ProcessLost(error)) => return machine_spawn_error(&name, error),
    };
    let mut data = json!({
        "bytes": base64_encode(&bytes),
        "delivered": handle.delivered(),
        "running": handle.is_running(),
    });
    if let Some(Ok(info)) = handle.exit_info() {
        let exit = match &info.outcome {
            ExitOutcome::Exited(code) => json!({"code": code}),
            ExitOutcome::Killed(signal) => json!({"signal": signal}),
        };
        if let Some(map) = data.as_object_mut() {
            map.insert("exit".to_string(), exit);
            map.insert("running".to_string(), json!(false));
        }
    }
    Json(json!({"data": data})).into_response()
}

/// `POST /api/experimental/machine/spawn/{id}/stdin?machine=<name>` —
/// body `{bytes:<base64>}` writes stdin (chunked by the driver) or
/// `{eof:true}` closes it (`data:null` frame); `eof:true` wins when
/// both are present. Success is `200 {"data":null}`.
pub(crate) async fn machine_spawn_stdin(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let (name, handle) = match machine_spawn_lookup(&s, &headers, &q, &id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let parsed = match serde_json::from_slice::<Value>(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return bad_request("request body must be a JSON object"),
    };
    let obj = parsed.as_object().unwrap();
    let eof = match obj.get("eof") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return bad_request("eof must be a boolean"),
    };
    if eof {
        return match handle.write_eof().await {
            Ok(()) => Json(json!({"data": null})).into_response(),
            Err(error) => machine_spawn_stdin_error(&name, &id, error),
        };
    }
    let bytes = match obj.get("bytes") {
        Some(Value::String(text)) => match machine_write_bytes_decode(text) {
            Some(bytes) => bytes,
            None => return bad_request("bytes must be a base64 string"),
        },
        _ => return bad_request("bytes is required and must be a base64 string"),
    };
    match handle.write_stdin(&bytes).await {
        Ok(()) => Json(json!({"data": null})).into_response(),
        Err(error) => machine_spawn_stdin_error(&name, &id, error),
    }
}

/// `DELETE /api/experimental/machine/spawn/{id}?machine=<name>` —
/// SIGTERM through the driver handle; `200 {"data":null}` (the kill
/// is recorded and re-sent on reconnect by the driver, never
/// awaited here).
pub(crate) async fn machine_spawn_delete(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let (_name, handle) = match machine_spawn_lookup(&s, &headers, &q, &id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    handle.kill(crate::machine_wire::Signal::Sigterm);
    Json(json!({"data": null})).into_response()
}

pub(crate) static PUSH_DEVICES: Mutex<Vec<Value>> = Mutex::new(Vec::new());
pub(crate) static PUSH_SESSION_BELLS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
pub(crate) static PUSH_SETTINGS: Mutex<Value> = Mutex::new(Value::Null);
lock_store!(lock_push_devices, PUSH_DEVICES);
lock_store!(lock_push_sessions, PUSH_SESSION_BELLS);

pub(crate) fn lock_push_settings() -> MutexGuard<'static, Value> {
    PUSH_SETTINGS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn push_device_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "PushDeviceNotFoundError",
            &format!("Push device not found: {id}"),
            vec![("deviceID", json!(id))],
        ),
    )
}

pub(crate) fn parse_bell(parsed: &Value) -> Result<Value, axum::response::Response> {
    let level = parsed.get("level").and_then(|v| v.as_str());
    if !matches!(level, Some("all" | "attention" | "none")) {
        return Err(bad_request("level is required and must be one of: all, attention, none"));
    }
    let mut bell = json!({"level": level.unwrap()});
    if let Some(until) = parsed.get("until").filter(|v| !v.is_null()) {
        let Some(until) = until.as_i64() else {
            return Err(bad_request("until must be an integer"));
        };
        if until <= crate::types::now_ms() {
            return Err(bad_request("until must be in the future"));
        }
        if let Some(obj) = bell.as_object_mut() {
            obj.insert("until".to_string(), json!(until));
        }
    }
    Ok(bell)
}

/// Upstream push bells reject subagent (child) sessions.
pub(crate) fn push_session_is_child(s: &crate::AppState, session_id: &str) -> bool {
    s.engine
        .get(session_id)
        .map(|info| info.get("parentID").and_then(|v| v.as_str()).is_some())
        .unwrap_or(false)
}

pub(crate) async fn push_get() -> impl IntoResponse {
    let settings = {
        let guard = lock_push_settings();
        if guard.is_null() { json!({"paused": false}) } else { guard.clone() }
    };
    let devices = lock_push_devices().clone();
    let mut sessions = serde_json::Map::new();
    for entry in lock_push_sessions().iter() {
        if let (Some(sid), Some(bell)) = (entry.get("sessionID").and_then(|v| v.as_str()), entry.get("bell")) {
            sessions.insert(sid.to_owned(), bell.clone());
        }
    }
    Json(json!({"data": {"settings": settings, "devices": devices, "sessions": Value::Object(sessions)}})).into_response()
}

pub(crate) async fn push_settings_set(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(paused) = parsed.get("paused").and_then(|v| v.as_bool()) else {
        return bad_request("paused is required and must be a boolean").into_response();
    };
    let mut settings = json!({"paused": paused});
    if let Some(until) = parsed.get("until").filter(|v| !v.is_null()) {
        let Some(until) = until.as_i64() else {
            return bad_request("until must be an integer").into_response();
        };
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("until".to_string(), json!(until));
        }
    }
    *lock_push_settings() = settings.clone();
    Json(json!({"data": settings})).into_response()
}

pub(crate) fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, c) in b.iter().enumerate() {
        let dash = matches!(i, 8 | 13 | 18 | 23);
        if dash {
            if *c != b'-' {
                return false;
            }
        } else if !c.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub(crate) async fn push_device_register(
    State(s): State<crate::AppState>,
    Path(device_id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = body_json(&body);
    if !is_uuid(&device_id) {
        return bad_request("device id must be a UUID").into_response();
    }
    if let Some(cb) = parsed.get("callbackURL").and_then(|v| v.as_str()) {
        if !cb.starts_with("https://") {
            return bad_request("callbackURL must be an https URL").into_response();
        }
    }
    let _ = &s;
    let callback = parsed.get("callbackURL").and_then(|v| v.as_str());
    let expires_at = parsed.get("expiresAt").and_then(|v| v.as_i64());
    let public_key = parsed.get("publicKey").and_then(|v| v.as_str());
    let platform = parsed.get("platform").and_then(|v| v.as_str());
    let name = parsed.get("name").and_then(|v| v.as_str());
    if callback.is_none() || expires_at.is_none() || public_key.is_none() || !matches!(platform, Some("android" | "ios")) || name.is_none()
    {
        return bad_request("callbackURL, expiresAt, publicKey, platform (android|ios) and name are required").into_response();
    }
    let settings = match parsed.get("settings").filter(|v| !v.is_null()) {
        Some(v) => {
            let Some(default) = v
                .get("default")
                .and_then(|d| d.as_str())
                .filter(|d| matches!(*d, "all" | "attention" | "none"))
            else {
                return bad_request("settings.default must be one of: all, attention, none").into_response();
            };
            json!({"default": default})
        }
        None => json!({"default": "all"}),
    };
    let public_key = public_key.unwrap().to_owned();
    let device = json!({
        "id": device_id.clone(),
        "name": name.unwrap(),
        "platform": platform.unwrap(),
        "expiresAt": expires_at.unwrap(),
        "settings": settings,
        "paused": false,
        "sessions": {},
        "time": {"created": crate::types::now_ms(), "updated": crate::types::now_ms()},
    });
    {
        let mut guard = lock_push_devices();
        match guard
            .iter_mut()
            .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(device_id.as_str()))
        {
            Some(existing) => {
                let created = existing
                    .pointer("/time/created")
                    .and_then(|v| v.as_i64())
                    .unwrap_or_else(crate::types::now_ms);
                let paused = existing.get("paused").and_then(|v| v.as_bool()).unwrap_or(false);
                let sessions = existing.get("sessions").cloned().unwrap_or_else(|| json!({}));
                let mut merged = device.clone();
                if let Some(obj) = merged.as_object_mut() {
                    obj.insert("paused".to_string(), json!(paused));
                    obj.insert("sessions".to_string(), sessions);
                    obj.insert("time".to_string(), json!({"created": created, "updated": crate::types::now_ms()}));
                }
                *existing = merged;
            }
            None => guard.push(device),
        }
    }
    Json(json!({"data": {"publicKey": public_key}})).into_response()
}

pub(crate) async fn push_device_remove(Path(device_id): Path<String>) -> StatusCode {
    lock_push_devices().retain(|e| e.get("id").and_then(|v| v.as_str()) != Some(device_id.as_str()));
    StatusCode::NO_CONTENT
}

pub(crate) async fn push_device_update(Path(device_id): Path<String>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let paused_patch = match parsed.get("paused") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return bad_request("paused must be a boolean").into_response(),
    };
    let settings_patch = match parsed.get("settings").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => {
            let Some(default) = v
                .get("default")
                .and_then(|d| d.as_str())
                .filter(|d| matches!(*d, "all" | "attention" | "none"))
            else {
                return bad_request("settings.default must be one of: all, attention, none").into_response();
            };
            Some(json!({"default": default}))
        }
    };
    let mut guard = lock_push_devices();
    let Some(device) = guard
        .iter_mut()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(device_id.as_str()))
    else {
        return push_device_not_found(&device_id).into_response();
    };
    let now = crate::types::now_ms();
    let created = device.pointer("/time/created").and_then(|v| v.as_i64()).unwrap_or(now);
    if let Some(obj) = device.as_object_mut() {
        if let Some(paused) = paused_patch {
            obj.insert("paused".to_string(), Value::Bool(paused));
        }
        if let Some(settings) = settings_patch {
            obj.insert("settings".to_string(), settings);
        }
        obj.insert("time".to_string(), json!({"created": created, "updated": now}));
    }
    Json(json!({"data": device.clone()})).into_response()
}

pub(crate) async fn push_device_session_set(
    State(s): State<crate::AppState>,
    Path((device_id, session_id)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = body_json(&body);
    let bell = match parse_bell(&parsed) {
        Ok(b) => b,
        Err(resp) => return resp.into_response(),
    };
    if push_session_is_child(&s, &session_id) {
        return bad_request("push bells are not supported for subagent sessions").into_response();
    }
    let mut guard = lock_push_devices();
    let Some(device) = guard
        .iter_mut()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(device_id.as_str()))
    else {
        return push_device_not_found(&device_id).into_response();
    };
    if let Some(obj) = device.as_object_mut() {
        let sessions = obj.entry("sessions".to_string()).or_insert_with(|| json!({}));
        if let Some(map) = sessions.as_object_mut() {
            map.insert(session_id.clone(), bell.clone());
        }
    }
    Json(json!({"data": bell})).into_response()
}

pub(crate) async fn push_device_session_remove(Path((device_id, session_id)): Path<(String, String)>) -> impl IntoResponse {
    let mut guard = lock_push_devices();
    let Some(device) = guard
        .iter_mut()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(device_id.as_str()))
    else {
        return push_device_not_found(&device_id).into_response();
    };
    if let Some(sessions) = device.pointer_mut("/sessions").and_then(|v| v.as_object_mut()) {
        sessions.remove(&session_id);
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn push_session_set(
    State(s): State<crate::AppState>,
    Path(session_id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = body_json(&body);
    let bell = match parse_bell(&parsed) {
        Ok(b) => b,
        Err(resp) => return resp.into_response(),
    };
    if push_session_is_child(&s, &session_id) {
        return bad_request("push bells are not supported for subagent sessions").into_response();
    }
    let mut guard = lock_push_sessions();
    match guard
        .iter_mut()
        .find(|e| e.get("sessionID").and_then(|v| v.as_str()) == Some(session_id.as_str()))
    {
        Some(existing) => {
            if let Some(obj) = existing.as_object_mut() {
                obj.insert("bell".to_string(), bell.clone());
            }
        }
        None => guard.push(json!({"sessionID": session_id, "bell": bell.clone()})),
    }
    Json(json!({"data": bell})).into_response()
}

pub(crate) async fn push_session_remove(Path(session_id): Path<String>) -> StatusCode {
    lock_push_sessions().retain(|e| e.get("sessionID").and_then(|v| v.as_str()) != Some(session_id.as_str()));
    StatusCode::NO_CONTENT
}

pub(crate) fn space_stream_not_found() -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(crate::types::err_body(
            "InvalidRequestError",
            "stream_not_found",
            vec![("kind", json!("stream_not_found")), ("field", json!("stream"))],
        )),
    )
        .into_response()
}

pub(crate) async fn space_write(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(changes) = parsed.get("changes").and_then(|v| v.as_array()) else {
        return bad_request("changes (array) is required").into_response();
    };
    let mut batch: Vec<crate::space::WriteChange> = Vec::new();
    for c in changes {
        let (Some(space), Some(key)) = (c.get("space").and_then(|v| v.as_str()), c.get("key").and_then(|v| v.as_str())) else {
            return bad_request("each change requires space and key").into_response();
        };
        let value = match c.get("value") {
            None => return bad_request("each change requires a value (null deletes)").into_response(),
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return bad_request("change value must be a string or null").into_response(),
        };
        batch.push(crate::space::WriteChange::new(space, key, value));
    }
    // SpaceStore publishes correctly-shaped bus frames itself (set_bus in main).
    match s.space_store.write_batch(&batch) {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad_request(&e).into_response(),
    }
}

pub(crate) async fn space_any_method(
    State(s): State<crate::AppState>,
    method: Method,
    uri: axum::http::Uri,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let op = uri.path().rsplit('/').next().unwrap_or("").to_string();
    let parsed: Option<Value> = if body.is_empty() {
        None
    } else {
        serde_json::from_slice(&body).ok()
    };
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let segs = ["api", "experimental", "space", op.as_str()];
    match crate::space::handle_space_request(&s.space_store, method.as_str(), &segs, &pairs, parsed.as_ref()) {
        Some((204, _)) => StatusCode::NO_CONTENT.into_response(),
        Some((code, v)) => (StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(v)).into_response(),
        None => err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body("NotFoundError", &format!("Unknown space operation: {op}"), Vec::new()),
        )
        .into_response(),
    }
}

pub(crate) async fn space_sync(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(spaces) = parsed.get("spaces").and_then(|v| v.as_array()) else {
        return bad_request("spaces (array) is required").into_response();
    };
    let mut reqs: Vec<crate::space::SyncRequest> = Vec::new();
    for sp in spaces {
        let Some(name) = sp.get("space").and_then(|v| v.as_str()) else {
            return bad_request("each space requires a name").into_response();
        };
        reqs.push(crate::space::SyncRequest {
            space: name.to_string(),
            cursor: sp.get("cursor").and_then(|v| v.as_str()).map(|x| x.to_string()),
        });
    }
    {
        let mut seen = std::collections::HashSet::new();
        for r in &reqs {
            if !seen.insert(r.space.clone()) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(crate::types::err_body(
                        "InvalidRequestError",
                        "Each space may appear only once",
                        vec![("field", json!("spaces"))],
                    )),
                )
                    .into_response();
            }
        }
    }
    match s.space_store.sync_spaces(&reqs) {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad_request(&e).into_response(),
    }
}

pub(crate) async fn space_reset(State(s): State<crate::AppState>) -> impl IntoResponse {
    s.space_store.reset();
    StatusCode::NO_CONTENT
}

pub(crate) async fn space_subscribe(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(stream) = parsed.get("stream").and_then(|v| v.as_str()) else {
        return bad_request("stream (string) and spaces (array) are required").into_response();
    };
    let Some(spaces) = parsed.get("spaces").and_then(|v| v.as_array()) else {
        return bad_request("stream (string) and spaces (array) are required").into_response();
    };
    let mut reqs: Vec<crate::space::SubscribeRequest> = Vec::new();
    for sp in spaces {
        let Some(name) = sp.get("space").and_then(|v| v.as_str()) else {
            return bad_request("each space requires a name and cursor").into_response();
        };
        reqs.push(crate::space::SubscribeRequest {
            space: name.to_string(),
            cursor: sp.get("cursor").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        });
    }
    {
        let mut seen = std::collections::HashSet::new();
        if reqs.iter().any(|r| !seen.insert(r.space.clone())) {
            return (
                StatusCode::BAD_REQUEST,
                Json(crate::types::err_body(
                    "InvalidRequestError",
                    "Each space may appear only once",
                    vec![("field", json!("spaces"))],
                )),
            )
                .into_response();
        }
    }
    if s.bus
        .subscribe_spaces_for(stream, reqs.iter().map(|r| r.space.clone()).collect::<Vec<_>>())
        .is_err()
    {
        return space_stream_not_found();
    }
    match s.space_store.subscribe(stream, &reqs) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) if e == crate::space::STREAM_NOT_FOUND => {
            // Bus-first ordering kept: `subscribe_spaces_for` never
            // creates a registration, so it cannot make an unknown
            // stream pass the check above. But it did add spaces to
            // the bus registry before the store rejected the stream
            // (gone, or receiver dropped and pruned there) — undo
            // that mutation so the two registries do not diverge.
            let _ = s
                .bus
                .unsubscribe_spaces_for(stream, reqs.iter().map(|r| r.space.clone()).collect::<Vec<_>>());
            space_stream_not_found()
        }
        Err(e) => bad_request(&e).into_response(),
    }
}

pub(crate) async fn space_unsubscribe(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(stream) = parsed.get("stream").and_then(|v| v.as_str()).map(|x| x.to_string()) else {
        return bad_request("stream (string) and spaces (array) are required").into_response();
    };
    let Some(spaces) = parsed.get("spaces").and_then(|v| v.as_array()) else {
        return bad_request("stream (string) and spaces (array) are required").into_response();
    };
    let names: Vec<String> = spaces
        .iter()
        .filter_map(|sp| {
            sp.as_str()
                .map(|x| x.to_string())
                .or_else(|| sp.get("space").and_then(|v| v.as_str()).map(|x| x.to_string()))
        })
        .collect();
    {
        let mut seen = std::collections::HashSet::new();
        if names.iter().any(|n| !seen.insert(n.clone())) {
            return (
                StatusCode::BAD_REQUEST,
                Json(crate::types::err_body(
                    "InvalidRequestError",
                    "Each space may appear only once",
                    vec![("field", json!("spaces"))],
                )),
            )
                .into_response();
        }
    }
    let _ = s.bus.unsubscribe_spaces_for(&stream, names.clone());
    match s.space_store.unsubscribe(&stream, &names) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) if e == crate::space::STREAM_NOT_FOUND => space_stream_not_found(),
        Err(e) => bad_request(&e).into_response(),
    }
}
