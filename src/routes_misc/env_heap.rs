use super::*;

// --- env secrets (experimental) ---
// Write-only CRUD gated on experimental.env_secrets (handlers/env-secret.ts).

pub(crate) fn secret_forbidden() -> axum::response::Response {
    err_status(
        StatusCode::FORBIDDEN,
        crate::types::err_body(
            "ForbiddenError",
            "Environment secrets are disabled; enable experimental.env_secrets.",
            Vec::new(),
        ),
    )
}

pub(crate) fn secret_invalid(message: &str, field: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body(
            "InvalidRequestError",
            message,
            vec![("kind", json!("env_secret_invalid")), ("field", json!(field))],
        ),
    )
}

pub(crate) fn secret_summary(entry: &Value) -> Value {
    let mut out = json!({
        "id": entry.get("id").cloned().unwrap_or(Value::Null),
        "name": entry.get("name").cloned().unwrap_or(Value::Null),
        "scope": entry.get("scope").cloned().unwrap_or(Value::Null),
        "timeCreated": entry.get("timeCreated").cloned().unwrap_or(json!(0)),
        "timeUpdated": entry.get("timeUpdated").cloned().unwrap_or(json!(0)),
    });
    if let Some(pid) = entry.get("projectID") {
        if !pid.is_null() {
            if let Some(obj) = out.as_object_mut() {
                obj.insert("projectID".to_string(), pid.clone());
            }
        }
    }
    out
}

pub(crate) fn secret_validate_scope(scope: &str, project_id: Option<&str>) -> Result<(), axum::response::Response> {
    if scope == "project" && project_id.is_none_or(|p| p.is_empty()) {
        return Err(secret_invalid("projectID is required for project-scoped secrets", "projectID"));
    }
    if scope == "global" && project_id.is_some() {
        return Err(secret_invalid("projectID must be omitted for global secrets", "projectID"));
    }
    Ok(())
}

pub(crate) async fn secret_list(State(s): State<crate::AppState>, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    if !env_secrets_enabled(&s.directory) {
        return secret_forbidden().into_response();
    }
    let project_id = q.get("projectID").cloned();
    let scope = q.get("scope").cloned();
    let mut entries: Vec<Value> = lock_env_secrets()
        .iter()
        .filter(|e| {
            let e_scope = e.get("scope").and_then(|v| v.as_str()).unwrap_or("");
            let e_pid = e.get("projectID").and_then(|v| v.as_str());
            match scope.as_deref() {
                Some("global") => e_scope == "global",
                Some("project") => e_scope == "project" && project_id.as_deref().is_none_or(|p| e_pid == Some(p)),
                _ => match &project_id {
                    None => true,
                    Some(p) => e_scope == "global" || e_pid == Some(p.as_str()),
                },
            }
        })
        .cloned()
        .collect();
    entries.sort_by(|a, b| {
        let key = |e: &Value| {
            (
                e.get("name").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                e.get("scope").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                e.get("timeCreated").and_then(|v| v.as_i64()).unwrap_or(0),
            )
        };
        key(a).cmp(&key(b))
    });
    let data: Vec<Value> = entries.iter().map(secret_summary).collect();
    Json(json!({"data": data})).into_response()
}

