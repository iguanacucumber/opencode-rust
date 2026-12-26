use super::*;

// --- ordinary /api/pty control plane (hub-backed) ---
//
// Upstream handlers/pty.ts + core/src/pty/pty.ts: create spawns a real
// PTY child and keeps its Info (title/command/args/cwd/status/pid,
// optional exitCode) until explicit removal; list/get/update/delete
// operate on the live hub entries; connect mints a short-lived
// single-use ticket (bound to ptyID+directory) and attaches a
// WebSocket to the existing process through the replay ring.

#[derive(Clone)]
pub(crate) struct OrdinaryPtyMeta {
    title: String,
    command: String,
    args: Vec<String>,
}

pub(crate) static ORDINARY_PTYS: std::sync::LazyLock<Mutex<HashMap<String, OrdinaryPtyMeta>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn lock_ordinary_ptys() -> MutexGuard<'static, HashMap<String, OrdinaryPtyMeta>> {
    ORDINARY_PTYS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn id_last4(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    chars[chars.len().saturating_sub(4)..].iter().collect()
}

/// Upstream `ShellSelect.resolve({priority:"config"})` default: `$SHELL`
/// when executable, else `bash` from PATH, else `/bin/sh`.
pub(crate) fn default_ordinary_shell() -> String {
    if let Some(shell) = std::env::var("SHELL").ok().filter(|s| !s.is_empty()) {
        let path = PathBuf::from(&shell);
        if path.is_absolute() && path.is_file() {
            return shell;
        }
        if !shell.contains('/') && crate::pty_ws::find_on_path(&shell).is_some() {
            return shell;
        }
    }
    if let Some(bash) = crate::pty_ws::find_on_path("bash") {
        return bash.display().to_string();
    }
    "/bin/sh".to_owned()
}

pub(crate) fn parse_ordinary_body(body: &[u8]) -> Result<Value, axum::response::Response> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    match serde_json::from_slice(body) {
        Ok(v @ Value::Object(_)) => Ok(v),
        _ => Err(payload_error("request body must be a JSON object").into_response()),
    }
}

pub(crate) fn ordinary_parse_size(parsed: &Value) -> Result<Option<crate::pty_ws::TerminalSize>, axum::response::Response> {
    let Some(size) = parsed.get("size") else {
        return Ok(None);
    };
    let Some(obj) = size.as_object() else {
        return Err(payload_error("size requires positive integer cols and rows").into_response());
    };
    let dim = |key: &str| -> Option<u16> {
        obj.get(key)
            .and_then(Value::as_u64)
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| *n > 0)
    };
    match (dim("cols"), dim("rows")) {
        (Some(cols), Some(rows)) => Ok(Some(crate::pty_ws::TerminalSize::new(cols, rows))),
        _ => Err(payload_error("size requires positive integer cols and rows").into_response()),
    }
}

pub(crate) fn ordinary_fallback_meta(handle: &crate::pty_ws::PtyHandle) -> OrdinaryPtyMeta {
    let (command, args) = match handle.cmd.split_first() {
        Some((command, rest)) => (command.clone(), rest.to_vec()),
        None => (crate::pty_ws::DEFAULT_SHELL.to_owned(), Vec::new()),
    };
    let title = handle.shell_title().unwrap_or_else(|| format!("Terminal {}", id_last4(&handle.id)));
    OrdinaryPtyMeta { title, command, args }
}

/// Upstream `Pty.Info` shape: `{id,title,command,args,cwd,status,pid}`
/// plus optional non-negative `exitCode` once exited.
pub(crate) fn ordinary_info(handle: &crate::pty_ws::PtyHandle) -> Value {
    let meta = lock_ordinary_ptys()
        .get(&handle.id)
        .cloned()
        .unwrap_or_else(|| ordinary_fallback_meta(handle));
    let status = handle.status();
    let mut info = json!({
        "id": handle.id,
        "title": meta.title,
        "command": meta.command,
        "args": meta.args,
        "cwd": handle.cwd.display().to_string(),
        "status": status,
        "pid": handle.pid,
    });
    if status == "exited" {
        if let Some(code) = handle.exit_code().filter(|code| *code >= 0) {
            info["exitCode"] = json!(code);
        }
    }
    info
}

pub(crate) async fn list_pty(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let data: Vec<Value> = s.pty_hub.list().iter().map(ordinary_info).collect();
    Json(located(&dir, Value::Array(data)))
}

pub(crate) async fn pty_create(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = crate::profile_service_unavailable_message(&s, "pty", "PTY sessions are not available in this runtime") {
        return resp;
    }
    // No-execution-plane gate (see session_shell in main.rs): upstream this
    // is the composition-root `EnvironmentHost.unavailableLayer` swap, with
    // the spawner failure mapped to 503 service="pty" before any spawn.
    if crate::types::env_var_compat("OPENCODE_RUST_NO_EXECUTION_PLANE").is_ok_and(|v| v == "1") {
        return err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                "This location has no execution plane: no workspace is attached and the host cannot spawn processes",
                vec![("service", json!("pty"))],
            ),
        );
    }
    let parsed = match parse_ordinary_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let command_input = match parsed.get("command") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) => Some(v.clone()),
        Some(_) => return payload_error("command must be a string").into_response(),
    };
    let args: Vec<String> = match parsed.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let Some(collected) = items.iter().map(|v| v.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>() else {
                return payload_error("args must be an array of strings").into_response();
            };
            collected
        }
        Some(_) => return payload_error("args must be an array of strings").into_response(),
    };
    let cwd_input = match parsed.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) => Some(v.clone()),
        Some(_) => return payload_error("cwd must be a string").into_response(),
    };
    let title_input = match parsed.get("title") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) => Some(v.clone()),
        Some(_) => return payload_error("title must be a string").into_response(),
    };
    let env_input: Vec<(String, String)> = match parsed.get("env") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Object(map)) => {
            let mut env = Vec::with_capacity(map.len());
            for (key, value) in map {
                let Some(value) = value.as_str() else {
                    return payload_error("env must be an object of strings").into_response();
                };
                env.push((key.clone(), value.to_owned()));
            }
            env
        }
        Some(_) => return payload_error("env must be an object of strings").into_response(),
    };
    let size = match ordinary_parse_size(&parsed) {
        Ok(Some(size)) => size,
        Ok(None) => crate::pty_ws::TerminalSize::default(),
        Err(resp) => return resp,
    };

    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let cwd_string = cwd_input.filter(|v| !v.is_empty()).unwrap_or_else(|| dir.clone());
    let command = command_input.filter(|v| !v.is_empty()).unwrap_or_else(default_ordinary_shell);
    let id = loop {
        let candidate = crate::types::gen_id("pty");
        if s.pty_hub.get(&candidate).is_none() {
            break candidate;
        }
    };
    let title = title_input
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("Terminal {}", id_last4(&id)));
    let mut cmd = Vec::with_capacity(args.len() + 1);
    cmd.push(command.clone());
    cmd.extend(args.iter().cloned());
    let mut env = env_input;
    env.retain(|(key, _)| key != "TERM" && key != "OPENCODE_TERMINAL");
    env.push(("TERM".to_owned(), "xterm-256color".to_owned()));
    env.push(("OPENCODE_TERMINAL".to_owned(), "1".to_owned()));
    if let Err(err) = s
        .pty_hub
        .create_with_id_env_size(id.clone(), cmd, PathBuf::from(&cwd_string), &env, size)
    {
        return err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body("ServiceUnavailableError", &err.to_string(), vec![("service", json!("pty"))]),
        );
    }
    lock_ordinary_ptys().insert(id.clone(), OrdinaryPtyMeta { title, command, args });
    let data = s.pty_hub.get(&id).map_or(Value::Null, |handle| ordinary_info(&handle));
    Json(located(&dir, data)).into_response()
}

pub(crate) async fn pty_get(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let Some(handle) = s.pty_hub.get(&id) else {
        return pty_not_found(&id);
    };
    Json(located(&dir, ordinary_info(&handle))).into_response()
}

pub(crate) async fn pty_update(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = match parse_ordinary_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let title_patch = match parsed.get("title") {
        None => None,
        Some(Value::String(title)) => Some(title.clone()),
        Some(_) => return payload_error("title must be a string").into_response(),
    };
    let size = match ordinary_parse_size(&parsed) {
        Ok(size) => size,
        Err(resp) => return resp,
    };
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let Some(handle) = s.pty_hub.get(&id) else {
        return pty_not_found(&id);
    };
    if let Some(title) = title_patch.filter(|title| !title.is_empty()) {
        let mut metas = lock_ordinary_ptys();
        let meta = metas.entry(id.clone()).or_insert_with(|| ordinary_fallback_meta(&handle));
        meta.title = title;
    }
    if let Some(size) = size {
        handle.set_size(size);
    }
    Json(located(&dir, ordinary_info(&handle))).into_response()
}

pub(crate) async fn pty_delete(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let _dir = crate::request_dir(&s, &pairs, &headers);
    if !s.pty_hub.kill(&id) {
        return pty_not_found(&id);
    }
    lock_ordinary_ptys().remove(&id);
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn pty_connect_token(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let header_ok = header_str(&headers, "x-opencode-ticket").as_deref() == Some("1");
    let origin_ok = match header_str(&headers, "origin") {
        None => true,
        Some(origin) => crate::is_allowed_request_origin_in(&origin, header_str(&headers, "host").as_deref(), &s.directory),
    };
    if !header_ok || !origin_ok {
        return err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid PTY connect token request", Vec::new()),
        );
    }
    // Resolve/register only for an existing terminal: a missing-id token
    // request must not load a location (upstream fetch.test location list).
    if s.pty_hub.get(&id).is_none() {
        return pty_not_found(&id);
    }
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let ticket = s.pty_tickets.mint_scoped(&id, &dir);
    Json(located(
        &dir,
        json!({"ticket": ticket, "expires_in": crate::pty_ws::TICKET_TTL_SECS}),
    ))
    .into_response()
}

