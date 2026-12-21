use super::*;

// --- local artifact store: <directory>/.opencode/artifacts/<id>/ ---
// `meta.json` carries the wire Info fields plus internal `directory`,
// `destination` and parsed `manifest`; `files/<relpath>` is the published
// snapshot (upstream keeps the row in its DB and the snapshot under the
// global data dir; here the owning directory scopes the record, matching
// upstream's per-project `requireRecord`). A process-local index maps
// id -> directory so location-less get/update/delete/view can locate the
// record (upstream `Artifact.locate`); on a miss the served directory's
// store is probed directly, which also covers a restart.

pub(crate) static ARTIFACT_INDEX: std::sync::LazyLock<Mutex<HashMap<String, String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn artifact_index_insert(id: &str, dir: &str) {
    ARTIFACT_INDEX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.to_string(), dir.to_string());
}

pub(crate) fn artifact_index_remove(id: &str) {
    ARTIFACT_INDEX.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
}

pub(crate) fn artifact_root(dir: &str) -> PathBuf {
    PathBuf::from(dir).join(".opencode").join("artifacts")
}

pub(crate) fn safe_artifact_id(id: &str) -> bool {
    id.starts_with("art_") && id.len() > 4 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(crate) fn artifact_item_dir(dir: &str, id: &str) -> PathBuf {
    artifact_root(dir).join(id)
}

pub(crate) fn artifact_files_dir(dir: &str, id: &str) -> PathBuf {
    artifact_item_dir(dir, id).join("files")
}

pub(crate) fn artifact_load_meta(dir: &str, id: &str) -> Option<Value> {
    if !safe_artifact_id(id) {
        return None;
    }
    let text = std::fs::read_to_string(artifact_item_dir(dir, id).join("meta.json")).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()
        .filter(|v| v.get("id").and_then(|v| v.as_str()) == Some(id))
}

pub(crate) fn artifact_save_meta(dir: &str, id: &str, meta: &Value) -> Result<(), String> {
    let item = artifact_item_dir(dir, id);
    std::fs::create_dir_all(&item).map_err(|e| e.to_string())?;
    let tmp = item.join("meta.json.tmp");
    std::fs::write(&tmp, serde_json::to_string(meta).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, item.join("meta.json")).map_err(|e| e.to_string())
}

pub(crate) fn artifact_write_snapshot(dir: &str, id: &str, files: &BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    let root = artifact_files_dir(dir, id);
    if root.exists() {
        std::fs::remove_dir_all(&root).map_err(|e| e.to_string())?;
    }
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    for (rel, bytes) in files {
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&dest, bytes).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(crate) fn artifact_read_snapshot(dir: &str, id: &str) -> BTreeMap<String, Vec<u8>> {
    fn walk(cur: &std::path::Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(rd) = std::fs::read_dir(cur) else { return };
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for p in entries {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            if p.is_dir() {
                walk(&p, &rel, out);
            } else if p.is_file() {
                if let Ok(bytes) = std::fs::read(&p) {
                    out.insert(rel, bytes);
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(&artifact_files_dir(dir, id), "", &mut out);
    out
}

pub(crate) fn artifact_list_metas(dir: &str) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(artifact_root(dir)) {
        let mut ids: Vec<String> = Vec::new();
        for entry in rd.filter_map(|e| e.ok()) {
            if entry.path().is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    ids.push(name.to_string());
                }
            }
        }
        ids.sort();
        for id in ids {
            if let Some(meta) = artifact_load_meta(dir, &id) {
                out.push(meta);
            }
        }
    }
    // Upstream list order: time_updated desc, id desc.
    out.sort_by(|a, b| {
        let ua = a.pointer("/time/updated").and_then(Value::as_i64).unwrap_or(0);
        let ub = b.pointer("/time/updated").and_then(Value::as_i64).unwrap_or(0);
        let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
        let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
        ub.cmp(&ua).then_with(|| ib.cmp(ia))
    });
    out
}

pub(crate) fn artifact_locate_dir(s: &crate::AppState, id: &str) -> Option<String> {
    let indexed = ARTIFACT_INDEX.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned();
    if let Some(dir) = indexed {
        if artifact_load_meta(&dir, id).is_some() {
            return Some(dir);
        }
        artifact_index_remove(id);
    }
    if artifact_load_meta(&s.directory, id).is_some() {
        artifact_index_insert(id, &s.directory);
        return Some(s.directory.clone());
    }
    None
}

pub(crate) fn artifact_explicit_dir(pairs: &[(String, String)], headers: &HeaderMap) -> bool {
    pairs.iter().any(|(k, v)| k == "location[directory]" && !v.is_empty())
        || headers
            .get("x-opencode-directory")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.is_empty())
}

/// Upstream handler `resolveLocation`: explicit location > session's
/// location (missing session fails here, before the service gate) >
/// artifact's stored directory > server directory.
pub(crate) fn artifact_resolve_dir(
    s: &crate::AppState,
    pairs: &[(String, String)],
    headers: &HeaderMap,
    session_id: Option<&str>,
    artifact_id: Option<&str>,
) -> Result<String, axum::response::Response> {
    if artifact_explicit_dir(pairs, headers) {
        return Ok(crate::request_dir(s, pairs, headers));
    }
    if let Some(sid) = session_id {
        return match session_info(s, sid) {
            Some(info) => Ok(session_directory(&info).unwrap_or_else(|| s.directory.clone())),
            None => Err(artifact_session_not_found(sid)),
        };
    }
    if let Some(id) = artifact_id {
        if let Some(dir) = artifact_locate_dir(s, id) {
            return Ok(dir);
        }
    }
    Ok(crate::request_dir(s, pairs, headers))
}

/// Upstream core `checkSession`, called after `requireEnabled` when the
/// location came from an explicit directory (session-based resolution
/// already proved existence in `artifact_resolve_dir`).
pub(crate) fn artifact_check_session(s: &crate::AppState, sid: &str) -> Option<axum::response::Response> {
    if session_exists(s, sid) {
        None
    } else {
        Some(artifact_session_not_found(sid))
    }
}

/// Upstream `normalizePath`; the `Err` string is the `InvalidError` reason.
pub(crate) fn artifact_normalize_path(raw: &str) -> Result<String, String> {
    let quoted = serde_json::to_string(raw).unwrap_or_else(|_| format!("\"{raw}\""));
    let replaced = raw.replace('\\', "/");
    let mut t = replaced.as_str();
    while let Some(rest) = t.strip_prefix("./") {
        t = rest;
    }
    while let Some(rest) = t.strip_prefix('/') {
        t = rest;
    }
    if t.is_empty() || t.contains('\0') {
        return Err(format!("Invalid artifact file path: {quoted}"));
    }
    if t.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return Err(format!("Artifact file path must stay relative: {quoted}"));
    }
    Ok(t.to_string())
}

pub(crate) fn artifact_normalize_files(
    obj: &serde_json::Map<String, Value>,
) -> Result<BTreeMap<String, Vec<u8>>, axum::response::Response> {
    if obj.is_empty() {
        return Err(artifact_invalid("Artifact must include at least one file", Some("files")));
    }
    let mut out = BTreeMap::new();
    for (raw, content) in obj {
        let Some(text) = content.as_str() else {
            return Err(bad_request("files values must be strings"));
        };
        let clean = match artifact_normalize_path(raw) {
            Ok(c) => c,
            Err(reason) => return Err(artifact_invalid(&reason, Some("files"))),
        };
        out.insert(clean, text.as_bytes().to_vec());
    }
    Ok(out)
}

#[derive(Clone, Default)]
pub(crate) struct ArtifactManifest {
    assets: Option<String>,
    server: Option<String>,
    spa: bool,
    bindings: Vec<Value>,
    crons: Vec<Value>,
}

impl ArtifactManifest {
    fn migrations(&self) -> Vec<String> {
        let mut out = Vec::new();
        for binding in &self.bindings {
            if let Some(ms) = binding.get("migrations").and_then(Value::as_array) {
                for m in ms {
                    if let Some(s) = m.as_str() {
                        out.push(s.to_string());
                    }
                }
            }
        }
        out
    }
    fn to_json(&self) -> Value {
        let mut o = serde_json::Map::new();
        if let Some(a) = &self.assets {
            o.insert("assets".to_string(), json!(a));
        }
        if let Some(sv) = &self.server {
            o.insert("server".to_string(), json!(sv));
        }
        o.insert("spa".to_string(), json!(self.spa));
        o.insert("bindings".to_string(), json!(self.bindings));
        o.insert("crons".to_string(), json!(self.crons));
        Value::Object(o)
    }
}

pub(crate) fn artifact_manifest_from_meta(meta: &Value) -> ArtifactManifest {
    let m = meta.get("manifest");
    ArtifactManifest {
        assets: m.and_then(|v| v.get("assets")).and_then(Value::as_str).map(str::to_owned),
        server: m.and_then(|v| v.get("server")).and_then(Value::as_str).map(str::to_owned),
        spa: m.and_then(|v| v.get("spa")).and_then(Value::as_bool).unwrap_or(false),
        bindings: m
            .and_then(|v| v.get("bindings"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        crons: m
            .and_then(|v| v.get("crons"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    }
}

pub(crate) fn artifact_parse_manifest(raw: &[u8]) -> Result<ArtifactManifest, axum::response::Response> {
    let invalid = |e: String| artifact_invalid(&format!("Invalid artifact.json: {e}"), Some("files"));
    let v: Value = serde_json::from_slice(raw).map_err(|e| invalid(e.to_string()))?;
    if !v.is_object() {
        return Err(invalid("expected an object".to_string()));
    }
    let norm = |key: &str| -> Result<Option<String>, axum::response::Response> {
        match v.get(key).and_then(Value::as_str) {
            Some(s) => artifact_normalize_path(s)
                .map(Some)
                .map_err(|r| artifact_invalid(&r, Some("files"))),
            None => Ok(None),
        }
    };
    let manifest = ArtifactManifest {
        assets: norm("assets")?,
        server: norm("server")?,
        spa: v.get("spa").and_then(Value::as_bool).unwrap_or(false),
        bindings: v.get("bindings").and_then(Value::as_array).cloned().unwrap_or_default(),
        crons: v.get("crons").and_then(Value::as_array).cloned().unwrap_or_default(),
    };
    for m in manifest.migrations() {
        artifact_normalize_path(&m).map_err(|r| artifact_invalid(&r, Some("files")))?;
    }
    Ok(manifest)
}

pub(crate) fn artifact_within(root: &str, path: &str) -> bool {
    path == root || path.starts_with(&format!("{root}/"))
}

pub(crate) fn artifact_resolve_entry(
    files: &BTreeMap<String, Vec<u8>>,
    requested: Option<&str>,
) -> Result<String, axum::response::Response> {
    if let Some(r) = requested {
        let clean = artifact_normalize_path(r).map_err(|e| artifact_invalid(&e, Some("files")))?;
        if files.contains_key(&clean) {
            return Ok(clean);
        }
        return Err(artifact_invalid(&format!("Entry file not found in files: {clean}"), Some("entry")));
    }
    for candidate in ["index.html", "index.md"] {
        if files.contains_key(candidate) {
            return Ok(candidate.to_string());
        }
    }
    if files.len() == 1 {
        if let Some(k) = files.keys().next() {
            return Ok(k.clone());
        }
    }
    Err(artifact_invalid(
        "Include \"index.html\" or \"index.md\", or specify \"entry\" when publishing multiple files",
        Some("entry"),
    ))
}

pub(crate) fn artifact_push_unique(needs: &mut Vec<String>, n: &str) {
    if !needs.iter().any(|x| x == n) {
        needs.push(n.to_string());
    }
}

pub(crate) fn artifact_needs(manifest: &ArtifactManifest, has_static: bool) -> Vec<String> {
    let mut needs: Vec<String> = Vec::new();
    if has_static {
        artifact_push_unique(&mut needs, "static");
    }
    if manifest.spa {
        artifact_push_unique(&mut needs, "spa");
    }
    if manifest.server.is_some() {
        artifact_push_unique(&mut needs, "server-code");
    }
    for b in &manifest.bindings {
        if let Some(k) = b.get("kind").and_then(Value::as_str) {
            artifact_push_unique(&mut needs, k);
        }
    }
    if !manifest.crons.is_empty() {
        artifact_push_unique(&mut needs, "cron");
    }
    needs
}

pub(crate) struct ArtifactBundle {
    entry: String,
    manifest: ArtifactManifest,
    needs: Vec<String>,
    published: BTreeMap<String, Vec<u8>>,
}

/// Upstream `readBundle` (local subset: full manifest validation, but only
/// the `local` provider exists so non-`static` needs fail `requireSupport`).
pub(crate) fn artifact_bundle(
    files: &BTreeMap<String, Vec<u8>>,
    requested: Option<&str>,
    previous: Option<&str>,
) -> Result<ArtifactBundle, axum::response::Response> {
    let invalid = |reason: String| artifact_invalid(&reason, Some("files"));
    let Some(raw) = files.get("artifact.json") else {
        let req = requested.or_else(|| previous.filter(|p| files.contains_key(*p)));
        let entry = artifact_resolve_entry(files, req)?;
        let manifest = ArtifactManifest::default();
        let needs = artifact_needs(&manifest, !files.is_empty());
        return Ok(ArtifactBundle {
            entry,
            manifest,
            needs,
            published: files.clone(),
        });
    };
    let parsed = artifact_parse_manifest(raw)?;
    if parsed.assets.is_none() && parsed.server.is_none() {
        return Err(invalid(
            "artifact.json must name an assets folder, a server bundle, or both".to_string(),
        ));
    }
    if parsed.server.is_none() && (!parsed.bindings.is_empty() || !parsed.crons.is_empty()) {
        return Err(invalid("artifact.json's bindings and crons need a server bundle".to_string()));
    }
    let migrations = parsed.migrations();
    let mut roots: Vec<String> = Vec::new();
    if let Some(a) = &parsed.assets {
        roots.push(a.clone());
    }
    if let Some(sv) = &parsed.server {
        roots.push(sv.clone());
    }
    roots.extend(migrations.iter().cloned());
    roots.push("artifact.json".to_string());
    for i in 0..roots.len() {
        for j in (i + 1)..roots.len() {
            if artifact_within(&roots[i], &roots[j]) || artifact_within(&roots[j], &roots[i]) {
                return Err(invalid(format!(
                    "artifact.json's {} and {} overlap; keep assets, server and migrations apart",
                    roots[i], roots[j]
                )));
            }
        }
    }
    let asset_files: BTreeMap<String, Vec<u8>> = match &parsed.assets {
        Some(a) => files
            .iter()
            .filter(|(k, _)| k.starts_with(&format!("{a}/")))
            .map(|(k, v)| (k[a.len() + 1..].to_string(), v.clone()))
            .collect(),
        None => BTreeMap::new(),
    };
    if parsed.assets.is_some() && asset_files.is_empty() {
        return Err(invalid(format!(
            "artifact.json's assets folder {} has no files",
            parsed.assets.as_deref().unwrap_or("")
        )));
    }
    if let Some(sv) = &parsed.server {
        if !files.contains_key(sv) {
            return Err(invalid(format!("artifact.json's server bundle {sv} is missing")));
        }
    }
    for m in &migrations {
        if !files.keys().any(|k| k.starts_with(&format!("{m}/"))) {
            return Err(invalid(format!("artifact.json's migrations folder {m} has no files")));
        }
    }
    if parsed.spa && !asset_files.contains_key("index.html") {
        return Err(invalid(format!(
            "A single-page app needs {}/index.html",
            parsed.assets.as_deref().unwrap_or("its assets folder")
        )));
    }
    let mut server_roots: Vec<String> = Vec::new();
    if let Some(sv) = &parsed.server {
        server_roots.push(sv.clone());
    }
    server_roots.extend(migrations.iter().cloned());
    let entry = if parsed.spa {
        "index.html".to_string()
    } else if parsed.assets.is_none() {
        parsed.server.clone().unwrap_or_else(|| "artifact.json".to_string())
    } else {
        let req = requested.or_else(|| previous.filter(|p| asset_files.contains_key(*p)));
        artifact_resolve_entry(&asset_files, req)?
    };
    let published: BTreeMap<String, Vec<u8>> = files
        .iter()
        .filter(|(k, _)| {
            *k == "artifact.json"
                || parsed.assets.as_ref().is_some_and(|a| artifact_within(a, k))
                || server_roots.iter().any(|r| artifact_within(r, k))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let needs = artifact_needs(&parsed, !asset_files.is_empty());
    Ok(ArtifactBundle {
        entry,
        manifest: parsed,
        needs,
        published,
    })
}

/// Upstream `requireSupport` with the single `local` provider
/// (`capabilities:["static"]`, `audiences:["local"]`).
pub(crate) fn artifact_require_support(needs: &[String], visibility: &str, chosen: Option<&str>) -> Result<(), axum::response::Response> {
    let caps = ["static"];
    let caps_ok = needs.iter().all(|n| caps.contains(&n.as_str()));
    if caps_ok && visibility == "local" {
        return Ok(());
    }
    let mut lacks: Vec<String> = needs.iter().filter(|n| !caps.contains(&n.as_str())).cloned().collect();
    if visibility != "local" {
        lacks.push(format!("{visibility} artifacts"));
    }
    let capable = caps_ok && chosen.map(|c| c == "local").unwrap_or(true);
    let suffix = if capable {
        "Active providers that can: local."
    } else {
        "No active provider can."
    };
    Err(artifact_invalid(
        &format!(
            "Provider local can't publish this artifact: it doesn't support {}. {suffix}",
            lacks.join(", ")
        ),
        Some("provider"),
    ))
}

pub(crate) fn artifact_info_of(meta: &Value) -> Value {
    let mut o = serde_json::Map::new();
    let get = |k: &str| meta.get(k).cloned().unwrap_or(Value::Null);
    o.insert("id".to_string(), get("id"));
    o.insert("provider".to_string(), get("provider"));
    if let Some(sid) = meta.get("sessionID").filter(|v| !v.is_null()) {
        o.insert("sessionID".to_string(), sid.clone());
    }
    o.insert("title".to_string(), get("title"));
    o.insert("entry".to_string(), get("entry"));
    o.insert("url".to_string(), get("url"));
    if let Some(v) = meta.get("visibility").filter(|v| !v.is_null()) {
        o.insert("visibility".to_string(), v.clone());
    }
    o.insert(
        "time".to_string(),
        meta.get("time").cloned().unwrap_or(json!({"created": 0, "updated": 0})),
    );
    Value::Object(o)
}

pub(crate) fn artifact_snapshot_entry(meta: &Value) -> String {
    let entry = meta.get("entry").and_then(Value::as_str).unwrap_or("").to_string();
    match artifact_manifest_from_meta(meta).assets {
        Some(a) => format!("{a}/{entry}"),
        None => entry,
    }
}

/// Upstream `inlineFiles` (entry first, then path order; 64 KiB per file,
/// 256 KiB total, UTF-8 only; the rest is `omitted` with byte sizes).
pub(crate) fn artifact_inline(
    files: &BTreeMap<String, Vec<u8>>,
    entry: &str,
) -> (serde_json::Map<String, Value>, serde_json::Map<String, Value>) {
    let mut keys: Vec<&String> = files.keys().collect();
    keys.sort_by(|a, b| {
        let ea = a.as_str() == entry;
        let eb = b.as_str() == entry;
        eb.cmp(&ea).then_with(|| a.cmp(b))
    });
    let mut inlined = serde_json::Map::new();
    let mut omitted = serde_json::Map::new();
    let mut total: usize = 0;
    for k in keys {
        let bytes = &files[k];
        match std::str::from_utf8(bytes) {
            Ok(text) if bytes.len() <= 64 * 1024 && total + bytes.len() <= 256 * 1024 => {
                inlined.insert(k.clone(), json!(text));
                total += bytes.len();
            }
            _ => {
                omitted.insert(k.clone(), json!(bytes.len()));
            }
        }
    }
    (inlined, omitted)
}

/// Upstream `detectFileMime`: mime-types lookup by extension (text-ish
/// types gain `; charset=utf-8`), else byte sniffing fallback.
pub(crate) fn artifact_mime(path: &str, bytes: &[u8]) -> String {
    let ext = if path.contains('.') {
        path.rsplit('.').next().unwrap_or("").to_ascii_lowercase()
    } else {
        String::new()
    };
    let known = match ext.as_str() {
        "html" | "htm" => "text/html",
        "txt" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "css" => "text/css",
        "js" | "mjs" => "application/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        _ => "",
    };
    if !known.is_empty() {
        if known.starts_with("text/") || known == "application/javascript" || known == "application/json" {
            return format!("{known}; charset=utf-8");
        }
        return known.to_string();
    }
    if bytes.starts_with(b"\x89PNG") {
        return "image/png".to_string();
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return "image/jpeg".to_string();
    }
    if bytes.starts_with(b"GIF8") {
        return "image/gif".to_string();
    }
    if bytes.starts_with(b"%PDF") {
        return "application/pdf".to_string();
    }
    "application/octet-stream".to_string()
}

pub(crate) fn artifact_view_url(id: &str) -> String {
    format!("/api/experimental/artifacts/{}/view/", percent_encode_component(id))
}

pub(crate) fn artifact_store_error(e: String) -> axum::response::Response {
    err_status(
        StatusCode::INTERNAL_SERVER_ERROR,
        crate::types::err_body("UnknownError", &e, Vec::new()),
    )
}

pub(crate) fn artifact_b64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub(crate) fn artifact_plugin_assets(published: &BTreeMap<String, Vec<u8>>) -> Value {
    let mut assets = serde_json::Map::new();
    for (path, bytes) in published {
        assets.insert(
            path.clone(),
            json!({
                "bytesBase64": artifact_b64_encode(bytes),
                "contentType": artifact_mime(path, bytes),
            }),
        );
    }
    Value::Object(assets)
}

pub(crate) fn artifact_plugin_require_support(
    provider: &Value,
    all_providers: &[Value],
    needs: &[String],
    visibility: &str,
) -> Result<(), axum::response::Response> {
    let capability_strings: Vec<&str> = provider
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let audience_strings: Vec<&str> = provider
        .get("audiences")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut lacks: Vec<String> = needs
        .iter()
        .filter(|need| !capability_strings.contains(&need.as_str()))
        .cloned()
        .collect();
    if !audience_strings.contains(&visibility) {
        lacks.push(format!("{visibility} artifacts"));
    }
    if lacks.is_empty() {
        return Ok(());
    }
    let provider_id = provider.get("id").and_then(Value::as_str).unwrap_or("provider");
    let mut capable: Vec<&str> = Vec::new();
    for candidate in all_providers {
        let caps: Vec<&str> = candidate
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let auds: Vec<&str> = candidate
            .get("audiences")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if needs.iter().all(|need| caps.contains(&need.as_str())) && auds.contains(&visibility) {
            if let Some(id) = candidate.get("id").and_then(Value::as_str) {
                capable.push(id);
            }
        }
    }
    let suffix = if capable.is_empty() {
        "No active provider can.".to_string()
    } else {
        format!("Active providers that can: {}.", capable.join(", "))
    };
    Err(artifact_invalid(
        &format!(
            "Provider {provider_id} can't publish this artifact: it doesn't support {}. {suffix}",
            lacks.join(", ")
        ),
        Some("provider"),
    ))
}

/// Test-only seam for upstream `Artifact.Service.transform` removal:
/// applies declarative transform ops to the location's Rust plugin host.
/// Registered only when `OPENCODE_RUST_TEST_SEAMS=1` (set by the upstream
/// shim's dedicated spawn), never in normal production routing.
pub(crate) async fn shim_artifact_transform(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let parsed = body_json(&body);
    let operations = parsed.get("operations").cloned().unwrap_or_else(|| json!([]));
    if !operations.is_array() {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                "operations must be an array",
                vec![("field", json!("operations"))],
            ),
        );
    }
    match crate::plugin_host::plugin_artifact_transform_async(&dir, &operations).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("ArtifactTransformError", &error, Vec::new()),
        ),
    }
}

/// Test-only seam for upstream SDK-plugin activation pending state. The
/// shim's fake `SdkPlugins.register` reports activation start/end; Rust keeps
/// the pending window and hides config providers from `/api/provider` while
/// any SDK plugin is activating.
pub(crate) async fn shim_sdk_plugin_pending(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    let parsed = body_json(&body);
    let Some(plugin_id) = parsed.get("pluginID").and_then(Value::as_str).filter(|value| !value.is_empty()) else {
        return err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", "pluginID is required", vec![("field", json!("pluginID"))]),
        );
    };
    let pending = parsed.get("pending").and_then(Value::as_bool).unwrap_or(true);
    crate::plugin_host::set_sdk_plugin_pending(&dir, plugin_id, pending);
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn shim_generate_override(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    match parsed.get("mode").and_then(Value::as_str) {
        Some("encoding_failure") | Some("config_model") => {
            crate::routes_misc::set_generate_override(Some(parsed));
            StatusCode::NO_CONTENT.into_response()
        }
        Some("none") | None => {
            crate::routes_misc::set_generate_override(None);
            StatusCode::NO_CONTENT.into_response()
        }
        Some(other) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("unknown generate override mode: {other}")),
        )
        .into_response(),
    }
}

pub(crate) async fn shim_usage_override(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    match parsed.get("mode").and_then(Value::as_str) {
        Some("limits") => {
            if !parsed.get("data").is_some_and(Value::is_object) {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::invalid_request("limits override requires object data"),
                )
                .into_response();
            }
            crate::routes_misc::set_usage_override(Some(parsed));
            StatusCode::NO_CONTENT.into_response()
        }
        Some("null") => {
            crate::routes_misc::set_usage_override(Some(parsed));
            StatusCode::NO_CONTENT.into_response()
        }
        Some("unavailable") => {
            if parsed.get("message").and_then(Value::as_str).is_none() {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::invalid_request("unavailable override requires message"),
                )
                .into_response();
            }
            crate::routes_misc::set_usage_override(Some(parsed));
            StatusCode::NO_CONTENT.into_response()
        }
        Some("none") | None => {
            crate::routes_misc::set_usage_override(None);
            StatusCode::NO_CONTENT.into_response()
        }
        Some(other) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("unknown usage override mode: {other}")),
        )
        .into_response(),
    }
}