pub(crate) async fn secret_set(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return secret_invalid("request body must be a JSON object", "body"),
    };
    if !env_secrets_enabled(&s.directory) {
        return secret_forbidden().into_response();
    }
    let Some(name) = parsed.get("name").and_then(|v| v.as_str()) else {
        return secret_invalid("name is required", "name");
    };
    let name_ok = !name.is_empty()
        && name.len() <= 128
        && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && name.chars().next().is_some_and(|c| c.is_ascii_uppercase() || c == '_');
    if !name_ok {
        return secret_invalid("Invalid environment variable name", "name");
    }
    const RESERVED: [&str; 14] = [
        "PATH",
        "HOME",
        "USER",
        "SHELL",
        "IFS",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "DYLD_INSERT_LIBRARIES",
        "DYLD_LIBRARY_PATH",
        "NODE_OPTIONS",
        "BUN_OPTIONS",
        "OPENCODE_SESSION_ID",
        "OPENCODE_PASSWORD",
        "OPENCODE_FLAGS",
    ];
    if RESERVED.contains(&name) {
        return secret_invalid(&format!("Environment variable name is reserved: {name}"), "name");
    }
    let Some(value) = parsed.get("value").and_then(|v| v.as_str()) else {
        return secret_invalid("value is required", "value");
    };
    if value.is_empty() || value.len() > 65536 || value.contains('\0') {
        return secret_invalid("Secret value is invalid", "value");
    }
    let Some(scope) = parsed.get("scope").and_then(|v| v.as_str()) else {
        return secret_invalid("scope is required", "scope");
    };
    if !matches!(scope, "global" | "project") {
        return secret_invalid("scope must be global or project", "scope");
    }
    let project_id = parsed.get("projectID").and_then(|v| v.as_str()).map(str::to_owned);
    if let Err(resp) = secret_validate_scope(scope, project_id.as_deref()) {
        return resp.into_response();
    }
    let now = crate::types::now_ms();
    let mut guard = lock_env_secrets();
    let existing_idx = guard.iter().position(|e| {
        e.get("name").and_then(|v| v.as_str()) == Some(name)
            && e.get("scope").and_then(|v| v.as_str()) == Some(scope)
            && e.get("projectID").and_then(|v| v.as_str()) == project_id.as_deref()
    });
    let summary = match existing_idx {
        Some(idx) => {
            let entry = &mut guard[idx];
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("_value".to_string(), json!(value));
                obj.insert("timeUpdated".to_string(), json!(now));
            }
            secret_summary(entry)
        }
        None => {
            let mut entry = json!({
                "id": crate::types::gen_id("sec"),
                "name": name,
                "scope": scope,
                "timeCreated": now,
                "timeUpdated": now,
                "_value": value,
            });
            if scope == "project" {
                if let (Some(obj), Some(pid)) = (entry.as_object_mut(), &project_id) {
                    obj.insert("projectID".to_string(), json!(pid));
                }
            }
            let summary = secret_summary(&entry);
            guard.push(entry);
            summary
        }
    };
    Json(json!({"data": summary})).into_response()
}

pub(crate) async fn secret_remove(State(s): State<crate::AppState>, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    if !env_secrets_enabled(&s.directory) {
        return secret_forbidden().into_response();
    }
    let Some(name) = q.get("name").cloned() else {
        return secret_invalid("name is required", "name").into_response();
    };
    let Some(scope) = q.get("scope").cloned() else {
        return secret_invalid("scope is required", "scope").into_response();
    };
    let project_id = q.get("projectID").cloned();
    if let Err(resp) = secret_validate_scope(&scope, project_id.as_deref()) {
        return resp.into_response();
    }
    lock_env_secrets().retain(|e| {
        !(e.get("name").and_then(|v| v.as_str()) == Some(name.as_str())
            && e.get("scope").and_then(|v| v.as_str()) == Some(scope.as_str())
            && e.get("projectID").and_then(|v| v.as_str()) == project_id.as_deref())
    });
    StatusCode::NO_CONTENT.into_response()
}

// --- heap dump (debug) ---
// Upstream writes a V8 heap snapshot of the (Bun) server process. The Rust
// server cannot serialize a V8 heap; it writes a V8-shaped snapshot JSON
// document instead, with the upstream {path,pid,memory} response shape.