pub(crate) async fn pty_connect(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    req: axum::extract::Request,
) -> impl IntoResponse {
    use axum::extract::FromRequestParts;
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir_untracked(&s, &pairs, req.headers());
    let origin_header = header_str(req.headers(), "origin");
    let host_header = header_str(req.headers(), "host");
    let origin_allowed = match origin_header.as_deref() {
        None => true,
        Some(origin) => crate::is_allowed_request_origin_in(origin, host_header.as_deref(), &s.directory),
    };
    if !origin_allowed {
        return err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid PTY connect ticket", Vec::new()),
        );
    }
    // Ticket consumed atomically BEFORE existence/upgrade: bad/replayed/
    // wrong-directory -> 403. No ticket is accepted only for an allowed
    // (same-host or CORS-allowed) browser Origin.
    let ticket_ok = match crate::query_one(&pairs, "ticket") {
        Some(ticket) => s.pty_tickets.consume_scoped(&ticket, &id, &dir),
        None => origin_header.is_some(),
    };
    if !ticket_ok {
        return err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid PTY connect ticket", Vec::new()),
        );
    }
    let cursor = crate::query_one(&pairs, "cursor").and_then(|raw| {
        let cursor = raw.trim().parse::<i64>().ok()?;
        (cursor >= -1 && cursor <= 9_007_199_254_740_991).then_some(cursor)
    });
    let Some(handle) = s.pty_hub.get(&id) else {
        return pty_not_found(&id);
    };
    crate::location_tracker::register(&dir);
    let (mut parts, _body) = req.into_parts();
    match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws
            .on_upgrade(move |socket| crate::pty_ws::ws_handler_ordinary(socket, handle, cursor))
            .into_response(),
        Err(e) => e.into_response(),
    }
}

// --- persistent PTY control plane (docs/r5-persistent-pty-notes.md) ---
// Hub-backed via state.pty_hub (create_with_id `pty_persistent_<n>`); the
// ordinary /api/pty routes above are hub-backed too. Hub children capture output into their replay ring from
// spawn, so Info output offsets, snapshot/screen text and connect replay
// all read the live handle directly (R23-17); env replacement is not
// supported by PtyHub::spawn (process env inherited) — documented divergence.

pub(crate) struct PersistentMeta {
    id: String,
    session_id: String,
    create_title: String,
    user_title: Option<String>,
    command: String,
    args: Vec<String>,
    cwd: String,
    cols: u16,
    rows: u16,
    /// Hub child pid recorded at create (R24-3): lets an imported
    /// (replacement-process) Info still report the original child's
    /// pid upstream-style when no live hub handle exists here.
    pid: u32,
    /// Creation time, unix epoch milliseconds (daemon `started_at`).
    created_ms: i64,
    /// Live hub handle clone when this process spawned the child;
    /// `None` for DB-imported metas. Backs the daemon-socket hooks
    /// (which have no `AppState`) with status/output/snapshot text.
    handle: Option<crate::pty_ws::PtyHandle>,
}

pub(crate) static PERSISTENT_PTYS: Mutex<Vec<PersistentMeta>> = Mutex::new(Vec::new());
pub(crate) static PERSISTENT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
pub(crate) static PERSISTENT_CURRENT: std::sync::LazyLock<Mutex<HashMap<String, String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn lock_persistent() -> MutexGuard<'static, Vec<PersistentMeta>> {
    PERSISTENT_PTYS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn pty_not_found(id: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body(
            "PtyNotFoundError",
            &format!("PTY session not found: {id}"),
            vec![("ptyID", json!(id))],
        ),
    )
}

/// Effective terminal title: user title, then the shell-set OSC
/// title captured from output, then the create title (upstream
/// daemon `refresh_title` precedence).
pub(crate) fn persistent_effective_title(user_title: &Option<String>, shell_title: Option<String>, create_title: &str) -> String {
    user_title
        .clone()
        .filter(|t| !t.is_empty())
        .or(shell_title)
        .unwrap_or_else(|| create_title.to_owned())
}

pub(crate) fn persistent_info(s: &crate::AppState, meta: &PersistentMeta) -> Value {
    let handle = s.pty_hub.get(&meta.id).or_else(|| meta.handle.clone());
    let (pid, status, output) = match &handle {
        Some(h) => (h.pid, h.status(), h.output_value()),
        // Imported meta (no live handle in this process): report the
        // pid recorded at create (R24-3), status exited.
        None => (meta.pid, "exited", json!({"head": 0, "tail": 0})),
    };
    let (cols, rows) = handle
        .as_ref()
        .map(|h| {
            let size = h.size();
            (size.cols, size.rows)
        })
        .unwrap_or((meta.cols, meta.rows));
    let foreground = handle
        .as_ref()
        .and_then(|h| h.foreground_process())
        .map_or(Value::Null, |name| json!(name));
    let mut info = json!({
        "id": meta.id,
        "title": persistent_effective_title(&meta.user_title, handle.as_ref().and_then(|h| h.shell_title()), &meta.create_title),
        "command": meta.command,
        "args": meta.args,
        "cwd": meta.cwd,
        "status": status,
        "pid": pid,
        "sessionID": meta.session_id,
        "userTitle": meta.user_title,
        "foregroundProcess": foreground,
        "size": {"cols": cols, "rows": rows},
        "output": output,
    });
    // R24-3: upstream `PersistentPty.Info` (schema/persistent-pty.ts)
    // has exactly the fields above — the exact-match assertions in
    // upstream persistent-pty.test.ts (e.g. :86, Info decodes) reject
    // extras. The server-global handoff signal fields below are
    // local-only diagnostics: emitted only in legacy mode (neither
    // `OPENCODE_RUST_PTY_ROOT` nor a handoff directory configured),
    // which keeps the already-ported Rust handoff tests green; in
    // upstream-parity mode (root/handoff env set, the shim-forwarded
    // case) Info is schema-exact.
    if !crate::pty_ws::persistent_upstream_exact_shapes() {
        let hs = handoff_snapshot();
        if let Some(obj) = info.as_object_mut() {
            obj.insert("handoffInFlight".to_string(), json!(hs.in_flight));
            obj.insert("in_flight".to_string(), json!(hs.in_flight));
            obj.insert("savedScripts".to_string(), json!(hs.saved_scripts));
            obj.insert("handoffRuns".to_string(), json!(hs.runs));
            obj.insert("handoffDiscards".to_string(), json!(hs.discards));
        }
    }
    info
}

// --- daemon-socket data hooks (R24-3, protocol-9 `list`/`get`/…) ---
// Called from `pty_ws::PersistentDaemon` connection threads, which have
// no `AppState`; hence metas carry their hub handle. Values follow the
// upstream daemon `ProcessInfo` wire shape (`daemon.ts`/`protocol.rs`).

pub(crate) fn persistent_daemon_num(id: &str) -> Option<u64> {
    id.strip_prefix("pty_persistent_").and_then(|s| s.parse().ok())
}

pub(crate) fn daemon_process_value(m: &PersistentMeta) -> Value {
    let id = persistent_daemon_num(&m.id).unwrap_or(0);
    let (pid, status, output): (u32, &str, Value) = match &m.handle {
        Some(h) => (if h.pid > 0 { h.pid } else { m.pid }, h.status(), h.output_value()),
        None => (m.pid, "exited", json!({"head": 0, "tail": 0})),
    };
    let lifecycle = if status == "running" {
        json!({"status": "running"})
    } else {
        json!({"status": "exited", "exit_code": Value::Null})
    };
    let mut command: Vec<Value> = vec![json!(m.command)];
    command.extend(m.args.iter().map(|a| json!(a)));
    json!({
        "id": id,
        "mode": "pty",
        "pid": pid,
        "command": command,
        "cwd": m.cwd,
        "group_id": m.session_id,
        "lifecycle": lifecycle,
        "output_head": output.get("head").cloned().unwrap_or(json!(0)),
        "output_tail": output.get("tail").cloned().unwrap_or(json!(0)),
        "started_at": m.created_ms.max(0),
        "exited_at": Value::Null,
        "pty": {
            "title": persistent_effective_title(&m.user_title, m.handle.as_ref().and_then(|h| h.shell_title()), &m.create_title),
            "user_title": m.user_title,
            "foreground_process": m.handle.as_ref().and_then(|h| h.foreground_process()),
            "cols": m.handle.as_ref().map_or(m.cols, |h| h.size().cols),
            "rows": m.handle.as_ref().map_or(m.rows, |h| h.size().rows),
        },
    })
}

pub(crate) fn persistent_daemon_find_meta(id: u64) -> Option<PersistentMeta> {
    let guard = lock_persistent();
    guard
        .iter()
        .find(|m| persistent_daemon_num(&m.id) == Some(id))
        .map(|m| PersistentMeta {
            id: m.id.clone(),
            session_id: m.session_id.clone(),
            create_title: m.create_title.clone(),
            user_title: m.user_title.clone(),
            command: m.command.clone(),
            args: m.args.clone(),
            cwd: m.cwd.clone(),
            cols: m.cols,
            rows: m.rows,
            pid: m.pid,
            created_ms: m.created_ms,
            handle: m.handle.clone(),
        })
}

/// Protocol-9 `list`: pty processes (pipe mode is always empty here —
/// this daemon serves terminals only, see R24 blockers).
#[must_use]
pub(crate) fn persistent_daemon_list(pipe_mode: bool) -> Vec<Value> {
    if pipe_mode {
        return Vec::new();
    }
    let guard = lock_persistent();
    let mut metas: Vec<&PersistentMeta> = guard.iter().collect();
    metas.sort_by_key(|m| persistent_daemon_num(&m.id).unwrap_or(u64::MAX));
    metas.into_iter().map(daemon_process_value).collect()
}

/// Protocol-9 `get`.
#[must_use]
pub(crate) fn persistent_daemon_get(id: u64) -> Option<Value> {
    persistent_daemon_find_meta(id).map(|m| daemon_process_value(&m))
}

/// Protocol-9 `snapshot` wire response. Checkpoint is empty (this
/// server has no ghostty screen checkpoint; see R24 blockers).
#[must_use]
pub(crate) fn persistent_daemon_snapshot(id: u64) -> Option<Value> {
    let meta = persistent_daemon_find_meta(id)?;
    let text = meta.handle.as_ref().map_or_else(String::new, |h| h.snapshot_text());
    // No ghostty screen state in this stdio server; the snapshot text
    // stands in as the checkpoint payload (non-empty with content).
    let checkpoint_base64 = if text.is_empty() {
        String::new()
    } else {
        crate::pty_ws::base64_encode(text.as_bytes())
    };
    Some(json!({
        "type": "snapshot",
        "process": daemon_process_value(&meta),
        "text": text,
        "checkpoint_base64": checkpoint_base64,
        "cursor_x": 0,
        "cursor_y": 0,
    }))
}