/// Test-only seam for an injected fake `Generate.video` provider: the shim
/// probes the fake once at boot (start/status/result) and reports the bytes
/// + mime; Rust then owns the job lifecycle, blob store, restart reads, and
/// blob-deletion semantics.
pub(crate) async fn shim_video_override(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    match parsed.get("mode").and_then(Value::as_str) {
        Some("fake_provider") => {
            let bytes_b64 = parsed.get("bytesBase64").and_then(Value::as_str).unwrap_or("");
            let bytes = crate::routes_misc::env_heap::base64_decode(bytes_b64);
            match bytes {
                Some(bytes) if !bytes.is_empty() && bytes.len() <= crate::routes_misc::VIDEO_MAX_BYTES => {
                    crate::routes_misc::set_video_override(Some(parsed));
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::invalid_request("fake_provider override requires non-empty bytesBase64 within size limit"),
                )
                .into_response(),
            }
        }
        Some("none") | None => {
            crate::routes_misc::set_video_override(None);
            StatusCode::NO_CONTENT.into_response()
        }
        Some(other) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("unknown video override mode: {other}")),
        )
        .into_response(),
    }
}

/// Test-only seam for an injected fake `Voice` service: the shim probes
/// `models()` plus one `session()` per catalogued model/transport at boot
/// and reports the outcomes; Rust owns the wire shapes (bare `{data}`,
/// 400/503 error mapping). See `shim_video_override` for the pattern.
pub(crate) async fn shim_voice_override(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    match parsed.get("mode").and_then(Value::as_str) {
        Some("fake_service") => {
            let has_models = parsed.get("models").is_some_and(Value::is_object);
            let has_error = parsed.get("modelsError").is_some_and(Value::is_object);
            let sessions_ok = parsed.get("sessions").map(|v| v.is_array()).unwrap_or(true);
            if (!has_models && !has_error) || !sessions_ok {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::invalid_request(
                        "fake_service override requires models object or modelsError object and optional sessions array",
                    ),
                )
                .into_response();
            }
            crate::routes_misc::set_voice_override(Some(parsed));
            StatusCode::NO_CONTENT.into_response()
        }
        Some("none") | None => {
            crate::routes_misc::set_voice_override(None);
            StatusCode::NO_CONTENT.into_response()
        }
        Some(other) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("unknown voice override mode: {other}")),
        )
        .into_response(),
    }
}

