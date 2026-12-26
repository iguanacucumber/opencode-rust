use super::*;

// --- filesystem (confined to AppState.directory) ---

pub(crate) fn normalize_lexically(path: &std::path::Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push(std::path::Path::new("/")),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Canonicalize the nearest existing ancestor of `path` (using
/// `symlink_metadata`, so dangling symlinks are detected instead of being
/// mistaken for missing components) and append the not-yet-existing suffix.
pub(crate) fn canonicalize_nearest(path: &std::path::Path, label: &str) -> Result<PathBuf, String> {
    let mut ancestor = path.to_path_buf();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(&ancestor) {
            Ok(_) => break,
            Err(_) => match ancestor.file_name().map(|n| n.to_os_string()) {
                Some(name) => {
                    suffix.push(name);
                    ancestor.pop();
                }
                None => return Err(format!("path escapes directory: {label}")),
            },
        }
    }
    let mut resolved = ancestor.canonicalize().map_err(|_| format!("path escapes directory: {label}"))?;
    for part in suffix.iter().rev() {
        resolved.push(part);
    }
    Ok(normalize_lexically(&resolved))
}

/// Resolve `input` inside `directory`; reject `..`/absolute/symlink escapes.
pub(crate) fn confine(directory: &str, input: &str) -> Result<PathBuf, String> {
    let base_raw = PathBuf::from(directory);
    let base_abs = if base_raw.is_absolute() {
        base_raw
    } else {
        std::env::current_dir().unwrap_or_default().join(&base_raw)
    };
    let base = normalize_lexically(&base_abs);
    let base_canon = canonicalize_nearest(&base, input)?;

    let input_path = std::path::Path::new(input.trim());
    let candidate_raw = if input_path.is_absolute() {
        input_path.to_path_buf()
    } else {
        base.join(input_path)
    };
    let candidate = normalize_lexically(&candidate_raw);
    if !candidate.starts_with(&base) && !candidate.starts_with(&base_canon) {
        return Err(format!("path escapes directory: {input}"));
    }
    let resolved = canonicalize_nearest(&candidate, input)?;
    if !resolved.starts_with(&base_canon) && !resolved.starts_with(&base) {
        return Err(format!("path escapes directory: {input}"));
    }
    Ok(resolved)
}

pub(crate) fn base_path(directory: &str) -> PathBuf {
    confine(directory, ".").unwrap_or_else(|_| normalize_lexically(std::path::Path::new(directory)))
}

pub(crate) fn fs_entry(base: &std::path::Path, path: &std::path::Path) -> Value {
    let rel = path
        .strip_prefix(base)
        .map(|r| r.display().to_string())
        .unwrap_or_else(|_| path.display().to_string());
    let kind = if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
        "directory"
    } else {
        "file"
    };
    json!({"path": rel, "type": kind})
}