/// Protocol-9 `read_rows` wire response: last `rows` screen lines
/// (terminal height when `rows` is `None`), from the snapshot text.
#[must_use]
pub(crate) fn persistent_daemon_read_rows(id: u64, rows: Option<u64>) -> Option<Value> {
    let meta = persistent_daemon_find_meta(id)?;
    let text = meta.handle.as_ref().map_or_else(String::new, |h| h.snapshot_text());
    let mut lines: Vec<&str> = text.split('\n').collect();
    // split() yields a trailing "" for a trailing newline; upstream
    // rows are screen lines without that artefact.
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let want = rows.filter(|n| *n > 0).unwrap_or_else(|| u64::from(meta.rows.max(1))) as usize;
    if lines.len() > want {
        lines = lines[lines.len() - want..].to_vec();
    }
    Some(json!({
        "type": "rows",
        "process": daemon_process_value(&meta),
        "lines": lines,
        "cursor_x": 0,
        "cursor_y": 0,
    }))
}

/// Protocol-9 `rename`: empty/null title clears the user title
/// (upstream daemon `user_title` semantics).
pub(crate) fn persistent_daemon_rename(id: u64, title: Option<String>) -> bool {
    let mut guard = lock_persistent();
    match guard.iter_mut().find(|m| persistent_daemon_num(&m.id) == Some(id)) {
        Some(m) => {
            m.user_title = title.filter(|t| !t.is_empty());
            true
        }
        None => false,
    }
}

/// Protocol-9 `terminate`: forget the meta and kill the hub child.
/// (DB row cleanup needs `AppState` and is left to the HTTP delete
/// path; a stale row may re-import on a later handoff POST.)
pub(crate) fn persistent_daemon_terminate(id: u64) -> bool {
    let (removed, handle) = {
        let mut guard = lock_persistent();
        let mut handle = None;
        let before = guard.len();
        guard.retain(|m| {
            if persistent_daemon_num(&m.id) == Some(id) {
                handle = m.handle.clone();
                false
            } else {
                true
            }
        });
        (guard.len() != before, handle)
    };
    if let Some(h) = handle {
        let _ = h.kill();
    }
    if removed {
        PERSISTENT_CURRENT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, v| persistent_daemon_num(v) != Some(id));
    }
    removed
}

/// Hub handle for a daemon numeric id (protocol-9 subscribe/write
/// bridging from `pty_ws` connection threads, which have no AppState).
#[must_use]
pub(crate) fn persistent_daemon_handle(id: u64) -> Option<crate::pty_ws::PtyHandle> {
    persistent_daemon_find_meta(id).and_then(|m| m.handle)
}

// --- detached daemon client (root mode, R25-2) ---
// When `OPENCODE_RUST_PTY_ROOT` is set, a detached daemon process
// (`__pty-daemon`) owns terminals; these handlers adopt it via
// `service.json` + protocol-9 ops and project its `ProcessInfo`
// values to `PersistentPty.Info`. Daemon unreachable -> fall back to
// the legacy local (hub/meta) behaviour below each branch.

pub(crate) fn daemon_process_to_info(process: &Value) -> Value {
    let num = process.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
    let command_items: Vec<String> = process
        .get("command")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let (command, args) = match command_items.split_first() {
        Some((first, rest)) => (first.clone(), rest.to_vec()),
        None => (crate::pty_ws::DEFAULT_SHELL.to_owned(), Vec::new()),
    };
    let pty = process.get("pty").cloned().unwrap_or(json!({}));
    let user_title = pty.get("user_title").cloned().unwrap_or(Value::Null);
    let title = match &user_title {
        Value::String(t) if !t.is_empty() => t.clone(),
        _ => pty.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
    };
    let status = process
        .pointer("/lifecycle/status")
        .and_then(|v| v.as_str())
        .unwrap_or("exited")
        .to_owned();
    json!({
        "id": format!("pty_persistent_{num}"),
        "title": title,
        "command": command,
        "args": args,
        "cwd": process.get("cwd").and_then(|v| v.as_str()).unwrap_or(""),
        "status": status,
        "pid": process.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
        "sessionID": process.get("group_id").and_then(|v| v.as_str()).unwrap_or(""),
        "userTitle": user_title,
        "foregroundProcess": pty.get("foreground_process").cloned().unwrap_or(Value::Null),
        "size": {
            "cols": pty.get("cols").and_then(|v| v.as_u64()).unwrap_or(80),
            "rows": pty.get("rows").and_then(|v| v.as_u64()).unwrap_or(24),
        },
        "output": {
            "head": process.get("output_head").and_then(|v| v.as_u64()).unwrap_or(0),
            "tail": process.get("output_tail").and_then(|v| v.as_u64()).unwrap_or(0),
        },
    })
}

/// Merge a daemon `ProcessInfo` into the local meta registry (+ DB
/// row + counter bump) so legacy paths (import, current-mapping)
/// resolve the id in this process. Returns the string id.
pub(crate) fn adopt_daemon_process(s: &crate::AppState, process: &Value) -> Option<String> {
    let num = process.get("id").and_then(|v| v.as_u64())?;
    let id = format!("pty_persistent_{num}");
    PERSISTENT_COUNTER.fetch_max(num + 1, std::sync::atomic::Ordering::SeqCst);
    let pty = process.get("pty").cloned().unwrap_or(json!({}));
    let command_items: Vec<String> = process
        .get("command")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let (command, args) = match command_items.split_first() {
        Some((first, rest)) => (first.clone(), rest.to_vec()),
        None => (crate::pty_ws::DEFAULT_SHELL.to_owned(), Vec::new()),
    };
    let pid = process
        .get("pid")
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    let cols = pty
        .get("cols")
        .and_then(|v| v.as_u64())
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(80);
    let rows = pty
        .get("rows")
        .and_then(|v| v.as_u64())
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(24);
    let user_title = pty
        .get("user_title")
        .and_then(|v| v.as_str())
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let meta = {
        let mut guard = lock_persistent();
        if let Some(existing) = guard.iter_mut().find(|m| m.id == id) {
            existing.pid = pid;
            existing.cols = cols;
            existing.rows = rows;
            existing.user_title = user_title.clone();
            PersistentMeta {
                id: existing.id.clone(),
                session_id: existing.session_id.clone(),
                create_title: existing.create_title.clone(),
                user_title: existing.user_title.clone(),
                command: existing.command.clone(),
                args: existing.args.clone(),
                cwd: existing.cwd.clone(),
                cols: existing.cols,
                rows: existing.rows,
                pid: existing.pid,
                created_ms: existing.created_ms,
                handle: existing.handle.clone(),
            }
        } else {
            let meta = PersistentMeta {
                id: id.clone(),
                session_id: process.get("group_id").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                create_title: pty.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                user_title,
                command,
                args,
                cwd: process.get("cwd").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                cols,
                rows,
                pid,
                created_ms: process
                    .get("started_at")
                    .and_then(|v| v.as_i64())
                    .unwrap_or_else(|| crate::types::now_ms()),
                handle: None,
            };
            guard.push(PersistentMeta {
                id: meta.id.clone(),
                session_id: meta.session_id.clone(),
                create_title: meta.create_title.clone(),
                user_title: meta.user_title.clone(),
                command: meta.command.clone(),
                args: meta.args.clone(),
                cwd: meta.cwd.clone(),
                cols: meta.cols,
                rows: meta.rows,
                pid: meta.pid,
                created_ms: meta.created_ms,
                handle: None,
            });
            meta
        }
    };
    persist_pty_meta(s, &meta);
    Some(id)
}

/// Daemon `get` for a string id: `None` = daemon unreachable (fall
/// back locally), `Some(None)` = reachable but not found (404),
/// `Some(Some(process))` = found.
pub(crate) fn root_daemon_get(s: &crate::AppState, id: &str) -> Option<Option<Value>> {
    let _ = s;
    let num = persistent_daemon_num(id)?;
    let (_, reg) = crate::pty_ws::daemon_registration_from_env()?;
    let resp = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "get", "id": num}))?;
    Some(resp.get("process").cloned())
}

pub(crate) fn adopt_from_daemon(s: &crate::AppState, id: &str) -> bool {
    match root_daemon_get(s, id) {
        Some(Some(process)) => adopt_daemon_process(s, &process).is_some(),
        _ => false,
    }
}

pub(crate) fn persistent_find(s: &crate::AppState, id: &str) -> Option<Value> {
    let guard = lock_persistent();
    guard.iter().find(|m| m.id == id).map(|m| persistent_info(s, m))
}

pub(crate) fn persistent_size(body: &Value) -> Result<Option<(u16, u16)>, axum::response::Response> {
    match body.get("size") {
        None | Some(Value::Null) => Ok(None),
        Some(size) => {
            let dim = |k: &str| -> Option<u16> {
                size.get(k)
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|n| *n > 0)
            };
            match (dim("cols"), dim("rows")) {
                (Some(c), Some(r)) => Ok(Some((c, r))),
                _ => Err(payload_error("size requires positive integer cols and rows").into_response()),
            }
        }
    }
}

pub(crate) fn pty_meta_row(m: &PersistentMeta) -> Value {
    let mut cmd: Vec<Value> = vec![json!(m.command)];
    cmd.extend(m.args.iter().map(|a| json!(a)));
    json!({
        "id": m.id,
        "session_id": m.session_id,
        "sessionID": m.session_id,
        "cols": m.cols,
        "rows": m.rows,
        "title": m.user_title.clone().unwrap_or_else(|| m.create_title.clone()),
        "checkpoint": Value::Null,
        "cmd": cmd,
        "cwd": m.cwd,
        "pid": m.pid,
        "created": m.created_ms,
    })
}

pub(crate) fn persist_pty_meta(s: &crate::AppState, m: &PersistentMeta) {
    let _ = s.engine.db.put_pty_state(&m.id, &pty_meta_row(m));
}

pub(crate) fn persist_all_pty_metas(s: &crate::AppState) {
    let rows: Vec<Value> = lock_persistent().iter().map(pty_meta_row).collect();
    for row in &rows {
        if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
            let _ = s.engine.db.put_pty_state(id, row);
        }
    }
}

/// Resolve the `shell` config for a location, mirroring upstream
/// `ShellSelect.resolve({priority:"config"})` for persistent terminals.
fn configured_shell_for_location(directory: &str) -> Option<String> {
    if !std::path::Path::new(directory).is_dir() {
        return None;
    }
    let configured = crate::config::load(directory)
        .raw
        .get("shell")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())?
        .to_string();
    let path = PathBuf::from(&configured);
    if path.is_absolute() {
        return path.is_file().then_some(configured);
    }
    if configured.contains('/') || configured.contains('\\') {
        return None;
    }
    crate::pty_ws::find_on_path(&configured).map(|p| p.display().to_string())
}