/// Test-only seam for injected TS `Job.Service` jobs: on each
/// `GET /api/experimental/job` the shim queries `backgroundJobs` and POSTs
/// the verbatim outcome here before forwarding; Rust validates, checks the
/// session, filters (kind/status/session/descendants), and responds.
/// Consumed once per request (`take_job_override`).
pub(crate) async fn shim_job_override(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    match parsed.get("mode").and_then(Value::as_str) {
        Some("snapshot") => {
            let Some(rows) = parsed.get("jobs").and_then(Value::as_array) else {
                return err_status(
                    StatusCode::BAD_REQUEST,
                    crate::types::invalid_request("snapshot override requires jobs array"),
                )
                .into_response();
            };
            let mut items = Vec::with_capacity(rows.len());
            for row in rows {
                match crate::job::JobInfo::from_json(row) {
                    Some(info) => items.push(info),
                    None => {
                        return err_status(
                            StatusCode::BAD_REQUEST,
                            crate::types::invalid_request("snapshot override job entry is invalid"),
                        )
                        .into_response();
                    }
                }
            }
            crate::routes_misc::set_job_override(Some(crate::routes_misc::JobOverride::Snapshot(items)));
            StatusCode::NO_CONTENT.into_response()
        }
        Some("failure") => {
            crate::routes_misc::set_job_override(Some(crate::routes_misc::JobOverride::Failure));
            StatusCode::NO_CONTENT.into_response()
        }
        Some("none") | None => {
            crate::routes_misc::set_job_override(None);
            StatusCode::NO_CONTENT.into_response()
        }
        Some(other) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("unknown job override mode: {other}")),
        )
        .into_response(),
    }
}

/// Test-only seam for an injected fake `SessionExecution` turn
/// (`session-diff.test.ts`): the shim wakes the fake, captures its
/// `session.step.started` event, and reports user + step here; Rust
/// inserts canonical user/assistant rows synchronously before responding,
/// so the test's next `/diff` read sees the turn. Replaces the shim's
/// direct `bun:sqlite` writes into the Rust DB file.
pub(crate) async fn shim_session_diff_execution(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |field: &str| {
        err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!("{field} is required"),
                vec![("field", json!(field))],
            ),
        )
        .into_response()
    };
    let Some(session_id) = parsed.get("sessionID").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
        return invalid("sessionID");
    };
    let Some(user_id) = parsed.pointer("/user/id").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
        return invalid("user.id");
    };
    let user_text = parsed.pointer("/user/text").and_then(Value::as_str).unwrap_or("");
    let step = parsed.get("step").cloned().unwrap_or(Value::Null);
    let agent = step
        .get("agent")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .unwrap_or("build");
    let provider_id = step
        .pointer("/model/providerID")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .unwrap_or("provider");
    let model_id = step
        .pointer("/model/id")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .unwrap_or("model");
    let assistant_id = step
        .get("assistantMessageID")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    match s.engine.record_fake_execution_turn(
        session_id,
        user_id,
        user_text,
        assistant_id.as_deref().unwrap_or(""),
        agent,
        provider_id,
        model_id,
    ) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(crate::session::SessionError::NotFound(id)) => err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "SessionNotFoundError",
                &format!("Session not found: {id}"),
                vec![("sessionID", json!(id))],
            ),
        )
        .into_response(),
        Err(crate::session::SessionError::Storage(message)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&message))).into_response()
        }
        Err(error) => err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(&error.to_string())).into_response(),
    }
}

/// Test-only seam for injected SdkPlugins VCS providers (`vcs.test.ts`):
/// per request the shim reports the selected provider's init support or
/// base() outcome; Rust owns the 501/503/{data} wire shapes. Consumed
/// once by the matching handler (`take_vcs_override`).
pub(crate) async fn shim_vcs_override(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |message: &str| err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(message)).into_response();
    match parsed.get("mode").and_then(Value::as_str) {
        Some("init") => {
            if parsed.get("providerID").and_then(Value::as_str).is_none_or(|v| v.is_empty())
                || parsed.get("registered").and_then(Value::as_bool).is_none()
                || parsed.get("hasInit").and_then(Value::as_bool).is_none()
            {
                return invalid("init override requires providerID, registered, hasInit");
            }
            crate::routes_misc::set_vcs_override(Some(parsed));
            StatusCode::NO_CONTENT.into_response()
        }
        Some("base") => {
            if parsed.get("ok").and_then(Value::as_bool).is_none() {
                return invalid("base override requires ok boolean");
            }
            crate::routes_misc::set_vcs_override(Some(parsed));
            StatusCode::NO_CONTENT.into_response()
        }
        Some("none") | None => {
            crate::routes_misc::set_vcs_override(None);
            StatusCode::NO_CONTENT.into_response()
        }
        Some(other) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("unknown vcs override mode: {other}")),
        )
        .into_response(),
    }
}

/// Test-only seam for in-memory SdkPlugins RPC registrations captured by
/// the shim (`rpc-handler-errors.test.ts`): per `POST /api/rpc/{id}/{method}`
/// the shim executes the captured handler (decode -> handler -> encode,
/// defect classification mirroring core `rpc.ts`) and reports the outcome;
/// Rust owns the wire mapping in `rpc_plugin_dispatch`. Detail text for
/// defects is accepted for logging only and never echoed.
pub(crate) async fn shim_rpc_override(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |message: &str| err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(message)).into_response();
    match parsed.get("mode").and_then(Value::as_str) {
        Some("outcome") => {
            let rpc_id_ok = parsed.get("rpcID").and_then(Value::as_str).is_some_and(|v| !v.is_empty());
            let method_ok = parsed.get("method").and_then(Value::as_str).is_some_and(|v| !v.is_empty());
            let kind = parsed.pointer("/outcome/kind").and_then(Value::as_str).unwrap_or("");
            if !rpc_id_ok || !method_ok || !matches!(kind, "ok" | "defect" | "invalid_input" | "invalid_output" | "declared_error") {
                return invalid("outcome override requires rpcID, method, and outcome.kind");
            }
            if kind == "declared_error" && parsed.pointer("/outcome/type").and_then(Value::as_str).is_none_or(|v| v.is_empty()) {
                return invalid("declared_error outcome requires type");
            }
            crate::routes_misc::set_rpc_override(Some(parsed));
            StatusCode::NO_CONTENT.into_response()
        }
        Some("none") | None => {
            crate::routes_misc::set_rpc_override(None);
            StatusCode::NO_CONTENT.into_response()
        }
        Some(other) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("unknown rpc override mode: {other}")),
        )
        .into_response(),
    }
}

/// Test-only seam backing the shim's fake `Mcp.Service` (`client-mcp.test.ts`):
/// attached client-MCP tools (server-level, attached shadows configured by
/// mapped name) merged over configured local MCP tools, raw entries verbatim
/// plus the owning `server` name.
pub(crate) async fn shim_client_mcp_tools(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let Some(directory) = parsed.get("directory").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
        return err_status(StatusCode::BAD_REQUEST, json!({"message": "directory is required"})).into_response();
    };
    // Fetch-option seam duty: with the bridge configured, proactively
    // start configured remote servers (their exchanges delegate via the
    // bridge) before snapshotting, mirroring mcp tools() ensure.
    if crate::fetch_bridge::enabled() {
        let dir = directory.to_string();
        let _ = tokio::task::spawn_blocking(move || crate::mcp_runtime::ensure_mcp_for_location(&dir)).await;
        crate::mcp_runtime::await_local_mcp_startup(directory, crate::mcp_runtime::DEFAULT_STARTUP_GRACE);
    }
    let mut tools: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push = |server: &str, raw: &Value, tools: &mut Vec<Value>, seen: &mut std::collections::HashSet<String>| {
        let Some(name) = raw.get("name").and_then(Value::as_str) else {
            return;
        };
        if !seen.insert(format!("{server}_{name}")) {
            return;
        }
        let mut entry = raw.clone();
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("server".to_string(), json!(server));
        }
        tools.push(entry);
    };
    for server in crate::pty_ws::client_mcp_attaches(directory) {
        for raw in crate::pty_ws::client_mcp_attach_tools(directory, &server).unwrap_or_default() {
            push(&server, &raw, &mut tools, &mut seen);
        }
    }
    for (server, raws) in crate::mcp_runtime::local_mcp_tools(directory) {
        for raw in &raws {
            push(&server, raw, &mut tools, &mut seen);
        }
    }
    Json(json!({"tools": tools})).into_response()
}

/// Test-only seam backing the shim's fake `Mcp.Service.callTool`
/// (`client-mcp.test.ts`): attached client owns its server name outright,
/// else configured local MCP relays; errors map to `400 {message}` (the
/// shim fails with a generic `Error`).
pub(crate) async fn shim_client_mcp_call(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let bad = |message: &str| err_status(StatusCode::BAD_REQUEST, json!({"message": message})).into_response();
    let directory = parsed.get("directory").and_then(Value::as_str).filter(|v| !v.is_empty());
    let server = parsed.get("server").and_then(Value::as_str).filter(|v| !v.is_empty());
    let name = parsed.get("name").and_then(Value::as_str).filter(|v| !v.is_empty());
    let (Some(directory), Some(server), Some(name)) = (directory, server, name) else {
        return bad("directory, server, and name are required");
    };
    let args = parsed.get("args").cloned();
    let session_id = parsed.get("sessionID").and_then(Value::as_str).map(str::to_owned);
    let result = if crate::pty_ws::client_mcp_attach_for(directory, server).is_some() {
        crate::pty_ws::client_mcp_call_tool(directory, server, name, args.as_ref(), session_id.as_deref()).await
    } else if crate::mcp_runtime::server_configured(directory, server) {
        crate::mcp_runtime::call_tool(directory, server, name, args.unwrap_or_else(|| json!({})), session_id).await
    } else {
        Err(format!("MCP server is not available: {server}"))
    };
    match result {
        Ok(result) => Json(json!({"result": result})).into_response(),
        Err(error) => err_status(StatusCode::BAD_REQUEST, json!({"message": error})).into_response(),
    }
}

/// Test-only seam for `ServerProcess.start`'s `remoteAccessDenied` report
/// (`remote-access.test.ts` leg 3): computed from the same policy documents
/// as the pair gate (`pair_create`), replacing the shim's former hardcoded
/// `undefined`. Returns `{"denied": <message|null>}`.
pub(crate) async fn shim_remote_access_denied(State(s): State<crate::AppState>) -> impl IntoResponse {
    let documents = crate::config::policy_documents(&s.directory);
    let denied = crate::pairing::remote_access_denied_message(&Value::Array(documents));
    Json(json!({"denied": denied})).into_response()
}

/// Test-only seam backing the shim's fake `Database.Service`
/// (`flag-channel.test.ts`): read-only projection of Rust blob hashes and
/// stored messages for shim-tracked sessions. `{"blobs":[{"hash":…}],
/// "messages":[{"id":…,"data":{…}}]}` — stored rows verbatim, no shaping.
pub(crate) async fn shim_stored_state(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let blobs: Vec<Value> = s
        .engine
        .db
        .list_blob_hashes()
        .unwrap_or_default()
        .into_iter()
        .map(|hash| json!({"hash": hash}))
        .collect();
    let mut messages: Vec<Value> = Vec::new();
    if let Some(ids) = parsed.get("sessionIDs").and_then(Value::as_array) {
        for id in ids {
            let Some(session_id) = id.as_str() else { continue };
            for msg in s.engine.messages(session_id) {
                messages.push(json!({"id": msg.get("id").cloned().unwrap_or(Value::Null), "data": msg}));
            }
        }
    }
    Json(json!({"blobs": blobs, "messages": messages})).into_response()
}

/// Test-only seam for per-session Instance plugin execution reported by
/// the shim (`session-instances.test.ts`): TS instance plugins execute in
/// the shim process (hooks/tools/commands/TestLLM are in-process closures);
/// Rust owns all HTTP-visible state — pending permissions (exact stored
/// shape), recorded turns, and command inbox items.
pub(crate) async fn shim_session_instance_override(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |field: &str| {
        err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                &format!("{field} is required"),
                vec![("field", json!(field))],
            ),
        )
        .into_response()
    };
    let not_found = |id: &str| {
        err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "SessionNotFoundError",
                &format!("Session not found: {id}"),
                vec![("sessionID", json!(id))],
            ),
        )
        .into_response()
    };
    match parsed.get("mode").and_then(Value::as_str) {
        Some("permission_lookup") | Some("form_lookup") => {
            let is_permission = parsed.get("mode").and_then(Value::as_str) == Some("permission_lookup");
            let Some(id) = parsed.get("id").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
                return invalid("id");
            };
            let Some(instance_id) = parsed.get("instanceID").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
                return invalid("instanceID");
            };
            let found = if is_permission {
                crate::routes_misc::lock_permission_requests()
                    .iter()
                    .find(|e| {
                        e.get("id").and_then(Value::as_str) == Some(id)
                            && e.get("__instance")
                                .and_then(Value::as_str)
                                .unwrap_or_else(|| e.get("sessionID").and_then(Value::as_str).unwrap_or(""))
                                == instance_id
                    })
                    .cloned()
            } else {
                crate::routes_misc::lock_forms()
                    .iter()
                    .find(|e| {
                        e.get("id").and_then(Value::as_str) == Some(id)
                            && e.get("__instance")
                                .and_then(Value::as_str)
                                .unwrap_or_else(|| e.get("sessionID").and_then(Value::as_str).unwrap_or(""))
                                == instance_id
                    })
                    .cloned()
            };
            match found {
                Some(mut entry) => {
                    if let Some(obj) = entry.as_object_mut() {
                        obj.remove("__instance");
                    }
                    Json(json!({"data": entry})).into_response()
                }
                None => err_status(StatusCode::NOT_FOUND, json!({"message": format!("not found: {id}")})).into_response(),
            }
        }
        Some("permission") => {
            let perm = parsed.get("permission").cloned().unwrap_or(Value::Null);
            let Some(id) = perm.get("id").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
                return invalid("permission.id");
            };
            let Some(session_id) = perm.get("sessionID").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
                return invalid("permission.sessionID");
            };
            let Some(action) = perm.get("action").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
                return invalid("permission.action");
            };
            let Some(resources) = perm.get("resources").and_then(Value::as_array).cloned() else {
                return invalid("permission.resources");
            };
            if !s.engine.exists(session_id) {
                return not_found(session_id);
            }
            let mut entry = json!({
                "id": id,
                "sessionID": session_id,
                "action": action,
                "resources": resources,
            });
            if let Some(message) = perm.get("message").and_then(Value::as_str) {
                entry
                    .as_object_mut()
                    .expect("permission entry object")
                    .insert("message".to_string(), json!(message));
            }
            let instance_id = parsed
                .get("instanceID")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .or_else(|| perm.get("__instance").and_then(Value::as_str).filter(|v| !v.is_empty()));
            if let Some(instance_id) = instance_id {
                entry
                    .as_object_mut()
                    .expect("permission entry object")
                    .insert("__instance".to_string(), json!(instance_id));
            }
            let mut guard = crate::routes_misc::lock_permission_requests();
            if guard
                .iter()
                .any(|e| e.get("id").and_then(Value::as_str) == Some(id) && e.get("sessionID").and_then(Value::as_str) == Some(session_id))
            {
                return err_status(
                    StatusCode::CONFLICT,
                    crate::types::err_body(
                        "ConflictError",
                        &format!("Permission request already pending: {id}"),
                        vec![("resource", json!(id))],
                    ),
                )
                .into_response();
            }
            guard.push(entry);
            StatusCode::NO_CONTENT.into_response()
        }
        Some("execution") | Some("generate") => {
            let Some(session_id) = parsed.get("sessionID").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
                return invalid("sessionID");
            };
            let user = parsed.get("user").cloned().unwrap_or(Value::Null);
            let user_id = user.get("id").and_then(Value::as_str).unwrap_or("");
            let user_text = user.get("text").and_then(Value::as_str).unwrap_or("");
            let assistant = parsed.get("assistant").cloned().unwrap_or(Value::Null);
            let assistant_id = assistant.get("id").and_then(Value::as_str).unwrap_or("");
            let assistant_text = assistant.get("text").and_then(Value::as_str).unwrap_or("");
            let tool = assistant.pointer("/tool/name").and_then(Value::as_str).map(|tool_name| {
                (
                    tool_name.to_owned(),
                    assistant.pointer("/tool/output").and_then(Value::as_str).unwrap_or("").to_owned(),
                )
            });
            let agent = parsed
                .get("agent")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .unwrap_or("build");
            let provider_id = parsed
                .pointer("/model/providerID")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .unwrap_or("provider");
            let model_id = parsed
                .pointer("/model/id")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .unwrap_or("model");
            // Consume the forwarded prompt inbox item this execution
            // corresponds to (shim forwards admitted prompts to Rust with
            // resume:false; TS resume drains them upstream-side).
            let consumed_user = user_id.to_owned();
            let consumed_text = user_text.to_owned();
            let record_result = s.engine.record_instance_turn(
                session_id,
                user_id,
                user_text,
                assistant_id,
                assistant_text,
                tool.as_ref().map(|(n, o)| (n.as_str(), o.as_str())),
                agent,
                provider_id,
                model_id,
            );
            if record_result.is_ok() && !consumed_text.is_empty() {
                for item in s.engine.list_inbox(session_id) {
                    let item_id = item.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                    let item_text = item.pointer("/payload/text").and_then(Value::as_str).unwrap_or("");
                    if !item_id.is_empty() && (item_id == consumed_user || item_text == consumed_text) {
                        s.engine.cancel_inbox(session_id, &item_id);
                    }
                }
            }
            match record_result {
                Ok(()) => StatusCode::NO_CONTENT.into_response(),
                Err(crate::session::SessionError::NotFound(id)) => not_found(&id),
                Err(crate::session::SessionError::Storage(message)) => {
                    (StatusCode::INTERNAL_SERVER_ERROR, Json(crate::types::db_error_body(&message))).into_response()
                }
                Err(error) => err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(&error.to_string())).into_response(),
            }
        }
        Some("command") => {
            let Some(session_id) = parsed.get("sessionID").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
                return invalid("sessionID");
            };
            if !s.engine.exists(session_id) {
                return not_found(session_id);
            }
            let text = parsed.get("text").and_then(Value::as_str).unwrap_or("");
            s.engine.enqueue(session_id, "user", json!({"text": text}), "steer");
            StatusCode::NO_CONTENT.into_response()
        }
        Some(other) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("unknown session instance override mode: {other}")),
        )
        .into_response(),
        None => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("session instance override requires mode"),
        )
        .into_response(),
    }
}