/// Lexical relative path from `base` to `target` (`..` components when
/// `target` sits outside `base`), mirroring upstream `envPath.relative`.
pub(crate) fn relative_to(base: &std::path::Path, target: &std::path::Path) -> String {
    let base_c: Vec<std::ffi::OsString> = base.components().map(|c| c.as_os_str().to_os_string()).collect();
    let tgt_c: Vec<std::ffi::OsString> = target.components().map(|c| c.as_os_str().to_os_string()).collect();
    let mut i = 0;
    while i < base_c.len() && i < tgt_c.len() && base_c[i] == tgt_c[i] {
        i += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in i..base_c.len() {
        parts.push("..".to_string());
    }
    for c in &tgt_c[i..] {
        parts.push(c.to_string_lossy().into_owned());
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join(&std::path::MAIN_SEPARATOR.to_string())
    }
}

/// Resolve `input` against `directory` without confinement: upstream
/// `fs.list` navigation may leave the cwd (`..`, absolute paths) while
/// reusing the current Location (`filesystem.ts` list).
pub(crate) fn resolve_unconfined(directory: &str, input: &str) -> PathBuf {
    let base_raw = PathBuf::from(directory);
    let base_abs = if base_raw.is_absolute() {
        base_raw
    } else {
        std::env::current_dir().unwrap_or_default().join(&base_raw)
    };
    let base = normalize_lexically(&base_abs);
    let input_path = std::path::Path::new(input.trim());
    let candidate_raw = if input_path.is_absolute() {
        input_path.to_path_buf()
    } else {
        base.join(input_path)
    };
    normalize_lexically(&candidate_raw)
}

pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

pub(crate) fn walk_files(
    dir: &std::path::Path,
    base: &std::path::Path,
    out: &mut Vec<Value>,
    pattern: &str,
    type_filter: Option<&str>,
    limit: usize,
) {
    walk_files_depth(dir, base, out, pattern, type_filter, limit, 0);
}

fn walk_files_depth(
    dir: &std::path::Path,
    base: &std::path::Path,
    out: &mut Vec<Value>,
    pattern: &str,
    type_filter: Option<&str>,
    limit: usize,
    depth: usize,
) {
    const MAX_WALK_DEPTH: usize = 64;
    if out.len() >= limit || depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for path in entries {
        if out.len() >= limit {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // Never follow symlinks while walking: a workspace symlink can point
        // outside the confined root (or form a cycle).
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_owned();
        let is_dir = meta.is_dir();
        if is_dir && matches!(name.as_str(), ".git" | "target" | "node_modules") {
            continue;
        }
        let rel = path
            .strip_prefix(base)
            .map(|r| r.display().to_string())
            .unwrap_or_else(|_| path.display().to_string());
        let matched = if pattern.is_empty() {
            true
        } else if pattern.contains('*') || pattern.contains('?') {
            glob_match(pattern, &rel) || glob_match(pattern, &name)
        } else {
            rel.contains(pattern) || name.contains(pattern)
        };
        let type_matches = match type_filter {
            Some("file") => !is_dir,
            Some("directory") | Some("dir") => is_dir,
            _ => true,
        };
        if matched && type_matches {
            let kind = if is_dir { "directory" } else { "file" };
            out.push(json!({"path": rel, "type": kind}));
        }
        if is_dir {
            walk_files_depth(&path, base, out, pattern, type_filter, limit, depth + 1);
        }
    }
}

pub(crate) async fn fs_list(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let root_dir = crate::request_dir(&s, &crate::parse_raw_query(raw.as_deref().unwrap_or("")), &headers);
    if let Some(resp) = crate::profile_fs_unavailable(&s, &root_dir) {
        return resp;
    }
    let mut rel = q.get("path").cloned();
    if rel.is_none() && !body.is_empty() {
        let parsed = body_json(&body);
        rel = parsed.get("path").and_then(|v| v.as_str()).map(|v| v.to_owned());
    }
    let rel = rel.unwrap_or_else(|| ".".to_string());
    // Upstream `fs.list` is navigation, not a confined read: `..` and
    // absolute paths leave the Location cwd while `location.directory`
    // in the reply stays the current Location (handlers/fs.ts `response`).
    let target = resolve_unconfined(&root_dir, &rel);
    if !target.is_dir() {
        return err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("Directory not found: {rel}"),
                vec![("path", json!(rel))],
            ),
        )
        .into_response();
    }
    // Spawn-on-location-load: fs_list has no loc_gate (unlike main.rs
    // handlers); the is_dir pass above is its effective gate.
    crate::mcp_runtime::ensure_mcp_for_location(&root_dir);
    let base = {
        let b = PathBuf::from(&root_dir);
        normalize_lexically(&if b.is_absolute() {
            b
        } else {
            std::env::current_dir().unwrap_or_default().join(&b)
        })
    };
    match std::fs::read_dir(&target) {
        Ok(rd) => {
            let mut data: Vec<Value> = Vec::new();
            for entry in rd.filter_map(|e| e.ok()) {
                let p = entry.path();
                let is_dir = p.is_dir();
                if !is_dir && !p.is_file() {
                    continue;
                }
                let mut rel_entry = relative_to(&base, &normalize_lexically(&p));
                if is_dir {
                    rel_entry.push(std::path::MAIN_SEPARATOR);
                }
                data.push(json!({"path": rel_entry, "type": if is_dir { "directory" } else { "file" }}));
            }
            // Upstream sort: directories first, then path order.
            data.sort_by(|a, b| {
                let da = a.get("type").and_then(|v| v.as_str()) == Some("directory");
                let db = b.get("type").and_then(|v| v.as_str()) == Some("directory");
                db.cmp(&da).then_with(|| {
                    a.get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .cmp(b.get("path").and_then(|v| v.as_str()).unwrap_or(""))
                })
            });
            Json(located(&root_dir, json!(data))).into_response()
        }
        Err(e) => err_body(StatusCode::INTERNAL_SERVER_ERROR, "UnknownError", e.to_string()).into_response(),
    }
}