fn configured_shell_from_body_request(
    s: &crate::AppState,
    session_id: Option<&str>,
    pairs: &[(String, String)],
    headers: &HeaderMap,
) -> String {
    // An existing Session's Location wins; otherwise use the request Location
    // (`location[directory]` query or `x-opencode-directory` header), matching
    // upstream `configuredShell(locations, session?.location ?? requestRef)`.
    let session_dir = session_id.and_then(|id| s.engine.get(id)).and_then(|info| {
        info.pointer("/location/directory")
            .and_then(Value::as_str)
            .or_else(|| info.get("directory").and_then(Value::as_str))
            .map(str::to_owned)
    });
    let request_dir = crate::query_one(pairs, "location[directory]")
        .or_else(|| {
            headers
                .get("x-opencode-directory")
                .and_then(|v| v.to_str().ok())
                .map(crate::percent_decode_or_raw)
        })
        .unwrap_or_else(|| s.directory.clone());
    configured_shell_for_location(session_dir.as_deref().unwrap_or(&request_dir)).unwrap_or_else(default_ordinary_shell)
}

pub(crate) async fn persistent_create_impl(
    s: &crate::AppState,
    session_from_path: Option<String>,
    pairs: &[(String, String)],
    headers: &HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return payload_error("request body must be a JSON object").into_response(),
        }
    };
    if let Some(v) = parsed.get("args") {
        if !v.is_array() || v.as_array().is_some_and(|a| a.iter().any(|x| !x.is_string())) {
            return payload_error("args must be an array of strings").into_response();
        }
    }
    if let Some(v) = parsed.get("env") {
        if !v.is_object() {
            return payload_error("env must be an object").into_response();
        }
    }
    let args: Vec<String> = parsed
        .get("args")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let explicit_command = parsed
        .get("command")
        .and_then(|v| v.as_str())
        .filter(|c| !c.is_empty())
        .map(str::to_owned);
    let session_id = session_from_path
        .clone()
        .filter(|v| !v.is_empty())
        .or_else(|| parsed.get("sessionID").and_then(|v| v.as_str()).map(str::to_owned))
        .or_else(|| parsed.get("sessionId").and_then(|v| v.as_str()).map(str::to_owned))
        .unwrap_or_default();
    let command = explicit_command
        .unwrap_or_else(|| configured_shell_from_body_request(s, (!session_id.is_empty()).then_some(session_id.as_str()), pairs, headers));
    let title = parsed.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let (cols, rows) = match persistent_size(&parsed) {
        Ok(Some(sz)) => sz,
        Ok(None) => (80, 24),
        Err(resp) => return resp,
    };
    // cwd: absent -> "/" (upstream resolution); present must be an
    // existing directory, rejected before any spawn (exact upstream shape).
    let cwd_raw = parsed.get("cwd").and_then(|v| v.as_str()).unwrap_or("/").to_owned();
    let cwd_path = {
        let p = PathBuf::from(&cwd_raw);
        if p.is_absolute() {
            p
        } else {
            std::env::current_dir().unwrap_or_default().join(p)
        }
    };
    if !cwd_path.is_dir() {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!("cwd is not a directory: {cwd_raw}"),
                vec![("kind", json!("invalid_cwd")), ("field", json!("cwd"))],
            ),
        )
        .into_response();
    }
    let cwd_string = cwd_path.display().to_string();
    let mut cmd = vec![command.clone()];
    cmd.extend(args.iter().cloned());
    // R25-2 detached-daemon mode (`OPENCODE_RUST_PTY_ROOT` set): a
    // separate `__pty-daemon` process owns the terminal (survives
    // this server). Spawn/adopt it, then `create_pty` over the
    // protocol-9 socket; the daemon-assigned numeric id becomes
    // `pty_persistent_<n>`. Validation above (incl. cwd) runs first,
    // so invalid creates never start the daemon.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        let Some((_daemon_dir, reg)) = crate::pty_ws::ensure_external_daemon() else {
            return err_status(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::types::err_body(
                    "ServiceUnavailableError",
                    "failed to start persistent PTY daemon",
                    vec![("service", json!("opencode-pty"))],
                ),
            )
            .into_response();
        };
        let env_value = parsed.get("env").cloned().unwrap_or_else(|| json!({}));
        let request = json!({
            "op": "create_pty",
            "command": cmd,
            "cwd": cwd_string.clone(),
            "cols": cols,
            "rows": rows,
            "title": title,
            "group_id": session_id,
            "env": env_value,
        });
        let resp = crate::pty_ws::daemon_request_once(&reg, &request);
        let process = resp.as_ref().and_then(|r| r.get("process").cloned());
        let Some(process) = process else {
            let message = resp
                .as_ref()
                .and_then(|r| r.get("message"))
                .and_then(|v| v.as_str())
                .map_or_else(|| "daemon create_pty failed".to_owned(), str::to_owned);
            return err_status(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::types::err_body(
                    "ServiceUnavailableError",
                    &format!("failed to start persistent PTY: {message}"),
                    vec![("service", json!("opencode-pty"))],
                ),
            )
            .into_response();
        };
        let num = process.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
        PERSISTENT_COUNTER.fetch_max(num + 1, std::sync::atomic::Ordering::SeqCst);
        let id = format!("pty_persistent_{num}");
        let pty = process.get("pty").cloned().unwrap_or(json!({}));
        let meta = PersistentMeta {
            id: id.clone(),
            session_id: process.get("group_id").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
            create_title: pty.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
            user_title: pty
                .get("user_title")
                .and_then(|v| v.as_str())
                .filter(|t| !t.is_empty())
                .map(str::to_owned),
            command,
            args,
            cwd: cwd_string.clone(),
            cols,
            rows,
            pid: process
                .get("pid")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0),
            created_ms: process
                .get("started_at")
                .and_then(|v| v.as_i64())
                .unwrap_or_else(|| crate::types::now_ms()),
            handle: None,
        };
        let info = daemon_process_to_info(&process);
        persist_pty_meta(s, &meta);
        s.bus.publish(s.bus.envelope(
            "persistent-pty.added",
            None,
            json!({"sessionID": meta.session_id, "terminal": info.clone()}),
        ));
        {
            let mut guard = lock_persistent();
            if !guard.iter().any(|m| m.id == id) {
                guard.push(meta);
            }
        }
        return Json(json!({"data": info})).into_response();
    }
    // Spawn under pty_persistent_<n>; retry on the (rare) id collision.
    let mut spawned_id = None;
    for _ in 0..16 {
        let n = PERSISTENT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = format!("pty_persistent_{n}");
        // Sized spawn (R29-4): create cols/rows become the child's
        // real initial winsize when the script+wrapper chain is
        // present, and are recorded on the handle either way.
        match s.pty_hub.create_with_id_size(
            id.clone(),
            cmd.clone(),
            cwd_path.clone(),
            crate::pty_ws::TerminalSize::new(cols, rows),
        ) {
            Ok(id) => {
                spawned_id = Some(id);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return err_status(
                    StatusCode::SERVICE_UNAVAILABLE,
                    crate::types::err_body(
                        "ServiceUnavailableError",
                        &format!("failed to start persistent PTY: {e}"),
                        vec![("service", json!("opencode-pty"))],
                    ),
                )
                .into_response();
            }
        }
    }
    let Some(id) = spawned_id else {
        return err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                "failed to allocate persistent PTY id",
                vec![("service", json!("opencode-pty"))],
            ),
        )
        .into_response();
    };
    // R24-3 daemon layout: lazily create `<root>/<uuid>/service.json`
    // + socket listener on first successful create (root mode only;
    // never on invalid-cwd/failed spawns above, list or handoff).
    let _daemon = crate::pty_ws::ensure_persistent_daemon();
    let handle = s.pty_hub.get(&id);
    let meta = PersistentMeta {
        id: id.clone(),
        session_id,
        create_title: title,
        user_title: None,
        command,
        args,
        cwd: cwd_string,
        cols,
        rows,
        pid: handle.as_ref().map_or(0, |h| h.pid),
        created_ms: crate::types::now_ms(),
        handle,
    };
    let info = persistent_info(s, &meta);
    persist_pty_meta(s, &meta);
    s.bus.publish(s.bus.envelope(
        "persistent-pty.added",
        None,
        json!({"sessionID": meta.session_id, "terminal": info.clone()}),
    ));
    lock_persistent().push(meta);
    Json(json!({"data": info})).into_response()
}

pub(crate) async fn persistent_create_no_session(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    persistent_create_impl(&s, None, &pairs, &headers, body).await.into_response()
}

pub(crate) async fn persistent_create_session(
    State(s): State<crate::AppState>,
    Path(session_id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    persistent_create_impl(&s, Some(session_id), &pairs, &headers, body)
        .await
        .into_response()
}

pub(crate) fn persistent_list_infos(s: &crate::AppState, session_filter: Option<&str>) -> Vec<Value> {
    // R25-2: in root mode the detached daemon is authoritative
    // (restart adoption: a fresh server lists the survivor's
    // terminals). Unreachable daemon -> legacy local list below.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
            if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "list", "mode": "pty"})) {
                if let Some(processes) = resp.get("processes").and_then(|v| v.as_array()) {
                    let mut infos: Vec<Value> = Vec::new();
                    for process in processes {
                        adopt_daemon_process(s, process);
                        let group = process.get("group_id").and_then(|v| v.as_str()).unwrap_or("");
                        if session_filter.is_none_or(|f| group == f) {
                            infos.push(daemon_process_to_info(process));
                        }
                    }
                    return infos;
                }
            }
        }
    }
    let guard = lock_persistent();
    let mut metas: Vec<&PersistentMeta> = guard.iter().collect();
    metas.sort_by(|a, b| a.id.cmp(&b.id));
    metas
        .into_iter()
        .filter(|m| session_filter.is_none_or(|f| m.session_id == f))
        .map(|m| persistent_info(s, m))
        .collect()
}

pub(crate) async fn persistent_list_all(State(s): State<crate::AppState>) -> Json<Value> {
    Json(json!({"data": persistent_list_infos(&s, None)}))
}