/// Test-only seam for `Status.make()` state machines
/// (`service-status.test.ts`): the env-gated shim wrapper in
/// `service-status.ts` reports each op here; Rust owns the transitions
/// (the exact `SharedServiceStatus` port). Seam instances are independent
/// of the server-lifecycle status in `/api/info`.
pub(crate) async fn shim_service_status(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |message: &str| err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(message)).into_response();
    let Some(id) = parsed.get("id").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
        return invalid("id is required");
    };
    let Some(op) = parsed.get("op").and_then(Value::as_str) else {
        return invalid("op is required");
    };
    let state_of = |handle: &crate::service_status::SharedServiceStatus| Json(json!({"type": handle.state().as_str()})).into_response();
    match op {
        "make" => {
            let state = match parsed.get("initial").and_then(Value::as_str) {
                None | Some("starting") => crate::service_status::ServiceState::Starting,
                Some("ready") => crate::service_status::ServiceState::Ready,
                Some("failed") => crate::service_status::ServiceState::Failed,
                Some("stopping") => crate::service_status::ServiceState::Stopping,
                Some(other) => return invalid(&format!("unknown initial state: {other}")),
            };
            let handle = crate::service_status::SharedServiceStatus::with_state(state);
            crate::routes_misc::SERVICE_STATUS_INSTANCES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.to_string(), handle.clone());
            state_of(&handle)
        }
        "current" | "ready" | "fail" | "begin_stopping" => {
            let handle = crate::routes_misc::SERVICE_STATUS_INSTANCES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(id)
                .cloned();
            let Some(handle) = handle else {
                return err_status(
                    StatusCode::NOT_FOUND,
                    json!({"message": format!("unknown service status instance: {id}")}),
                )
                .into_response();
            };
            match op {
                "ready" => {
                    handle.ready();
                }
                "fail" => {
                    handle.fail();
                }
                "begin_stopping" => {
                    handle.begin_stopping();
                }
                _ => {}
            }
            state_of(&handle)
        }
        other => invalid(&format!("unknown service status op: {other}")),
    }
}

/// Test-only seam for handler error-shape helpers
/// (`handler-policy.test.ts`): Rust owns the exact wire bodies/refs
/// (`SessionNotFoundError` via `types::not_found`, message-decode
/// `UnknownError` via `message_decode_error_body` + `error_ref`); the
/// env-gated shim in `handlers/session-error.ts` reports and re-emits.
pub(crate) async fn shim_handler_policy(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |field: &str| {
        err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("{field} is required")),
        )
        .into_response()
    };
    match parsed.get("mode").and_then(Value::as_str) {
        Some("missing_session") => {
            let Some(session_id) = parsed.get("sessionID").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
                return invalid("sessionID");
            };
            Json(crate::types::not_found("SessionNotFoundError", "sessionID", session_id)).into_response()
        }
        Some("message_decode") => {
            let Some(session_id) = parsed.get("sessionID").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
                return invalid("sessionID");
            };
            let Some(message_id) = parsed.get("messageID").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
                return invalid("messageID");
            };
            let reference = crate::types::error_ref();
            let body = crate::types::message_decode_error_body(&reference, session_id, message_id);
            Json(json!({"ref": reference, "body": body})).into_response()
        }
        Some(other) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("unknown handler policy mode: {other}")),
        )
        .into_response(),
        None => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request("handler policy requires mode"),
        )
        .into_response(),
    }
}

/// Test-only seam for `ServerAuth` (`auth.test.ts`): synchronous pure
/// functions delegated per call (the env-gated shim in `auth.ts` uses a
/// synchronous curl transport). Passwords in payloads are synthetic test
/// fixtures; bodies are never logged.
pub(crate) async fn shim_auth(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |message: &str| err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(message)).into_response();
    let password_of = |value: Option<&Value>| -> Option<String> {
        match value {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        }
    };
    let required_str = |field: &str| parsed.get(field).and_then(Value::as_str).map(str::to_owned);
    match parsed.get("op").and_then(Value::as_str) {
        Some("required") => {
            let password = password_of(parsed.get("password"));
            Json(json!({"result": crate::pairing::password_required(password.as_deref())})).into_response()
        }
        Some("authorized") => {
            let (Some(username), Some(presented), Some(config_username)) = (
                required_str("username"),
                required_str("presentedPassword"),
                required_str("configUsername"),
            ) else {
                return invalid("authorized requires username, presentedPassword, configUsername");
            };
            let expected = password_of(parsed.get("configPassword")).unwrap_or_default();
            Json(json!({"result": crate::pairing::authorized(&username, &presented, &config_username, &expected)})).into_response()
        }
        Some("issue_session") => {
            let Some(now_ms) = parsed.get("nowMs").and_then(Value::as_i64) else {
                return invalid("issue_session requires nowMs");
            };
            let password = password_of(parsed.get("configPassword")).unwrap_or_default();
            let token = crate::pairing::issue_session(&password, now_ms);
            Json(json!({"token": if token.is_empty() { Value::Null } else { json!(token) }})).into_response()
        }
        Some("verify_session") => {
            let Some(token) = required_str("token") else {
                return invalid("verify_session requires token");
            };
            let password = password_of(parsed.get("configPassword")).unwrap_or_default();
            Json(json!({"result": crate::pairing::verify_session(&token, &password)})).into_response()
        }
        Some("issue_file_ticket") => {
            let (Some(path), Some(now_ms)) = (required_str("path"), parsed.get("nowMs").and_then(Value::as_i64)) else {
                return invalid("issue_file_ticket requires path and nowMs");
            };
            let password = password_of(parsed.get("configPassword")).unwrap_or_default();
            if password.is_empty() {
                return Json(json!({"ticket": Value::Null, "expires": Value::Null})).into_response();
            }
            let (ticket, expires) = crate::routes_misc::machine_file_ticket_mint(&password, &path, now_ms);
            Json(json!({"ticket": ticket, "expires": expires})).into_response()
        }
        Some("verify_file_ticket") => {
            let (Some(ticket), Some(path), Some(now_ms)) = (
                required_str("ticket"),
                required_str("path"),
                parsed.get("nowMs").and_then(Value::as_i64),
            ) else {
                return invalid("verify_file_ticket requires ticket, path, and nowMs");
            };
            let password = password_of(parsed.get("configPassword")).unwrap_or_default();
            let valid = !password.is_empty() && crate::routes_misc::machine_ticket_valid(&ticket, &path, &password, now_ms);
            Json(json!({"result": valid})).into_response()
        }
        Some(other) => invalid(&format!("unknown auth op: {other}")),
        None => invalid("auth op is required"),
    }
}

/// Test-only seam for `defect-response.test.ts`: executes the test's SQL
/// defect induction on Rust's own connection (allowlisted statements
/// only) and computes redacted routes via the production redactor.
/// Seam failure is loud (fixture dies on non-OK).
pub(crate) async fn shim_defect(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |message: &str| err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(message)).into_response();
    if let Some(op) = parsed.get("op").and_then(Value::as_str) {
        return match op {
            "redact_route" => {
                let (Some(method), Some(url)) = (
                    parsed.get("method").and_then(Value::as_str),
                    parsed.get("url").and_then(Value::as_str),
                ) else {
                    return invalid("redact_route requires method and url");
                };
                let (Ok(method), Ok(uri)) = (axum::http::Method::from_bytes(method.as_bytes()), url.parse::<axum::http::Uri>()) else {
                    return invalid("redact_route method/url malformed");
                };
                Json(json!({"route": crate::defect_redacted_route(&method, &uri)})).into_response()
            }
            other => invalid(&format!("unknown defect op: {other}")),
        };
    }
    let Some(sql_raw) = parsed.get("sql").and_then(Value::as_str) else {
        return invalid("defect seam requires sql or op");
    };
    let sql = sql_raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let exec = |sql: &str| -> Result<(), String> {
        let conn = s.engine.db.conn.lock_unpoisoned();
        conn.execute_batch(sql).map_err(|e| e.to_string())
    };
    let outcome = match sql.to_ascii_lowercase().as_str() {
        "pragma max_page_count = 1" => exec("PRAGMA max_page_count = 1"),
        "create temp table session_v2 (shadow text)" => {
            let result = exec("CREATE TEMP TABLE sessions (shadow text)");
            if result.is_ok() {
                crate::routes_misc::set_defect_shadow_sessions(true);
            }
            result
        }
        "drop table temp.session_v2" => {
            let result = exec("DROP TABLE IF EXISTS temp.sessions");
            if result.is_ok() {
                crate::routes_misc::set_defect_shadow_sessions(false);
            }
            result
        }
        _ => return invalid("sql is not allowlisted for the defect seam"),
    };
    match outcome {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(message) => err_status(StatusCode::INTERNAL_SERVER_ERROR, crate::types::db_error_body(&message)).into_response(),
    }
}

/// Test-only seam for W3C traceparent continuation decisions
/// (`request-tracing.test.ts`): Rust parses/validates the inbound header
/// and reports the expected trace/parent linkage; the env-gated shim
/// wrapper in `request-tracing.ts` verifies the live server span against
/// it (continued ⇒ ids match, fresh ⇒ no parent). No ids are minted here.
pub(crate) async fn shim_request_tracing(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |message: &str| err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(message)).into_response();
    if parsed.get("mode").and_then(Value::as_str) != Some("verify") {
        return invalid("request_tracing requires mode verify");
    }
    let Some(span_trace_id) = parsed.get("spanTraceId").and_then(Value::as_str) else {
        return invalid("spanTraceId is required");
    };
    let span_parent = match parsed.get("spanParentSpanId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return invalid("spanParentSpanId must be a string or null"),
    };
    let traceparent = match parsed.get("traceparent") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return invalid("traceparent must be a string or null"),
    };
    let continued_from = traceparent.and_then(|header| {
        let parts: Vec<&str> = header.split('-').collect();
        if parts.len() != 4 {
            return None;
        }
        let version = parts[0].to_ascii_lowercase();
        let trace_id = parts[1].to_ascii_lowercase();
        let span_id = parts[2].to_ascii_lowercase();
        let flags = parts[3].to_ascii_lowercase();
        let hex = |s: &str, len: usize| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit());
        if !hex(&version, 2) || version == "ff" || !hex(&trace_id, 32) || !hex(&span_id, 16) || !hex(&flags, 2) {
            return None;
        }
        if trace_id.bytes().all(|b| b == b'0') || span_id.bytes().all(|b| b == b'0') {
            return None;
        }
        Some((trace_id, span_id))
    });
    // Shim-side span ids are lowercase hex from Effect/NativeSpan.
    let span_trace_id = span_trace_id.to_ascii_lowercase();
    let span_parent = span_parent.map(str::to_ascii_lowercase);
    let continued = continued_from
        .as_ref()
        .is_some_and(|(trace_id, span_id)| span_trace_id == *trace_id && span_parent.as_deref() == Some(span_id.as_str()));
    Json(json!({
        "continued": continued_from.is_some(),
        "expectedTraceId": continued_from.as_ref().map(|(t, _)| t.as_str()),
        "expectedParentSpanId": continued_from.as_ref().map(|(_, s)| s.as_str()),
        "matched": continued,
    }))
    .into_response()
}