pub(crate) fn file_not_found(path: &str) -> axum::response::Response {
    err_status(
        StatusCode::NOT_FOUND,
        crate::types::err_body("FileNotFoundError", &format!("File not found: {path}"), vec![("path", json!(path))]),
    )
}

pub(crate) fn mime_for_path(path: &str) -> String {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let mime = match ext.as_str() {
        "html" | "htm" => "text/html",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "txt" | "md" => "text/plain",
        "css" => "text/css",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    };
    // Upstream ContentHeaders.download remaps html/js/xml-ish types to plain text.
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("text/html")
        || lower.starts_with("text/javascript")
        || lower.starts_with("application/javascript")
        || lower.starts_with("application/x-javascript")
        || lower.contains("/xml")
        || lower.contains("+xml")
    {
        "text/plain; charset=utf-8".to_string()
    } else {
        mime.to_string()
    }
}

pub(crate) fn percent_encode_component(s: &str) -> String {
    // encodeURIComponent, then ['()*] -> %XX (upstream content-headers.ts).
    let mut out = String::new();
    for b in s.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'!' | b'\'' | b'(' | b')' | b'*');
        if matches!(b, b'\'' | b'(' | b')' | b'*') {
            out.push_str(&format!("%{b:02X}"));
        } else if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(crate) fn download_headers(path: &str) -> Vec<(String, String)> {
    let base = path.rsplit('/').next().unwrap_or(path);
    let fallback: String = base
        .chars()
        .map(|c| {
            if (' '..='~').contains(&c) && c != '"' && c != '\\' && c != '%' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let disposition = if base.is_empty() {
        "attachment".to_string()
    } else {
        format!(
            "attachment; filename=\"{fallback}\"; filename*=UTF-8''{}",
            percent_encode_component(base)
        )
    };
    vec![
        ("content-type".to_string(), mime_for_path(path)),
        ("content-disposition".to_string(), disposition),
        (
            "content-security-policy".to_string(),
            "default-src 'none'; img-src 'self'; media-src 'self'; sandbox".to_string(),
        ),
        ("referrer-policy".to_string(), "no-referrer".to_string()),
        ("x-content-type-options".to_string(), "nosniff".to_string()),
    ]
}

pub(crate) fn strip_weak(etag: &str) -> String {
    let t = etag.trim();
    if t.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("w/")) {
        t.get(2..).unwrap_or("").trim().to_string()
    } else {
        t.to_string()
    }
}

pub(crate) enum ByteRange {
    Range { start: u64, end: u64 },
    Unsatisfiable,
    Undefined,
}

/// Port of upstream `ByteRange.parse` (range.ts).
pub(crate) fn parse_byte_range(header: &str, size: u64) -> ByteRange {
    if !header.is_ascii() {
        return ByteRange::Undefined;
    }
    let t = header.trim();
    let Some(rest) = t.strip_prefix("bytes=") else {
        // case-insensitive unit
        if t.len() >= 6 && t[..6].eq_ignore_ascii_case("bytes=") {
            return parse_byte_range(&format!("bytes={}", &t[6..]), size);
        }
        return ByteRange::Undefined;
    };
    let rest = rest.trim();
    let Some((a, b)) = rest.split_once('-') else {
        return ByteRange::Undefined;
    };
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() && b.is_empty() {
        return ByteRange::Undefined;
    }
    if !a.is_empty() && a.parse::<u64>().is_err() {
        return ByteRange::Undefined;
    }
    if !b.is_empty() && b.parse::<u64>().is_err() {
        return ByteRange::Undefined;
    }
    if a.is_empty() {
        let n: u64 = b.parse().unwrap_or(0);
        if n == 0 || size == 0 {
            return ByteRange::Unsatisfiable;
        }
        return ByteRange::Range {
            start: size.saturating_sub(n),
            end: size - 1,
        };
    }
    let start: u64 = a.parse().unwrap_or(0);
    let end: u64 = if b.is_empty() {
        size.wrapping_sub(1)
    } else {
        b.parse().unwrap_or(0)
    };
    if (b.is_empty() && size == 0) || start > end || start >= size {
        return ByteRange::Unsatisfiable;
    }
    ByteRange::Range {
        start,
        end: end.min(size - 1),
    }
}

pub(crate) fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned)
}