pub(crate) async fn persistent_list_session(State(s): State<crate::AppState>, Path(session_id): Path<String>) -> Json<Value> {
    Json(json!({"data": persistent_list_infos(&s, Some(&session_id))}))
}

pub(crate) async fn persistent_get(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        match root_daemon_get(&s, &id) {
            Some(Some(process)) => {
                adopt_daemon_process(&s, &process);
                return Json(json!({"data": daemon_process_to_info(&process)})).into_response();
            }
            Some(None) => return pty_not_found(&id),
            None => {}
        }
    }
    match persistent_find(&s, &id) {
        Some(info) => Json(json!({"data": info})).into_response(),
        None => pty_not_found(&id),
    }
}

pub(crate) async fn persistent_update(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return payload_error("request body must be a JSON object").into_response(),
        }
    };
    // R25-2 root mode: forward resize/rename to the detached daemon
    // (validating exactly like the local path first), then answer
    // from a fresh daemon `get`. Reachable-not-found -> 404;
    // unreachable daemon -> fall through to the local path.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        let size_opt = match persistent_size(&parsed) {
            Err(resp) => return resp,
            Ok(v) => v,
        };
        let title_patch: Option<Option<String>> = match parsed.get("title") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(t)) => Some(if t.is_empty() { None } else { Some(t.clone()) }),
            Some(_) => return payload_error("title must be a string or null").into_response(),
        };
        if let Some(num) = persistent_daemon_num(&id) {
            if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
                if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "get", "id": num})) {
                    if resp.get("process").is_none() {
                        return pty_not_found(&id);
                    }
                    if let Some((cols, rows)) = size_opt {
                        // Forward the caller's attachment (upstream core
                        // resize authorizes against it) and record the
                        // session selection on success (core `command`).
                        let attachment_value = parsed
                            .get("attachmentID")
                            .and_then(|v| v.as_str())
                            .map(|a| json!(a))
                            .unwrap_or(Value::Null);
                        let resize_resp = crate::pty_ws::daemon_request_once(
                            &reg,
                            &json!({"op": "resize", "id": num, "attachment_id": attachment_value, "cols": cols, "rows": rows}),
                        );
                        if resize_resp.as_ref().and_then(|r| r.get("type")).and_then(|v| v.as_str()) == Some("ok") {
                            if let Some(group_id) = resp.pointer("/process/group_id").and_then(|v| v.as_str()) {
                                crate::pty_ws::persistent_select(group_id, &id);
                            }
                        }
                    }
                    if let Some(new_title) = &title_patch {
                        let title_value = new_title.as_ref().map_or(Value::Null, |t| json!(t));
                        let _ = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "rename", "id": num, "title": title_value}));
                    }
                    if let Some(fresh) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "get", "id": num})) {
                        if let Some(process) = fresh.get("process") {
                            adopt_daemon_process(&s, process);
                            let info = daemon_process_to_info(process);
                            if title_patch.is_some() {
                                let session_id = info.get("sessionID").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                                s.bus.publish(s.bus.envelope(
                                    "persistent-pty.updated",
                                    None,
                                    json!({"sessionID": session_id, "terminal": info.clone()}),
                                ));
                            }
                            return Json(json!({"data": info})).into_response();
                        }
                    }
                    return pty_not_found(&id);
                }
            }
        }
    }
    // Unknown id -> 404 on either path (checked before applying).
    {
        let guard = lock_persistent();
        if !guard.iter().any(|m| m.id == id) {
            return pty_not_found(&id);
        }
    }
    // Resize first (record-only against the stdio hub), then rename.
    match persistent_size(&parsed) {
        Err(resp) => return resp,
        Ok(None) => {}
        Ok(Some((cols, rows))) => {
            s.pty_hub.resize(&id, crate::pty_ws::TerminalSize::new(cols, rows));
            let mut selected_session: Option<String> = None;
            {
                let mut guard = lock_persistent();
                if let Some(m) = guard.iter_mut().find(|m| m.id == id) {
                    m.cols = cols;
                    m.rows = rows;
                    selected_session = Some(m.session_id.clone());
                }
            }
            // Upstream core resize marks the terminal as its session's
            // current (selection for `terminal/read`).
            if let Some(session_id) = selected_session {
                crate::pty_ws::persistent_select(&session_id, &id);
            }
        }
    }
    // title present: null clears user title; string sets it (empty -> None).
    let title_patch: Option<Option<String>> = match parsed.get("title") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(t)) => Some(if t.is_empty() { None } else { Some(t.clone()) }),
        Some(_) => return payload_error("title must be a string or null").into_response(),
    };
    let renamed = title_patch.is_some();
    if let Some(new_title) = title_patch {
        let mut guard = lock_persistent();
        if let Some(m) = guard.iter_mut().find(|m| m.id == id) {
            m.user_title = new_title;
        }
    }
    if let Some(m) = lock_persistent().iter().find(|m| m.id == id).map(|m| {
        (
            m.id.clone(),
            m.session_id.clone(),
            m.create_title.clone(),
            m.user_title.clone(),
            m.command.clone(),
            m.args.clone(),
            m.cwd.clone(),
            m.cols,
            m.rows,
            m.pid,
            m.created_ms,
            m.handle.clone(),
        )
    }) {
        let meta = PersistentMeta {
            id: m.0,
            session_id: m.1,
            create_title: m.2,
            user_title: m.3,
            command: m.4,
            args: m.5,
            cwd: m.6,
            cols: m.7,
            rows: m.8,
            pid: m.9,
            created_ms: m.10,
            handle: m.11,
        };
        persist_pty_meta(&s, &meta);
    }
    match persistent_find(&s, &id) {
        Some(info) => {
            if renamed {
                let session_id = info.get("sessionID").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                s.bus.publish(s.bus.envelope(
                    "persistent-pty.updated",
                    None,
                    json!({"sessionID": session_id, "terminal": info.clone()}),
                ));
            }
            Json(json!({"data": info})).into_response()
        }
        None => pty_not_found(&id),
    }
}

pub(crate) async fn persistent_delete(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    // R25-2 root mode: terminate on the detached daemon first;
    // local meta/DB cleanup follows either way when reachable.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        if let Some(num) = persistent_daemon_num(&id) {
            if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
                if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "terminate", "id": num})) {
                    let daemon_ok = resp.get("type").and_then(|v| v.as_str()) == Some("ok");
                    let removed_session = {
                        let mut guard = lock_persistent();
                        let session = guard.iter().find(|m| m.id == id).map(|m| m.session_id.clone());
                        guard.retain(|m| m.id != id);
                        session
                    };
                    let local_existed = removed_session.is_some();
                    s.pty_hub.kill(&id);
                    s.pty_persistent.kill(&id);
                    let _ = s.engine.db.delete_pty_state(&id);
                    PERSISTENT_CURRENT.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, v| v != &id);
                    if daemon_ok || local_existed {
                        s.bus.publish(s.bus.envelope(
                            "persistent-pty.removed",
                            None,
                            json!({"sessionID": removed_session.unwrap_or_default(), "ptyID": id}),
                        ));
                        return StatusCode::NO_CONTENT.into_response();
                    }
                    return pty_not_found(&id);
                }
            }
        }
    }
    let removed_session = {
        let mut guard = lock_persistent();
        let session = guard.iter().find(|m| m.id == id).map(|m| m.session_id.clone());
        guard.retain(|m| m.id != id);
        session
    };
    let Some(removed_session) = removed_session else {
        return pty_not_found(&id);
    };
    s.pty_hub.kill(&id);
    s.pty_persistent.kill(&id);
    let _ = s.engine.db.delete_pty_state(&id);
    PERSISTENT_CURRENT.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, v| v != &id);
    s.bus.publish(
        s.bus
            .envelope("persistent-pty.removed", None, json!({"sessionID": removed_session, "ptyID": id})),
    );
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn persistent_snapshot(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    // R25-2 root mode: snapshot text/offsets live in the detached
    // daemon (this is the restart-adoption read path). Reachable
    // error -> 404; unreachable -> legacy local snapshot below.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        if let Some(num) = persistent_daemon_num(&id) {
            if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
                if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "snapshot", "id": num})) {
                    if resp.get("type").and_then(|v| v.as_str()) == Some("error") {
                        return pty_not_found(&id);
                    }
                    if let Some(process) = resp.get("process") {
                        adopt_daemon_process(&s, process);
                        let text = resp.get("text").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                        let info = daemon_process_to_info(process);
                        let cursor_x = resp.get("cursor_x").and_then(|v| v.as_u64()).unwrap_or(0);
                        let cursor_y = resp.get("cursor_y").and_then(|v| v.as_u64()).unwrap_or(0);
                        // Pass the daemon checkpoint through; fall back
                        // to the snapshot text when the daemon sent none.
                        let checkpoint_resp = resp.get("checkpoint_base64").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                        let checkpoint = if !checkpoint_resp.is_empty() {
                            checkpoint_resp
                        } else if !text.is_empty() {
                            crate::pty_ws::base64_encode(text.as_bytes())
                        } else {
                            checkpoint_resp
                        };
                        return Json(
                            json!({"data": {"info": info, "text": text, "checkpoint": checkpoint, "cursor": {"x": cursor_x, "y": cursor_y}}}),
                        )
                        .into_response();
                    }
                }
            }
        }
    }
    // Meta-first (preserves 404 + correct title/session): Info already
    // carries handoff fields and hub output offsets via persistent_info;
    // text comes from the live hub handle's captured ring, falling back
    // to a persistent-store-only (imported) session's ring when no hub
    // handle exists. Checkpoint likewise from the persistent store.
    if let Some(mut info) = persistent_find(&s, &id) {
        let local = s.pty_persistent.snapshot(&id);
        let hub_handle = s.pty_hub.get(&id);
        let text = match &hub_handle {
            // Atomic text+offsets: persistent_find built info before
            // this read, so replace its output with the same locked
            // snapshot the text came from (a reader append between
            // separate reads would pair new text with a stale tail).
            Some(h) => {
                let (text, output) = h.snapshot_text_and_output();
                if let Some(obj) = info.as_object_mut() {
                    obj.insert("output".to_string(), output);
                }
                text
            }
            None => local
                .as_ref()
                .and_then(|v| v.get("text").and_then(|t| t.as_str()).map(str::to_owned))
                .unwrap_or_default(),
        };
        let checkpoint = local
            .as_ref()
            .and_then(|v| v.get("checkpoint").and_then(|t| t.as_str()).map(str::to_owned))
            .unwrap_or_default();
        // No stored screen checkpoint: a live hub handle answers
        // with its real VT checkpoint (`PtyHandle::checkpoint_base64`,
        // round42 VT leg); only the hub-less fallback stands the
        // snapshot text in (non-empty whenever the screen has content).
        let checkpoint = if checkpoint.is_empty() && !text.is_empty() {
            match &hub_handle {
                Some(h) => {
                    let from_vt = h.checkpoint_base64();
                    if from_vt.is_empty() {
                        crate::pty_ws::base64_encode(text.as_bytes())
                    } else {
                        from_vt
                    }
                }
                None => crate::pty_ws::base64_encode(text.as_bytes()),
            }
        } else {
            checkpoint
        };
        return Json(json!({"data": {"info": info, "text": text, "checkpoint": checkpoint, "cursor": {"x": 0, "y": 0}}})).into_response();
    }
    // No meta: preserve the persistent-store-only hit (imported
    // sessions) as before; hub-only ids no longer bridge (R23-17).
    if let Some(mut snap) = s.pty_persistent.snapshot(&id) {
        // Merge server-global handoff signal fields (store info lacks
        // them) — legacy mode only; upstream-exact mode leaves the
        // store Info schema-exact (R24-3, see persistent_info).
        if !crate::pty_ws::persistent_upstream_exact_shapes() {
            let hs = handoff_snapshot();
            if let Some(info) = snap.get_mut("info").and_then(|v| v.as_object_mut()) {
                info.insert("handoffInFlight".to_string(), json!(hs.in_flight));
                info.insert("in_flight".to_string(), json!(hs.in_flight));
                info.insert("savedScripts".to_string(), json!(hs.saved_scripts.clone()));
                info.insert("handoffRuns".to_string(), json!(hs.runs));
                info.insert("handoffDiscards".to_string(), json!(hs.discards));
            }
        }
        return Json(json!({"data": snap})).into_response();
    }
    pty_not_found(&id)
}