/// Per-instance handoff decision state for the `pty_handoff` seam
/// (`persistent-pty-handoff.test.ts`): Rust owns begin/cap/reset/single-
/// flight-role decisions; prepare/pty closures + signal run TS-side.
#[derive(Debug, Clone)]
pub(crate) struct PtyHandoffSeamState {
    pub(crate) explicit_cap_ms: Option<Option<u64>>,
    pub(crate) active: bool,
    pub(crate) cached: bool,
    pub(crate) in_flight: bool,
}

pub(crate) static PTY_HANDOFF_INSTANCES: std::sync::LazyLock<Mutex<HashMap<String, PtyHandoffSeamState>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Test-only seam for `makePersistentPtyHandoff`
/// (`persistent-pty-handoff.test.ts`): per-instance begin/prepared/
/// complete/shutdown decisions over an env-gated sync transport. The
/// production HTTP handoff path (`pty_routes`) is untouched.
pub(crate) async fn shim_pty_handoff(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |message: &str| err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request(message)).into_response();
    let Some(id) = parsed.get("id").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
        return invalid("id is required");
    };
    let Some(op) = parsed.get("op").and_then(Value::as_str) else {
        return invalid("op is required");
    };
    let snapshot = |state: &PtyHandoffSeamState, role: &str| json!({"role": role, "active": state.active, "cached": state.cached, "inFlight": state.in_flight});
    match op {
        "make" => {
            let explicit_cap_ms = match parsed.get("timeoutKind").and_then(Value::as_str) {
                Some("default") => None,
                Some("null") => Some(None),
                Some("explicit") => {
                    let Some(ms) = parsed.get("timeoutMs").and_then(Value::as_u64) else {
                        return invalid("explicit timeout requires timeoutMs");
                    };
                    Some(Some(ms))
                }
                _ => return invalid("timeoutKind must be default, explicit, or null"),
            };
            PTY_HANDOFF_INSTANCES.lock().unwrap_or_else(|e| e.into_inner()).insert(
                id.to_string(),
                PtyHandoffSeamState {
                    explicit_cap_ms,
                    active: false,
                    cached: false,
                    in_flight: false,
                },
            );
            Json(json!({"ok": true})).into_response()
        }
        "begin" | "prepared" | "complete" | "shutdown" => {
            let mut guard = PTY_HANDOFF_INSTANCES.lock().unwrap_or_else(|e| e.into_inner());
            let Some(state) = guard.get_mut(id) else {
                return err_status(
                    StatusCode::NOT_FOUND,
                    json!({"message": format!("unknown pty handoff instance: {id}")}),
                )
                .into_response();
            };
            match op {
                "begin" => {
                    let role = if state.cached {
                        "cached"
                    } else if state.in_flight {
                        "follower"
                    } else {
                        state.active = true;
                        state.in_flight = true;
                        "leader"
                    };
                    Json(snapshot(state, role)).into_response()
                }
                "prepared" => {
                    let prepare_result = parsed.get("prepareResult");
                    let cap_ms: Option<u64> = match state.explicit_cap_ms {
                        Some(explicit) => explicit,
                        None => {
                            if prepare_result.and_then(Value::as_bool) == Some(true) {
                                Some(crate::routes_misc::HANDOFF_DEFAULT_CAP_MS)
                            } else {
                                None
                            }
                        }
                    };
                    Json(json!({
                        "capMs": cap_ms,
                        "message": crate::routes_misc::HANDOFF_TIMEOUT_MESSAGE,
                    }))
                    .into_response()
                }
                "complete" => {
                    match parsed.get("outcome").and_then(Value::as_str) {
                        Some("success") => {
                            state.cached = true;
                            state.in_flight = false;
                        }
                        Some("failure") => {
                            state.active = false;
                            state.cached = false;
                            state.in_flight = false;
                        }
                        _ => return invalid("complete requires outcome success or failure"),
                    }
                    Json(snapshot(state, "complete")).into_response()
                }
                _ => {
                    state.active = false;
                    state.cached = false;
                    state.in_flight = false;
                    Json(snapshot(state, "shutdown")).into_response()
                }
            }
        }
        other => invalid(&format!("unknown pty handoff op: {other}")),
    }
}

/// Test-only seam for EventFeed encode observability/failure
/// (`event-feed.test.ts`): stats + one-shot encoding-failure arm over the
/// filtered SSE registry. Production paths never arm (seam env-gated).
pub(crate) async fn shim_event_feed(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    match parsed.get("op").and_then(Value::as_str) {
        Some("arm_encoding_failure") => {
            s.bus.arm_encoding_failure();
            Json(json!({"ok": true})).into_response()
        }
        Some("encode_count") => Json(json!({"count": s.bus.encode_count()})).into_response(),
        Some("reset_stats") => {
            s.bus.reset_encode_stats();
            Json(json!({"ok": true})).into_response()
        }
        Some(other) => err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("unknown event_feed op: {other}")),
        )
        .into_response(),
        None => err_status(StatusCode::BAD_REQUEST, crate::types::invalid_request("event_feed op is required")).into_response(),
    }
}

/// Test-only seam arming a one-shot mid-stream `session.log` failure
/// (`sse-failure.test.ts`): the next log read for the session emits the
/// reserved SSE failure event instead of `log.synced`.
pub(crate) async fn shim_session_log_failure(body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |field: &str| {
        err_status(
            StatusCode::BAD_REQUEST,
            crate::types::invalid_request(&format!("{field} is required")),
        )
        .into_response()
    };
    let Some(session_id) = parsed.get("sessionID").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
        return invalid("sessionID");
    };
    let Some(message) = parsed.get("message").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
        return invalid("message");
    };
    crate::routes_misc::arm_session_log_failure(session_id, message);
    Json(json!({"ok": true})).into_response()
}

/// Test-only WS seam (r73): the Rust-owned `runPtySocket` pump
/// state machine for `pty-socket{,.property}.test.ts`. The shim
/// adapter (`handlers/pty-socket.ts`, gated `RUST_SHIM_PTY_SOCKET`)
/// relays the test's fake-socket operations as JSON events and
/// executes Rust commands, so drain/read ordering, serialization
/// (one pull/deliver/write at a time) and the exit taxonomy
/// (void / die-SocketReadError / die-SocketWriteError /
/// die-generic / interrupted, first terminal wins) are Rust-owned.
pub(crate) async fn shim_pty_socket_pump(ws: axum::extract::ws::WebSocketUpgrade) -> impl axum::response::IntoResponse {
    ws.on_upgrade(|socket| async move {
        use futures_util::{SinkExt, StreamExt};
        #[derive(Clone, Copy, PartialEq)]
        enum Exit {
            Void,
            DieRead,
            DieWrite,
            DieGeneric,
            Interrupted,
        }
        let mut socket = socket;
        let mut reader_done = false;
        let mut open_done = false;
        let mut pull_out: Option<()> = None;
        let mut deliver_out: Option<()> = None;
        let mut take_out: Option<()> = None;
        let mut write_out: Option<Value> = None;
        let mut batch: std::collections::VecDeque<Value> = std::collections::VecDeque::new();
        let mut outbox: std::collections::VecDeque<Value> = std::collections::VecDeque::new();
        let mut exit: Option<Exit> = None;
        let mut exit_error: Option<(String, String)> = None;
        loop {
            // Issue every free command slot (gate order: take,
            // write, pull, deliver — drain may run before open,
            // pulls wait for open_done, serial single-flight each).
            if exit.is_none() {
                let mut cmds: Vec<Value> = Vec::new();
                if take_out.is_none() && outbox.is_empty() {
                    // take is issued when the queue may be empty;
                    // only once the adapter can produce items. The
                    // adapter answers with an outbound event.
                    take_out = Some(());
                    cmds.push(json!({"cmd": "take"}));
                }
                if write_out.is_none() {
                    if let Some(item) = outbox.pop_front() {
                        write_out = Some(item.clone());
                        cmds.push(json!({"cmd": "write", "item": item}));
                    }
                }
                if open_done && pull_out.is_none() && batch.is_empty() && deliver_out.is_none() {
                    pull_out = Some(());
                    cmds.push(json!({"cmd": "pull"}));
                }
                if deliver_out.is_none() {
                    if let Some(item) = batch.pop_front() {
                        deliver_out = Some(());
                        cmds.push(json!({"cmd": "deliver", "item": item}));
                    }
                }
                let mut send_failed = false;
                for cmd in cmds {
                    if socket.send(axum::extract::ws::Message::Text(cmd.to_string().into())).await.is_err() {
                        send_failed = true;
                        break;
                    }
                }
                if send_failed {
                    break;
                }
            }
            let Some(Ok(message)) = socket.next().await else {
                break;
            };
            let axum::extract::ws::Message::Text(text) = message else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let ev = event.get("ev").and_then(Value::as_str).unwrap_or("");
            let decide = |exit: &mut Option<Exit>, error: &mut Option<(String, String)>, kind: Exit, tag: &str, msg: &str| {
                if exit.is_none() {
                    *exit = Some(kind);
                    *error = Some((tag.to_string(), msg.to_string()));
                }
            };
            match ev {
                "reader_acquired" => reader_done = true,
                "open_start" => {}
                "open_end" => open_done = true,
                "open_error" => {
                    let msg = event.get("message").and_then(Value::as_str).unwrap_or("onOpen failed");
                    decide(&mut exit, &mut exit_error, Exit::DieGeneric, "Error", msg);
                }
                "outbound" => {
                    take_out = None;
                    if let Some(item) = event.get("item") {
                        outbox.push_back(item.clone());
                    }
                }
                "write_done" => {
                    let was_close = write_out.as_ref().and_then(|item| item.get("t")).and_then(Value::as_str) == Some("close");
                    write_out = None;
                    if was_close {
                        decide(&mut exit, &mut exit_error, Exit::Void, "", "");
                    }
                }
                "write_error" => {
                    write_out = None;
                    let msg = event.get("message").and_then(Value::as_str).unwrap_or("write failed");
                    decide(&mut exit, &mut exit_error, Exit::DieWrite, "SocketWriteError", msg);
                }
                "drain_done" => decide(&mut exit, &mut exit_error, Exit::Void, "", ""),
                "take_error" => {
                    take_out = None;
                    let msg = event.get("message").and_then(Value::as_str).unwrap_or("take failed");
                    decide(&mut exit, &mut exit_error, Exit::DieGeneric, "Error", msg);
                }
                "batch" => {
                    pull_out = None;
                    if let Some(items) = event.get("messages").and_then(Value::as_array) {
                        batch.extend(items.iter().cloned());
                    }
                }
                "read_closed" => {
                    pull_out = None;
                    decide(&mut exit, &mut exit_error, Exit::Void, "", "");
                }
                "read_error" => {
                    pull_out = None;
                    let msg = event.get("message").and_then(Value::as_str).unwrap_or("read failed");
                    decide(&mut exit, &mut exit_error, Exit::DieRead, "SocketReadError", msg);
                }
                "deliver_done" => deliver_out = None,
                "deliver_error" => {
                    deliver_out = None;
                    let msg = event.get("message").and_then(Value::as_str).unwrap_or("onMessage failed");
                    decide(&mut exit, &mut exit_error, Exit::DieGeneric, "Error", msg);
                }
                "interrupt" => decide(&mut exit, &mut exit_error, Exit::Interrupted, "", ""),
                _ => {}
            }
            let _ = reader_done;
            if let Some(kind) = exit {
                let (tag, message) = exit_error.take().unwrap_or_default();
                let mut cmd = json!({"cmd": "exit"});
                match kind {
                    Exit::Void => {
                        cmd["kind"] = json!("void");
                    }
                    Exit::DieRead | Exit::DieWrite | Exit::DieGeneric => {
                        cmd["kind"] = json!("die");
                        cmd["tag"] = json!(tag);
                        cmd["message"] = json!(message);
                    }
                    Exit::Interrupted => {
                        cmd["kind"] = json!("interrupted");
                    }
                }
                let _ = socket.send(axum::extract::ws::Message::Text(cmd.to_string().into())).await;
                // Wait (bounded) for the adapter's close instead of
                // dropping into it immediately: some Bun WebSocket
                // clients discard a just-preceding message when the
                // FIN lands in the same batch, losing the exit cmd
                // and wedging the adapter fiber (r73 wedge runs).
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    while let Some(Ok(message)) = socket.next().await {
                        if matches!(message, axum::extract::ws::Message::Close(_)) {
                            break;
                        }
                    }
                })
                .await;
                break;
            }
        }
    })
}

pub(crate) fn test_seam_router() -> axum::Router<crate::AppState> {
    axum::Router::new()
        .route("/__rust_shim/artifact_transform", post(shim_artifact_transform))
        .route("/__rust_shim/sdk_plugin_pending", post(shim_sdk_plugin_pending))
        .route("/__rust_shim/generate_override", post(shim_generate_override))
        .route("/__rust_shim/usage_override", post(shim_usage_override))
        .route("/__rust_shim/video_override", post(shim_video_override))
        .route("/__rust_shim/voice_override", post(shim_voice_override))
        .route("/__rust_shim/job_override", post(shim_job_override))
        .route("/__rust_shim/session_diff_execution", post(shim_session_diff_execution))
        .route("/__rust_shim/vcs_override", post(shim_vcs_override))
        .route("/__rust_shim/rpc_override", post(shim_rpc_override))
        .route("/__rust_shim/client_mcp_tools", post(shim_client_mcp_tools))
        .route("/__rust_shim/client_mcp_call", post(shim_client_mcp_call))
        .route("/__rust_shim/remote_access_denied", post(shim_remote_access_denied))
        .route("/__rust_shim/stored_state", post(shim_stored_state))
        .route("/__rust_shim/session_instance_override", post(shim_session_instance_override))
        .route("/__rust_shim/service_status", post(shim_service_status))
        .route("/__rust_shim/handler_policy", post(shim_handler_policy))
        .route("/__rust_shim/auth", post(shim_auth))
        .route("/__rust_shim/defect", post(shim_defect))
        .route("/__rust_shim/request_tracing", post(shim_request_tracing))
        .route("/__rust_shim/pty_handoff", post(shim_pty_handoff))
        .route("/__rust_shim/event_feed", post(shim_event_feed))
        .route("/__rust_shim/session_log_failure", post(shim_session_log_failure))
        .route("/__rust_shim/pty_socket_pump", get(shim_pty_socket_pump))
}

pub(crate) async fn artifact_list(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let session_id = crate::query_one(&pairs, "sessionID").filter(|v| !v.is_empty());
    let provider = crate::query_one(&pairs, "provider").filter(|v| !v.is_empty());
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, session_id.as_deref(), None) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    if let Some(sid) = &session_id {
        if let Some(r) = artifact_check_session(&s, sid) {
            return r;
        }
    }
    let data: Vec<Value> = artifact_list_metas(&dir)
        .into_iter()
        .filter(|m| {
            session_id
                .as_ref()
                .is_none_or(|sid| m.get("sessionID").and_then(Value::as_str) == Some(sid.as_str()))
        })
        .filter(|m| {
            provider
                .as_ref()
                .is_none_or(|p| m.get("provider").and_then(Value::as_str) == Some(p.as_str()))
        })
        .map(|m| artifact_info_of(&m))
        .collect();
    Json(located(&dir, json!(data))).into_response()
}