pub(crate) async fn fs_read(
    State(s): State<crate::AppState>,
    method: Method,
    headers: HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    Path(path): Path<String>,
) -> impl IntoResponse {
    let root_dir = crate::request_dir(&s, &crate::parse_raw_query(raw.as_deref().unwrap_or("")), &headers);
    if let Some(resp) = crate::profile_fs_unavailable(&s, &root_dir) {
        return resp;
    }
    // Upstream (handlers/fs.ts): missing/escape/symlink/dir all map to 404 FileNotFoundError.
    let target = match confine(&root_dir, &path) {
        Ok(p) => p,
        Err(_) => return file_not_found(&path).into_response(),
    };
    serve_file(&target, &path, &headers, &method)
}

/// Post-confinement file serving (ETag/Last-Modified/conditional/single-range),
/// shared by `fs_read` and the machine file read route. `path` is the display
/// path used for 404 bodies and download basename/mime derivation.
pub(crate) fn serve_file(target: &PathBuf, path: &str, headers: &HeaderMap, method: &Method) -> axum::response::Response {
    let meta = match std::fs::metadata(target) {
        Ok(m) if m.is_file() => m,
        _ => return file_not_found(&path).into_response(),
    };
    let size = meta.len();
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let etag = format!("W/\"{size:x}-{mtime_ms:x}\"");
    let last_modified = if mtime_ms > 0 { Some(format_http_date(mtime_ms)) } else { None };

    let mut validator_headers: Vec<(String, String)> = vec![
        ("cache-control".to_string(), "private, no-cache, no-transform".to_string()),
        ("etag".to_string(), etag.clone()),
    ];
    if let Some(lm) = &last_modified {
        validator_headers.push(("last-modified".to_string(), lm.clone()));
    }

    // Conditional (before Range): If-None-Match alone decides when present.
    let not_modified = if let Some(inm) = header_str(&headers, "if-none-match") {
        inm.split(',').any(|tag| tag.trim() == "*" || strip_weak(tag) == strip_weak(&etag))
    } else if let Some(ims) = header_str(&headers, "if-modified-since") {
        match (&last_modified, parse_http_date(&ims)) {
            (Some(lm), Some(ims_ms)) => parse_http_date(lm).is_some_and(|lm_ms| lm_ms <= ims_ms),
            _ => false,
        }
    } else {
        false
    };
    if not_modified {
        let mut hs = validator_headers;
        hs.extend(download_headers(&path));
        return bytes_response(StatusCode::NOT_MODIFIED, hs, Vec::new());
    }

    // Range: GET only, gated by If-Range.
    let mut range: Option<(u64, u64)> = None;
    if *method == Method::GET {
        if let Some(range_header) = header_str(&headers, "range") {
            let if_range_ok = match header_str(&headers, "if-range") {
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
    }

    let (start, len) = match range {
        Some((st, en)) => (st, en - st + 1),
        None => (0, size),
    };
    let mut hs = validator_headers;
    hs.extend(download_headers(&path));
    hs.push(("accept-ranges".to_string(), "bytes".to_string()));
    let status = if range.is_some() {
        let (st, en) = range.unwrap();
        hs.push(("content-range".to_string(), format!("bytes {st}-{en}/{size}")));
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    hs.push(("content-length".to_string(), len.to_string()));
    if *method == Method::HEAD {
        // Metadata-only: no file open/read (handlers/fs.ts HEAD semantics).
        return bytes_response(status, hs, Vec::new());
    }
    if len == 0 {
        return bytes_response(status, hs, Vec::new());
    }
    // Stream the slice: the file stays open inside the body stream and
    // is closed when the stream ends or the download is aborted (drop).
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = match std::fs::File::open(target) {
        Ok(f) => f,
        Err(_) => return file_not_found(&path),
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return file_not_found(&path);
    }
    let stream = futures_util::stream::unfold((file, len), |(mut f, mut remaining)| async move {
        if remaining == 0 {
            return None;
        }
        let mut buf = vec![0u8; (remaining.min(64 * 1024)) as usize];
        match f.read(&mut buf) {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                remaining -= n as u64;
                Some((Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(buf)), (f, remaining)))
            }
            Err(e) => Some((Err(e), (f, 0))),
        }
    });
    let mut builder = axum::response::Response::builder().status(status);
    for (name, value) in hs {
        builder = builder.header(name, value);
    }
    match builder.body(axum::body::Body::from_stream(stream)) {
        Ok(resp) => resp,
        Err(_) => file_not_found(&path),
    }
}

pub(crate) async fn fs_watch_create(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let root_dir = crate::request_dir(&s, &crate::parse_raw_query(raw.as_deref().unwrap_or("")), &headers);
    let parsed = body_json(&body);
    let Some(p) = parsed.get("path").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) else {
        return payload_error("path is required and must be a string").into_response();
    };
    let p = p.to_owned();
    let target = match confine(&root_dir, &p) {
        Ok(t) => t,
        Err(_) => return file_not_found(&p).into_response(),
    };
    if !target.is_file() {
        return file_not_found(&p).into_response();
    }
    // No watcher in the Rust server: upstream DisabledError shape.
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body(
            "ServiceUnavailableError",
            "File watching is disabled",
            vec![("service", json!("filewatcher"))],
        ),
    )
    .into_response()
}