pub(crate) async fn persistent_read(
    State(s): State<crate::AppState>,
    Path(session_id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let lines_param: Option<u64> = match q.get("lines") {
        None => None,
        Some(raw) => {
            let valid = raw.parse::<i64>().is_ok_and(|n| (1..=65535).contains(&n)) && !raw.contains('.');
            if !valid {
                return payload_error("lines must be an integer between 1 and 65535").into_response();
            }
            raw.parse::<u64>().ok()
        }
    };
    // Upstream core `read`: the session's *selected* terminal only —
    // set by controller attach or control/input/resize activity
    // (`PersistentPty.current`), never by create/list/snapshot. No
    // selection (or a stale selection naming a removed/another
    // session's terminal) reads `null`.
    let Some(pty_id) = crate::pty_ws::persistent_selected(&session_id) else {
        return Json(json!({"data": Value::Null})).into_response();
    };
    let meta = {
        let guard = lock_persistent();
        guard
            .iter()
            .find(|m| m.id == pty_id && m.session_id == session_id)
            .map(|m| PersistentMeta {
                id: m.id.clone(),
                session_id: m.session_id.clone(),
                create_title: m.create_title.clone(),
                user_title: m.user_title.clone(),
                command: m.command.clone(),
                args: m.args.clone(),
                cwd: m.cwd.clone(),
                cols: m.cols,
                rows: m.rows,
                pid: m.pid,
                created_ms: m.created_ms,
                handle: m.handle.clone(),
            })
    };
    let Some(meta) = meta else {
        crate::pty_ws::persistent_clear_selection(&session_id, &pty_id);
        return Json(json!({"data": Value::Null})).into_response();
    };

    // Gather (title, cwd, foreground, cols, rows, full text): the
    // detached daemon snapshot in root mode, the live hub handle
    // locally.
    let mut gathered: Option<(String, String, Value, u16, u16, String)> = None;
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        if let Some(num) = persistent_daemon_num(&pty_id) {
            if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
                if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "snapshot", "id": num})) {
                    if let Some(process) = resp.get("process").cloned() {
                        adopt_daemon_process(&s, &process);
                        let info = daemon_process_to_info(&process);
                        let cols = info.pointer("/size/cols").and_then(|v| v.as_u64()).unwrap_or(80);
                        let rows = info.pointer("/size/rows").and_then(|v| v.as_u64()).unwrap_or(24);
                        gathered = Some((
                            info.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                            info.get("cwd").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                            info.get("foregroundProcess").cloned().unwrap_or(Value::Null),
                            u16::try_from(cols).unwrap_or(80),
                            u16::try_from(rows).unwrap_or(24),
                            resp.get("text").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                        ));
                    }
                }
            }
        }
    }
    let (title, cwd, foreground, cols, rows, text) = match gathered {
        Some(g) => g,
        None => {
            let handle = s.pty_hub.get(&meta.id).or_else(|| meta.handle.clone());
            let text = match &handle {
                Some(h) => h.snapshot_text(),
                None => s
                    .pty_persistent
                    .snapshot(&meta.id)
                    .and_then(|v| v.get("text").and_then(|t| t.as_str()).map(str::to_owned))
                    .unwrap_or_default(),
            };
            let (cols, rows) = handle
                .as_ref()
                .map(|h| {
                    let size = h.size();
                    (size.cols, size.rows)
                })
                .unwrap_or((meta.cols, meta.rows));
            (
                persistent_effective_title(&meta.user_title, handle.as_ref().and_then(|h| h.shell_title()), &meta.create_title),
                meta.cwd.clone(),
                handle
                    .as_ref()
                    .and_then(|h| h.foreground_process())
                    .map_or(Value::Null, |name| json!(name)),
                cols,
                rows,
                text,
            )
        }
    };

    // Screen projection: the last `lines` physical lines of the
    // snapshot text (terminal height when `lines` is omitted). The
    // trailing empty segment after a final newline counts as a
    // screen line, matching upstream's emulator rows.
    let want = lines_param.unwrap_or(u64::from(rows.max(1))) as usize;
    let split: Vec<&str> = text.split('\n').collect();
    let screen_lines: &[&str] = if split.len() > want {
        &split[split.len() - want..]
    } else {
        &split[..]
    };
    let screen_text = screen_lines.join("\n");
    let cursor_x = screen_lines
        .last()
        .map(|line| line.chars().count())
        .unwrap_or(0)
        .min(usize::from(cols));
    let cursor_y = screen_lines.len().saturating_sub(1);
    Json(json!({"data": {
        "ptyID": meta.id,
        "title": title,
        "cwd": cwd,
        "foregroundProcess": foreground,
        "screen": {
            "text": screen_text,
            "cols": cols,
            "rows": rows,
            "cursor": {"x": cursor_x, "y": cursor_y},
        },
    }}))
    .into_response()
}

pub(crate) async fn persistent_connect_token(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Guard before existence: custom header (forces CORS preflight) and,
    // when both Origin+Host are present, a same-host Origin. Absent Origin
    // (non-browser fetch) is allowed, matching upstream tests.
    let header_ok = header_str(&headers, "x-opencode-ticket").as_deref() == Some("1");
    let origin_ok = match (header_str(&headers, "origin"), header_str(&headers, "host")) {
        (Some(origin), Some(host)) => origin.contains(&host) || crate::is_allowed_cors_origin_in(&origin, &s.directory),
        _ => true,
    };
    if !header_ok || !origin_ok {
        return err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid persistent PTY connect token request", Vec::new()),
        );
    }
    if persistent_find(&s, &id).is_none() {
        // R25-2: after a restart the meta may only exist on the
        // detached daemon; adopt it before declaring 404.
        if crate::pty_ws::persistent_pty_root_from_env().is_some() {
            adopt_from_daemon(&s, &id);
        }
        if persistent_find(&s, &id).is_none() {
            return pty_not_found(&id);
        }
    }
    let ticket = s.pty_tickets.mint(&id);
    Json(json!({"data": {"ticket": ticket, "expires_in": crate::pty_ws::TICKET_TTL_SECS}})).into_response()
}

/// Upgrade then close 4404 `terminal unavailable` (upstream connect
/// upgrades before the daemon attach can fail).
pub(crate) async fn upgrade_terminal_unavailable(req: axum::extract::Request) -> axum::response::Response {
    use axum::extract::FromRequestParts;
    let (mut parts, _body) = req.into_parts();
    match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws
            .on_upgrade(|socket| crate::pty_ws::ws_handler_terminal_unavailable(socket))
            .into_response(),
        Err(e) => e.into_response(),
    }
}