pub(crate) async fn artifact_providers_list(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    let mut providers = crate::config::artifact_providers(&dir);
    let (plugin_providers, plugin_default) = crate::plugin_host::plugin_artifact_providers_async(&dir).await;
    let default_id = plugin_default
        .filter(|id| {
            plugin_providers
                .iter()
                .any(|provider| provider.get("id").and_then(Value::as_str) == Some(id.as_str()))
        })
        .unwrap_or_else(|| "local".to_string());
    providers.extend(plugin_providers);
    for provider in &mut providers {
        let is_default = provider.get("id").and_then(Value::as_str) == Some(default_id.as_str());
        if let Some(object) = provider.as_object_mut() {
            // Upstream `Artifact.Provider` wire summary omits the prompt and
            // handler closures; the plugin runtime's internal descriptor
            // carries `prompt`, so strip it from the list response.
            object.remove("prompt");
            object.insert("default".to_string(), json!(is_default));
        }
    }
    providers.sort_by(|a, b| {
        let ad = a.get("default").and_then(Value::as_bool).unwrap_or(false);
        let bd = b.get("default").and_then(Value::as_bool).unwrap_or(false);
        bd.cmp(&ad).then_with(|| {
            let an = a.get("name").and_then(Value::as_str).unwrap_or("");
            let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
            an.cmp(bn)
        })
    });
    Json(located(&dir, Value::Array(providers))).into_response()
}

pub(crate) async fn artifact_create(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = body_json(&body);
    let session_id = parsed
        .get("sessionID")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, session_id.as_deref(), None) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    if let Some(sid) = &session_id {
        if let Some(r) = artifact_check_session(&s, sid) {
            return r;
        }
    }
    let Some(files_obj) = parsed.get("files").and_then(Value::as_object) else {
        return bad_request("files is required and must be an object");
    };
    let visibility_input = parsed.get("visibility").and_then(Value::as_str).map(str::to_owned);
    if let Some(v) = &visibility_input {
        if !matches!(v.as_str(), "local" | "private" | "public") {
            return bad_request("visibility must be one of \"local\", \"private\", \"public\"");
        }
    }
    let title = parsed.get("title").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    if title.is_empty() {
        return artifact_invalid("Artifact title must not be empty", Some("title"));
    }
    let files = match artifact_normalize_files(files_obj) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let bundle = match artifact_bundle(&files, parsed.get("entry").and_then(Value::as_str), None) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let (plugin_providers, plugin_default) = crate::plugin_host::plugin_artifact_providers_async(&dir).await;
    let provider = parsed
        .get("provider")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .or(plugin_default)
        .unwrap_or_else(|| "local".to_string());
    let plugin_meta = if provider == "local" {
        None
    } else {
        let found = plugin_providers
            .iter()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some(provider.as_str()))
            .cloned();
        if found.is_none() {
            return artifact_provider_not_found(&provider);
        }
        found
    };
    let visibility = match (visibility_input.clone(), plugin_meta.as_ref()) {
        (Some(value), _) => value,
        (None, Some(meta)) => meta.get("defaultAudience").and_then(Value::as_str).unwrap_or("local").to_string(),
        (None, None) => "local".to_string(),
    };
    let id = crate::types::gen_id("art");
    let now = crate::types::now_ms();
    if let Some(meta) = plugin_meta.as_ref() {
        let mut all_providers = crate::config::artifact_providers(&dir);
        all_providers.extend(plugin_providers.clone());
        if let Err(r) = artifact_plugin_require_support(meta, &all_providers, &bundle.needs, &visibility) {
            return r;
        }
        let destination = match crate::plugin_host::plugin_artifact_call_async(
            &dir,
            &provider,
            "destination",
            &json!({"id": id, "title": title}),
        )
        .await
        {
            Ok(value) => value.get("value").and_then(Value::as_str).unwrap_or("").to_string(),
            Err(error) => return artifact_store_error(error),
        };
        let publish_input = json!({
            "id": id,
            "title": title,
            "entry": bundle.entry,
            "visibility": visibility,
            "destination": destination,
            "manifest": bundle.manifest.to_json(),
            "assets": artifact_plugin_assets(&bundle.published),
            "serverFiles": {},
            "sessionID": session_id,
        });
        let published = match crate::plugin_host::plugin_artifact_call_async(&dir, &provider, "create", &publish_input).await {
            Ok(value) => value.get("result").cloned().unwrap_or_else(|| json!({})),
            Err(error) => return artifact_store_error(error),
        };
        let url = published.get("url").cloned().unwrap_or(Value::Null);
        let mut meta = json!({
            "id": id,
            "provider": provider,
            "title": title,
            "entry": bundle.entry,
            "url": url,
            "visibility": visibility,
            "directory": dir,
            "destination": destination,
            "manifest": bundle.manifest.to_json(),
            "time": {"created": now, "updated": now},
        });
        if let Some(receipt) = published.get("receipt").filter(|value| !value.is_null()) {
            meta["receipt"] = receipt.clone();
        }
        if let Some(sid) = &session_id {
            if let Some(o) = meta.as_object_mut() {
                o.insert("sessionID".to_string(), json!(sid));
            }
        }
        if let Err(e) = artifact_write_snapshot(&dir, &id, &bundle.published) {
            return artifact_store_error(e);
        }
        if let Err(e) = artifact_save_meta(&dir, &id, &meta) {
            return artifact_store_error(e);
        }
        artifact_index_insert(&id, &dir);
        return Json(located(&dir, artifact_info_of(&meta))).into_response();
    }
    if let Err(r) = artifact_require_support(&bundle.needs, &visibility, visibility_input.as_deref()) {
        return r;
    }
    let mut meta = json!({
        "id": id,
        "provider": "local",
        "title": title,
        "entry": bundle.entry,
        "url": artifact_view_url(&id),
        "visibility": visibility,
        "directory": dir,
        "destination": "local",
        "manifest": bundle.manifest.to_json(),
        "time": {"created": now, "updated": now},
    });
    if let Some(sid) = &session_id {
        if let Some(o) = meta.as_object_mut() {
            o.insert("sessionID".to_string(), json!(sid));
        }
    }
    if let Err(e) = artifact_write_snapshot(&dir, &id, &bundle.published) {
        return artifact_store_error(e);
    }
    if let Err(e) = artifact_save_meta(&dir, &id, &meta) {
        return artifact_store_error(e);
    }
    artifact_index_insert(&id, &dir);
    Json(located(&dir, artifact_info_of(&meta))).into_response()
}

pub(crate) async fn artifact_get(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, None, Some(&id)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    let Some(meta) = artifact_load_meta(&dir, &id) else {
        return artifact_not_found(&id);
    };
    let snapshot = artifact_read_snapshot(&dir, &id);
    let provider = meta.get("provider").and_then(Value::as_str).unwrap_or("local").to_string();
    if provider != "local" && snapshot.is_empty() {
        return artifact_provider_not_found(&provider);
    }
    if !artifact_files_dir(&dir, &id).exists() {
        return artifact_provider_not_found(&provider);
    }
    let (files, omitted) = artifact_inline(&snapshot, &artifact_snapshot_entry(&meta));
    let content = json!({
        "info": artifact_info_of(&meta),
        "files": Value::Object(files),
        "omitted": Value::Object(omitted),
        "source": "snapshot",
    });
    Json(located(&dir, content)).into_response()
}