pub(crate) async fn fs_watch_delete() -> StatusCode {
    StatusCode::NO_CONTENT
}

pub(crate) async fn fs_find(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let root_dir = crate::request_dir(&s, &crate::parse_raw_query(raw.as_deref().unwrap_or("")), &headers);
    if let Some(resp) = crate::profile_fs_unavailable(&s, &root_dir) {
        return resp;
    }
    let pattern = q
        .get("pattern")
        .or_else(|| q.get("query"))
        .or_else(|| q.get("q"))
        .cloned()
        .unwrap_or_default();
    let limit = q.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(100).clamp(1, 1000);
    let rel = q.get("path").cloned().unwrap_or_else(|| ".".to_string());
    let root = match confine(&root_dir, &rel) {
        Ok(p) => p,
        Err(e) => {
            return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", e).into_response();
        }
    };
    if !root.exists() {
        return err_body(StatusCode::NOT_FOUND, "FileNotFoundError", format!("not found: {rel}")).into_response();
    }
    let base = base_path(&root_dir);
    let mut data: Vec<Value> = Vec::new();
    if root.is_file() {
        data.push(fs_entry(&base, &root));
    } else {
        walk_files(&root, &base, &mut data, &pattern, q.get("type").map(|v| v.as_str()), limit);
    }
    Json(located(&root_dir, json!(data))).into_response()
}

pub(crate) const FS_WRITE_TEMP_PREFIX: &str = "opencode-rust-fs";
pub(crate) const FS_WRITE_SPOOL_PREFIX: &str = "opencode-rust-fs-spool";