pub(crate) async fn persistent_connect(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> impl IntoResponse {
    // Ticket consumed atomically BEFORE existence check / upgrade.
    if let Some(ticket) = q.get("ticket") {
        if !s.pty_tickets.consume(ticket, &id) {
            return err_status(
                StatusCode::FORBIDDEN,
                crate::types::err_body("ForbiddenError", "Invalid persistent PTY connect ticket", Vec::new()),
            )
            .into_response();
        }
    } else {
        // No ticket: a disallowed Origin is rejected before cursor
        // validation; allowed/same-host origins proceed to it.
        let origin_ok = match (header_str(&headers, "origin"), header_str(&headers, "host")) {
            (Some(o), Some(h)) => o.contains(&h) || crate::is_allowed_cors_origin_in(&o, &s.directory),
            _ => true,
        };
        if !origin_ok {
            return err_status(
                StatusCode::FORBIDDEN,
                crate::types::err_body("ForbiddenError", "Invalid persistent PTY connect ticket", Vec::new()),
            )
            .into_response();
        }
    }
    if let Some(raw) = q.get("cursor") {
        let valid = raw.parse::<i64>().is_ok_and(|n| n >= 0);
        if !valid {
            return payload_error("cursor must be a non-negative integer").into_response();
        }
    }
    let cursor: u64 = q
        .get("cursor")
        .and_then(|raw| raw.parse::<i64>().ok())
        .filter(|n| *n >= 0)
        .map(|n| n as u64)
        .unwrap_or(0);
    // Upstream connect query: attachment_id (generated when absent),
    // role (controller unless `observer`), takeover, input_protocol.
    let attachment_id = q
        .get("attachment_id")
        .cloned()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| crate::types::gen_id("attach"));
    let role_controller = q.get("role").map(|r| r.as_str()) != Some("observer");
    let takeover = q.get("takeover").map(|r| r.as_str()) == Some("true");
    let framed_input = q.get("input_protocol").map(|r| r.as_str()) == Some("1");
    // R25-2 root mode: attach via the detached daemon's `subscribe`
    // stream (replay from cursor + live output; input/resize ride
    // the same connection). Reachable-not-found upgrades then closes
    // 4404 (ticket already consumed above); unreachable daemon ->
    // local hub attach below. Selection is recorded by the WS
    // handlers on granted-controller attach / control-input activity.
    if crate::pty_ws::persistent_pty_root_from_env().is_some() {
        if let Some(num) = persistent_daemon_num(&id) {
            if let Some((_, reg)) = crate::pty_ws::daemon_registration_from_env() {
                if let Some(resp) = crate::pty_ws::daemon_request_once(&reg, &json!({"op": "get", "id": num})) {
                    let Some(process) = resp.get("process").cloned() else {
                        return upgrade_terminal_unavailable(req).await;
                    };
                    adopt_daemon_process(&s, &process);
                    let group_id = process.get("group_id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                    let params = crate::pty_ws::PersistentAttachParams {
                        cursor,
                        attachment_id,
                        role_controller,
                        takeover,
                        framed_input,
                        info: daemon_process_to_info(&process),
                        session_id: group_id,
                    };
                    use axum::extract::FromRequestParts;
                    let (mut parts, _body) = req.into_parts();
                    return match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
                        Ok(ws) => ws
                            .on_upgrade(move |socket| crate::pty_ws::ws_handler_daemon(socket, reg, num, params))
                            .into_response(),
                        Err(e) => e.into_response(),
                    };
                }
            }
        }
    }
    let Some(handle) = s.pty_hub.get(&id) else {
        return upgrade_terminal_unavailable(req).await;
    };
    let session_id = lock_persistent()
        .iter()
        .find(|m| m.id == id)
        .map(|m| m.session_id.clone())
        .unwrap_or_default();
    let params = crate::pty_ws::PersistentAttachParams {
        cursor,
        attachment_id,
        role_controller,
        takeover,
        framed_input,
        info: persistent_find(&s, &id).unwrap_or(Value::Null),
        session_id,
    };
    // Attach to the existing hub child at `cursor` (attached frame,
    // replay, then live); disconnect detaches only the socket, the
    // persistent child survives (ws_handler_attached guarantee).
    // Manual upgrade extraction (like ordinary pty_connect) so the
    // guard/cursor checks above run before upgrade validation.
    use axum::extract::FromRequestParts;
    let (mut parts, _body) = req.into_parts();
    match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws
            .on_upgrade(move |socket| crate::pty_ws::ws_handler_attached(socket, handle, params))
            .into_response(),
        Err(e) => e.into_response(),
    }
}

// --- persistent-pty handoff signal (upstream persistent-pty-handoff.ts) ---
// Server-global "being replaced" signal (ServerHandoff, TTL 120 s): set
// first by POST handoff whether or not a daemon exists, concurrent POSTs
// share the one in-flight run (upstream `cachedInvalidateWithTTL(run,
// ServerHandoff.TTL)`, persistent-pty-handoff.ts:70 — the result is
// cached only once the run settles), and reset (upstream failure path
// and shutdown share it) clears the signal, then discards saved
// scripts, then invalidates the cache — in that order. This server
// has no daemon and no Code Mode saved-script store wired in this
// section, so the daemon step answers `{handoff: null}` (upstream's
// no-daemon success — not an error, not a fabricated ticket) and
// `savedScripts` stays honestly empty; `handoffRuns`/`handoffDiscards`
// count actual runs and discard-step executions so the cache/reset
// cycle is wire-visible in Info/snapshot.info and the handoff response.
pub(crate) struct HandoffSignalState {
    active_until_ms: i64,
    cached: bool,
    runs: u64,
    discards: u64,
    saved_scripts: Vec<String>,
    /// The one in-flight run, if any: followers subscribe to this watch
    /// channel and share its settled outcome (upstream
    /// `cachedInvalidateWithTTL` sharing one run, :70). Held only while
    /// the run is pending — never for a completed (cached) result.
    in_flight: Option<HandoffFlight>,
}

#[derive(Clone)]
pub(crate) struct HandoffSnapshot {
    in_flight: bool,
    saved_scripts: Vec<String>,
    runs: u64,
    discards: u64,
}

/// Shared handle to an in-flight run's outcome channel (`Ok(snapshot)`
/// on success, `Err(())` on the run's timeout/failure path).
pub(crate) type HandoffFlight = Arc<tokio::sync::watch::Sender<Option<Result<HandoffSnapshot, ()>>>>;

pub(crate) static HANDOFF_SIGNAL: std::sync::LazyLock<Mutex<HandoffSignalState>> = std::sync::LazyLock::new(|| {
    Mutex::new(HandoffSignalState {
        active_until_ms: 0,
        cached: false,
        runs: 0,
        discards: 0,
        saved_scripts: Vec::new(),
        in_flight: None,
    })
});

/// Upstream `ServerHandoff.TTL` / daemon ticket lifetime: 120 s.
pub(crate) const HANDOFF_TTL_MS: i64 = 120_000;

/// Upstream `PTY_TIMEOUT` (`persistent-pty-handoff.ts`): when Code Mode
/// prepared scripts, daemon preparation gets this much of the client's
/// request budget (one second) unless an explicit timeout overrides it.
pub(crate) const HANDOFF_DEFAULT_CAP_MS: u64 = 1_000;

/// Upstream timeout error text (`persistent-pty-handoff.ts:60`:
/// `new PersistentPty.UnavailableError({ message: "process daemon
/// handoff preparation timed out" })` inside the run's
/// `Effect.timeoutOrElse`); surfaced here as the 503
/// `ServiceUnavailableError` body for this route.
pub(crate) const HANDOFF_TIMEOUT_MESSAGE: &str = "process daemon handoff preparation timed out";

pub(crate) fn lock_handoff() -> MutexGuard<'static, HandoffSignalState> {
    HANDOFF_SIGNAL.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn handoff_expire_locked(state: &mut HandoffSignalState, now_ms: i64) {
    if now_ms >= state.active_until_ms {
        state.active_until_ms = 0;
        state.cached = false;
        state.saved_scripts.clear();
        // An in-flight run is not cancelled by signal expiry: a later
        // caller still joins it instead of starting a second run.
    }
}

pub(crate) fn handoff_snapshot_of(state: &HandoffSignalState, now_ms: i64) -> HandoffSnapshot {
    HandoffSnapshot {
        in_flight: now_ms < state.active_until_ms,
        saved_scripts: state.saved_scripts.clone(),
        runs: state.runs,
        discards: state.discards,
    }
}

/// Current signal state, applying TTL expiry lazily (signal and cached
/// result expire together, as upstream `cachedInvalidateWithTTL`).
pub(crate) fn handoff_snapshot() -> HandoffSnapshot {
    let now_ms = crate::types::now_ms();
    let mut state = lock_handoff();
    handoff_expire_locked(&mut state, now_ms);
    handoff_snapshot_of(&state, now_ms)
}

/// Whether a server handoff is currently in flight (upstream
/// `ServerHandoff.active()`): Code Mode refuses to start new full scripts
/// while this is true.
pub(crate) fn handoff_active() -> bool {
    let now_ms = crate::types::now_ms();
    let mut state = lock_handoff();
    handoff_expire_locked(&mut state, now_ms);
    now_ms < state.active_until_ms
}

/// Upstream `reset` (uninterruptible): clear the signal BEFORE discarding
/// saved scripts, then invalidate the cached result.
pub(crate) fn handoff_reset_locked(state: &mut HandoffSignalState) {
    state.active_until_ms = 0;
    state.saved_scripts.clear();
    state.discards += 1;
    state.cached = false;
    // Detach any in-flight run so the next POST starts a fresh one;
    // callers already holding that flight still receive its outcome.
    state.in_flight = None;
}

/// Role of one POST caller w.r.t. the shared handoff run.
pub(crate) enum HandoffBegin {
    /// A previously completed run's result, still within TTL: returned
    /// without re-running (upstream cache hit, :70).
    Cached(HandoffSnapshot),
    /// This caller owns the run and must settle it via
    /// `handoff_complete_success` / `handoff_complete_timeout`.
    Leader(HandoffFlight),
    /// A run is already in flight: this caller waits for and shares
    /// that run's outcome instead of starting a second one (upstream
    /// concurrent requests single-flight, test :170 `calls == 1`).
    Follower(HandoffFlight),
}

/// Begin (or join) the shared POST handoff run. Mirrors upstream run
/// order (`persistent-pty-handoff.ts:44-70`): `begin()` the signal
/// first (`:46`), then prepare/daemon run *outside* the lock, and the
/// result enters the cache only after the run succeeds
/// (`cachedInvalidateWithTTL(run, ServerHandoff.TTL)` `:70` caches the
/// settled run). The previous mark-cached-before-run shape returned a
/// premature success to callers arriving mid-run even when that run
/// later timed out.
pub(crate) fn handoff_begin() -> HandoffBegin {
    let now_ms = crate::types::now_ms();
    let mut state = lock_handoff();
    handoff_expire_locked(&mut state, now_ms);
    if let Some(flight) = &state.in_flight {
        return HandoffBegin::Follower(flight.clone());
    }
    if state.cached {
        return HandoffBegin::Cached(handoff_snapshot_of(&state, now_ms));
    }
    state.active_until_ms = now_ms + HANDOFF_TTL_MS;
    state.runs += 1;
    // Prepare step is the caller's (no Code Mode saved-script store in
    // this server, so nothing is saved and `saved_scripts` remains
    // empty); daemon step: no daemon/owner connection here, so
    // upstream answers `{handoff: null}` — a success, and the signal
    // stays active. `cached` is deliberately NOT set here: it is set
    // by `handoff_complete_success` once the run has actually run.
    let (tx, _rx) = tokio::sync::watch::channel(None);
    let flight: HandoffFlight = Arc::new(tx);
    state.in_flight = Some(flight.clone());
    HandoffBegin::Leader(flight)
}

pub(crate) fn handoff_flight_is_current(state: &HandoffSignalState, flight: &HandoffFlight) -> bool {
    state.in_flight.as_ref().is_some_and(|current| Arc::ptr_eq(current, flight))
}