pub(crate) async fn artifact_patch(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let parsed = body_json(&body);
    let session_id = parsed
        .get("sessionID")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, session_id.as_deref(), Some(&id)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    if let Some(sid) = &session_id {
        if let Some(r) = artifact_check_session(&s, sid) {
            return r;
        }
    }
    let Some(files_obj) = parsed.get("files").and_then(Value::as_object) else {
        return bad_request("files is required and must be an object");
    };
    let Some(mut meta) = artifact_load_meta(&dir, &id) else {
        return artifact_not_found(&id);
    };
    let existing_title = meta.get("title").and_then(Value::as_str).unwrap_or("").to_string();
    let title_owned = parsed.get("title").and_then(Value::as_str).map(|t| t.trim().to_owned());
    let title = match &title_owned {
        Some(t) => {
            if t.is_empty() {
                return artifact_invalid("Artifact title must not be empty", Some("title"));
            }
            t.clone()
        }
        None => existing_title,
    };
    let supplied = match artifact_normalize_files(files_obj) {
        Ok(f) => f,
        Err(r) => return r,
    };
    // Omitted (binary/oversized) files carry over unless replaced, only
    // into the same manifest layout (upstream `update`).
    let previous = artifact_read_snapshot(&dir, &id);
    let existing_manifest = artifact_manifest_from_meta(&meta);
    let same_layout = match supplied.get("artifact.json") {
        None => !previous.contains_key("artifact.json"),
        Some(raw) => {
            previous.contains_key("artifact.json")
                && existing_manifest.assets.is_some()
                && artifact_parse_manifest(raw)
                    .map(|m| m.assets == existing_manifest.assets)
                    .unwrap_or(false)
        }
    };
    let (_, omitted) = artifact_inline(&previous, &artifact_snapshot_entry(&meta));
    let mut merged: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    if same_layout {
        for (k, v) in &previous {
            let prior_ok = omitted.contains_key(k) && existing_manifest.assets.as_ref().is_none_or(|a| k.starts_with(&format!("{a}/")));
            if prior_ok {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in supplied {
        merged.insert(k, v);
    }
    let previous_entry = meta.get("entry").and_then(Value::as_str).map(str::to_owned);
    let bundle = match artifact_bundle(&merged, parsed.get("entry").and_then(Value::as_str), previous_entry.as_deref()) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let provider = meta.get("provider").and_then(Value::as_str).unwrap_or("local").to_string();
    let visibility = meta.get("visibility").and_then(Value::as_str).unwrap_or("local").to_string();
    let now_plugin = crate::types::now_ms();
    let existing_sid_plugin = meta.get("sessionID").and_then(Value::as_str).map(str::to_owned);
    let created_at_plugin = meta.pointer("/time/created").and_then(Value::as_i64).unwrap_or(now_plugin);
    let final_sid_plugin = session_id.clone().or(existing_sid_plugin);
    if provider != "local" {
        let (plugin_providers, _) = crate::plugin_host::plugin_artifact_providers_async(&dir).await;
        let Some(plugin_meta) = plugin_providers
            .iter()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some(provider.as_str()))
            .cloned()
        else {
            return artifact_provider_not_found(&provider);
        };
        let mut all_providers = crate::config::artifact_providers(&dir);
        all_providers.extend(plugin_providers);
        if let Err(r) = artifact_plugin_require_support(&plugin_meta, &all_providers, &bundle.needs, &visibility) {
            return r;
        }
        let destination = meta.get("destination").and_then(Value::as_str).unwrap_or("").to_string();
        let publish_input = json!({
            "id": id,
            "title": title,
            "entry": bundle.entry,
            "visibility": visibility,
            "destination": destination,
            "manifest": bundle.manifest.to_json(),
            "assets": artifact_plugin_assets(&bundle.published),
            "serverFiles": {},
            "receipt": meta.get("receipt").cloned().unwrap_or(Value::Null),
            "sessionID": final_sid_plugin,
        });
        let published = match crate::plugin_host::plugin_artifact_call_async(&dir, &provider, "update", &publish_input).await {
            Ok(value) => value.get("result").cloned().unwrap_or_else(|| json!({})),
            Err(error) => return artifact_store_error(error),
        };
        if let Some(o) = meta.as_object_mut() {
            o.insert("title".to_string(), json!(title));
            o.insert("entry".to_string(), json!(bundle.entry));
            o.insert("url".to_string(), published.get("url").cloned().unwrap_or(Value::Null));
            o.insert("manifest".to_string(), bundle.manifest.to_json());
            o.insert("time".to_string(), json!({"created": created_at_plugin, "updated": now_plugin}));
            match &final_sid_plugin {
                Some(sid) => {
                    o.insert("sessionID".to_string(), json!(sid));
                }
                None => {
                    o.remove("sessionID");
                }
            }
            if let Some(receipt) = published.get("receipt").filter(|value| !value.is_null()) {
                o.insert("receipt".to_string(), receipt.clone());
            }
        }
        if let Err(e) = artifact_write_snapshot(&dir, &id, &bundle.published) {
            return artifact_store_error(e);
        }
        if let Err(e) = artifact_save_meta(&dir, &id, &meta) {
            return artifact_store_error(e);
        }
        artifact_index_insert(&id, &dir);
        return Json(located(&dir, artifact_info_of(&meta))).into_response();
    }
    if let Err(r) = artifact_require_support(&bundle.needs, &visibility, Some(&visibility)) {
        return r;
    }
    let now = crate::types::now_ms();
    let existing_sid = meta.get("sessionID").and_then(Value::as_str).map(str::to_owned);
    let created_at = meta.pointer("/time/created").and_then(Value::as_i64).unwrap_or(now);
    let final_sid = session_id.clone().or(existing_sid);
    if let Some(o) = meta.as_object_mut() {
        o.insert("title".to_string(), json!(title));
        o.insert("entry".to_string(), json!(bundle.entry));
        o.insert("url".to_string(), json!(artifact_view_url(&id)));
        o.insert("manifest".to_string(), bundle.manifest.to_json());
        match &final_sid {
            Some(sid) => {
                o.insert("sessionID".to_string(), json!(sid));
            }
            None => {
                o.remove("sessionID");
            }
        }
        o.insert("time".to_string(), json!({"created": created_at, "updated": now}));
    }
    if let Err(e) = artifact_write_snapshot(&dir, &id, &bundle.published) {
        return artifact_store_error(e);
    }
    if let Err(e) = artifact_save_meta(&dir, &id, &meta) {
        return artifact_store_error(e);
    }
    artifact_index_insert(&id, &dir);
    Json(located(&dir, artifact_info_of(&meta))).into_response()
}

pub(crate) async fn artifact_delete(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, None, Some(&id)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    let Some(meta) = artifact_load_meta(&dir, &id) else {
        return artifact_not_found(&id);
    };
    let provider = meta.get("provider").and_then(Value::as_str).unwrap_or("local").to_string();
    if provider != "local" {
        let (plugin_providers, _) = crate::plugin_host::plugin_artifact_providers_async(&dir).await;
        if !plugin_providers
            .iter()
            .any(|entry| entry.get("id").and_then(Value::as_str) == Some(provider.as_str()))
        {
            return artifact_provider_not_found(&provider);
        }
        let delete_input = json!({
            "id": id,
            "receipt": meta.get("receipt").cloned().unwrap_or(Value::Null),
        });
        if let Err(error) = crate::plugin_host::plugin_artifact_call_async(&dir, &provider, "delete", &delete_input).await {
            return artifact_store_error(error);
        }
    }
    if safe_artifact_id(&id) {
        let _ = std::fs::remove_dir_all(artifact_item_dir(&dir, &id));
    }
    artifact_index_remove(&id);
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) fn artifact_serve_file(
    s: &crate::AppState,
    pairs: &[(String, String)],
    headers: &HeaderMap,
    id: &str,
    subpath: Option<&str>,
) -> axum::response::Response {
    let dir = match artifact_resolve_dir(s, pairs, headers, None, Some(id)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    let Some(meta) = artifact_load_meta(&dir, id) else {
        return artifact_not_found(id);
    };
    let provider = meta.get("provider").and_then(Value::as_str).unwrap_or("local").to_string();
    if provider != "local" {
        return artifact_invalid(
            &format!("Artifact {id} is hosted by provider \"{provider}\", not the local server"),
            Some("artifactID"),
        );
    }
    let requested = match subpath.filter(|p| !p.trim().is_empty()) {
        Some(p) => match artifact_normalize_path(p.trim()) {
            Ok(c) => c,
            Err(reason) => return artifact_invalid(&reason, Some("files")),
        },
        None => meta.get("entry").and_then(Value::as_str).unwrap_or("").to_string(),
    };
    let assets = artifact_manifest_from_meta(&meta).assets;
    let rel = match &assets {
        Some(a) => format!("{a}/{requested}"),
        None => requested.clone(),
    };
    let target = artifact_files_dir(&dir, id).join(&rel);
    let bytes = if target.is_file() {
        match std::fs::read(&target) {
            Ok(b) => b,
            Err(_) => {
                return err_status(
                    StatusCode::NOT_FOUND,
                    crate::types::err_body(
                        "FileNotFoundError",
                        &format!("Artifact file not found: {requested}"),
                        vec![("path", json!(requested))],
                    ),
                );
            }
        }
    } else {
        return err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "FileNotFoundError",
                &format!("Artifact file not found: {requested}"),
                vec![("path", json!(requested))],
            ),
        );
    };
    let mime = artifact_mime(&requested, &bytes);
    bytes_response(
        StatusCode::OK,
        vec![
            ("content-type".to_string(), mime),
            ("access-control-allow-origin".to_string(), "*".to_string()),
            ("cache-control".to_string(), "private, no-cache".to_string()),
            ("content-security-policy".to_string(), "sandbox allow-scripts".to_string()),
            ("x-content-type-options".to_string(), "nosniff".to_string()),
        ],
        bytes,
    )
}

pub(crate) async fn artifact_view(
    State(s): State<crate::AppState>,
    Path((id, path)): Path<(String, String)>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    artifact_serve_file(&s, &pairs, &headers, &id, Some(&path))
}

pub(crate) async fn artifact_view_empty(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    artifact_serve_file(&s, &pairs, &headers, &id, None)
}

/// Bare `/view` (no trailing slash): upstream checks `info()` first
/// (403 disabled / 404 missing), then `308` to `/view/` preserving the
/// query string so relative `./assets/*` references resolve.
pub(crate) async fn artifact_view_bare(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let raw_q = raw.as_deref().unwrap_or("").to_string();
    let pairs = crate::parse_raw_query(&raw_q);
    let dir = match artifact_resolve_dir(&s, &pairs, &headers, None, Some(&id)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(g) = artifacts_gate_dir(&dir) {
        return g;
    }
    if artifact_load_meta(&dir, &id).is_none() {
        return artifact_not_found(&id);
    }
    let suffix = if raw_q.is_empty() { String::new() } else { format!("?{raw_q}") };
    bytes_response(
        StatusCode::PERMANENT_REDIRECT,
        vec![("location".to_string(), format!("{}{suffix}", artifact_view_url(&id)))],
        Vec::new(),
    )
    .into_response()
}

/// xAI realtime API base (upstream `XAI_BASE_URL` const,
/// `packages/ai/src/experimental/realtime.ts:8`). `XAI_BASE_URL` env
/// overrides it as the hermetic fake-mint seam (same pattern as
/// `OPENROUTER_BASE_URL` / `OPENCODE_GO_BASE_URL` in the providers);
/// upstream itself hard-codes the canonical base.
pub(crate) const XAI_REALTIME_BASE_URL: &str = "https://api.x.ai/v1";

pub(crate) fn xai_voice_base_url() -> String {
    std::env::var("XAI_BASE_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| XAI_REALTIME_BASE_URL.to_owned())
}

/// `encodeURIComponent` (unreserved set `A-Za-z0-9-_.!~*'()`), for the
/// realtime websocket URL query (upstream `realtime.ts:206`).
pub(crate) fn voice_percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(byte as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// Websocket URL for a minted xAI ephemeral token: upstream
/// `` `${baseURL.replace(/^http/, "ws")}/realtime?model=${...}` ``
/// (`realtime.ts:206`), so the canonical base yields
/// `wss://api.x.ai/v1/realtime?model=<model>`.
pub(crate) fn xai_websocket_url(base: &str, model: &str) -> String {
    let ws_base = match base.strip_prefix("http") {
        Some(rest) => format!("ws{rest}"),
        None => base.to_owned(),
    };
    format!("{ws_base}/realtime?model={}", voice_percent_encode(model))
}

/// xAI voice API key: active stored `xai` credential first, else
/// `XAI_API_KEY`. Stored credentials are loaded from SQLite at startup and
/// after every credential mutation into the provider credential map. The key
/// is cloned out and never logged or put in errors.
pub(crate) fn xai_voice_api_key() -> Option<String> {
    if let Some(stored) = crate::providers::integration_credential_key("xai") {
        return Some(stored);
    }
    std::env::var("XAI_API_KEY").ok().filter(|k| !k.is_empty())
}

/// Mint an xAI realtime ephemeral token the upstream way
/// (`realtime.ts:91-101,194-211`): `POST {base}/realtime/client_secrets`
/// with the provider API key as Bearer and body
/// `{expires_after:{seconds:60}}` (the xAI engine ignores the caller's
/// `session`), expecting `{value, expires_at}`; the returned transport
/// pairs that token with the derived websocket URL. The server never
/// dials the websocket itself — the client does, with `token`.
/// Errors never contain the API key.
pub(crate) async fn mint_xai_voice_transport(model: &str, api_key: &str, base: &str) -> Result<Value, String> {
    let url = format!("{base}/realtime/client_secrets");
    let client = crate::http_client();
    let mint = async {
        let sent = client
            .post(&url)
            .bearer_auth(api_key)
            .json(&json!({"expires_after": {"seconds": 60}}))
            .send()
            .await;
        match sent {
            Err(e) => Err(format!("xai-realtime client_secrets request failed: {e}")),
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    match response.json::<Value>().await {
                        Err(e) => Err(format!("xai-realtime client_secrets response was not valid JSON: {e}")),
                        Ok(reply) => {
                            let token = reply.get("value").and_then(|v| v.as_str()).filter(|v| !v.is_empty());
                            let expires_at = reply.get("expires_at").filter(|v| v.is_number()).cloned();
                            match (token, expires_at) {
                                (Some(token), Some(expires_at)) => Ok(json!({
                                    "type": "websocket",
                                    "url": xai_websocket_url(base, model),
                                    "token": token,
                                    "expiresAt": expires_at,
                                })),
                                (None, _) => Err("xai-realtime client_secrets response missing value".to_owned()),
                                (_, None) => Err("xai-realtime client_secrets response missing expires_at".to_owned()),
                            }
                        }
                    }
                } else {
                    let text: String = response.text().await.unwrap_or_default().chars().take(512).collect();
                    Err(if text.is_empty() {
                        format!("xai-realtime client_secrets failed with status {status}")
                    } else {
                        format!("xai-realtime client_secrets failed with status {status}: {text}")
                    })
                }
            }
        }
    };
    match tokio::time::timeout(std::time::Duration::from_secs(30), mint).await {
        Ok(result) => result,
        Err(_) => Err("xai-realtime client_secrets timed out".to_owned()),
    }
}

pub(crate) async fn voice_session_handler(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed = body_json(&body);
    let invalid = |field: &str, message: &str| {
        err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError", message, vec![("field", json!(field))]),
        )
    };
    let Some(model) = parsed.get("model").and_then(|v| v.as_str()).filter(|m| !m.is_empty()) else {
        return invalid("model", "model is required").into_response();
    };
    let transport = parsed.get("transport");
    let ttype = transport.and_then(|t| t.get("type")).and_then(|v| v.as_str()).unwrap_or("");
    if ttype != "webrtc" && ttype != "websocket" {
        return invalid("transport", "transport type must be webrtc or websocket").into_response();
    }
    // Fake-service seam (`voice.test.ts`): shim probes each catalogued
    // model/transport once at boot; a table hit returns bare `{data}`
    // (protocol shape, no location sibling). Misses fall through to the
    // native legs below (invalid/unavailable models keep native shapes).
    if let Some(over) = crate::routes_misc::voice_override() {
        let sdp = transport.and_then(|t| t.get("sdp")).and_then(Value::as_str).unwrap_or("");
        let hit = over
            .get("sessions")
            .and_then(Value::as_array)
            .and_then(|rows| {
                rows.iter().find(|row| {
                    row.get("model").and_then(Value::as_str) == Some(model)
                        && row.pointer("/transport/type").and_then(Value::as_str) == Some(ttype)
                        && (ttype != "webrtc" || row.pointer("/transport/sdp").and_then(Value::as_str) == Some(sdp))
                })
            })
            .cloned();
        if let Some(row) = hit {
            let outcome = row.get("outcome").cloned().unwrap_or(Value::Null);
            if outcome.get("ok").and_then(Value::as_bool) == Some(true) {
                let transport_out = outcome.get("transport").cloned().unwrap_or(Value::Null);
                return Json(json!({"data": {"transport": transport_out}})).into_response();
            }
            let tag = outcome.get("tag").and_then(Value::as_str).unwrap_or("");
            let message = outcome.get("message").and_then(Value::as_str).unwrap_or("voice request failed");
            let service = outcome.get("service").and_then(Value::as_str);
            return crate::routes_misc::voice_failure_response(tag, message, service);
        }
    }
    // Upstream fake-service stub input (`packages/server/test/voice.test.ts:57-58`):
    // the literal `unavailable` model is the fake Voice service's
    // catalogued-but-unavailable entry, mapped by the handler
    // (`packages/server/src/handlers/voice.ts:37-42`) from
    // `Voice.UnavailableError` to 503 `ServiceUnavailableError`.
    // Mirrors the static fake-catalog shim in `voice_models` above;
    // real core logic reaches the same 503 for catalogued models
    // without a provider credential (`packages/core/src/voice.ts:139-143`,
    // grok leg below), while uncatalogued models stay 400
    // (`voice.ts:126-129`).
    if model == "unavailable" {
        return err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                "OpenAI API key is required",
                vec![("service", json!("openai"))],
            ),
        )
        .into_response();
    }
    if model != "gpt-live-1" && model != "grok-voice-3.0" {
        return invalid("model", "unknown voice model").into_response();
    }
    if model == "gpt-live-1" && ttype == "webrtc" {
        let sdp = transport.and_then(|t| t.get("sdp")).and_then(|v| v.as_str()).unwrap_or("");
        if sdp.is_empty() {
            return invalid("transport.sdp", "sdp is required for webrtc transport").into_response();
        }
        let provider = crate::providers::go::GoProvider::from_env();
        return match provider.voice_session_for(model, parsed.get("session"), sdp).await {
            Ok(v) => {
                let tr = v.get("transport").cloned().unwrap_or(v);
                Json(located(&s.directory, json!({"transport": tr}))).into_response()
            }
            Err(e) => err_status(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::types::err_body(
                    "ServiceUnavailableError",
                    &format!("voice session unavailable: {e}"),
                    vec![("service", json!("voice"))],
                ),
            )
            .into_response(),
        };
    }
    if model == "grok-voice-3.0" {
        // xAI realtime engine (`realtime.ts:40,91-101`): websocket
        // only — an unsupported transport is InvalidRequest before
        // any network I/O (`realtime.ts:48-49`), mapped to 400 by
        // `packages/core/src/voice.ts:153-158`.
        if ttype != "websocket" {
            return invalid("transport", &format!("{model} only supports websocket transport")).into_response();
        }
        // Credential: upstream resolves the xai provider connection
        // (stored credential or env key; `voice.ts:67-73`); this
        // server consults the `XAI_API_KEY` env seam first (the xai
        // entry in `models.dev`'s provider environment), then the
        // active stored `xai` key credential (`xai_voice_api_key`).
        // Without either the catalogued model is unavailable:
        // `Voice.UnavailableError` {service: "xai", message:
        // missingKeyMessage.xai} (`voice.ts:139-143,198`) -> 503
        // `ServiceUnavailableError`.
        let api_key = xai_voice_api_key();
        let Some(api_key) = api_key else {
            return err_status(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::types::err_body(
                    "ServiceUnavailableError",
                    "Voice needs an xAI API key on the server (a stored key or XAI_API_KEY).",
                    vec![("service", json!("xai"))],
                ),
            )
            .into_response();
        };
        let base = xai_voice_base_url();
        return match mint_xai_voice_transport(model, &api_key, &base).await {
            Ok(tr) => Json(located(&s.directory, json!({"transport": tr}))).into_response(),
            Err(e) => err_status(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::types::err_body("ServiceUnavailableError", &e, vec![("service", json!("xai"))]),
            )
            .into_response(),
        };
    }
    // Only gpt-live-1 + websocket reaches here: the openai-live
    // engine is webrtc-only (`realtime.ts:38,48-49`).
    invalid("transport", &format!("{model} only supports webrtc transport")).into_response()
}