/// Parse a spooled fs/write temp file as a JSON object only when it looks
/// like one (first non-whitespace byte `{`), preserving the handler's old
/// `serde_json::from_slice::<Value>(&body)` JSON-form detection without
/// reading binary raw uploads back into memory.
pub(crate) fn fs_write_json_object(path: &std::path::Path) -> Option<serde_json::Map<String, Value>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 8192];
    let read = file.read(&mut head).ok()?;
    let first = head[..read].iter().copied().find(|byte| !byte.is_ascii_whitespace());
    if first != Some(b'{') {
        return None;
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    match serde_json::from_reader::<_, Value>(std::io::BufReader::new(file)) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

pub(crate) fn fs_write_internal_error(error: impl std::fmt::Display) -> axum::response::Response {
    err_body(StatusCode::INTERNAL_SERVER_ERROR, "UnknownError", error.to_string()).into_response()
}

pub(crate) fn fs_write_parent(target: &std::path::Path) -> &std::path::Path {
    target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."))
}

pub(crate) async fn fs_write(
    State(s): State<crate::AppState>,
    Query(q): Query<HashMap<String, String>>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Body,
) -> impl IntoResponse {
    let root_dir = crate::request_dir(&s, &crate::parse_raw_query(raw.as_deref().unwrap_or("")), &headers);
    if let Some(resp) = crate::profile_fs_unavailable(&s, &root_dir) {
        return resp;
    }
    let limit = crate::upload::DEFAULT_BODY_LIMIT_BYTES;
    if crate::upload::content_length_exceeds(&headers, limit) {
        return crate::upload::payload_too_large_response(limit);
    }
    let mut raw_path = q.get("path").cloned();
    let query_has_path = raw_path.as_deref().is_some_and(|path| !path.is_empty());
    // If ?path= is known, stream directly to a temp file in the target's
    // directory (same filesystem, so rename is atomic). Otherwise spool to a
    // guarded temp file first; the JSON `{path, content}` form determines its
    // target only after the bounded body arrives.
    let temp = if query_has_path {
        let target = match confine(&root_dir, raw_path.as_deref().unwrap_or_default()) {
            Ok(path) => path,
            Err(error) => return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", error).into_response(),
        };
        let parent = fs_write_parent(&target);
        if parent != std::path::Path::new(".") {
            if let Err(error) = std::fs::create_dir_all(parent) {
                return fs_write_internal_error(error);
            }
        }
        match crate::upload::stream_body_to_temp(body, parent, FS_WRITE_TEMP_PREFIX, limit).await {
            Ok(temp) => temp,
            Err(crate::upload::BodyReadError::TooLarge { limit }) => {
                return crate::upload::payload_too_large_response(limit);
            }
            Err(crate::upload::BodyReadError::Stream(message)) => {
                tracing::warn!("fs write body failed: {message}");
                return crate::upload::invalid_payload_response("Failed to read request body");
            }
            Err(crate::upload::BodyReadError::Io(error)) => return fs_write_internal_error(error),
        }
    } else {
        match crate::upload::stream_body_to_temp(body, &std::env::temp_dir(), FS_WRITE_SPOOL_PREFIX, limit).await {
            Ok(temp) => temp,
            Err(crate::upload::BodyReadError::TooLarge { limit }) => {
                return crate::upload::payload_too_large_response(limit);
            }
            Err(crate::upload::BodyReadError::Stream(message)) => {
                tracing::warn!("fs write body failed: {message}");
                return crate::upload::invalid_payload_response("Failed to read request body");
            }
            Err(crate::upload::BodyReadError::Io(error)) => return fs_write_internal_error(error),
        }
    };
    // Accept either spec-style raw body + ?path=, or a JSON {path, content} body.
    let mut content_from_field: Option<String> = None;
    if let Some(map) = fs_write_json_object(temp.path()) {
        let keys_ok = map
            .keys()
            .all(|k| matches!(k.as_str(), "path" | "content" | "contents" | "data" | "text" | "directory"));
        if keys_ok {
            let field = ["content", "contents", "text", "data"]
                .iter()
                .find_map(|k| map.get(*k).and_then(|v| v.as_str()));
            if let Some(text) = field {
                content_from_field = Some(text.to_owned());
            }
            if raw_path.is_none() {
                raw_path = map.get("path").and_then(|v| v.as_str()).map(|v| v.to_owned());
            }
        }
    }
    let Some(raw_path) = raw_path.filter(|p| !p.is_empty()) else {
        return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", "path is required".to_string()).into_response();
    };
    let target = match confine(&root_dir, &raw_path) {
        Ok(p) => p,
        Err(e) => {
            return err_body(StatusCode::BAD_REQUEST, "InvalidRequestError", e).into_response();
        }
    };
    let parent = fs_write_parent(&target);
    if parent != std::path::Path::new(".") {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return fs_write_internal_error(e);
        }
    }
    if query_has_path {
        // Already streamed to a temp in the target directory; JSON content
        // fields rewrite it in place before the single atomic rename.
        if let Some(text) = content_from_field {
            use std::io::Write as _;
            let rewrite = (|| -> std::io::Result<()> {
                let mut file = std::fs::OpenOptions::new().write(true).truncate(true).open(temp.path())?;
                file.write_all(text.as_bytes())?;
                file.flush()?;
                file.sync_all()
            })();
            if let Err(error) = rewrite {
                return fs_write_internal_error(error);
            }
        }
        match temp.persist(&target) {
            Ok(()) => Json(located(&root_dir, json!({"path": target.display().to_string()}))).into_response(),
            Err(e) => fs_write_internal_error(e),
        }
    } else {
        let staged = if let Some(text) = content_from_field {
            crate::upload::TempFile::create_with_bytes(parent, FS_WRITE_TEMP_PREFIX, text.as_bytes())
        } else {
            crate::upload::TempFile::create_by_copying(parent, FS_WRITE_TEMP_PREFIX, temp.path())
        };
        match staged {
            Ok(staged) => match staged.persist(&target) {
                Ok(()) => Json(located(&root_dir, json!({"path": target.display().to_string()}))).into_response(),
                Err(e) => fs_write_internal_error(e),
            },
            Err(e) => fs_write_internal_error(e),
        }
    }
}