/// Settle the shared run as succeeded: cache the result (now, after the
/// run — upstream `:70`), detach the flight, and publish the outcome
/// snapshot to every follower. A flight detached by a shutdown reset
/// mid-run does not resurrect the cache.
pub(crate) fn handoff_complete_success(flight: &HandoffFlight) -> HandoffSnapshot {
    let now_ms = crate::types::now_ms();
    let snap = {
        let mut state = lock_handoff();
        handoff_expire_locked(&mut state, now_ms);
        if handoff_flight_is_current(&state, flight) {
            state.cached = true;
            state.in_flight = None;
        }
        handoff_snapshot_of(&state, now_ms)
    };
    let _ = flight.send(Some(Ok(snap.clone())));
    snap
}

/// Settle the shared run as timed out: run the failure-path reset
/// (upstream `onExit` -> `reset`, `:68` — signal cleared, scripts
/// discarded, cache invalidated) once, then publish the failure to
/// every follower so no caller observes a premature success.
pub(crate) fn handoff_complete_timeout(flight: &HandoffFlight) {
    {
        let mut state = lock_handoff();
        if handoff_flight_is_current(&state, flight) {
            handoff_reset_locked(&mut state);
        }
    }
    let _ = flight.send(Some(Err(())));
}

/// Wait for the shared run's outcome (success snapshot or timed-out).
pub(crate) async fn handoff_wait_flight(flight: &HandoffFlight) -> Result<HandoffSnapshot, ()> {
    let mut rx = flight.subscribe();
    match rx.wait_for(|outcome| outcome.is_some()).await {
        Ok(outcome) => outcome.clone().unwrap_or(Err(())),
        // Sender dropped before settling: unreachable while the leader
        // holds its flight handle, treated as a failed run.
        Err(_) => Err(()),
    }
}

/// Simulated prepare latency (`OPENCODE_RUST_HANDOFF_PREPARE_DELAY_MS`,
/// test injection only; default 0).
pub(crate) fn handoff_prepare_delay_ms() -> u64 {
    crate::types::env_var_compat("OPENCODE_RUST_HANDOFF_PREPARE_DELAY_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

/// The run's timeout cap: explicit `OPENCODE_RUST_HANDOFF_TIMEOUT_MS`
/// when set, else upstream's default once Code Mode prepared scripts
/// (`OPENCODE_RUST_HANDOFF_PREPARED_SCRIPTS` > 0 selects the 1 s
/// `HANDOFF_DEFAULT_CAP_MS`); no scripts means no cap (upstream `:50`).
pub(crate) fn handoff_cap_ms() -> Option<u64> {
    let prepared_scripts: usize = crate::types::env_var_compat("OPENCODE_RUST_HANDOFF_PREPARED_SCRIPTS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    crate::types::env_var_compat("OPENCODE_RUST_HANDOFF_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .or(if prepared_scripts > 0 { Some(HANDOFF_DEFAULT_CAP_MS) } else { None })
}

/// The 503 timeout error response (upstream message constant above).
pub(crate) fn handoff_timeout_response() -> axum::response::Response {
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body(
            "ServiceUnavailableError",
            HANDOFF_TIMEOUT_MESSAGE,
            vec![("service", json!("opencode-pty"))],
        ),
    )
    .into_response()
}

pub(crate) async fn persistent_shutdown(State(s): State<crate::AppState>) -> StatusCode {
    crate::pty_ws::close_all_client_mcp(crate::pty_ws::CLIENT_MCP_CLOSE_SERVICE_RESTART);
    persist_all_pty_metas(&s);
    // Upstream `endpoint.shutdown` reset runs before `pty.shutdown`:
    // signal cleared first, saved scripts discarded, cache invalidated.
    handoff_reset_locked(&mut lock_handoff());
    let ids: Vec<String> = lock_persistent().drain(..).map(|m| m.id).collect();
    for id in ids {
        s.pty_hub.kill(&id);
    }
    PERSISTENT_CURRENT.lock().unwrap_or_else(|e| e.into_inner()).clear();
    // R24-3: upstream `pty.shutdown` also stops the daemon (its
    // `service.json` disappears); a later create restarts the listener
    // in the same directory. No-op when no daemon was created.
    crate::pty_ws::persistent_daemon_shutdown();
    StatusCode::NO_CONTENT
}

pub(crate) async fn persistent_handoff(State(s): State<crate::AppState>) -> impl IntoResponse {
    persist_all_pty_metas(&s);
    // Explicit receiving-side import: persisted rows become visible only
    // via handoff (second-server isolation until handoff, r14).
    let rows = s.engine.db.list_pty_states().unwrap_or_default();
    if !rows.is_empty() {
        let mut max_suffix: u64 = 0;
        {
            let mut guard = lock_persistent();
            for row in &rows {
                let Some(id) = row.get("id").and_then(|v| v.as_str()).map(|x| x.to_string()) else {
                    continue;
                };
                if let Some(suffix) = id.strip_prefix("pty_persistent_").and_then(|x| x.parse::<u64>().ok()) {
                    max_suffix = max_suffix.max(suffix);
                }
                if guard.iter().any(|m| m.id == id) {
                    continue;
                }
                let cmd: Vec<String> = row
                    .get("cmd")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(|x| x.to_string())).collect())
                    .unwrap_or_default();
                let (command, args) = match cmd.split_first() {
                    Some((first, rest)) => (first.clone(), rest.to_vec()),
                    None => (String::new(), Vec::new()),
                };
                let handle = s.pty_hub.get(&id);
                guard.push(PersistentMeta {
                    id,
                    session_id: row
                        .get("session_id")
                        .or_else(|| row.get("sessionID"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    create_title: row.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    user_title: None,
                    command,
                    args,
                    cwd: row.get("cwd").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    cols: row
                        .get("cols")
                        .and_then(|v| v.as_u64())
                        .and_then(|n| u16::try_from(n).ok())
                        .unwrap_or(80),
                    rows: row
                        .get("rows")
                        .and_then(|v| v.as_u64())
                        .and_then(|n| u16::try_from(n).ok())
                        .unwrap_or(24),
                    pid: row
                        .get("pid")
                        .and_then(|v| v.as_u64())
                        .and_then(|n| u32::try_from(n).ok())
                        .unwrap_or(0),
                    created_ms: row.get("created").and_then(|v| v.as_i64()).unwrap_or(0),
                    handle,
                });
            }
        }
        if max_suffix > 0 {
            PERSISTENT_COUNTER.fetch_max(max_suffix + 1, std::sync::atomic::Ordering::SeqCst);
        }
        let _ = s.pty_persistent.import_state(&rows);
    }
    // Shared single-flight run (upstream `cachedInvalidateWithTTL(run,
    // ServerHandoff.TTL)`, persistent-pty-handoff.ts:70): a completed
    // run is served from cache, a concurrent caller joins the in-flight
    // run and shares its outcome, and only the leader executes the
    // prepare/daemon step. Simulated slow prepare/daemon step (test
    // injection, upstream persistent-pty-handoff.test.ts:105/120/138/157
    // budget matrix): `OPENCODE_RUST_HANDOFF_PREPARE_DELAY_MS` (default
    // 0) is the simulated latency, capped per `handoff_cap_ms`.
    // Exceeding the cap fails the whole run with the upstream
    // "process daemon handoff preparation timed out" message (:60) and
    // runs the failure-path reset (signal cleared, scripts discarded,
    // cache invalidated).
    let snap = match handoff_begin() {
        HandoffBegin::Cached(snap) => snap,
        HandoffBegin::Leader(flight) => {
            // Upstream timeout wraps the daemon step inside the shared
            // run itself (`timeoutOrElse`, :52-63), so this leader's cap
            // runs from the run's start.
            let delay_ms = handoff_prepare_delay_ms();
            if delay_ms > 0 {
                let delay = std::time::Duration::from_millis(delay_ms);
                let timed_out = match handoff_cap_ms() {
                    Some(cap) => tokio::time::timeout(std::time::Duration::from_millis(cap), tokio::time::sleep(delay))
                        .await
                        .is_err(),
                    None => {
                        tokio::time::sleep(delay).await;
                        false
                    }
                };
                if timed_out {
                    handoff_complete_timeout(&flight);
                    return handoff_timeout_response();
                }
            }
            handoff_complete_success(&flight)
        }
        HandoffBegin::Follower(flight) => {
            // Join the in-flight run: wait for its shared outcome. The
            // follower's own cap runs from this join point; with the
            // leader's in-run cap (from run start) the leader's timeout
            // settles the flight first, so a follower whose own cap
            // expires here simply reports the timeout for itself while
            // the leader still owns the reset.
            let outcome = match handoff_cap_ms() {
                Some(cap) => match tokio::time::timeout(std::time::Duration::from_millis(cap), handoff_wait_flight(&flight)).await {
                    Ok(outcome) => outcome,
                    Err(_) => Err(()),
                },
                None => handoff_wait_flight(&flight).await,
            };
            match outcome {
                Ok(snap) => snap,
                Err(()) => return handoff_timeout_response(),
            }
        }
    };
    // R24-3 upstream-exact mode (daemon root or handoff directory
    // configured): upstream `endpoint.handoff` returns the bare
    // `{handoff}` object — `null` when no daemon owner exists (never
    // started, or shut down), otherwise the prepared
    // `{directory, instanceID, ticket, expiresAt}`. The exact-match
    // assertion at upstream persistent-pty.test.ts:335 rejects any
    // `data` wrapper or diagnostic extras here. This must NOT create
    // the daemon directory (the test asserts the root still does not
    // exist after this POST), hence `persistent_daemon_if_created`.
    if crate::pty_ws::persistent_upstream_exact_shapes() {
        // In-process daemon when created; else a live detached
        // daemon's prepared ticket via its owner connection (R25-2).
        // Neither path creates the daemon directory.
        let handoff = crate::pty_ws::persistent_handoff_value();
        return Json(json!({"handoff": handoff})).into_response();
    }
    // No daemon process in this server: honest null handoff (both the
    // spec's bare {handoff} wrapper and {data:{handoff}} are carried,
    // as before), plus additive signal-state fields also carried in Info.
    Json(json!({
        "handoff": Value::Null,
        "data": {
            "handoff": Value::Null,
            "handoffInFlight": snap.in_flight,
            "in_flight": snap.in_flight,
            "savedScripts": snap.saved_scripts.clone(),
            "handoffRuns": snap.runs,
            "handoffDiscards": snap.discards,
        },
        "handoffInFlight": snap.in_flight,
        "in_flight": snap.in_flight,
        "savedScripts": snap.saved_scripts,
        "handoffRuns": snap.runs,
        "handoffDiscards": snap.discards,
    }))
    .into_response()
}