/// Publish the browser `attached` control for a freshly
/// registered attachment (exactly once per registration). Called
/// by the `attach` RPC handler after `park_attachment`
/// (r37 — the upstream sequence: attach emits, a following
/// `tunnel.ticket` only mints), and by the `tunnel.ticket` RPC
/// fallback after `register_attachment_with_options` succeeds
/// when no `attach` preceded it — emission moved off the WS
/// bind path (r35) so an RPC observes it before any upgrade.
/// The attachment registry stays transport-local and never emits
/// itself; publishing lives here, next to the bus owner.
/// Upstream emits from the plugin `attach` RPC after the
/// permission sync (`machine.ts:306`, `connection.ts:181-193`)
/// with `capabilities:["tunnel.ws.v1"]` iff stream-enabled (the
/// attachment's snapshot). The upstream `Control` union
/// (`rpc.ts:733-748`) has no `detached` member, so unregister
/// publishes nothing.
pub(crate) fn publish_browser_attached_control(s: &crate::AppState, attachment: &crate::tunnel_ws::BrowserAttachment) {
    let Some(connection_id) = attachment.binding().connection_id.as_deref() else {
        return;
    };
    if !attachment.take_attached_emission() {
        return;
    }
    s.bus.publish(browser_control_envelope(
        s,
        browser_attachment_location(s, attachment),
        crate::tunnel_ws::browser_control_attached_data(connection_id, attachment.stream_enabled()),
    ));
}

pub(crate) async fn browser_tunnel(State(s): State<crate::AppState>, req: axum::extract::Request) -> impl IntoResponse {
    use axum::extract::FromRequestParts;
    // Pre-upgrade ticket gateway (docs/r23-browser-tunnel.md §6
    // steps 4-5): upstream validates origin/WS/ticket shape and
    // atomically consumes the attachment-bound ticket before
    // upgrading (handlers/experimental/browser-tunnel.ts:152-217;
    // gateway core/src/experimental/browser-tunnel.ts:80-133, 30s
    // TTL). Tickets are minted by the `tunnel.ticket` RPC
    // (`rpc_call`, registering the attachment) and, in-crate only,
    // `tunnel_ws::mint_browser_ticket` (direct echo-seam tickets;
    // no HTTP mint route exists upstream either), so unissued
    // presentations still consume-miss to 403. The `attached`
    // control is emitted by that RPC at registration, not here at
    // WS bind. A consumed ticket
    // upgrades to the egress mux (`tunnel_ws::browser_tunnel_ws_egress`,
    // real TCP under egress policy) when its binding matches a
    // registered attachment, else to the StreamMux echo session
    // test seam (`tunnel_ws::browser_tunnel_ws`). Origin (`:153`
    // via `isAllowedRequestOrigin`, `cors.ts:22-26`: absent →
    // allow, same-host → allow, else the CORS allowlist) and the
    // non-WS `400` (`:157-159`) run before any consume, in
    // upstream order. Refusals keep the existing shapes:
    // missing/empty ticket `401` without credentials
    // (auth-middleware shape) / `403` with,
    // unknown/expired/reused/binding-mismatched ticket `403`. A
    // `?ticket=` presentation and a non-WS request never reach
    // the store, so neither burns a ticket (upstream consumes
    // only after the `:157-181` pre-checks).
    let has_credentials = header_str(req.headers(), "authorization").is_some();
    let ticket = header_str(req.headers(), "x-opencode-browser-ticket");
    let query_owned = req.uri().query().unwrap_or("").to_owned();
    let pairs = crate::parse_raw_query(&query_owned);
    let query_ticket = pairs.iter().any(|(key, _)| key == "ticket");
    // Header values trim (upstream handler `:166,171-175`); the
    // session/connection/protocol headers fall back to query params
    // (`:171-176`) and `location[directory]` binds the location
    // (`:183-190` against `sameLocation`, core `:49-51` — directory
    // only here, no workspaceID in this slice).
    let session_id = header_str(req.headers(), "x-opencode-browser-session")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| crate::query_one(&pairs, "sessionID").filter(|value| !value.is_empty()));
    let connection_id = header_str(req.headers(), "x-opencode-browser-connection")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| crate::query_one(&pairs, "connectionID").filter(|value| !value.is_empty()));
    let protocol = header_str(req.headers(), "x-opencode-browser-protocol")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| crate::query_one(&pairs, "protocol").filter(|value| !value.is_empty()))
        .and_then(|value| value.parse::<u32>().ok());
    let location_directory = crate::query_one(&pairs, "location[directory]").filter(|value| !value.is_empty());
    let is_ws_upgrade = req
        .headers()
        .get("connection")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|part| part.trim().eq_ignore_ascii_case("upgrade")))
        && req
            .headers()
            .get("upgrade")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("websocket"));
    // Origin first (upstream `:153`, before the WS check and any
    // ticket consume): no Origin header passes, a same-host
    // Origin passes, anything else must be on the CORS allowlist
    // (`config::cors_origins` + the built-in loopback/tauri/
    // opencode.ai rules in `is_allowed_request_origin`).
    let origin_allowed = match header_str(req.headers(), "origin") {
        None => true,
        Some(origin) => crate::is_allowed_request_origin_in(&origin, header_str(req.headers(), "host").as_deref(), &s.directory),
    };
    if !origin_allowed {
        return err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid browser tunnel origin", Vec::new()),
        )
        .into_response();
    }
    if !is_ws_upgrade {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let consumed_binding = (!query_ticket && crate::tunnel_ws::browser_ticket_present(ticket.as_deref()))
        .then(|| {
            crate::tunnel_ws::browser_ticket_store().consume(
                ticket.as_deref().unwrap_or("").trim(),
                &crate::tunnel_ws::BrowserTicketConsume {
                    session_id: session_id.as_deref(),
                    connection_id: connection_id.as_deref(),
                    location_directory: location_directory.as_deref(),
                    protocol,
                },
            )
        })
        .flatten();
    let ticket_valid = consumed_binding.is_some();
    match crate::tunnel_ws::browser_tunnel_gate(ticket.as_deref(), has_credentials, ticket_valid) {
        crate::tunnel_ws::BrowserTunnelGate::Unauthorized => err_status(
            StatusCode::UNAUTHORIZED,
            crate::types::err_body("UnauthorizedError", "Authentication required", Vec::new()),
        )
        .into_response(),
        crate::tunnel_ws::BrowserTunnelGate::Forbidden => err_status(
            StatusCode::FORBIDDEN,
            crate::types::err_body("ForbiddenError", "Invalid browser tunnel ticket", Vec::new()),
        )
        .into_response(),
        crate::tunnel_ws::BrowserTunnelGate::Upgrade => {
            // Registered attachment → egress mux; direct-mint
            // ticket with no registration → echo test seam.
            let attachment = consumed_binding
                .as_ref()
                .and_then(|binding| crate::tunnel_ws::attachment_for_binding(binding));
            // Assign the mux generation NOW (handler entry, pre-upgrade)
            // so supersede order matches upgrade order even when
            // post-upgrade handler tasks are scheduled out of order.
            let mux_token = attachment.as_ref().map(|a| a.next_mux_token());
            let (mut parts, _body) = req.into_parts();
            match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
                Ok(ws) => match attachment {
                    Some(attachment) => {
                        let token = mux_token.expect("attachment implies token");
                        ws.on_upgrade(move |socket| crate::tunnel_ws::browser_tunnel_ws_egress(socket, attachment, token))
                            .into_response()
                    }
                    None => ws.on_upgrade(|socket| crate::tunnel_ws::browser_tunnel_ws(socket)).into_response(),
                },
                Err(e) => e.into_response(),
            }
        }
    }
}

pub(crate) async fn machine_link_upgrade(State(s): State<crate::AppState>, mut req: axum::extract::Request) -> axum::response::Response {
    // Upstream `makeMachineLink` gate (`handlers/machine.ts:341-347`):
    // anything but a GET WebSocket upgrade, or machines disabled,
    // answers as an unknown route — empty 404, before any upgrade
    // attempt. This is NOT `machines_gate`'s 403 (that is the
    // `machine.*` HTTP routes' `requireEnabled`); the link handler
    // 404s on `!enabled`, and the auth middleware already bypassed
    // only the `isWebSocketUpgrade` shape, so unauthenticated
    // non-upgrade shapes never reach here (401 in `main.rs`).
    // `isWebSocketUpgrade` (protocol `groups/machine.ts:37-46`):
    // GET + `Upgrade: websocket` + `upgrade` among Connection tokens.
    let is_ws_upgrade = req.method() == Method::GET
        && req
            .headers()
            .get("connection")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').any(|token| token.trim().eq_ignore_ascii_case("upgrade")))
        && req
            .headers()
            .get("upgrade")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("websocket"));
    if !is_ws_upgrade || !machines_enabled(&s.directory) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Handshake places (upstream `MAX_HANDSHAKES` semaphore): taken
    // before the upgrade, answered pre-upgrade as an empty 503 when
    // full (`makeMachineLink`'s `withPermitsIfAvailable` none branch),
    // never a WebSocket. `connection: close` so a client reading
    // until close sees the socket end with the refusal.
    let Some(permit) = crate::tunnel_ws::try_acquire_link_handshake() else {
        let mut resp = StatusCode::SERVICE_UNAVAILABLE.into_response();
        resp.headers_mut()
            .insert(axum::http::header::CONNECTION, axum::http::HeaderValue::from_static("close"));
        return resp;
    };
    // Upgrade-shaped but no valid WebSocket handshake (missing/invalid
    // `Sec-WebSocket-Key`/version): the WS layer's 400 is upstream's
    // `ws`-layer refusal (`handleUpgrade` answers 400 itself,
    // machine-link.test.ts:528) — distinct from the non-upgrade 404
    // above. Permit is released by drop on this early return. This
    // mirrors the axum extractor's header checks while keeping the raw
    // upgraded IO for write-progress accounting during stalled sends.
    let key = match req.headers().get("sec-websocket-key").and_then(|v| v.to_str().ok()) {
        Some(key) if !key.is_empty() => key.to_owned(),
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let version_ok = req
        .headers()
        .get("sec-websocket-version")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "13");
    if !version_ok {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(on_upgrade) = req.extensions_mut().remove::<hyper::upgrade::OnUpgrade>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // Snapshot the pending invite secrets and paired worker keys
    // for the Noise XX link handshake (see
    // `machine_link_config_snapshot`); copied out before the
    // upgrade so no store lock is held across the socket's life.
    let config = machine_link_config_snapshot();
    let accept = crate::tunnel_ws::machine_link_websocket_accept(&key);
    let response = axum::response::Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(axum::http::header::CONNECTION, "upgrade")
        .header(axum::http::header::UPGRADE, "websocket")
        .header(axum::http::HeaderName::from_static("sec-websocket-accept"), accept)
        .body(axum::body::Body::empty())
        .expect("machine link upgrade response builds");
    // Upstream `ws` server caps `maxPayload` at MAX_FRAME (65535):
    // applied in `machine_link_ws_upgraded` before reading Noise bytes
    // (`handlers/machine.ts:323`, machine-link.test.ts:616).
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                crate::tunnel_ws::machine_link_ws_upgraded(upgraded, config, Some(permit)).await;
            }
            Err(_) => {
                drop(permit);
            }
        }
    });
    response
}

pub(crate) fn job_query_invalid(field: &str, message: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body(
            "InvalidRequestError",
            message,
            vec![("kind", json!("Query")), ("field", json!(field))],
        ),
    )
}

pub(crate) async fn job_list(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> axum::response::Response {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let session_id = match crate::query_one(&pairs, "sessionID") {
        Some(value) if value.is_empty() => {
            return job_query_invalid("sessionID", "Expected a session ID string, got empty string");
        }
        Some(value) => Some(value),
        None => None,
    };
    let kind = match crate::query_one(&pairs, "kind") {
        Some(value) => match crate::job::JobKind::parse(&value) {
            Some(kind) => Some(kind),
            None => {
                return job_query_invalid(
                    "kind",
                    &format!("Expected one of shell, subagent, image, video, codemode; got {value:?}"),
                );
            }
        },
        None => None,
    };
    let status = match crate::query_one(&pairs, "status") {
        Some(value) => match crate::job::JobStatus::parse(&value) {
            Some(status) => Some(status),
            None => {
                return job_query_invalid(
                    "status",
                    &format!("Expected one of running, completed, error, cancelled; got {value:?}"),
                );
            }
        },
        None => None,
    };
    let descendants = match crate::query_one(&pairs, "descendants") {
        Some(value) if value == "true" => true,
        Some(value) if value == "false" => false,
        Some(value) => {
            return job_query_invalid("descendants", &format!("Expected \"true\" or \"false\", got {value:?}"));
        }
        None => false,
    };
    if let Some(session_id) = session_id.as_deref() {
        if !session_exists(&s, session_id) {
            return session_not_found_resp(session_id);
        }
    }
    let parent_of =
        |session_id: &str| session_info(&s, session_id).and_then(|info| info.get("parentID").and_then(Value::as_str).map(str::to_owned));
    let filter = crate::job::JobFilter {
        session_id,
        kind,
        status,
        descendants,
    };
    // Injected TS Job.Service snapshot (per-request seam): Rust filtering
    // and error shapes own the response; failure maps to the 500 below.
    if let Some(over) = crate::routes_misc::take_job_override() {
        return match over {
            crate::routes_misc::JobOverride::Failure => err_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::types::err_body("UnknownError", "Failed to list jobs", Vec::new()),
            )
            .into_response(),
            crate::routes_misc::JobOverride::Snapshot(snapshot) => {
                let items = crate::job::filter_jobs(snapshot, &filter, &parent_of);
                let data: Vec<Value> = items.iter().map(crate::job::JobInfo::to_json).collect();
                Json(json!({"data": data})).into_response()
            }
        };
    }
    let items = s.jobs.list(&filter, &parent_of);
    let data: Vec<Value> = items.iter().map(crate::job::JobInfo::to_json).collect();
    Json(json!({"data": data})).into_response()
}

pub(crate) async fn job_cancel(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> axum::response::Response {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let quiet = match crate::query_one(&pairs, "quiet").as_deref() {
        None => false,
        Some("true") => true,
        Some("false") => false,
        Some(other) => {
            return err_status(
                StatusCode::BAD_REQUEST,
                crate::types::err_body(
                    "InvalidRequestError",
                    &format!("quiet must be true or false: {other}"),
                    vec![("field", json!("quiet"))],
                ),
            );
        }
    };
    if quiet {
        let _ = s.jobs.cancel_quiet(&id);
    } else if let Some(info) = s.jobs.cancel(&id) {
        crate::job::publish_updated(&s.bus, &info);
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod xai_voice_tests {
    use super::*;

    #[test]
    fn xai_canonical_realtime_websocket_url_shape() {
        assert_eq!(XAI_REALTIME_BASE_URL, "https://api.x.ai/v1");
        assert_eq!(
            xai_websocket_url(XAI_REALTIME_BASE_URL, "grok-voice-3.0"),
            "wss://api.x.ai/v1/realtime?model=grok-voice-3.0"
        );
        assert_eq!(
            xai_websocket_url("http://127.0.0.1:8080", "model/with space"),
            "ws://127.0.0.1:8080/realtime?model=model%2Fwith%20space"
        );
    }
}