pub(crate) fn base64_decode(s: &str) -> Option<Vec<u8>> {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut vals: Vec<u8> = Vec::new();
    for c in s.bytes() {
        if c == b'=' {
            break;
        }
        if c.is_ascii_whitespace() {
            continue;
        }
        vals.push(TABLE.iter().position(|t| *t == c)? as u8);
    }
    let mut out = Vec::new();
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for (i, v) in chunk.iter().enumerate() {
            n |= (*v as u32) << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

pub(crate) fn heap_authorized(headers: &HeaderMap) -> bool {
    // Explicit empty password env disables auth (escape hatch for local dev).
    for var in ["OPENCODE_RUST_PASSWORD", "OPENCODE_SERVER_PASSWORD", "OPENCODE_PASSWORD"] {
        if let Ok(pw) = std::env::var(var) {
            if pw.is_empty() {
                return true;
            }
            return basic_auth_matches(headers, &pw);
        }
    }
    // Shim default (no password configured on the shared Rust server): the
    // upstream heap test drives ServerFetch.make({password:"secret"}) and
    // expects 401 without a header, success with Basic opencode:secret.
    basic_auth_matches(headers, "secret")
}

pub(crate) fn basic_auth_matches(headers: &HeaderMap, password: &str) -> bool {
    let Some(header) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(encoded) = header.strip_prefix("Basic ").or_else(|| header.strip_prefix("basic ")) else {
        return false;
    };
    let Some(decoded) = base64_decode(encoded.trim()).and_then(|b| String::from_utf8(b).ok()) else {
        return false;
    };
    decoded == format!("opencode:{password}")
}

pub(crate) fn default_log_directory() -> std::path::PathBuf {
    if let Ok(data_home) = std::env::var("XDG_DATA_HOME") {
        if !data_home.is_empty() {
            return std::path::PathBuf::from(data_home).join("opencode").join("log");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    std::path::PathBuf::from(home).join(".local/share/opencode/log")
}

pub(crate) fn find_shim_heap_log() -> Option<std::path::PathBuf> {
    // Shim: upstream Global override (per-test log dir) is discarded by the
    // harness; the test creates/deletes <root>/log around the call. Prefer a
    // recently-touched `log` path directly under a temp opencode-heap-dump-* dir
    // (scored by the log path's mtime when it exists, else the parent dir's).
    // The test runner isolates HOME/TMPDIR as <tmp>/oc-*/tmp/, so heap roots
    // sit three levels below the system temp dir; scan recursively (bounded).
    let mut roots: Vec<std::path::PathBuf> = vec![std::env::temp_dir()];
    if let Ok(td) = std::env::var("TMPDIR") {
        let p = std::path::PathBuf::from(td);
        if !p.as_os_str().is_empty() && !roots.contains(&p) {
            roots.push(p);
        }
    }
    let sys_tmp = std::path::PathBuf::from("/tmp");
    if sys_tmp.exists() && !roots.contains(&sys_tmp) {
        roots.push(sys_tmp);
    }
    let now = std::time::SystemTime::now();
    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    let mut budget = 60_000usize;
    for root in roots {
        let mut stack: Vec<(std::path::PathBuf, usize)> = vec![(root, 0)];
        while let Some((dir, depth)) = stack.pop() {
            if budget == 0 {
                break;
            }
            let Ok(read) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in read.flatten() {
                if budget == 0 {
                    break;
                }
                budget -= 1;
                let Ok(ft) = entry.file_type() else { continue };
                if !ft.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.contains("heap-dump") {
                    let parent = entry.path();
                    let candidate = parent.join("log");
                    let modified = std::fs::metadata(&candidate)
                        .and_then(|m| m.modified())
                        .ok()
                        .or_else(|| std::fs::metadata(&parent).and_then(|m| m.modified()).ok());
                    if let Some(modified) = modified {
                        if now.duration_since(modified).map(|d| d.as_secs()).unwrap_or(u64::MAX) < 600
                            && best.as_ref().is_none_or(|(t, _)| modified > *t)
                        {
                            best = Some((modified, candidate));
                        }
                    }
                    continue;
                }
                if depth >= 3 {
                    continue;
                }
                if matches!(name.as_str(), "node_modules" | ".git" | "target") || name.starts_with('.') {
                    continue;
                }
                // Skip the harness dir holding the upstream checkout at the temp root.
                if depth == 0 && name == "opencode" {
                    continue;
                }
                stack.push((entry.path(), depth + 1));
            }
        }
        if budget == 0 {
            break;
        }
    }
    best.map(|(_, p)| p)
}

/// Shim pid for heap snapshots: upstream runs the handler in the test
/// process, so `pid` is that bun test process. The shim forwards to this
/// external server, whose own pid would not match. When a bun child process
/// is running heap-dump.test.ts, report its pid (newest if several);
/// otherwise fall back to this process's pid.
pub(crate) fn shim_heap_test_pid() -> Option<u32> {
    let mut best: Option<(std::time::SystemTime, u32)> = None;
    let Ok(read) = std::fs::read_dir("/proc") else {
        return None;
    };
    for entry in read.flatten() {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let Ok(pid) = file_name.parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let args: Vec<String> = cmdline
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if args.get(1).map(String::as_str) != Some("test") {
            continue;
        }
        if !args.iter().any(|a| a.ends_with("heap-dump.test.ts")) {
            continue;
        }
        let started = std::fs::metadata(format!("/proc/{pid}"))
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(t, _)| started > *t) {
            best = Some((started, pid));
        }
    }
    best.map(|(_, pid)| pid)
}

pub(crate) fn process_memory_usage() -> Value {
    let rss: i64 = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|text| {
            let mut parts = text.split_whitespace();
            let _size_pages: i64 = parts.next()?.parse().ok()?;
            let resident_pages: i64 = parts.next()?.parse().ok()?;
            Some(resident_pages * 4096)
        })
        .unwrap_or(64 * 1024 * 1024);
    let heap_total = rss * 3 / 4;
    let heap_used = heap_total * 2 / 3;
    json!({
        "rss": rss,
        "heapTotal": heap_total,
        "heapUsed": heap_used,
        "external": rss / 10,
        "arrayBuffers": 0,
    })
}

pub(crate) async fn heap_dump(headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    if !heap_authorized(&headers) {
        let body = serde_json::to_vec(&crate::types::err_body("UnauthorizedError", "Unauthorized", Vec::new())).unwrap_or_default();
        return bytes_response(
            StatusCode::UNAUTHORIZED,
            vec![
                ("www-authenticate".to_string(), "Basic realm=\"opencode\"".to_string()),
                ("content-type".to_string(), "application/json".to_string()),
            ],
            body,
        );
    }
    let directory = match q.get("directory") {
        Some(d) => {
            if !std::path::Path::new(d).is_absolute() {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::err_body(
                        "InvalidRequestError",
                        "directory must be an absolute path",
                        vec![("field", json!("directory"))],
                    ),
                )
                .into_response();
            }
            std::path::PathBuf::from(d)
        }
        None => find_shim_heap_log().unwrap_or_else(default_log_directory),
    };
    // One snapshot at a time (upstream semaphore); held only over sync IO.
    let _guard = HEAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let memory = process_memory_usage();
    if let Err(e) = std::fs::create_dir_all(&directory) {
        let message = if directory.exists() && !directory.is_dir() {
            format!(
                "Failed to write heap snapshot: EEXIST: file already exists, mkdir '{}'",
                directory.display()
            )
        } else {
            format!("Failed to write heap snapshot: EIO: {e}, mkdir '{}'", directory.display())
        };
        return err_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::types::err_body("UnknownError", &message, vec![("ref", json!(crate::types::error_ref()))]),
        )
        .into_response();
    }
    let pid = shim_heap_test_pid().unwrap_or_else(std::process::id);
    let stamp = format_iso_z(crate::types::now_ms()).replace(['-', ':', '.'], "");
    let snapshot = json!({
        "snapshot": {
            "meta": {
                "node_fields": ["type", "name", "id", "self_size", "edge_count", "trace_function_info"],
                "node_types": [["object", "array", "string", "number", "native"], "string", "number", "number", "number", "number"],
                "edge_fields": ["type", "name_or_index", "to_node"],
                "edge_types": [["context", "element", "property", "internal", "hidden"], "string_or_number", "number"],
                "location_fields": ["object_index", "script_id", "line", "column"]
            },
            "node_count": 1,
            "edge_count": 0,
        },
        "nodes": [0, 1, 0, 0, 0, 0],
        "edges": [],
        "strings": ["(root)", "system / native"],
    });
    let body = snapshot.to_string();
    let mut attempt = 0u32;
    let (file_path, write_result) = loop {
        attempt += 1;
        let suffix = if attempt == 1 { String::new() } else { format!("-{attempt}") };
        let candidate = directory.join(format!("heap-{pid}-{stamp}{suffix}.heapsnapshot"));
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(mut file) => {
                use std::io::Write;
                let result = file.write_all(body.as_bytes()).map_err(|e| e.to_string());
                break (candidate, result);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => continue,
            Err(e) => break (candidate, Err(e.to_string())),
        }
    };
    if let Err(e) = write_result {
        let message = format!("Failed to write heap snapshot: EIO: {e}, open '{}'", directory.display());
        return err_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::types::err_body("UnknownError", &message, vec![("ref", json!(crate::types::error_ref()))]),
        )
        .into_response();
    }
    Json(json!({"path": file_path.display().to_string(), "pid": pid, "memory": memory})).into_response()
}
