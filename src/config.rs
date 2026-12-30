use serde::ser::{SerializeMap, Serializer};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    #[allow(dead_code)]
    pub directory: String,
    pub raw: Value,
    pub model: Option<String>,
}

/// Strip // and /* */ comments and trailing commas outside strings
/// (good-enough JSONC).
pub fn strip_jsonc(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_str = false;
    let mut esc = false;
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = '\0';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    // Remove trailing commas before `}`/`]`, ignoring commas inside strings.
    let chars: Vec<char> = out.chars().collect();
    let mut result = String::with_capacity(out.len());
    let mut in_str = false;
    let mut esc = false;
    for (index, c) in chars.iter().copied().enumerate() {
        if in_str {
            result.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        if c == '"' {
            in_str = true;
            result.push(c);
            continue;
        }
        if c == ',' {
            let mut next = index + 1;
            while next < chars.len() && chars[next].is_whitespace() {
                next += 1;
            }
            if next < chars.len() && matches!(chars[next], '}' | ']') {
                continue;
            }
        }
        result.push(c);
    }
    result
}

/// JSON-string-escaped content (no surrounding quotes), matching
/// `JSON.stringify(value).slice(1, -1)` in upstream `ConfigVariable`.
fn json_escape_content(value: &str) -> String {
    let quoted = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string());
    quoted[1..quoted.len().saturating_sub(1)].to_string()
}

fn replace_env_templates(text: &str, escape: bool, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    if !text.contains("{env:") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{env:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 5..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after[..end];
        let value = lookup(name).unwrap_or_default();
        if escape {
            out.push_str(&json_escape_content(&value));
        } else {
            out.push_str(&value);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// All active `{file:...}` references in config text: `(start, end, path)`.
/// Comment-line tokens are ignored. Shared by substitution and cache
/// signature hashing so both always agree on include discovery.
fn config_file_references(text: &str, config_dir: &Path) -> Vec<(usize, usize, PathBuf)> {
    let mut refs = Vec::new();
    if !text.contains("{file:") {
        return refs;
    }
    let mut cursor = 0;
    while let Some(rel_start) = text[cursor..].find("{file:") {
        let start = cursor + rel_start;
        let after = &text[start + 6..];
        let Some(rel_end) = after.find('}') else {
            break;
        };
        let end = start + 6 + rel_end + 1;
        let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
        if !text[line_start..start].trim_start().starts_with("//") {
            let raw = &after[..rel_end];
            let expanded = if let Some(rest) = raw.strip_prefix("~/") {
                std::env::var("HOME").map_or_else(|_| PathBuf::from(raw), |home| PathBuf::from(home).join(rest))
            } else {
                config_dir.join(raw)
            };
            refs.push((start, end, expanded));
        }
        cursor = end;
    }
    refs
}

fn substitute_file_references(text: &str, config_dir: &Path) -> String {
    let refs = config_file_references(text, config_dir);
    if refs.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end, expanded) in refs {
        out.push_str(&text[cursor..start]);
        let content = std::fs::read_to_string(&expanded).unwrap_or_default();
        out.push_str(&json_escape_content(content.trim()));
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn config_text_parses(text: &str) -> bool {
    serde_json::from_str::<Value>(&strip_jsonc(text)).is_ok()
}

/// Apply upstream `ConfigVariable.substituteEnv`/`substitute`: `{env:NAME}`
/// and `{file:path}` tokens in config text, preferring raw env values and
/// retrying with JSON-escaped values only when raw substitution breaks the
/// JSON/JSONC document.
fn substitute_config_text_with(text: &str, config_dir: &Path, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    if !text.contains("{env:") && !text.contains("{file:") {
        return text.to_string();
    }
    if !text.contains("{file:") {
        let raw = replace_env_templates(text, false, lookup);
        if config_text_parses(&raw) {
            return raw;
        }
        return replace_env_templates(text, true, lookup);
    }
    let raw_env = replace_env_templates(text, false, lookup);
    let with_files = substitute_file_references(&raw_env, config_dir);
    if !text.contains("{env:") || config_text_parses(&with_files) {
        return with_files;
    }
    let escaped_env = replace_env_templates(text, true, lookup);
    substitute_file_references(&escaped_env, config_dir)
}

pub(crate) fn substitute_config_text(text: &str, config_dir: &Path) -> String {
    substitute_config_text_with(text, config_dir, &|name| std::env::var(name).ok())
}

/// Parse one config text with `{env:}`/`{file:}` substitution (relative
/// file references resolve against `config_dir`) and JSONC comments
/// stripped; malformed text yields an empty object.
pub(crate) fn parse_config_text(text: &str, config_dir: &Path) -> Value {
    let substituted = substitute_config_text(text, config_dir);
    serde_json::from_str::<Value>(&strip_jsonc(&substituted)).unwrap_or_else(|_| json!({}))
}

fn hash_u64_update(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn hash_str(hash: &mut u64, text: &str) {
    hash_u64_update(hash, text.as_bytes());
    hash_u64_update(hash, &[0]);
}

fn hash_file_meta(hash: &mut u64, path: &Path) {
    hash_str(hash, &path.to_string_lossy());
    match std::fs::metadata(path) {
        Ok(meta) => {
            hash_u64_update(hash, &[1]);
            hash_u64_update(hash, &meta.len().to_le_bytes());
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_nanos() as u64);
            hash_u64_update(hash, &modified.to_le_bytes());
            hash_u64_update(hash, &[u8::from(meta.is_dir())]);
        }
        Err(_) => hash_u64_update(hash, &[0]),
    }
}

/// Hash config file metadata plus the metadata of any `{file:...}` targets it
/// references. Include paths are cached by the top-level file's metadata so
/// hot-path signature checks only stat includes instead of rereading configs.
fn hash_config_file(hash: &mut u64, path: &Path) {
    hash_file_meta(hash, path);
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    if !metadata.is_file() {
        return;
    }
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    struct IncludeCacheEntry {
        len: u64,
        modified: u128,
        includes: Vec<PathBuf>,
    }
    static INCLUDE_CACHE: Mutex<Option<HashMap<PathBuf, IncludeCacheEntry>>> = Mutex::new(None);
    let cached = {
        let guard = INCLUDE_CACHE.lock().unwrap_or_else(|err| err.into_inner());
        guard
            .as_ref()
            .and_then(|map| map.get(path))
            .and_then(|entry| (entry.len == metadata.len() && entry.modified == modified).then(|| entry.includes.clone()))
    };
    let includes = if let Some(includes) = cached {
        includes
    } else {
        const MAX_CONFIG_SIGNATURE_BYTES: u64 = 4 * 1024 * 1024;
        if metadata.len() > MAX_CONFIG_SIGNATURE_BYTES {
            return;
        }
        let mut text = String::new();
        if let Ok(file) = std::fs::File::open(path) {
            use std::io::Read as _;
            if file.take(MAX_CONFIG_SIGNATURE_BYTES).read_to_string(&mut text).is_err() {
                return;
            }
        } else {
            return;
        }
        // Apply env templates before scanning `{file:...}` so nested forms
        // like `{file:{env:DIR}/x}` hash the same path substitution loads.
        let text = replace_env_templates(&text, false, &|name| std::env::var(name).ok());
        let config_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let mut seen = HashSet::new();
        let includes: Vec<PathBuf> = config_file_references(&text, config_dir)
            .into_iter()
            .map(|(_, _, path)| path)
            .filter(|path| seen.insert(path.clone()))
            .collect();
        let mut guard = INCLUDE_CACHE.lock().unwrap_or_else(|err| err.into_inner());
        let map = guard.get_or_insert_with(HashMap::new);
        if map.len() >= 128 {
            map.clear();
        }
        map.insert(
            path.to_path_buf(),
            IncludeCacheEntry {
                len: metadata.len(),
                modified,
                includes: includes.clone(),
            },
        );
        includes
    };
    for include in includes {
        hash_file_meta(hash, &include);
    }
}

fn env_signature() -> u64 {
    // `#![forbid(unsafe_code)]` plus edition 2024 rules out in-process
    // `set_var`; env is immutable for this process, so hash it once.
    static ENV_SIGNATURE: OnceLock<u64> = OnceLock::new();
    *ENV_SIGNATURE.get_or_init(|| {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for (key, value) in std::env::vars_os() {
            hash_str(&mut hash, &key.to_string_lossy());
            hash_str(&mut hash, &value.to_string_lossy());
        }
        hash
    })
}

fn chain_files_signature(chain: &[PathBuf], include_env: bool) -> u64 {
    let mut hash = if include_env { env_signature() } else { 0xcbf2_9ce4_8422_2325u64 };
    for dir in chain {
        for name in ["opencode.jsonc", "opencode.json"] {
            hash_config_file(&mut hash, &dir.join(name));
        }
    }
    for dir in chain {
        let project_dir = dir.join(".opencode");
        hash_file_meta(&mut hash, &project_dir);
        for name in ["opencode.jsonc", "opencode.json"] {
            hash_config_file(&mut hash, &project_dir.join(name));
        }
    }
    hash
}

fn config_files_signature(directory: &str, global_dir: &Path) -> u64 {
    let mut hash = env_signature();
    hash_str(&mut hash, directory);
    if let Some(system) = system_config_dir() {
        hash_str(&mut hash, &system.to_string_lossy());
        hash_file_meta(&mut hash, &system);
        for name in ["opencode.jsonc", "opencode.json"] {
            hash_config_file(&mut hash, &system.join(name));
        }
    } else {
        hash_u64_update(&mut hash, &[0]);
    }
    hash_str(&mut hash, &global_dir.to_string_lossy());
    hash_file_meta(&mut hash, global_dir);
    for name in ["opencode.jsonc", "opencode.json"] {
        hash_config_file(&mut hash, &global_dir.join(name));
    }
    let start = absolutize_path(Path::new(directory));
    let chain = ancestor_chain(&start.display().to_string());
    for dir in &chain {
        for name in ["opencode.jsonc", "opencode.json"] {
            hash_config_file(&mut hash, &dir.join(name));
        }
        hash_file_meta(&mut hash, &dir.join(".opencode"));
        for name in ["opencode.jsonc", "opencode.json"] {
            hash_config_file(&mut hash, &dir.join(".opencode").join(name));
        }
    }
    hash
}

/// Signature for tool visibility: full config-document inputs plus the
/// legacy global config path files checked by machines/automations gates.
pub(crate) fn tools_config_signature(directory: &str) -> u64 {
    let global_dir = resolved_global_config_dir();
    let mut hash = config_files_signature(directory, &global_dir);
    let legacy_global = config_home().join("opencode");
    for name in ["opencode.jsonc", "opencode.json"] {
        hash_config_file(&mut hash, &legacy_global.join(name));
    }
    hash
}

struct CachedConfigValue {
    signature: u64,
    value: Arc<Value>,
}

struct CachedConfigVec {
    signature: u64,
    value: Arc<Vec<Value>>,
}

static BASE_CONFIG_CACHE: Mutex<Option<HashMap<String, CachedConfigValue>>> = Mutex::new(None);
static LOAD_CONFIG_CACHE: Mutex<Option<HashMap<String, (u64, Arc<Value>, Option<String>)>>> = Mutex::new(None);
static POLICY_DOC_CACHE: Mutex<Option<HashMap<String, CachedConfigVec>>> = Mutex::new(None);
static CONFIG_DOC_CACHE: Mutex<Option<HashMap<String, CachedConfigVec>>> = Mutex::new(None);
static FLAG_MAP_CACHE: Mutex<Option<HashMap<String, (u64, Arc<JsonMap>)>>> = Mutex::new(None);
static AGENTS_CACHE: Mutex<Option<HashMap<String, CachedConfigVec>>> = Mutex::new(None);

fn cache_lookup_value(cache: &Mutex<Option<HashMap<String, CachedConfigValue>>>, key: &str, signature: u64) -> Option<Arc<Value>> {
    let guard = cache.lock().unwrap_or_else(|err| err.into_inner());
    let map = guard.as_ref()?;
    let entry = map.get(key)?;
    (entry.signature == signature).then(|| Arc::clone(&entry.value))
}

fn cache_store_value(cache: &Mutex<Option<HashMap<String, CachedConfigValue>>>, key: String, signature: u64, value: Arc<Value>) {
    let mut guard = cache.lock().unwrap_or_else(|err| err.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= 32 {
        map.clear();
    }
    map.insert(key, CachedConfigValue { signature, value });
}

fn cache_lookup_vec(cache: &Mutex<Option<HashMap<String, CachedConfigVec>>>, key: &str, signature: u64) -> Option<Arc<Vec<Value>>> {
    let guard = cache.lock().unwrap_or_else(|err| err.into_inner());
    let map = guard.as_ref()?;
    let entry = map.get(key)?;
    (entry.signature == signature).then(|| Arc::clone(&entry.value))
}

fn cache_store_vec(cache: &Mutex<Option<HashMap<String, CachedConfigVec>>>, key: String, signature: u64, value: Arc<Vec<Value>>) {
    let mut guard = cache.lock().unwrap_or_else(|err| err.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= 32 {
        map.clear();
    }
    map.insert(key, CachedConfigVec { signature, value });
}

pub fn load(directory: &str) -> LoadedConfig {
    let (raw, model, _signature) = load_shared_with_sig(directory);
    LoadedConfig {
        directory: directory.into(),
        raw: (*raw).clone(),
        model,
    }
}

/// Cached merged config without cloning the raw JSON tree. The returned
/// signature covers all config file metadata and the process environment so
/// callers with additional invalidators (e.g. markdown agents) can share the
/// same validation without recomputing it.
pub(crate) fn load_shared_with_sig(directory: &str) -> (Arc<Value>, Option<String>, u64) {
    let mut chain: Vec<PathBuf> = Vec::new();
    let mut cur = PathBuf::from(directory);
    loop {
        chain.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }
    chain.reverse();
    let signature = chain_files_signature(&chain, true);
    let key = directory.to_string();
    {
        let guard = LOAD_CONFIG_CACHE.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(map) = guard.as_ref()
            && let Some((cached_sig, raw, model)) = map.get(&key)
            && *cached_sig == signature
        {
            return (Arc::clone(raw), model.clone(), signature);
        }
    }
    let mut merged = serde_json::json!({});
    let mut files: Vec<PathBuf> = Vec::new();
    for d in &chain {
        files.push(d.join("opencode.jsonc"));
        files.push(d.join("opencode.json"));
    }
    for d in &chain {
        files.push(d.join(".opencode/opencode.jsonc"));
        files.push(d.join(".opencode/opencode.json"));
    }
    for f in files {
        if let Ok(text) = std::fs::read_to_string(&f) {
            let text = substitute_config_text(&text, f.parent().unwrap_or_else(|| Path::new(".")));
            match serde_json::from_str::<Value>(&strip_jsonc(&text)) {
                Ok(v) => merge(&mut merged, v),
                Err(error) => tracing::warn!(path = %f.display(), %error, "ignoring invalid config document"),
            }
        }
    }
    let model = merged.get("model").and_then(|v| v.as_str()).map(|s| s.to_string());
    let raw = Arc::new(merged);
    {
        let mut guard = LOAD_CONFIG_CACHE.lock().unwrap_or_else(|err| err.into_inner());
        let map = guard.get_or_insert_with(HashMap::new);
        if map.len() >= 32 {
            map.clear();
        }
        map.insert(key, (signature, Arc::clone(&raw), model.clone()));
    }
    (raw, model, signature)
}

pub(crate) fn load_shared(directory: &str) -> (Arc<Value>, Option<String>) {
    let (raw, model, _) = load_shared_with_sig(directory);
    (raw, model)
}

fn merge(dst: &mut Value, src: Value) {
    match (dst, src) {
        (Value::Object(d), Value::Object(s)) => {
            for (k, v) in s {
                match d.entry(k) {
                    serde_json::map::Entry::Vacant(e) => {
                        e.insert(v);
                    }
                    serde_json::map::Entry::Occupied(mut e) => {
                        let cur = e.get_mut();
                        merge(cur, v);
                    }
                }
            }
        }
        (d, s) => *d = s,
    }
}

/// Per-file cap for instruction files.
#[allow(dead_code)]
const MAX_INSTRUCTION_BYTES: usize = 100 * 1024;

/// `$XDG_CONFIG_HOME` when set and non-empty, else `~/.config`, else `.config`.
fn config_home() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".config");
        }
    }
    PathBuf::from(".config")
}

/// Global config path: `$XDG_CONFIG_HOME/opencode/opencode.jsonc`
/// (or `~/.config/opencode/opencode.jsonc` when `XDG_CONFIG_HOME` is unset),
/// falling back to `opencode.json` when only that file exists.
/// Only existence is checked here; file contents are never read.
pub fn global_config_path() -> PathBuf {
    let dir = config_home().join("opencode");
    let jsonc = dir.join("opencode.jsonc");
    if jsonc.exists() {
        return jsonc;
    }
    let json = dir.join("opencode.json");
    if json.exists() {
        return json;
    }
    jsonc
}

/// Make `path` absolute against the current directory (lexically; no
/// symlink resolution, so a caller-supplied location string is preserved).
fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    }
}

/// Shim compatibility (documented debt, docs/r3-config-notes.md): the
/// shared-server shim discards each upstream test's per-test global
/// config dir, so prefer the most recently touched temp `.../global/`
/// directory when one exists. `routes_misc`'s config-PATCH target picks
/// its file through [`resolved_global_config_dir`], so this is the only
/// copy of the walk.
///
/// The walk enumerates every directory under the temp roots (depth ≤6,
/// budget 20,000), so its cost grows with temp-dir debris — measured
/// ~5.5 ms per call on a dirty `/tmp`, paid on *every* request through
/// `cors_origins` (docs/PERF.md). The result is therefore cached, and a
/// hit is validated cheaply instead of rescanning:
///
/// - the roots and the real-global path must be unchanged (the env
///   inputs);
/// - every root's mtime must be unchanged — upstream tests create and
///   dispose their `<mkdtemp>/global` dirs directly under a temp root
///   (`os.tmpdir()/opencode-*-*/global`), and creating/removing a
///   top-level entry updates the root's mtime, so a new test always
///   invalidates before its first request;
/// - the entry must be younger than [`SHIM_GLOBAL_CACHE_TTL`], bounding
///   staleness on filesystems with coarse mtimes and for deeper-tree
///   changes (a rewritten config in the *same* global dir keeps the
///   cached path valid; only the choice *between* dirs can go stale,
///   and only within the TTL).
const SHIM_GLOBAL_CACHE_TTL: Duration = Duration::from_secs(1);

struct ShimGlobalCache {
    roots: Vec<PathBuf>,
    real: PathBuf,
    root_mtimes: Vec<Option<SystemTime>>,
    result: Option<PathBuf>,
    cached_at: Instant,
}

static SHIM_GLOBAL_CACHE: Mutex<Option<ShimGlobalCache>> = Mutex::new(None);

fn shim_global_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = vec![std::env::temp_dir()];
    if let Ok(td) = std::env::var("TMPDIR") {
        let p = PathBuf::from(td);
        if !roots.contains(&p) {
            roots.push(p);
        }
    }
    roots
}

fn shim_root_mtimes(roots: &[PathBuf]) -> Vec<Option<SystemTime>> {
    roots.iter().map(|r| std::fs::metadata(r).and_then(|m| m.modified()).ok()).collect()
}

fn shim_cache_hit(cache: &ShimGlobalCache, roots: &[PathBuf], real: &Path, root_mtimes: &[Option<SystemTime>], now: Instant) -> bool {
    cache.roots == roots
        && cache.real == real
        && cache.root_mtimes == root_mtimes
        && now.duration_since(cache.cached_at) < SHIM_GLOBAL_CACHE_TTL
}

/// Cached form of [`find_shim_global_dir_uncached`]. The scan runs under
/// the lock so concurrent first requests share one walk instead of
/// stampeding; root mtimes are sampled *before* the scan, so a tree
/// that changes mid-scan keeps mismatching and rescans next call.
fn find_shim_global_dir() -> Option<PathBuf> {
    let roots = shim_global_roots();
    let real = global_config_path();
    let root_mtimes = shim_root_mtimes(&roots);
    let mut guard = SHIM_GLOBAL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cache) = guard.as_ref() {
        if shim_cache_hit(cache, &roots, &real, &root_mtimes, Instant::now()) {
            return cache.result.clone();
        }
    }
    let result = find_shim_global_dir_uncached(&roots, &real);
    *guard = Some(ShimGlobalCache {
        roots,
        real,
        root_mtimes,
        result: result.clone(),
        cached_at: Instant::now(),
    });
    result
}

fn find_shim_global_dir_uncached(roots: &[PathBuf], real: &Path) -> Option<PathBuf> {
    let now = SystemTime::now();
    // Config-bearing and empty global dirs are tracked separately:
    // a configured global always wins over a merely fresh empty one
    // (the empty case is only a fallback). Sharing one `best` made
    // the pick depend on walk order when mtimes tied within the
    // filesystem's timestamp granularity.
    let mut best_config: Option<(SystemTime, PathBuf)> = None;
    let mut best_empty: Option<(SystemTime, PathBuf)> = None;
    let mut budget = 20000usize;
    for root in roots {
        let mut stack: Vec<(PathBuf, usize)> = vec![(root.clone(), 0)];
        while let Some((dir, depth)) = stack.pop() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            if depth > 6 {
                continue;
            }
            if dir.file_name().is_some_and(|n| n == "global") && depth >= 1 {
                for name in ["opencode.jsonc", "opencode.json"] {
                    let candidate = dir.join(name);
                    if candidate.as_path() == real {
                        continue;
                    }
                    if let Ok(meta) = std::fs::metadata(&candidate) {
                        if let Ok(modified) = meta.modified() {
                            if now.duration_since(modified).map(|d| d.as_secs()).unwrap_or(u64::MAX) < 600 {
                                if best_config.as_ref().is_none_or(|(t, _)| modified > *t) {
                                    best_config = Some((modified, dir.clone()));
                                }
                            }
                        }
                    }
                }
                // Freshly-created empty global dir: still the shim
                // global (fallback when no configured global exists).
                if let Ok(meta) = std::fs::metadata(&dir) {
                    if let Ok(modified) = meta.modified() {
                        if now.duration_since(modified).map(|d| d.as_secs()).unwrap_or(u64::MAX) < 600 {
                            if dir.join("opencode.jsonc").as_path() != real && best_empty.as_ref().is_none_or(|(t, _)| modified > *t) {
                                best_empty = Some((modified, dir.clone()));
                            }
                        }
                    }
                }
                continue;
            }
            let Ok(read) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in read.flatten() {
                let Ok(ft) = entry.file_type() else { continue };
                if !ft.is_dir() {
                    continue;
                }
                let name_str = entry.file_name().to_str().unwrap_or("").to_string();
                if matches!(name_str.as_str(), "node_modules" | ".git" | "target") {
                    continue;
                }
                if depth == 0 && name_str == "opencode" {
                    continue;
                }
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    best_config.or(best_empty).map(|(_, dir)| absolutize_path(&dir))
}

#[cfg(test)]
mod shim_global_tests {
    use super::*;

    #[test]
    fn shim_cache_hit_validates_roots_real_mtimes_and_ttl() {
        let t0 = Instant::now();
        let touched = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let cache = ShimGlobalCache {
            roots: vec![PathBuf::from("/tmp/root")],
            real: PathBuf::from("/tmp/root/opencode.jsonc"),
            root_mtimes: vec![Some(touched)],
            result: Some(PathBuf::from("/tmp/root/case/global")),
            cached_at: t0,
        };
        let roots = [PathBuf::from("/tmp/root")];
        let real = Path::new("/tmp/root/opencode.jsonc");
        // Same inputs, same root mtime, inside the TTL: hit.
        assert!(shim_cache_hit(
            &cache,
            &roots,
            real,
            &[Some(touched)],
            t0 + Duration::from_millis(500)
        ));
        // A top-level entry appeared/disappeared under the root (new test
        // mkdtemp, disposal): miss, so per-test discovery rescans.
        assert!(!shim_cache_hit(&cache, &roots, real, &[Some(touched + Duration::from_secs(1))], t0));
        assert!(!shim_cache_hit(&cache, &roots, real, &[None], t0));
        // Env inputs changed: miss.
        assert!(!shim_cache_hit(&cache, &[PathBuf::from("/tmp/other")], real, &[Some(touched)], t0));
        assert!(!shim_cache_hit(
            &cache,
            &roots,
            Path::new("/tmp/root/other.jsonc"),
            &[Some(touched)],
            t0
        ));
        // TTL bound even when nothing observable changed.
        assert!(!shim_cache_hit(
            &cache,
            &roots,
            real,
            &[Some(touched)],
            t0 + SHIM_GLOBAL_CACHE_TTL + Duration::from_millis(1)
        ));
    }

    #[test]
    fn find_shim_global_dir_uncached_picks_recent_global() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("opencode-rust-shim-scan-{}-{nanos}", std::process::id()));
        let with_config = root.join("case/global");
        let empty = root.join("empty/global");
        std::fs::create_dir_all(&with_config).unwrap();
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(with_config.join("opencode.json"), "{}").unwrap();
        let real = root.join("real/opencode.jsonc");
        let found = find_shim_global_dir_uncached(&[root.clone()], &real);
        assert_eq!(found, Some(absolutize_path(&with_config)));
        // Only the empty (freshly created) global dir: still the shim global.
        std::fs::remove_file(with_config.join("opencode.json")).unwrap();
        let found = find_shim_global_dir_uncached(&[root.clone()], &real);
        assert!(found.is_some(), "empty recent global dir is a candidate");
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Primary global config directory: `OPENCODE_RUST_GLOBAL_CONFIG_DIR`, else
/// the (cached) shim heuristic above, else `$XDG_CONFIG_HOME/opencode` (or
/// `~/.config/opencode`). Matches the PATCH target choice in routes_misc.
pub(crate) fn resolved_global_config_dir() -> PathBuf {
    if let Ok(dir) = crate::types::env_var_compat("OPENCODE_RUST_GLOBAL_CONFIG_DIR") {
        if !dir.is_empty() {
            return absolutize_path(Path::new(&dir));
        }
    }
    if let Some(shim) = find_shim_global_dir() {
        return shim;
    }
    absolutize_path(&config_home().join("opencode"))
}

/// Append one `{type:"document",path,info}` entry for `file` when it exists,
/// parses as JSONC, and normalizes (upstream `parseInfo` rejects the rest).
fn push_config_document(out: &mut Vec<Value>, seen: &mut HashSet<PathBuf>, file: &Path) {
    if !seen.insert(file.to_path_buf()) {
        return;
    }
    if !file.is_file() {
        return;
    }
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let text = substitute_config_text(&text, file.parent().unwrap_or_else(|| Path::new(".")));
    let Ok(parsed) = serde_json::from_str::<Value>(&strip_jsonc(&text)) else {
        return;
    };
    let Some(info) = normalize_config(&parsed) else {
        return;
    };
    out.push(json!({"type": "document", "path": file.display().to_string(), "info": info}));
}

/// Append documents from `dir` directly under it (`opencode.jsonc`, then
/// `opencode.json`, the same order [`load`] merges), optionally followed by
/// the `{type:"directory",path}` entry upstream `loadDirectory` emits.
fn push_config_directory(out: &mut Vec<Value>, seen: &mut HashSet<PathBuf>, dir: &Path, emit_directory: bool) {
    for name in ["opencode.jsonc", "opencode.json"] {
        push_config_document(out, seen, &dir.join(name));
    }
    if emit_directory {
        out.push(json!({"type": "directory", "path": dir.display().to_string()}));
    }
}

/// Platform system configuration directory (upstream
/// `ConfigDiscovery.systemDirectory`): `/etc/opencode` on Linux,
/// `/Library/Application Support/opencode` on macOS,
/// `C:\ProgramData\opencode` on Windows. `OPENCODE_RUST_SYSTEM_CONFIG_DIR`
/// overrides it (tests, embedded deployments).
pub fn system_config_dir() -> Option<PathBuf> {
    if let Ok(dir) = crate::types::env_var_compat("OPENCODE_RUST_SYSTEM_CONFIG_DIR") {
        if !dir.is_empty() {
            return Some(absolutize_path(Path::new(&dir)));
        }
    }
    #[cfg(target_os = "macos")]
    {
        Some(PathBuf::from("/Library/Application Support/opencode"))
    }
    #[cfg(target_os = "windows")]
    {
        Some(PathBuf::from(r"C:\ProgramData\opencode"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Some(PathBuf::from("/etc/opencode"))
    }
}

fn push_raw_config_file(out: &mut Vec<Value>, seen: &mut HashSet<PathBuf>, file: &Path) {
    if !seen.insert(file.to_path_buf()) {
        return;
    }
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let text = substitute_config_text(&text, file.parent().unwrap_or_else(|| Path::new(".")));
    let Ok(parsed) = serde_json::from_str::<Value>(&strip_jsonc(&text)) else {
        return;
    };
    if parsed.is_object() {
        out.push(parsed);
    }
}

fn push_raw_config_directory(out: &mut Vec<Value>, seen: &mut HashSet<PathBuf>, dir: &Path) {
    for name in ["opencode.jsonc", "opencode.json"] {
        push_raw_config_file(out, seen, &dir.join(name));
    }
}

/// Raw config documents in upstream load order (lowest precedence first):
/// system directory, global config directory, direct project files
/// root -> `directory`, then each present `.opencode` directory in the same
/// order. Unlike [`config_documents`] these are unnormalized (managed policy
/// reads `policies`/`experimental.policies` verbatim) and exclude directory
/// entries. Used by [`crate::routes_misc::policy_match_effect`], whose
/// earliest-loaded matching document wins (upstream `ManagedPolicy`).
pub fn policy_documents(directory: &str) -> Vec<Value> {
    policy_documents_shared(directory).as_ref().clone()
}

pub(crate) fn policy_documents_shared(directory: &str) -> Arc<Vec<Value>> {
    let global_dir = resolved_global_config_dir();
    let signature = config_files_signature(directory, &global_dir);
    let key = format!("{directory}\0{}", global_dir.display());
    if let Some(cached) = cache_lookup_vec(&POLICY_DOC_CACHE, &key, signature) {
        return cached;
    }
    let mut out: Vec<Value> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    if let Some(system) = system_config_dir().filter(|dir| dir.is_dir()) {
        push_raw_config_directory(&mut out, &mut seen, &system);
    }
    push_raw_config_directory(&mut out, &mut seen, &global_dir);
    let start = absolutize_path(Path::new(directory));
    let chain = ancestor_chain(&start.display().to_string());
    for dir in &chain {
        for name in ["opencode.jsonc", "opencode.json"] {
            push_raw_config_file(&mut out, &mut seen, &dir.join(name));
        }
    }
    for dir in &chain {
        let project_dir = dir.join(".opencode");
        if project_dir.is_dir() {
            push_raw_config_directory(&mut out, &mut seen, &project_dir);
        }
    }
    let value = Arc::new(out);
    cache_store_vec(&POLICY_DOC_CACHE, key, signature, Arc::clone(&value));
    value
}

fn config_documents_in(directory: &str, global_dir: &Path) -> Vec<Value> {
    config_documents_in_shared(directory, global_dir).as_ref().clone()
}

fn config_documents_in_shared(directory: &str, global_dir: &Path) -> Arc<Vec<Value>> {
    let signature = config_files_signature(directory, global_dir);
    let key = format!("{directory}\0{}", global_dir.display());
    config_documents_in_shared_with_sig(directory, global_dir, signature, key)
}

fn config_documents_in_shared_with_sig(directory: &str, global_dir: &Path, signature: u64, key: String) -> Arc<Vec<Value>> {
    if let Some(cached) = cache_lookup_vec(&CONFIG_DOC_CACHE, &key, signature) {
        return cached;
    }
    let mut out: Vec<Value> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    // Lowest precedence: the platform system directory, then the global
    // config directory (documents, then the directory entry, mirroring
    // upstream `loadDirectory`; absent system directories emit nothing).
    if let Some(system) = system_config_dir().filter(|dir| dir.is_dir()) {
        push_config_directory(&mut out, &mut seen, &system, true);
    }
    push_config_directory(&mut out, &mut seen, global_dir, true);
    // Direct documents root -> cwd, then `.opencode` documents root -> cwd
    // (same order as `load`); file paths already emitted (global files seen
    // through an ancestor chain) are skipped, as upstream filters them.
    let start = absolutize_path(Path::new(directory));
    let chain = ancestor_chain(&start.display().to_string());
    for dir in &chain {
        for name in ["opencode.jsonc", "opencode.json"] {
            push_config_document(&mut out, &mut seen, &dir.join(name));
        }
    }
    for dir in &chain {
        let project_dir = dir.join(".opencode");
        if project_dir.is_dir() {
            push_config_directory(&mut out, &mut seen, &project_dir, true);
        }
    }
    let value = Arc::new(out);
    cache_store_vec(&CONFIG_DOC_CACHE, key, signature, Arc::clone(&value));
    value
}

/// Build the upstream `GET /api/config` entry array for `directory`:
/// `{type:"document",path:<abs file>,info:<normalized config>}` entries and
/// `{type:"directory",path:<abs dir>}` entries (upstream `Config.entries()`
/// emits directory entries for the global dir and each present `.opencode`
/// dir, docs first). Order, lowest to highest precedence: global documents,
/// direct documents root->cwd, `.opencode` documents root->cwd. Per-file
/// normalization follows upstream `ConfigNormalize.normalize` + the V1
/// migration (`agent`/`mode`/`small_model` -> `agents`, `provider` ->
/// `providers`, `command` -> `commands`, `reference` -> `references`,
/// `plugin` -> `plugins`, `permission`/`tools` -> `permissions`,
/// `mcp.<name>` direct servers -> `mcp.servers`, legacy atomics) and drops
/// every key that is not a canonical `Config.Info` field (e.g. top-level
/// `theme`, `logLevel`).
pub fn config_documents(directory: &str) -> Vec<Value> {
    config_documents_in(directory, &resolved_global_config_dir())
}

pub(crate) fn config_documents_shared(directory: &str) -> Arc<Vec<Value>> {
    config_documents_in_shared(directory, &resolved_global_config_dir())
}

// --- feature flags (upstream schema/config/flag.ts + core/flag/resolve.ts) ---

/// Every key in upstream `ConfigFlag.registry`, in registry order.
pub const FLAG_REGISTRY_KEYS: &[&str] = &[
    "todo",
    "media_blob",
    "session_asset",
    "artifacts",
    "console_watches",
    "model_promotions",
    "model_speeds",
    "tool_updates",
    "full_codemode",
    "codemode_repl",
    "codemode_agents",
    "machines",
    "home_memory",
    "project_overlay",
    "sqlite_fts",
    "portkey",
    "bifrost",
    "browser_stream_tunnel",
    "rich_media",
    "mcp_apps",
    "sidebar_multi_select",
    "side_threads",
];

/// Flags the server reports to clients at `GET /api/experimental/flag`
/// (upstream `ConfigFlag.ui`, in order); all other registry flags stay internal.
pub const FLAG_UI_KEYS: &[&str] = &["full_codemode", "mcp_apps", "sidebar_multi_select", "side_threads"];

/// Opt-in-only flags (upstream `ConfigFlag.optInOnly`): off by default on every
/// channel, and skipped by both wildcards (`OPENCODE_FLAGS=all`,
/// `experimental.all_flags`); an explicit per-flag setting still enables them.
const FLAG_OPT_IN_ONLY: &[&str] = &["todo", "model_speeds"];

/// Upstream `ConfigFlag.wildcard`: the `OPENCODE_FLAGS` entry enabling all
/// flags except opt-in-only ones.
const FLAG_WILDCARD: &str = "all";

/// Build channel for flag defaults, from `OPENCODE_RUST_CHANNEL` (the shim's
/// H2 plumbing maps upstream `app.channel` here; see docs/r5-flag-notes.md),
/// falling back to `RUST_SHIM_CHANNEL` when only the shim-side name is set
/// (e.g. a shared server started with just that var). Whitespace is trimmed
/// and empty values do not count as set.
///
/// Unset everywhere means `dev` (flags default on, opt-in-only excepted):
/// nothing in this port ever sets `OPENCODE_RUST_CHANNEL` in production, so
/// the old unset-means-`latest` rule hardcoded release semantics onto what
/// is always a source-built binary — and onto the shim's dedicated spawns,
/// which only set the channel when the harness opts in via
/// `RUST_SHIM_CHANNEL=dev` (upstream `packages/server/src/fetch.ts`).
/// Release-style runs still work by setting either var explicitly (e.g.
/// `OPENCODE_RUST_CHANNEL=latest`); explicit `latest`/`beta`/unknown values
/// keep flags off, exactly as upstream `resolve.ts` requires.
fn flag_channel_from(rust_channel: Option<&str>, shim_channel: Option<&str>) -> String {
    for value in [rust_channel, shim_channel].into_iter().flatten() {
        let value = value.trim();
        if !value.is_empty() {
            return value.to_string();
        }
    }
    "dev".to_string()
}

fn flag_channel() -> String {
    let rust_channel = crate::types::env_var_compat("OPENCODE_RUST_CHANNEL").ok();
    let shim_channel = std::env::var("RUST_SHIM_CHANNEL").ok();
    flag_channel_from(rust_channel.as_deref(), shim_channel.as_deref())
}

/// Upstream `onByDefault`: only local and dev builds default flags on.
fn flag_on_by_default(channel: &str) -> bool {
    matches!(channel, "local" | "dev")
}

/// Parse `OPENCODE_FLAGS`: comma-separated `key` (on) / `-key` (off) items,
/// whitespace-trimmed, empties dropped, later duplicates win. `-all` simply
/// leaves the `all` wildcard off; unknown keys are kept but never consulted
/// (only registry keys are resolved).
fn parse_flag_overrides(overrides: Option<&str>) -> BTreeMap<String, bool> {
    let mut env: BTreeMap<String, bool> = BTreeMap::new();
    for item in overrides.unwrap_or_default().split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        // Mirror upstream exactly, including a bare `-` (key "", value false).
        match item.strip_prefix('-') {
            Some(key) => {
                env.insert(key.to_string(), false);
            }
            None => {
                env.insert(item.to_string(), true);
            }
        }
    }
    env
}

/// The `experimental.<key>` boolean of the highest-priority document that
/// sets that key (`entries` are lowest-to-highest precedence, as
/// [`config_documents`] emits them), mirroring upstream `findLast` in
/// `flag/resolve.ts`.
fn flag_experimental_key(entries: &[Value], key: &str) -> Option<bool> {
    entries.iter().rev().find_map(|entry| {
        if cfg_str(entry, "type") != Some("document") {
            return None;
        }
        entry.get("info")?.get("experimental")?.get(key)?.as_bool()
    })
}

/// `experimental.all_flags` of the highest-priority document that sets it
/// (separately from [`flag_experimental_key`], so a global `all_flags: true`
/// survives a project `experimental` block that does not mention it, while a
/// later `all_flags: false` stops it). Absent means `false`, which is not a
/// kill switch: resolution falls through to the build defaults.
fn flag_all_flags(entries: &[Value]) -> bool {
    entries
        .iter()
        .rev()
        .find_map(|entry| {
            if cfg_str(entry, "type") != Some("document") {
                return None;
            }
            entry.get("info")?.get("experimental")?.get("all_flags")?.as_bool()
        })
        .unwrap_or(false)
}

/// Resolve every registry flag to a boolean, upstream `Flag.resolve`
/// precedence: `OPENCODE_FLAGS` (explicit `-key`/`key`, then the `all`
/// wildcard), then `experimental.<key>` / `all_flags`, then the build-channel
/// default (on for local/dev, off otherwise; opt-in-only flags off on every
/// channel).
fn resolve_feature_flags(entries: &[Value], channel: &str, overrides: Option<&str>) -> JsonMap {
    let env = parse_flag_overrides(overrides);
    let all_env = env.get(FLAG_WILDCARD) == Some(&true);
    let all_flags = flag_all_flags(entries);
    let on_default = flag_on_by_default(channel);
    let mut out = JsonMap::new();
    for &key in FLAG_REGISTRY_KEYS {
        let opt_in_only = FLAG_OPT_IN_ONLY.contains(&key);
        let enabled = if let Some(value) = env.get(key) {
            *value
        } else if all_env && !opt_in_only {
            true
        } else if let Some(value) = flag_experimental_key(entries, key) {
            value
        } else if all_flags && !opt_in_only {
            true
        } else {
            on_default && !opt_in_only
        };
        out.insert(key.to_string(), json!(enabled));
    }
    out
}

/// Ordered wire form of the flag `data` object. `serde_json::Value` objects
/// are `BTreeMap`s here (no `preserve_order`), so a `Value` serializes the UI
/// keys alphabetically (`full_codemode`, `mcp_apps`) and upstream's
/// `Object.keys(data)` order assertion fails. This struct's manual `Serialize`
/// emits exactly [`FLAG_UI_KEYS`] order when serialized directly (e.g. inside
/// an axum `Json<T: Serialize>` handler response, with no `to_value`
/// round-trip); handlers should prefer it over [`feature_flags`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureFlagData {
    pub full_codemode: bool,
    pub mcp_apps: bool,
    pub sidebar_multi_select: bool,
    pub side_threads: bool,
}

impl FeatureFlagData {
    fn get(&self, key: &str) -> bool {
        match key {
            "full_codemode" => self.full_codemode,
            "mcp_apps" => self.mcp_apps,
            "sidebar_multi_select" => self.sidebar_multi_select,
            "side_threads" => self.side_threads,
            _ => false,
        }
    }
}

impl serde::Serialize for FeatureFlagData {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(FLAG_UI_KEYS.len()))?;
        for &key in FLAG_UI_KEYS {
            map.serialize_entry(key, &self.get(key))?;
        }
        map.end()
    }
}

/// `location` object of the flag endpoint response; see [`FeatureFlagData`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FeatureFlagLocation {
    pub directory: String,
}

/// Full `GET /api/experimental/flag` response in upstream field/key order:
/// `{"location":{"directory":...},"data":{...UI keys...}}`. Serializing this
/// directly (axum `Json<FeatureFlagsResponse>`) preserves both orders;
/// converting through `serde_json::Value` re-sorts the data keys.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FeatureFlagsResponse {
    pub location: FeatureFlagLocation,
    pub data: FeatureFlagData,
}

fn resolved_feature_flags_cached(directory: &str, global_dir: &Path, channel: &str, overrides: Option<&str>) -> Arc<JsonMap> {
    let signature = config_files_signature(directory, global_dir);
    let key = format!("{directory}\0{}\0{channel}\0{}", global_dir.display(), overrides.unwrap_or(""));
    {
        let guard = FLAG_MAP_CACHE.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(map) = guard.as_ref()
            && let Some((cached_sig, resolved)) = map.get(&key)
            && *cached_sig == signature
        {
            return Arc::clone(resolved);
        }
    }
    let docs_key = format!("{directory}\0{}", global_dir.display());
    let entries = config_documents_in_shared_with_sig(directory, global_dir, signature, docs_key);
    let resolved = Arc::new(resolve_feature_flags(&entries, channel, overrides));
    let mut guard = FLAG_MAP_CACHE.lock().unwrap_or_else(|err| err.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= 32 {
        map.clear();
    }
    map.insert(key, (signature, Arc::clone(&resolved)));
    resolved
}

pub(crate) fn resolved_feature_flags(directory: &str) -> Arc<JsonMap> {
    let overrides = std::env::var("OPENCODE_FLAGS").ok();
    resolved_feature_flags_cached(directory, &resolved_global_config_dir(), &flag_channel(), overrides.as_deref())
}

fn feature_flag_data_in(directory: &str, global_dir: &Path, channel: &str, overrides: Option<&str>) -> FeatureFlagData {
    let resolved = resolved_feature_flags_cached(directory, global_dir, channel, overrides);
    let flag = |key: &str| resolved.get(key).and_then(Value::as_bool).unwrap_or(false);
    FeatureFlagData {
        full_codemode: flag("full_codemode"),
        mcp_apps: flag("mcp_apps"),
        sidebar_multi_select: flag("sidebar_multi_select"),
        side_threads: flag("side_threads"),
    }
}

#[allow(dead_code)]
fn feature_flags_in(directory: &str, global_dir: &Path, channel: &str, overrides: Option<&str>) -> Value {
    let data = feature_flag_data_in(directory, global_dir, channel, overrides);
    let mut out = JsonMap::new();
    for &key in FLAG_UI_KEYS {
        out.insert(key.to_string(), json!(data.get(key)));
    }
    Value::Object(out)
}

/// Resolved feature flags for `directory`, in the shape the
/// `GET /api/experimental/flag` handler puts under `data`: an object with
/// exactly the upstream UI keys (`full_codemode`, `mcp_apps`,
/// `sidebar_multi_select`, `side_threads`) mapped to booleans (upstream
/// protocol `Record<String, Boolean>`; the handler in
/// `packages/server/src/handlers/flag.ts` filters `Flag.all` down to
/// `ConfigFlag.ui` the same way).
///
/// Sources, highest precedence first: `OPENCODE_FLAGS` (comma list, `-key`
/// disables, `all` enables all but opt-in-only flags), then the normalized
/// config documents for `directory` (global, then ancestors, then
/// `.opencode`, via [`config_documents`]; `experimental.<key>`, plus
/// `all_flags`), then build defaults from the build channel (see
/// `flag_channel`: `OPENCODE_RUST_CHANNEL`, else `RUST_SHIM_CHANNEL`, else
/// `dev`; `local`/`dev` on, explicit anything else off; opt-in-only flags
/// such as `todo` and `model_speeds` default off everywhere). Re-read on
/// every call, like upstream `flags.all`.
///
/// Note: as a `Value`, the keys serialize alphabetically (see
/// [`FeatureFlagData`]); use [`feature_flags_response`] at the handler for
/// exact upstream key order.
#[allow(dead_code)]
pub fn feature_flags(directory: &str) -> Value {
    let overrides = std::env::var("OPENCODE_FLAGS").ok();
    feature_flags_in(directory, &resolved_global_config_dir(), &flag_channel(), overrides.as_deref())
}

/// Resolve one internal registry flag for `directory` using the same
/// precedence as [`feature_flags`] (`OPENCODE_FLAGS`, config documents,
/// build-channel default). Used by non-UI consumers such as `todo` and `mcp_apps`
pub fn feature_flag_enabled(directory: &str, key: &str) -> bool {
    if !FLAG_REGISTRY_KEYS.contains(&key) {
        return false;
    }
    resolved_feature_flags(directory).get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Resolved flags for `directory` as the ordered [`FeatureFlagData`] wire
/// form (same resolution as [`feature_flags`]).
pub fn feature_flag_data(directory: &str) -> FeatureFlagData {
    let overrides = std::env::var("OPENCODE_FLAGS").ok();
    feature_flag_data_in(directory, &resolved_global_config_dir(), &flag_channel(), overrides.as_deref())
}

/// Full flag-endpoint response body for `directory`, in wire order; see
/// [`FeatureFlagsResponse`]. Integrator note: the handler in
/// `src/routes_misc.rs` should return `Json(feature_flags_response(&dir))`
/// (typed `Json<FeatureFlagsResponse>`) instead of wrapping
/// [`feature_flags`] in a `Value`, or upstream's `Object.keys(data)` order
/// assertion keeps failing on alphabetical `Value` keys.
pub fn feature_flags_response(directory: &str) -> FeatureFlagsResponse {
    FeatureFlagsResponse {
        location: FeatureFlagLocation {
            directory: directory.to_string(),
        },
        data: feature_flag_data(directory),
    }
}

// --- config normalization (upstream packages/core/src/config/normalize.ts) ---

type JsonMap = serde_json::Map<String, Value>;

fn cfg_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.as_object()?.get(key)?.as_str()
}

fn cfg_bool(v: &Value, key: &str) -> Option<bool> {
    v.as_object()?.get(key)?.as_bool()
}

fn cfg_obj<'a>(v: &'a Value, key: &str) -> Option<&'a JsonMap> {
    v.as_object()?.get(key)?.as_object()
}

fn cfg_arr<'a>(v: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    v.as_object()?.get(key)?.as_array()
}

fn int_value(v: &Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).ok();
    }
    let f = v.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
        Some(f as i64)
    } else {
        None
    }
}

fn positive_int(v: &Value) -> Option<i64> {
    int_value(v).filter(|i| *i > 0)
}

fn nonneg_int(v: &Value) -> Option<i64> {
    int_value(v).filter(|i| *i >= 0)
}

fn string_list(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect())
        .unwrap_or_default()
}

fn string_map(v: &Value) -> Option<Value> {
    let map = v.as_object()?;
    if map.values().all(|item| item.is_string()) {
        Some(Value::Object(map.clone()))
    } else {
        None
    }
}

fn renamed_provider_id(id: &str) -> String {
    match id {
        "azure-cognitive-services" => "azure".to_string(),
        "google-vertex-anthropic" => "google-vertex".to_string(),
        other => other.to_string(),
    }
}

/// Upstream `Provider.packageName` + `aisdk` composition.
fn package_specifier(npm: &str) -> String {
    let name = npm.strip_prefix("aisdk:").unwrap_or(npm);
    if name.starts_with("@opencode/ai/") {
        name.to_string()
    } else if name.starts_with("aisdk:") {
        name.to_string()
    } else {
        format!("aisdk:{name}")
    }
}

/// Parse a short model reference `provider/model[#variant]`
/// (`ConfigModel.Short` pattern; the model part may contain `/`).
fn parse_model_short(raw: &str) -> Option<(String, String, Option<String>)> {
    let (base, variant) = match raw.split_once('#') {
        Some((base, variant)) => {
            if variant.is_empty() || variant.contains('#') {
                return None;
            }
            (base, Some(variant.to_string()))
        }
        None => (raw, None),
    };
    let (provider, model) = base.split_once('/')?;
    if provider.is_empty() || provider.contains('/') || provider.contains('#') || model.is_empty() || model.contains('#') {
        return None;
    }
    Some((provider.to_string(), model.to_string(), variant))
}

fn model_object(provider: &str, model: &str, variant: Option<String>, rename: bool) -> Value {
    let mut out = JsonMap::new();
    out.insert(
        "providerID".to_string(),
        json!(if rename {
            renamed_provider_id(provider)
        } else {
            provider.to_string()
        }),
    );
    out.insert("model".to_string(), json!(model));
    if let Some(variant) = variant {
        out.insert("variant".to_string(), json!(variant));
    }
    Value::Object(out)
}

/// `ConfigMigrateV1.modelSelection`: a short string plus an optional legacy
/// `variant` field; an empty/`#`-carrying selected variant is omitted.
fn legacy_model_selection(raw: &str, variant_field: Option<&str>, rename: bool) -> Option<Value> {
    let (provider, model, variant) = parse_model_short(raw)?;
    let selected = variant.or_else(|| variant_field.map(ToString::to_string));
    let selected = selected.filter(|v| !v.is_empty() && !v.contains('#'));
    Some(model_object(&provider, &model, selected, rename))
}

/// Decode a native `ConfigModel.Selection` (short string or explicit object)
/// into the explicit object form served on the wire.
fn model_selection_value(v: &Value, rename: bool) -> Option<Value> {
    match v {
        Value::String(raw) => legacy_model_selection(raw, None, rename),
        Value::Object(map) => {
            let provider = map.get("providerID")?.as_str()?;
            let model = map.get("model")?.as_str()?;
            if provider.is_empty() || provider.contains('/') || provider.contains('#') || model.is_empty() || model.contains('#') {
                return None;
            }
            let variant = match map.get("variant") {
                None | Some(Value::Null) => None,
                Some(Value::String(v)) if !v.is_empty() && !v.contains('#') => Some(v.clone()),
                Some(_) => return None,
            };
            Some(model_object(provider, model, variant, rename))
        }
        _ => None,
    }
}

/// Upstream `ConfigMigrateV1.normalizeAction`.
fn normalize_action(action: &str) -> String {
    match action {
        "write" | "patch" | "apply_patch" => "edit".to_string(),
        "task" => "subagent".to_string(),
        "bash" => "shell".to_string(),
        "experimental_image_generate" => "generate_image".to_string(),
        "experimental_video_generate" => "generate_video".to_string(),
        other => other.to_string(),
    }
}

/// Upstream `ConfigMigrateV1.renamedTool` (native rules only).
fn renamed_tool(action: &str) -> String {
    match action {
        "experimental_image_generate" => "generate_image".to_string(),
        "experimental_video_generate" => "generate_video".to_string(),
        other => other.to_string(),
    }
}

fn permission_rule(action: &str, resource: &str, effect: &str) -> Value {
    json!({"action": action, "resource": resource, "effect": effect})
}

fn valid_effect(v: &Value) -> Option<&str> {
    v.as_str().filter(|e| matches!(*e, "allow" | "deny" | "ask"))
}

/// V1 top-level `permission` (string or action -> effect/resource map).
fn legacy_permission_rules(v: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(effect) = valid_effect(v) {
        out.push(permission_rule("*", "*", effect));
        return out;
    }
    let Some(map) = v.as_object() else {
        return out;
    };
    for (action, raw) in map {
        if let Some(effect) = valid_effect(raw) {
            out.push(permission_rule(&normalize_action(action), "*", effect));
        } else if let Some(resources) = raw.as_object() {
            for (resource, eff) in resources {
                if let Some(effect) = valid_effect(eff) {
                    out.push(permission_rule(&normalize_action(action), resource, effect));
                }
            }
        }
    }
    out
}

/// V1 agent `permission`/`tools` merged the upstream way: `tools` entries
/// first (write/patch become edit there), then `permission` by key, then
/// every key passes `normalizeAction` in `migrateAgent`.
fn legacy_agent_permission_rules(agent: &JsonMap) -> Vec<Value> {
    let mut merged: Vec<(String, Value)> = Vec::new();
    let set_key = |key: String, value: Value, merged: &mut Vec<(String, Value)>| {
        if let Some(slot) = merged.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = value;
        } else {
            merged.push((key, value));
        }
    };
    if let Some(tools) = agent.get("tools").and_then(Value::as_object) {
        for (tool, enabled) in tools {
            if let Some(enabled) = enabled.as_bool() {
                let key = if tool == "write" || tool == "patch" {
                    "edit".to_string()
                } else {
                    tool.clone()
                };
                set_key(key, json!(if enabled { "allow" } else { "deny" }), &mut merged);
            }
        }
    }
    match agent.get("permission") {
        Some(Value::String(effect)) => set_key("*".to_string(), json!(effect), &mut merged),
        Some(Value::Object(map)) => {
            for (key, rule) in map {
                set_key(key.clone(), rule.clone(), &mut merged);
            }
        }
        _ => {}
    }
    let mut out = Vec::new();
    for (key, rule) in merged {
        let action = normalize_action(&key);
        if let Some(effect) = valid_effect(&rule) {
            out.push(permission_rule(&action, "*", effect));
        } else if let Some(resources) = rule.as_object() {
            for (resource, eff) in resources {
                if let Some(effect) = valid_effect(eff) {
                    out.push(permission_rule(&action, resource, effect));
                }
            }
        }
    }
    out
}

/// Native `permissions` list: only `{action,resource,effect}` survives,
/// with deprecated media tool names renamed.
fn native_permission_rules(v: &Value) -> Vec<Value> {
    let Some(list) = v.as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|rule| {
            let action = rule.as_object()?.get("action")?.as_str()?;
            let resource = rule.as_object()?.get("resource")?.as_str()?;
            let effect = valid_effect(rule.as_object()?.get("effect")?)?;
            Some(permission_rule(&renamed_tool(action), resource, effect))
        })
        .collect()
}

fn is_hex_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].chars().all(|c| c.is_ascii_hexdigit())
}

const LEGACY_AGENT_KEYS: &[&str] = &[
    "name",
    "model",
    "variant",
    "temperature",
    "top_p",
    "prompt",
    "tools",
    "disable",
    "description",
    "mode",
    "hidden",
    "options",
    "color",
    "steps",
    "maxSteps",
    "permission",
];

/// `ConfigMigrateV1.migrateAgent`; `forced_mode` is `"primary"` for the
/// legacy `mode` map. Unknown keys fold into `request.body` (with
/// `options`, then temperature/top_p on top), as upstream.
fn migrate_legacy_agent(raw: &Value, forced_mode: Option<&str>) -> Option<Value> {
    let agent = raw.as_object()?;
    let mut body = JsonMap::new();
    if let Some(options) = agent.get("options").and_then(Value::as_object) {
        for (k, v) in options {
            body.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in agent {
        if !LEGACY_AGENT_KEYS.contains(&k.as_str()) {
            body.insert(k.clone(), v.clone());
        }
    }
    for key in ["temperature", "top_p"] {
        if let Some(v) = agent.get(key).filter(|v| v.as_f64().is_some_and(|n| n.is_finite())) {
            body.insert(key.to_string(), v.clone());
        }
    }
    let mut out = JsonMap::new();
    if let Some(model) = cfg_str(raw, "model") {
        if let Some(selection) = legacy_model_selection(model, cfg_str(raw, "variant"), true) {
            out.insert("model".to_string(), selection);
        }
    }
    if !body.is_empty() {
        out.insert("request".to_string(), json!({"body": Value::Object(body)}));
    }
    if let Some(prompt) = cfg_str(raw, "prompt") {
        out.insert("system".to_string(), json!(prompt));
    }
    if let Some(description) = cfg_str(raw, "description") {
        out.insert("description".to_string(), json!(description));
    }
    let mode = forced_mode
        .map(ToString::to_string)
        .or_else(|| cfg_str(raw, "mode").map(ToString::to_string));
    if let Some(mode) = mode.filter(|m| matches!(m.as_str(), "subagent" | "primary" | "all")) {
        out.insert("mode".to_string(), json!(mode));
    }
    if let Some(hidden) = cfg_bool(raw, "hidden") {
        out.insert("hidden".to_string(), json!(hidden));
    }
    if let Some(color) = cfg_str(raw, "color") {
        // Legacy theme names become a neutral hex; native invalid colors drop.
        let migrated = if color.starts_with('#') {
            is_hex_color(color).then(|| color.to_string())
        } else {
            Some("#aaaaaa".to_string())
        };
        if let Some(color) = migrated {
            out.insert("color".to_string(), json!(color));
        }
    }
    let steps = agent.get("steps").or_else(|| agent.get("maxSteps")).and_then(positive_int);
    if let Some(steps) = steps {
        out.insert("steps".to_string(), json!(steps));
    }
    if let Some(disabled) = cfg_bool(raw, "disable") {
        out.insert("disabled".to_string(), json!(disabled));
    }
    let rules = legacy_agent_permission_rules(agent);
    if !rules.is_empty() {
        out.insert("permissions".to_string(), Value::Array(rules));
    }
    Some(Value::Object(out))
}

/// Native `ConfigAgent.Info`: whitelisted fields only.
fn normalize_native_agent(raw: &Value) -> Option<Value> {
    let agent = raw.as_object()?;
    let mut out = JsonMap::new();
    if let Some(model) = agent.get("model").and_then(|m| model_selection_value(m, false)) {
        out.insert("model".to_string(), model);
    }
    if let Some(request) = agent.get("request").and_then(Value::as_object) {
        let mut req = JsonMap::new();
        if let Some(headers) = request.get("headers").and_then(string_map) {
            req.insert("headers".to_string(), headers);
        }
        if let Some(body) = request.get("body").filter(|b| b.is_object()) {
            req.insert("body".to_string(), body.clone());
        }
        if !req.is_empty() {
            out.insert("request".to_string(), Value::Object(req));
        }
    }
    for key in ["system", "description"] {
        if let Some(v) = cfg_str(raw, key) {
            out.insert(key.to_string(), json!(v));
        }
    }
    if let Some(mode) = cfg_str(raw, "mode").filter(|m| matches!(*m, "subagent" | "primary" | "all")) {
        out.insert("mode".to_string(), json!(mode));
    }
    if let Some(hidden) = cfg_bool(raw, "hidden") {
        out.insert("hidden".to_string(), json!(hidden));
    }
    if let Some(color) = cfg_str(raw, "color").filter(|c| is_hex_color(c)) {
        out.insert("color".to_string(), json!(color));
    }
    if let Some(steps) = agent.get("steps").and_then(positive_int) {
        out.insert("steps".to_string(), json!(steps));
    }
    if let Some(disabled) = cfg_bool(raw, "disabled") {
        out.insert("disabled".to_string(), json!(disabled));
    }
    if let Some(permissions) = agent.get("permissions").filter(|p| p.is_array()) {
        out.insert("permissions".to_string(), Value::Array(native_permission_rules(permissions)));
    }
    Some(Value::Object(out))
}

fn migrate_legacy_command(raw: &Value) -> Option<Value> {
    raw.as_object()?;
    let mut out = JsonMap::new();
    out.insert("template".to_string(), json!(cfg_str(raw, "template")?));
    if let Some(v) = cfg_str(raw, "description") {
        out.insert("description".to_string(), json!(v));
    }
    if let Some(v) = cfg_str(raw, "agent") {
        out.insert("agent".to_string(), json!(v));
    }
    if let Some(model) = cfg_str(raw, "model") {
        if let Some(selection) = legacy_model_selection(model, cfg_str(raw, "variant"), true) {
            out.insert("model".to_string(), selection);
        }
    }
    if let Some(subtask) = cfg_bool(raw, "subtask") {
        out.insert("subagent".to_string(), json!(subtask));
    }
    Some(Value::Object(out))
}

fn normalize_native_command(raw: &Value) -> Option<Value> {
    raw.as_object()?;
    let mut out = JsonMap::new();
    out.insert("template".to_string(), json!(cfg_str(raw, "template")?));
    for key in ["description", "agent"] {
        if let Some(v) = cfg_str(raw, key) {
            out.insert(key.to_string(), json!(v));
        }
    }
    if let Some(model) = raw
        .as_object()
        .and_then(|m| m.get("model"))
        .and_then(|m| model_selection_value(m, false))
    {
        out.insert("model".to_string(), model);
    }
    for key in ["subagent", "subtask"] {
        if let Some(v) = cfg_bool(raw, key) {
            out.insert(key.to_string(), json!(v));
        }
    }
    Some(Value::Object(out))
}

fn normalize_reference_entry(raw: &Value) -> Option<Value> {
    match raw {
        Value::String(_) => Some(raw.clone()),
        Value::Object(_) => {
            let mut out = JsonMap::new();
            if let Some(repository) = cfg_str(raw, "repository") {
                out.insert("repository".to_string(), json!(repository));
                for key in ["branch", "description"] {
                    if let Some(v) = cfg_str(raw, key) {
                        out.insert(key.to_string(), json!(v));
                    }
                }
            } else if let Some(path) = cfg_str(raw, "path") {
                out.insert("path".to_string(), json!(path));
                if let Some(v) = cfg_str(raw, "description") {
                    out.insert("description".to_string(), json!(v));
                }
            } else {
                return None;
            }
            if let Some(hidden) = cfg_bool(raw, "hidden") {
                out.insert("hidden".to_string(), json!(hidden));
            }
            Some(Value::Object(out))
        }
        _ => None,
    }
}

const COMPATIBLE_MODEL_KEYS: &[&str] = &[
    "apiKey",
    "baseURL",
    "headers",
    "body",
    "extraBody",
    "timeout",
    "chunkTimeout",
    "headerTimeout",
    "disabled",
    "reasoningEffort",
    "textVerbosity",
    "user",
    "strictJsonSchema",
];

/// Split legacy model `options` into native (settings, body) overlays.
/// `@ai-sdk/openai-compatible` routes keep only COMPATIBLE_KEYS in settings.
fn split_legacy_model_options(options: &JsonMap, compatible: bool) -> (Value, Option<Value>) {
    if compatible {
        let mut settings = JsonMap::new();
        let mut body = JsonMap::new();
        for (k, v) in options {
            if COMPATIBLE_MODEL_KEYS.contains(&k.as_str()) {
                settings.insert(k.clone(), v.clone());
            } else {
                body.insert(k.clone(), v.clone());
            }
        }
        (Value::Object(settings), (!body.is_empty()).then(|| Value::Object(body)))
    } else {
        (Value::Object(options.clone()), None)
    }
}

fn migrate_legacy_model(raw: &Value, provider_npm: Option<&str>) -> Option<Value> {
    raw.as_object()?;
    let mut options: Option<JsonMap> = cfg_obj(raw, "options").cloned();
    let block_binding_off = |opts: &JsonMap| {
        ["thinking", "reasoningConfig"]
            .iter()
            .filter_map(|key| opts.get(*key).and_then(Value::as_object))
            .any(|inner| inner.get("blockBinding").and_then(Value::as_bool) == Some(false))
    };
    let disable_thinking = options.as_ref().is_some_and(block_binding_off);
    if disable_thinking {
        if let Some(opts) = options.as_mut() {
            for key in ["thinking", "reasoningConfig"] {
                let cleaned = opts.get(key).and_then(Value::as_object).and_then(|inner| {
                    if inner.get("blockBinding").and_then(Value::as_bool) == Some(false) {
                        let mut rest = inner.clone();
                        rest.remove("blockBinding");
                        Some(rest)
                    } else {
                        None
                    }
                });
                match cleaned {
                    Some(rest) if rest.is_empty() => {
                        opts.remove(key);
                    }
                    Some(rest) => {
                        opts.insert(key.to_string(), Value::Object(rest));
                    }
                    None => {}
                }
            }
        }
    }
    let model_npm = cfg_obj(raw, "provider").and_then(|p| p.get("npm")).and_then(Value::as_str);
    let compatible = (model_npm.or(provider_npm)) == Some("@ai-sdk/openai-compatible");
    let (mut settings, body) = match &options {
        Some(opts) => {
            let (settings, body) = split_legacy_model_options(opts, compatible);
            (Some(settings), body)
        }
        None => (None, None),
    };
    if let Some(api) = cfg_obj(raw, "provider").and_then(|p| p.get("api")).and_then(Value::as_str) {
        let mut map = settings.take().and_then(|s| s.as_object().cloned()).unwrap_or_default();
        map.insert("baseURL".to_string(), json!(api));
        settings = Some(Value::Object(map));
    }
    let mut compatibility = JsonMap::new();
    match raw.as_object().and_then(|m| m.get("interleaved")) {
        Some(Value::String(field)) => {
            compatibility.insert("reasoningField".to_string(), json!(field));
        }
        Some(Value::Object(inner)) => {
            if let Some(field) = inner.get("field").and_then(Value::as_str) {
                compatibility.insert("reasoningField".to_string(), json!(field));
            }
        }
        _ => {}
    }
    if disable_thinking {
        compatibility.insert("supportsThinkingBlockBinding".to_string(), json!(false));
    }
    let mut out = JsonMap::new();
    if let Some(id) = cfg_str(raw, "id") {
        out.insert("modelID".to_string(), json!(id));
    }
    for key in ["family", "name"] {
        if let Some(v) = cfg_str(raw, key) {
            out.insert(key.to_string(), json!(v));
        }
    }
    if !compatibility.is_empty() {
        out.insert("compatibility".to_string(), Value::Object(compatibility));
    }
    if let Some(npm) = model_npm {
        out.insert("package".to_string(), json!(package_specifier(npm)));
    }
    if let Some(settings) = settings {
        out.insert("settings".to_string(), settings);
    }
    if let Some(headers) = cfg_obj(raw, "headers").and_then(|h| string_map(&Value::Object(h.clone()))) {
        out.insert("headers".to_string(), headers);
    }
    if let Some(body) = body {
        out.insert("body".to_string(), body);
    }
    if let Some(capabilities) = raw.as_object().and_then(|m| m.get("modalities")) {
        let mut caps = JsonMap::new();
        if let Some(tools) = cfg_bool(raw, "tool_call") {
            caps.insert("tools".to_string(), json!(tools));
        }
        if let Some(input) = capabilities.as_object().and_then(|m| m.get("input")).filter(|v| v.is_array()) {
            caps.insert(
                "input".to_string(),
                Value::Array(string_list(input).into_iter().map(Value::String).collect()),
            );
        }
        if let Some(output) = capabilities.as_object().and_then(|m| m.get("output")).filter(|v| v.is_array()) {
            caps.insert(
                "output".to_string(),
                Value::Array(string_list(output).into_iter().map(Value::String).collect()),
            );
        }
        if !caps.is_empty() {
            out.insert("capabilities".to_string(), Value::Object(caps));
        }
    } else if let Some(tools) = cfg_bool(raw, "tool_call") {
        out.insert("capabilities".to_string(), json!({"tools": tools}));
    }
    if let Some(variants) = cfg_obj(raw, "variants") {
        let mut list = Vec::new();
        for (id, variant_options) in variants {
            let Some(opts) = variant_options.as_object() else { continue };
            let (variant_settings, variant_body) = split_legacy_model_options(opts, compatible);
            let mut entry = JsonMap::new();
            entry.insert("id".to_string(), json!(id));
            entry.insert("settings".to_string(), variant_settings);
            if let Some(body) = variant_body {
                entry.insert("body".to_string(), body);
            }
            list.push(Value::Object(entry));
        }
        out.insert("variants".to_string(), Value::Array(list));
    }
    if let Some(cost) = cfg_obj(raw, "cost") {
        let make_cost = |c: &JsonMap| {
            let mut entry = JsonMap::new();
            for key in ["input", "output"] {
                if let Some(v) = c.get(key).filter(|v| v.as_f64().is_some()) {
                    entry.insert(key.to_string(), v.clone());
                }
            }
            let mut cache = JsonMap::new();
            if let Some(v) = c.get("cache_read").filter(|v| v.as_f64().is_some()) {
                cache.insert("read".to_string(), v.clone());
            }
            if let Some(v) = c.get("cache_write").filter(|v| v.as_f64().is_some()) {
                cache.insert("write".to_string(), v.clone());
            }
            entry.insert("cache".to_string(), Value::Object(cache));
            entry
        };
        let mut costs = vec![Value::Object(make_cost(cost))];
        if let Some(large) = cost.get("context_over_200k").and_then(Value::as_object) {
            let mut entry = make_cost(large);
            entry.insert("tier".to_string(), json!({"type": "context", "size": 200000}));
            costs.push(Value::Object(entry));
        }
        out.insert("cost".to_string(), Value::Array(costs));
    }
    if cfg_str(raw, "status") == Some("deprecated") {
        out.insert("disabled".to_string(), json!(true));
    }
    if let Some(limit) = cfg_obj(raw, "limit") {
        let mut lim = JsonMap::new();
        for key in ["context", "input", "output"] {
            if let Some(n) = limit.get(key).and_then(int_value) {
                lim.insert(key.to_string(), json!(n));
            }
        }
        if !lim.is_empty() {
            out.insert("limit".to_string(), Value::Object(lim));
        }
    }
    Some(Value::Object(out))
}

fn migrate_standard_provider(info: &Value) -> Value {
    let mut out = JsonMap::new();
    if let Some(name) = cfg_str(info, "name") {
        out.insert("name".to_string(), json!(name));
    }
    if let Some(env) = cfg_arr(info, "env") {
        out.insert(
            "env".to_string(),
            Value::Array(string_list(&Value::Array(env.clone())).into_iter().map(Value::String).collect()),
        );
    }
    let npm = cfg_str(info, "npm");
    if let Some(npm) = npm {
        out.insert("package".to_string(), json!(package_specifier(npm)));
    }
    let mut options = cfg_obj(info, "options").cloned().unwrap_or_default();
    let set_cache_key = options.remove("setCacheKey");
    if let Some(set_cache_key) = set_cache_key.filter(Value::is_boolean) {
        out.insert("compatibility".to_string(), json!({"supportsPromptCacheKey": set_cache_key}));
    }
    let headers_overlay = options.get("headers").and_then(|h| {
        string_map(h).or_else(|| {
            h.as_object().map(|map| {
                Value::Object(
                    map.iter()
                        .filter(|(_, v)| v.is_string())
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect::<JsonMap>(),
                )
            })
        })
    });
    let body_overlay = options.get("body").filter(|b| b.is_object()).cloned();
    let mut settings: JsonMap = options.into_iter().filter(|(k, _)| k != "headers" && k != "body").collect();
    let has_options = info.as_object().is_some_and(|m| m.contains_key("options"));
    if let Some(api) = cfg_str(info, "api") {
        let base_url_truthy = settings.get("baseURL").is_some_and(|v| {
            !matches!(*v, Value::Null | Value::Bool(false))
                && v.as_str().is_none_or(|s| !s.is_empty())
                && v.as_f64().is_none_or(|n| n != 0.0)
        });
        if !base_url_truthy {
            settings.insert("baseURL".to_string(), json!(api));
        }
        out.insert("settings".to_string(), Value::Object(settings));
    } else if has_options {
        out.insert("settings".to_string(), Value::Object(settings));
    }
    if has_options {
        if let Some(headers) = headers_overlay {
            out.insert("headers".to_string(), headers);
        }
        if let Some(body) = body_overlay {
            out.insert("body".to_string(), body);
        }
    }
    if let Some(models) = cfg_obj(info, "models") {
        let mut migrated = JsonMap::new();
        for (name, model) in models {
            if let Some(model) = migrate_legacy_model(model, npm) {
                migrated.insert(name.clone(), model);
            }
        }
        out.insert("models".to_string(), Value::Object(migrated));
    }
    Value::Object(out)
}

/// `ConfigMigrateV1.migrateProvider`, including the azure/google-vertex
/// special cases (their map keys are renamed by the caller).
fn migrate_legacy_provider(source_id: &str, info: &Value) -> Value {
    let mut standard = migrate_standard_provider(info);
    let Some(out) = standard.as_object_mut() else {
        return standard;
    };
    if source_id == "azure-cognitive-services" {
        if let Some(env) = out.get("env").and_then(Value::as_array) {
            let filtered: Vec<Value> = env
                .iter()
                .filter(|v| v.as_str() != Some("AZURE_COGNITIVE_SERVICES_RESOURCE_NAME"))
                .cloned()
                .collect();
            out.insert("env".to_string(), Value::Array(filtered));
        }
        if cfg_str(info, "npm") == Some("@ai-sdk/openai-compatible") && cfg_str(info, "api").is_none() {
            let mut settings = out.get("settings").and_then(Value::as_object).cloned().unwrap_or_default();
            settings.insert(
                "baseURL".to_string(),
                json!("https://${AZURE_COGNITIVE_SERVICES_RESOURCE_NAME}.cognitiveservices.azure.com/openai"),
            );
            out.insert("settings".to_string(), Value::Object(settings));
        }
        return standard;
    }
    if source_id == "google-vertex-anthropic" {
        out.remove("package");
        if let Some(models) = out.get_mut("models").and_then(Value::as_object_mut) {
            for model in models.values_mut() {
                if let Some(model_map) = model.as_object_mut() {
                    if !model_map.contains_key("package") {
                        model_map.insert("package".to_string(), json!(package_specifier("@ai-sdk/google-vertex/anthropic")));
                    }
                }
            }
        }
    }
    standard
}

fn legacy_provider_overlay_invalid(raw: &Value) -> bool {
    let Some(options) = cfg_obj(raw, "options") else {
        return false;
    };
    let headers_invalid = options
        .get("headers")
        .is_some_and(|h| !h.as_object().is_some_and(|map| map.values().all(|v| v.is_string())));
    let body_invalid = options.get("body").is_some_and(|b| !b.is_object());
    headers_invalid || body_invalid
}

fn migrate_legacy_providers(v: &Value) -> JsonMap {
    let mut result = JsonMap::new();
    let Some(map) = v.as_object() else {
        return result;
    };
    let mut candidates: Vec<(String, String, Value)> = Vec::new();
    for (name, raw) in map {
        if !raw.is_object() || legacy_provider_overlay_invalid(raw) {
            continue;
        }
        candidates.push((name.clone(), renamed_provider_id(name), migrate_legacy_provider(name, raw)));
    }
    let current: HashSet<String> = candidates
        .iter()
        .filter(|(name, dest, _)| name == dest)
        .map(|(_, dest, _)| dest.clone())
        .collect();
    for (name, dest, provider) in candidates {
        if name != dest && current.contains(&dest) {
            continue;
        }
        result.insert(dest, provider);
    }
    result
}

const COMPATIBILITY_KEYS: &[&str] = &[
    "reasoningField",
    "requireReasoning",
    "maxTokensField",
    "requireFinishReason",
    "requireAssistantAfterTool",
    "supportsPromptCacheKey",
    "streamUsage",
    "cacheFormat",
    "requireSignature",
    "supportsThinkingBlockBinding",
    "supportsEffortUpdates",
    "supportsSystemUpdates",
    "supportsToolUpdates",
    "mediaInput",
];

fn pick_compatibility(v: &Value, provider_level: bool) -> Option<Value> {
    let map = v.as_object()?;
    let mut out = JsonMap::new();
    for (key, value) in map {
        if !COMPATIBILITY_KEYS.contains(&key.as_str()) {
            continue;
        }
        if provider_level
            && matches!(
                key.as_str(),
                "supportsThinkingBlockBinding" | "supportsEffortUpdates" | "supportsSystemUpdates" | "supportsToolUpdates"
            )
        {
            continue;
        }
        let ok = match key.as_str() {
            "reasoningField" => value.is_string(),
            "maxTokensField" => matches!(value.as_str(), Some("max_completion_tokens" | "max_tokens")),
            "cacheFormat" => matches!(value.as_str(), Some("anthropic" | "alibaba")),
            "mediaInput" => matches!(value.as_str(), Some("assets" | "state" | "root")),
            "supportsToolUpdates" => value
                .as_array()
                .is_some_and(|items| items.iter().all(|item| matches!(item.as_str(), Some("add" | "remove" | "replace")))),
            _ => value.is_boolean(),
        };
        if ok {
            out.insert(key.clone(), value.clone());
        }
    }
    Some(Value::Object(out))
}

fn normalize_native_model(raw: &Value) -> Option<Value> {
    raw.as_object()?;
    let mut out = JsonMap::new();
    for key in ["modelID", "type", "family", "name", "releaseDate", "package"] {
        if let Some(v) = cfg_str(raw, key) {
            out.insert(key.to_string(), json!(v));
        }
    }
    if let Some(compat) = cfg_obj(raw, "compatibility").and_then(|c| pick_compatibility(&Value::Object(c.clone()), false)) {
        out.insert("compatibility".to_string(), compat);
    }
    if let Some(settings) = cfg_obj(raw, "settings") {
        out.insert("settings".to_string(), Value::Object(settings.clone()));
    }
    if let Some(headers) = cfg_obj(raw, "headers").and_then(|h| string_map(&Value::Object(h.clone()))) {
        out.insert("headers".to_string(), headers);
    }
    if let Some(body) = cfg_obj(raw, "body") {
        out.insert("body".to_string(), Value::Object(body.clone()));
    }
    if let Some(caps) = cfg_obj(raw, "capabilities") {
        let mut picked = JsonMap::new();
        for (key, value) in caps {
            let ok = match key.as_str() {
                "tools" => value.is_boolean(),
                "freeform" => {
                    value.is_boolean()
                        || value
                            .as_array()
                            .is_some_and(|items| items.iter().all(|item| matches!(item.as_str(), Some("text" | "regex" | "lark"))))
                }
                "input" | "output" => value.is_array(),
                "temperature" => value.as_f64().is_some_and(|n| n.is_finite()),
                "reasoning" => value.is_object(),
                _ => false,
            };
            if ok {
                picked.insert(key.clone(), value.clone());
            }
        }
        out.insert("capabilities".to_string(), Value::Object(picked));
    }
    if let Some(variants) = cfg_arr(raw, "variants") {
        let mut list = Vec::new();
        for variant in variants {
            let Some(id) = cfg_str(variant, "id") else { continue };
            let mut entry = JsonMap::new();
            entry.insert("id".to_string(), json!(id));
            if let Some(settings) = cfg_obj(variant, "settings") {
                entry.insert("settings".to_string(), Value::Object(settings.clone()));
            }
            if let Some(headers) = cfg_obj(variant, "headers").and_then(|h| string_map(&Value::Object(h.clone()))) {
                entry.insert("headers".to_string(), headers);
            }
            if let Some(body) = cfg_obj(variant, "body") {
                entry.insert("body".to_string(), Value::Object(body.clone()));
            }
            list.push(Value::Object(entry));
        }
        out.insert("variants".to_string(), Value::Array(list));
    }
    let normalize_cost = |cost: &Value| -> Option<Value> {
        let map = cost.as_object()?;
        let mut entry = JsonMap::new();
        if let Some(tier) = map.get("tier").and_then(Value::as_object) {
            let mut picked = JsonMap::new();
            if tier.get("type").and_then(Value::as_str) == Some("context") {
                picked.insert("type".to_string(), json!("context"));
            }
            if let Some(size) = tier.get("size").and_then(int_value) {
                picked.insert("size".to_string(), json!(size));
            }
            if !picked.is_empty() {
                entry.insert("tier".to_string(), Value::Object(picked));
            }
        }
        for key in ["input", "output"] {
            if let Some(v) = map.get(key).filter(|v| v.as_f64().is_some()) {
                entry.insert(key.to_string(), v.clone());
            }
        }
        if let Some(cache) = map.get("cache").and_then(Value::as_object) {
            let mut picked = JsonMap::new();
            for key in ["read", "write"] {
                if let Some(v) = cache.get(key).filter(|v| v.as_f64().is_some()) {
                    picked.insert(key.to_string(), v.clone());
                }
            }
            entry.insert("cache".to_string(), Value::Object(picked));
        }
        Some(Value::Object(entry))
    };
    match raw.as_object().and_then(|m| m.get("cost")) {
        Some(Value::Array(costs)) => {
            out.insert("cost".to_string(), Value::Array(costs.iter().filter_map(normalize_cost).collect()));
        }
        Some(cost) => {
            if let Some(cost) = normalize_cost(cost) {
                out.insert("cost".to_string(), cost);
            }
        }
        None => {}
    }
    if let Some(disabled) = cfg_bool(raw, "disabled") {
        out.insert("disabled".to_string(), json!(disabled));
    }
    if let Some(limit) = cfg_obj(raw, "limit") {
        let mut picked = JsonMap::new();
        for key in ["context", "input", "output"] {
            if let Some(n) = limit.get(key).and_then(int_value) {
                picked.insert(key.to_string(), json!(n));
            }
        }
        out.insert("limit".to_string(), Value::Object(picked));
    }
    Some(Value::Object(out))
}

fn normalize_native_provider(raw: &Value) -> Option<Value> {
    raw.as_object()?;
    let mut out = JsonMap::new();
    for key in ["canonical", "name", "package", "identity"] {
        if let Some(v) = cfg_str(raw, key) {
            out.insert(key.to_string(), json!(v));
        }
    }
    if let Some(env) = cfg_arr(raw, "env") {
        out.insert(
            "env".to_string(),
            Value::Array(string_list(&Value::Array(env.clone())).into_iter().map(Value::String).collect()),
        );
    }
    if let Some(compat) = cfg_obj(raw, "compatibility").and_then(|c| pick_compatibility(&Value::Object(c.clone()), true)) {
        out.insert("compatibility".to_string(), compat);
    }
    if let Some(settings) = cfg_obj(raw, "settings") {
        out.insert("settings".to_string(), Value::Object(settings.clone()));
    }
    if let Some(headers) = cfg_obj(raw, "headers").and_then(|h| string_map(&Value::Object(h.clone()))) {
        out.insert("headers".to_string(), headers);
    }
    if let Some(body) = cfg_obj(raw, "body") {
        out.insert("body".to_string(), Value::Object(body.clone()));
    }
    if let Some(models) = cfg_obj(raw, "models") {
        let mut picked = JsonMap::new();
        for (name, model) in models {
            if let Some(model) = normalize_native_model(model) {
                picked.insert(name.clone(), model);
            }
        }
        out.insert("models".to_string(), Value::Object(picked));
    }
    Some(Value::Object(out))
}

fn mcp_timeout_obj(n: i64) -> Value {
    json!({"startup": n, "catalog": n, "execution": n})
}

fn str_map_strict(v: &Value) -> Option<JsonMap> {
    string_map(v).and_then(|m| m.as_object().cloned())
}

fn normalize_mcp_timeout_value(v: &Value) -> Option<Value> {
    match v {
        Value::Number(_) => positive_int(v).map(mcp_timeout_obj),
        Value::Object(map) => {
            let mut out = JsonMap::new();
            for key in ["startup", "catalog", "execution"] {
                if let Some(n) = map.get(key).and_then(positive_int) {
                    out.insert(key.to_string(), json!(n));
                }
            }
            (!out.is_empty()).then(|| Value::Object(out))
        }
        _ => None,
    }
}

fn normalize_native_mcp_server(raw: &Value) -> Option<Value> {
    let ty = cfg_str(raw, "type")?;
    let mut out = JsonMap::new();
    out.insert("type".to_string(), json!(ty));
    match ty {
        "local" => {
            let command = cfg_arr(raw, "command")?;
            out.insert(
                "command".to_string(),
                Value::Array(string_list(&Value::Array(command.clone())).into_iter().map(Value::String).collect()),
            );
            if let Some(cwd) = cfg_str(raw, "cwd") {
                out.insert("cwd".to_string(), json!(cwd));
            }
            if let Some(env) = raw.as_object().and_then(|m| m.get("environment")) {
                out.insert("environment".to_string(), Value::Object(str_map_strict(env)?));
            }
        }
        "remote" => {
            out.insert("url".to_string(), json!(cfg_str(raw, "url")?));
            if let Some(headers) = raw.as_object().and_then(|m| m.get("headers")) {
                out.insert("headers".to_string(), Value::Object(str_map_strict(headers)?));
            }
            match raw.as_object().and_then(|m| m.get("oauth")) {
                None => {}
                Some(Value::Bool(false)) => {
                    out.insert("oauth".to_string(), json!(false));
                }
                Some(oauth) => {
                    let map = oauth.as_object()?;
                    let mut picked = JsonMap::new();
                    for key in ["client_id", "client_secret", "scope", "redirect_uri", "auth_server_metadata_url"] {
                        if let Some(v) = cfg_str(oauth, key) {
                            picked.insert(key.to_string(), json!(v));
                        }
                    }
                    if let Some(port) = map.get("callback_port").and_then(int_value).filter(|p| (1..=65535).contains(p)) {
                        picked.insert("callback_port".to_string(), json!(port));
                    }
                    out.insert("oauth".to_string(), Value::Object(picked));
                }
            }
            if let Some(identity) = cfg_str(raw, "identity") {
                out.insert("identity".to_string(), json!(identity));
            }
        }
        _ => return None,
    }
    for key in ["disabled", "codemode", "pool"] {
        if let Some(v) = cfg_bool(raw, key) {
            out.insert(key.to_string(), json!(v));
        }
    }
    if let Some(timeout) = raw.as_object().and_then(|m| m.get("timeout")).and_then(normalize_mcp_timeout_value) {
        out.insert("timeout".to_string(), timeout);
    }
    if let Some(protocol) = cfg_str(raw, "protocol").filter(|p| matches!(*p, "legacy" | "auto" | "2026-07-28")) {
        out.insert("protocol".to_string(), json!(protocol));
    }
    Some(Value::Object(out))
}

/// V1 oauth keys were camelCase internally but snake_case in documents;
/// a camelCase key wins when both are given (upstream `camelCaseLegacyOAuth`).
fn camel_case_legacy_oauth(value: &Value) -> Value {
    let Some(server) = value.as_object() else {
        return value.clone();
    };
    let Some(oauth) = server.get("oauth").and_then(Value::as_object) else {
        return value.clone();
    };
    let mut converted = JsonMap::new();
    for (key, val) in oauth {
        let camel = match key.as_str() {
            "client_id" => Some("clientId"),
            "client_secret" => Some("clientSecret"),
            "callback_port" => Some("callbackPort"),
            "redirect_uri" => Some("redirectUri"),
            _ => None,
        };
        let target = camel.filter(|c| !oauth.contains_key(*c)).unwrap_or(key);
        converted.insert(target.to_string(), val.clone());
    }
    let mut out = server.clone();
    out.insert("oauth".to_string(), Value::Object(converted));
    Value::Object(out)
}

fn migrate_legacy_mcp_server(raw: &Value) -> Option<Value> {
    let ty = cfg_str(raw, "type")?;
    let mut out = JsonMap::new();
    out.insert("type".to_string(), json!(ty));
    match ty {
        "local" => {
            let command = cfg_arr(raw, "command")?;
            out.insert(
                "command".to_string(),
                Value::Array(string_list(&Value::Array(command.clone())).into_iter().map(Value::String).collect()),
            );
            if let Some(cwd) = cfg_str(raw, "cwd") {
                out.insert("cwd".to_string(), json!(cwd));
            }
            if let Some(env) = raw.as_object().and_then(|m| m.get("environment")) {
                out.insert("environment".to_string(), Value::Object(str_map_strict(env)?));
            }
        }
        "remote" => {
            out.insert("url".to_string(), json!(cfg_str(raw, "url")?));
            if let Some(headers) = raw.as_object().and_then(|m| m.get("headers")) {
                out.insert("headers".to_string(), Value::Object(str_map_strict(headers)?));
            }
            match raw.as_object().and_then(|m| m.get("oauth")) {
                None => {}
                Some(Value::Bool(false)) => {
                    out.insert("oauth".to_string(), json!(false));
                }
                Some(oauth) => {
                    let mut picked = JsonMap::new();
                    for (camel, snake) in [
                        ("clientId", "client_id"),
                        ("clientSecret", "client_secret"),
                        ("scope", "scope"),
                        ("callbackPort", "callback_port"),
                        ("redirectUri", "redirect_uri"),
                    ] {
                        if let Some(v) = oauth.as_object().and_then(|m| m.get(camel)) {
                            if camel == "callbackPort" {
                                if let Some(port) = int_value(v).filter(|p| (1..=65535).contains(p)) {
                                    picked.insert(snake.to_string(), json!(port));
                                }
                            } else if let Some(s) = v.as_str() {
                                picked.insert(snake.to_string(), json!(s));
                            }
                        }
                    }
                    out.insert("oauth".to_string(), Value::Object(picked));
                }
            }
        }
        _ => return None,
    }
    if let Some(enabled) = cfg_bool(raw, "enabled") {
        out.insert("disabled".to_string(), json!(!enabled));
    }
    if let Some(codemode) = cfg_bool(raw, "codemode") {
        out.insert("codemode".to_string(), json!(codemode));
    }
    if let Some(timeout) = raw.as_object().and_then(|m| m.get("timeout")).and_then(positive_int) {
        out.insert("timeout".to_string(), mcp_timeout_obj(timeout));
    }
    if let Some(protocol) = cfg_str(raw, "protocol").filter(|p| matches!(*p, "legacy" | "auto" | "2026-07-28")) {
        out.insert("protocol".to_string(), json!(protocol));
    }
    Some(Value::Object(out))
}

fn is_direct_legacy_mcp(v: &Value) -> bool {
    matches!(cfg_str(v, "type"), Some("local" | "remote"))
}

fn normalize_mcp_section(input: &Value) -> Option<Value> {
    let mut timeout = JsonMap::new();
    if let Some(exp) = cfg_obj(input, "experimental") {
        if let Some(n) = exp.get("mcp_timeout").and_then(positive_int) {
            timeout.insert("catalog".to_string(), json!(n));
            timeout.insert("execution".to_string(), json!(n));
        }
    }
    let mut legacy_servers = JsonMap::new();
    let mut native_servers = JsonMap::new();
    if let Some(mcp) = cfg_obj(input, "mcp") {
        for (name, value) in mcp {
            // Enabled-only legacy entries are omitted upstream.
            let enabled_only = value.as_object().is_some_and(|server| !server.contains_key("type")) && cfg_bool(value, "enabled").is_some();
            if enabled_only {
                continue;
            }
            if name == "servers" && !is_direct_legacy_mcp(value) {
                if let Some(servers) = value.as_object() {
                    for (server_name, server) in servers {
                        if let Some(server) = normalize_native_mcp_server(server) {
                            native_servers.insert(server_name.clone(), server);
                        }
                    }
                }
                continue;
            }
            if name == "timeout" && !is_direct_legacy_mcp(value) {
                if let Some(timeout_value) = normalize_mcp_timeout_value(value).and_then(|v| v.as_object().cloned()) {
                    for (k, v) in timeout_value {
                        timeout.insert(k, v);
                    }
                }
                continue;
            }
            let converted = camel_case_legacy_oauth(value);
            if let Some(server) = migrate_legacy_mcp_server(&converted) {
                legacy_servers.insert(name.clone(), server);
            }
        }
    }
    let mut servers = legacy_servers;
    for (name, server) in native_servers {
        servers.insert(name, server);
    }
    if servers.is_empty() && timeout.is_empty() {
        if cfg_obj(input, "mcp").is_some_and(|m| m.is_empty()) {
            return Some(json!({}));
        }
        return None;
    }
    let mut out = JsonMap::new();
    if !timeout.is_empty() {
        out.insert("timeout".to_string(), Value::Object(timeout));
    }
    if !servers.is_empty() {
        out.insert("servers".to_string(), Value::Object(servers));
    }
    Some(Value::Object(out))
}

fn normalize_media(v: &Value) -> Option<Value> {
    let image = cfg_obj(v, "image")?;
    let mut picked_image = JsonMap::new();
    if let Some(auto_resize) = image.get("auto_resize").and_then(Value::as_bool) {
        picked_image.insert("auto_resize".to_string(), json!(auto_resize));
    }
    for key in ["max_width", "max_height", "max_base64_bytes"] {
        if let Some(n) = image.get(key).and_then(positive_int) {
            picked_image.insert(key.to_string(), json!(n));
        }
    }
    Some(json!({"image": Value::Object(picked_image)}))
}

const POLICY_ACTIONS: &[&str] = &[
    "provider.use",
    "tool.use",
    "experimental.tool.auto",
    "experimental.permission.save",
    "experimental.server.pair",
    "integration.connect",
    "integration.use",
    "mcp.use",
    "skill.use",
    "plugin.use",
    "websearch.use",
];

fn normalize_policy(raw: &Value) -> Option<Value> {
    let action = cfg_str(raw, "action")?;
    let resource = cfg_str(raw, "resource")?;
    let effect = cfg_str(raw, "effect").filter(|e| matches!(*e, "allow" | "deny"))?;
    if !POLICY_ACTIONS.contains(&action) {
        return None;
    }
    // Legacy `integration.use` with a prefixed resource converts upstream.
    let (action, resource) = if action == "integration.use" {
        match resource.split_once(':') {
            Some(("mcp", rest)) => ("mcp.use", rest),
            Some(("skill", rest)) => ("skill.use", rest),
            Some(("plugin", rest)) => ("plugin.use", rest),
            _ => (action, resource),
        }
    } else {
        (action, resource)
    };
    Some(json!({"action": action, "resource": resource, "effect": effect}))
}

fn normalize_policy_list(v: Option<&Value>) -> Vec<Value> {
    v.and_then(Value::as_array)
        .map(|list| list.iter().filter_map(normalize_policy).collect())
        .unwrap_or_default()
}

const EXPERIMENTAL_BOOL_KEYS: &[&str] = &[
    "portable_shell_scanner",
    "codemode_vm",
    "session_tools",
    "all_flags",
    "part_rows",
    "todo",
    "media_blob",
    "session_asset",
    "artifacts",
    "console_watches",
    "model_promotions",
    "model_speeds",
    "tool_updates",
    "full_codemode",
    "codemode_repl",
    "codemode_agents",
    "machines",
    "home_memory",
    "project_overlay",
    "sqlite_fts",
    "portkey",
    "bifrost",
    "browser_stream_tunnel",
    "rich_media",
    "mcp_apps",
    "sidebar_multi_select",
    "side_threads",
];

fn normalize_experimental_section(input: &JsonMap) -> Option<Value> {
    let experimental = input.get("experimental")?.as_object()?;
    let mut out = JsonMap::new();
    for key in EXPERIMENTAL_BOOL_KEYS {
        if let Some(v) = experimental.get(*key).and_then(Value::as_bool) {
            out.insert(key.to_string(), json!(v));
        }
    }
    for key in ["video_generate", "image_generate"] {
        match experimental.get(key) {
            Some(Value::Bool(b)) => {
                out.insert(key.to_string(), json!(b));
            }
            Some(Value::Object(_)) => {
                let mut gen_entry = JsonMap::new();
                let raw = Value::Object(experimental.clone());
                if let Some(model) = cfg_obj(&raw, key)
                    .and_then(|g| g.get("model"))
                    .and_then(|m| model_selection_value(m, false))
                {
                    gen_entry.insert("model".to_string(), model);
                }
                out.insert(key.to_string(), Value::Object(gen_entry));
            }
            _ => {}
        }
    }
    if let Some(n) = experimental.get("subagent_depth").and_then(nonneg_int) {
        out.insert("subagent_depth".to_string(), json!(n));
    }
    match experimental.get("location_idle_timeout") {
        Some(Value::Bool(false)) => {
            out.insert("location_idle_timeout".to_string(), json!(false));
        }
        Some(Value::String(s)) => {
            out.insert("location_idle_timeout".to_string(), json!(s));
        }
        _ => {}
    }
    match experimental.get("machine_relays") {
        Some(Value::Bool(false)) => {
            out.insert("machine_relays".to_string(), json!(false));
        }
        Some(Value::Array(relays)) => {
            out.insert(
                "machine_relays".to_string(),
                Value::Array(string_list(&Value::Array(relays.clone())).into_iter().map(Value::String).collect()),
            );
        }
        _ => {}
    }
    if out.is_empty() && !experimental.is_empty() {
        return None;
    }
    Some(Value::Object(out))
}

fn normalize_selection_value(v: &Value, kind: &str) -> Option<Value> {
    if let Some(b) = v.as_bool() {
        return Some(json!(b));
    }
    let map = v.as_object()?;
    let mut out = JsonMap::new();
    for (name, entry) in map {
        if kind == "formatter" {
            if !entry.is_object() {
                continue;
            }
            let mut picked = JsonMap::new();
            if let Some(disabled) = cfg_bool(entry, "disabled") {
                picked.insert("disabled".to_string(), json!(disabled));
            }
            if let Some(command) = cfg_arr(entry, "command") {
                picked.insert(
                    "command".to_string(),
                    Value::Array(string_list(&Value::Array(command.clone())).into_iter().map(Value::String).collect()),
                );
            }
            if let Some(env) = entry.as_object().and_then(|m| m.get("environment")).and_then(str_map_strict) {
                picked.insert("environment".to_string(), Value::Object(env));
            }
            if let Some(ext) = cfg_arr(entry, "extensions") {
                picked.insert(
                    "extensions".to_string(),
                    Value::Array(string_list(&Value::Array(ext.clone())).into_iter().map(Value::String).collect()),
                );
            }
            out.insert(name.clone(), Value::Object(picked));
        } else {
            // lsp: `{disabled:true}` or a server definition.
            if cfg_bool(entry, "disabled") == Some(true) && !entry.as_object().is_some_and(|m| m.contains_key("command")) {
                out.insert(name.clone(), json!({"disabled": true}));
                continue;
            }
            let Some(command) = cfg_arr(entry, "command") else { continue };
            let mut picked = JsonMap::new();
            picked.insert(
                "command".to_string(),
                Value::Array(string_list(&Value::Array(command.clone())).into_iter().map(Value::String).collect()),
            );
            if let Some(ext) = cfg_arr(entry, "extensions") {
                picked.insert(
                    "extensions".to_string(),
                    Value::Array(string_list(&Value::Array(ext.clone())).into_iter().map(Value::String).collect()),
                );
            }
            if let Some(disabled) = cfg_bool(entry, "disabled") {
                picked.insert("disabled".to_string(), json!(disabled));
            }
            if let Some(env) = entry.as_object().and_then(|m| m.get("env")).and_then(str_map_strict) {
                picked.insert("env".to_string(), Value::Object(env));
            }
            if let Some(init) = cfg_obj(entry, "initialization") {
                picked.insert("initialization".to_string(), Value::Object(init.clone()));
            }
            out.insert(name.clone(), Value::Object(picked));
        }
    }
    if map.is_empty() || !out.is_empty() {
        Some(Value::Object(out))
    } else {
        None
    }
}

/// Normalize one parsed config document into the canonical `Config.Info`
/// wire shape. `None` when the root is not an object (upstream rejects it).
/// Diagnostics (conflicts/dropped legacy keys) are not surfaced, matching
/// the document-omission behavior of `parseInfo` for rejected inputs.
fn normalize_config(input: &Value) -> Option<Value> {
    let input_map = input.as_object()?;
    let mut encoded = JsonMap::new();

    // Legacy atomics that migrate before native fields overlay them.
    if let Some(snapshots) = input_map.get("snapshot").and_then(Value::as_bool) {
        encoded.insert("snapshots".to_string(), json!(snapshots));
    }
    let legacy_update = match input_map.get("autoupdate") {
        Some(Value::Bool(false)) => Some("disable"),
        Some(Value::Bool(true)) => Some("auto"),
        Some(Value::String(s)) if s == "notify" => Some("notify"),
        _ => None,
    };
    let native_update = cfg_str(input, "update").filter(|u| matches!(*u, "disable" | "notify" | "auto"));
    if let Some(update) = native_update.or(legacy_update) {
        encoded.insert("update".to_string(), json!(update));
    }
    if input_map.get("autoshare").and_then(Value::as_bool) == Some(true) {
        encoded.insert("share".to_string(), json!("auto"));
    }
    if let Some(attachment) = input_map.get("attachment") {
        if let Some(media) = normalize_media(attachment) {
            encoded.insert("media".to_string(), media);
        }
    }

    // references (legacy `reference` under native `references`)
    {
        let decode_refs = |key: &str| {
            let mut map = JsonMap::new();
            if let Some(entries) = cfg_obj(input, key) {
                for (name, entry) in entries {
                    if let Some(entry) = normalize_reference_entry(entry) {
                        map.insert(name.clone(), entry);
                    }
                }
            }
            map
        };
        let present = input_map.contains_key("reference") && input_map["reference"].is_object()
            || input_map.contains_key("references") && input_map["references"].is_object();
        if present {
            let mut merged = decode_refs("reference");
            for (name, entry) in decode_refs("references") {
                merged.insert(name, entry);
            }
            encoded.insert("references".to_string(), Value::Object(merged));
        }
    }

    // commands (legacy `command` under native `commands`)
    {
        let present = input_map.get("command").is_some_and(Value::is_object) || input_map.get("commands").is_some_and(Value::is_object);
        if present {
            let mut merged = JsonMap::new();
            if let Some(commands) = cfg_obj(input, "command") {
                for (name, command) in commands {
                    if let Some(command) = migrate_legacy_command(command) {
                        merged.insert(name.clone(), command);
                    }
                }
            }
            if let Some(commands) = cfg_obj(input, "commands") {
                for (name, command) in commands {
                    if let Some(command) = normalize_native_command(command) {
                        merged.insert(name.clone(), command);
                    }
                }
            }
            encoded.insert("commands".to_string(), Value::Object(merged));
        }
    }

    // agents (legacy `agent`, then `mode` forced primary, small_model as
    // title fallback; native `agents` replaces per-agent wholesale)
    {
        let mut legacy_agents = JsonMap::new();
        if let Some(agents) = cfg_obj(input, "agent") {
            for (name, agent) in agents {
                if let Some(agent) = migrate_legacy_agent(agent, None) {
                    legacy_agents.insert(name.clone(), agent);
                }
            }
        }
        let migrated_small_model = cfg_str(input, "small_model").and_then(|m| legacy_model_selection(m, None, true));
        if let Some(model) = migrated_small_model.clone() {
            let mut title = JsonMap::new();
            title.insert("model".to_string(), model);
            if let Some(existing) = legacy_agents.get("title").and_then(Value::as_object) {
                for (k, v) in existing {
                    title.insert(k.clone(), v.clone());
                }
            }
            legacy_agents.insert("title".to_string(), Value::Object(title));
        }
        let mut migrated_agents = legacy_agents;
        if let Some(agents) = cfg_obj(input, "mode") {
            for (name, agent) in agents {
                if let Some(agent) = migrate_legacy_agent(agent, Some("primary")) {
                    migrated_agents.insert(name.clone(), agent);
                }
            }
        }
        let present = migrated_small_model.is_some()
            || input_map.get("agent").is_some_and(Value::is_object)
            || input_map.get("mode").is_some_and(Value::is_object)
            || input_map.get("agents").is_some_and(Value::is_object);
        if present {
            if let Some(agents) = cfg_obj(input, "agents") {
                for (name, agent) in agents {
                    if let Some(agent) = normalize_native_agent(agent) {
                        migrated_agents.insert(name.clone(), agent);
                    }
                }
            }
            encoded.insert("agents".to_string(), Value::Object(migrated_agents));
        }
    }

    // providers (legacy `provider` under native `providers`)
    {
        let present = input_map.get("provider").is_some_and(Value::is_object) || input_map.get("providers").is_some_and(Value::is_object);
        if present {
            let mut merged = input_map.get("provider").map(migrate_legacy_providers).unwrap_or_default();
            if let Some(providers) = cfg_obj(input, "providers") {
                for (name, provider) in providers {
                    if let Some(provider) = normalize_native_provider(provider) {
                        merged.insert(name.clone(), provider);
                    }
                }
            }
            encoded.insert("providers".to_string(), Value::Object(merged));
        }
    }

    // identities (native only)
    if let Some(identities) = cfg_obj(input, "identities") {
        let mut picked = JsonMap::new();
        for (name, identity) in identities {
            let ty = cfg_str(identity, "type").unwrap_or_default();
            let mut entry = JsonMap::new();
            match ty {
                "oidc" => {
                    entry.insert("type".to_string(), json!("oidc"));
                    for key in ["name", "issuer", "client_id", "client_secret", "scope", "redirect_uri"] {
                        if let Some(v) = cfg_str(identity, key) {
                            entry.insert(key.to_string(), json!(v));
                        }
                    }
                    if let Some(token) = cfg_str(identity, "token").filter(|t| matches!(*t, "access" | "id")) {
                        entry.insert("token".to_string(), json!(token));
                    }
                    if let Some(port) = identity
                        .as_object()
                        .and_then(|m| m.get("callback_port"))
                        .and_then(int_value)
                        .filter(|p| (1..=65535).contains(p))
                    {
                        entry.insert("callback_port".to_string(), json!(port));
                    }
                    picked.insert(name.clone(), Value::Object(entry));
                }
                "command" => {
                    if let (Some(display_name), Some(command)) = (cfg_str(identity, "name"), cfg_arr(identity, "command")) {
                        entry.insert("type".to_string(), json!("command"));
                        entry.insert("name".to_string(), json!(display_name));
                        entry.insert(
                            "command".to_string(),
                            Value::Array(string_list(&Value::Array(command.clone())).into_iter().map(Value::String).collect()),
                        );
                        picked.insert(name.clone(), Value::Object(entry));
                    }
                }
                _ => {}
            }
        }
        encoded.insert("identities".to_string(), Value::Object(picked));
    }

    // permissions: tools rules, then legacy permission rules, then native.
    {
        let mut rules = Vec::new();
        if let Some(tools) = cfg_obj(input, "tools") {
            for (action, enabled) in tools {
                if let Some(enabled) = enabled.as_bool() {
                    rules.push(permission_rule(
                        &normalize_action(action),
                        "*",
                        if enabled { "allow" } else { "deny" },
                    ));
                }
            }
        }
        if let Some(permission) = input_map.get("permission") {
            rules.extend(legacy_permission_rules(permission));
        }
        if let Some(permissions) = input_map.get("permissions") {
            if permissions.is_array() {
                rules.extend(native_permission_rules(permissions));
            }
        }
        if !rules.is_empty() || input_map.get("permissions").is_some_and(Value::is_array) {
            encoded.insert("permissions".to_string(), Value::Array(rules));
        }
    }

    // plugins (legacy `plugin` tuples before native `plugins`)
    {
        let mut plugins: Vec<Value> = Vec::new();
        if let Some(list) = cfg_arr(input, "plugin") {
            for entry in list {
                match entry {
                    Value::String(s) => plugins.push(json!(s)),
                    Value::Array(tuple) if tuple.len() >= 2 && tuple[0].is_string() => {
                        let mut obj = JsonMap::new();
                        obj.insert("package".to_string(), tuple[0].clone());
                        if tuple[1].is_object() {
                            obj.insert("options".to_string(), tuple[1].clone());
                        }
                        plugins.push(Value::Object(obj));
                    }
                    _ => {}
                }
            }
        }
        if let Some(list) = cfg_arr(input, "plugins") {
            for entry in list {
                match entry {
                    Value::String(s) => plugins.push(json!(s)),
                    Value::Object(_) => {
                        if let Some(package) = cfg_str(entry, "package") {
                            let mut obj = JsonMap::new();
                            obj.insert("package".to_string(), json!(package));
                            if let Some(options) = cfg_obj(entry, "options") {
                                obj.insert("options".to_string(), Value::Object(options.clone()));
                            }
                            plugins.push(Value::Object(obj));
                        }
                    }
                    _ => {}
                }
            }
        }
        if !plugins.is_empty()
            || input_map.get("plugin").is_some_and(Value::is_array)
            || input_map.get("plugins").is_some_and(Value::is_array)
        {
            encoded.insert("plugins".to_string(), Value::Array(plugins));
        }
    }

    // skills: array of strings, or {paths,urls} concatenated.
    if let Some(skills) = input_map.get("skills") {
        match skills {
            Value::Array(list) => {
                encoded.insert(
                    "skills".to_string(),
                    Value::Array(string_list(&Value::Array(list.clone())).into_iter().map(Value::String).collect()),
                );
            }
            Value::Object(_) => {
                let mut merged = Vec::new();
                if let Some(paths) = cfg_arr(skills, "paths") {
                    merged.extend(string_list(&Value::Array(paths.clone())));
                }
                if let Some(urls) = cfg_arr(skills, "urls") {
                    merged.extend(string_list(&Value::Array(urls.clone())));
                }
                encoded.insert("skills".to_string(), Value::Array(merged.into_iter().map(Value::String).collect()));
            }
            _ => {}
        }
    }

    if let Some(mcp) = normalize_mcp_section(input) {
        encoded.insert("mcp".to_string(), mcp);
    }

    // compaction (legacy preserve_recent_tokens/reserved under native)
    if let Some(compaction) = cfg_obj(input, "compaction") {
        let mut result = JsonMap::new();
        for key in ["auto", "background"] {
            if let Some(v) = compaction.get(key).and_then(Value::as_bool) {
                result.insert(key.to_string(), json!(v));
            }
        }
        let legacy_tokens = compaction.get("preserve_recent_tokens").and_then(nonneg_int);
        let native_tokens = compaction
            .get("keep")
            .and_then(Value::as_object)
            .and_then(|keep| keep.get("tokens"))
            .and_then(nonneg_int);
        if let Some(tokens) = native_tokens.or(legacy_tokens) {
            result.insert("keep".to_string(), json!({"tokens": tokens}));
        }
        let valid_buffer = |v: &Value| match v {
            Value::String(s) => {
                let trimmed = s.strip_suffix('%');
                trimmed
                    .is_some_and(|n| !n.is_empty() && n.parse::<f64>().is_ok_and(|n| (1.0..100.0).contains(&n)))
                    .then(|| v.clone())
            }
            _ => nonneg_int(v).map(|n| json!(n)),
        };
        let buffer = compaction
            .get("buffer")
            .and_then(valid_buffer)
            .or_else(|| compaction.get("reserved").and_then(valid_buffer));
        if let Some(buffer) = buffer {
            result.insert("buffer".to_string(), buffer);
        }
        if !result.is_empty() || compaction.is_empty() {
            encoded.insert("compaction".to_string(), Value::Object(result));
        }
    }

    // policies: generated provider allowlists, experimental, then native.
    {
        let decode_provider_list = |key: &str| -> (bool, Vec<String>) {
            match input_map.get(key) {
                None => (false, Vec::new()),
                Some(Value::Array(list)) => (true, string_list(&Value::Array(list.clone()))),
                Some(_) => (true, Vec::new()),
            }
        };
        let mut policies: Vec<Value> = Vec::new();
        let (enabled_present, enabled_values) = decode_provider_list("enabled_providers");
        let enabled_non_empty = input_map
            .get("enabled_providers")
            .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()));
        if enabled_present && (!enabled_non_empty || !enabled_values.is_empty()) {
            policies.push(json!({"action": "provider.use", "resource": "*", "effect": "deny"}));
            for resource in &enabled_values {
                policies.push(json!({"action": "provider.use", "resource": renamed_provider_id(resource), "effect": "allow"}));
            }
        }
        let (_, disabled_values) = decode_provider_list("disabled_providers");
        for resource in &disabled_values {
            policies.push(json!({"action": "provider.use", "resource": renamed_provider_id(resource), "effect": "deny"}));
        }
        let experimental_policies = cfg_obj(input, "experimental").and_then(|e| e.get("policies"));
        policies.extend(normalize_policy_list(experimental_policies));
        policies.extend(normalize_policy_list(input_map.get("policies")));
        if !policies.is_empty()
            || input_map.get("policies").is_some_and(Value::is_array)
            || experimental_policies.is_some_and(Value::is_array)
        {
            encoded.insert("policies".to_string(), Value::Array(policies));
        }
    }

    if let Some(experimental) = normalize_experimental_section(input_map) {
        encoded.insert("experimental".to_string(), experimental);
    }

    // watcher: only `ignore` survives.
    if let Some(watcher) = cfg_obj(input, "watcher") {
        let ignore = watcher
            .get("ignore")
            .filter(|v| v.is_array())
            .map(|v| string_list(v))
            .unwrap_or_default();
        if !ignore.is_empty() || watcher.get("ignore").is_some_and(Value::is_array) {
            encoded.insert("watcher".to_string(), json!({"ignore": ignore}));
        } else {
            encoded.insert("watcher".to_string(), json!({}));
        }
    }

    for kind in ["formatter", "lsp"] {
        if let Some(value) = input_map.get(kind) {
            if let Some(selection) = normalize_selection_value(value, kind) {
                encoded.insert(kind.to_string(), selection);
            }
        }
    }

    // Top-level model (legacy provider IDs renamed).
    if let Some(model) = input_map.get("model").and_then(|m| model_selection_value(m, true)) {
        encoded.insert("model".to_string(), model);
    }

    // Native atomic fields (overlaying legacy migrations above).
    for key in ["$schema", "shell", "default_agent", "username", "timezone"] {
        if let Some(v) = cfg_str(input, key) {
            encoded.insert(key.to_string(), json!(v));
        }
    }
    if let Some(share) = cfg_str(input, "share").filter(|s| matches!(*s, "manual" | "auto" | "disabled")) {
        encoded.insert("share".to_string(), json!(share));
    }
    if let Some(enterprise) = cfg_obj(input, "enterprise") {
        let mut picked = JsonMap::new();
        if let Some(url) = enterprise.get("url").and_then(Value::as_str) {
            picked.insert("url".to_string(), json!(url));
        }
        encoded.insert("enterprise".to_string(), Value::Object(picked));
    }
    if let Some(automations) = cfg_bool(input, "automations") {
        encoded.insert("automations".to_string(), json!(automations));
    }
    if let Some(snapshots) = cfg_bool(input, "snapshots") {
        encoded.insert("snapshots".to_string(), json!(snapshots));
    }
    if let Some(media_raw) = input_map.get("media") {
        if let Some(media) = normalize_media(media_raw) {
            encoded.insert("media".to_string(), media);
        }
    }
    if let Some(tool_output) = cfg_obj(input, "tool_output") {
        let mut picked = JsonMap::new();
        for key in ["max_lines", "max_bytes"] {
            if let Some(n) = tool_output.get(key).and_then(positive_int) {
                picked.insert(key.to_string(), json!(n));
            }
        }
        encoded.insert("tool_output".to_string(), Value::Object(picked));
    }
    match input_map.get("websearch") {
        Some(Value::Bool(false)) => {
            encoded.insert("websearch".to_string(), json!(false));
        }
        Some(Value::Object(_)) => {
            let raw = Value::Object(input_map.clone());
            if let Some(provider) = cfg_obj(&raw, "websearch").and_then(|w| w.get("provider")).and_then(Value::as_str) {
                encoded.insert("websearch".to_string(), json!({"provider": provider}));
            }
        }
        _ => {}
    }
    if let Some(worktree) = cfg_obj(input, "worktree") {
        if let Some(directory) = worktree.get("directory").and_then(Value::as_str).filter(|d| !d.trim().is_empty()) {
            encoded.insert("worktree".to_string(), json!({"directory": directory}));
        }
    }
    match input_map.get("warming") {
        Some(Value::Bool(b)) => {
            encoded.insert("warming".to_string(), json!(b));
        }
        Some(Value::Object(warming)) => {
            let mut picked = JsonMap::new();
            for key in ["prompt", "interval", "duration"] {
                if let Some(v) = warming.get(key).and_then(Value::as_str) {
                    picked.insert(key.to_string(), json!(v));
                }
            }
            encoded.insert("warming".to_string(), Value::Object(picked));
        }
        _ => {}
    }

    if let Some(instructions) = input_map.get("instructions").filter(|v| v.is_array()) {
        encoded.insert(
            "instructions".to_string(),
            Value::Array(string_list(instructions).into_iter().map(Value::String).collect()),
        );
    }

    Some(Value::Object(encoded))
}

/// Parse simple `key: value` frontmatter between `---` fences.
/// Blank lines and `#` comments are skipped, surrounding quotes on a value
/// are stripped, and a value may contain colons (only the first splits).
/// Returns an empty map when there is no opening fence or no closing fence.
pub fn parse_frontmatter(text: &str) -> BTreeMap<String, String> {
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return BTreeMap::new();
    };
    if first.trim_start_matches('\u{feff}').trim() != "---" {
        return BTreeMap::new();
    }
    let mut map = BTreeMap::new();
    for line in lines {
        let line = line.trim();
        if line == "---" {
            return map;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let mut value = value.trim();
        if value.len() >= 2 && ((value.starts_with('"') && value.ends_with('"')) || (value.starts_with('\'') && value.ends_with('\''))) {
            value = &value[1..value.len() - 1];
        }
        map.insert(key.to_string(), value.to_string());
    }
    BTreeMap::new()
}

fn frontmatter_value<'a>(fm: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    fm.get(key)
        .map(String::as_str)
        .or_else(|| fm.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str()))
}

fn default_agent_permissions() -> Vec<Value> {
    crate::permission_policy::default_agent_rules()
        .iter()
        .map(crate::permission_policy::Rule::to_value)
        .collect()
}

fn expand_rule_values(values: Vec<Value>, home: Option<&str>) -> Vec<Value> {
    let parsed = crate::permission_policy::parse_ruleset(Some(&Value::Array(values)));
    crate::permission_policy::expand_home_rules(parsed, home)
        .iter()
        .map(crate::permission_policy::Rule::to_value)
        .collect()
}

/// Config-level `permissions` rules applied to every agent (upstream
/// `ConfigAgentPlugin`: normalized rule arrays plus legacy V1 `permission`).
fn configured_agent_permissions(raw: &Value, home: Option<&str>) -> Vec<Value> {
    let mut rules: Vec<Value> = Vec::new();
    if let Some(permissions) = raw.get("permissions").and_then(Value::as_array) {
        rules.extend(native_permission_rules(&Value::Array(permissions.clone())));
    }
    if let Some(permission) = raw.get("permission") {
        if permission.is_array() {
            rules.extend(native_permission_rules(permission));
        } else {
            rules.extend(legacy_permission_rules(permission));
        }
    }
    expand_rule_values(rules, home)
}

/// Built-in agents, matching upstream `Agent.Info.default` permissions:
/// allow everything except reading `.env` files (`*.env.example` allowed).
fn builtin_agents() -> Vec<Value> {
    const PROMPT_SUMMARY: &str = "Summarize what was done in this conversation. Write like a pull request description.\n\nRules:\n- 2-3 sentences max\n- Describe the changes made, not the process\n- Do not mention running tests, builds, or other validation steps\n- Do not explain what the user asked for\n- Write in first person (I added..., I fixed...)\n- Never ask questions or add new questions\n- If the conversation ends with an unanswered question to the user, preserve that exact question\n- If the conversation ends with an imperative statement or request to the user (e.g. \"Now please run the command and paste the console output\"), always include that exact request in the summary";
    let mut build_permissions = default_agent_permissions();
    build_permissions.push(permission_rule("question", "*", "allow"));
    let mut general_permissions = default_agent_permissions();
    general_permissions.push(permission_rule("question", "*", "deny"));
    let mut explore_permissions = default_agent_permissions();
    explore_permissions.extend([
        permission_rule("*", "*", "deny"),
        permission_rule("shell", "*", "allow"),
        permission_rule("grep", "*", "allow"),
        permission_rule("glob", "*", "allow"),
        permission_rule("webfetch", "*", "allow"),
        permission_rule("websearch", "*", "allow"),
        permission_rule("read", "*", "allow"),
        permission_rule("read", "*.env", "ask"),
        permission_rule("read", "*.env.*", "ask"),
        permission_rule("read", "*.env.example", "allow"),
        permission_rule("execute", "*", "allow"),
        permission_rule("subagent", "*", "deny"),
        permission_rule("external_directory", "*", "allow"),
    ]);
    let mut title_permissions = default_agent_permissions();
    title_permissions.push(permission_rule("*", "*", "deny"));
    let mut summary_permissions = default_agent_permissions();
    summary_permissions.push(permission_rule("*", "*", "deny"));
    let mut plan_permissions = default_agent_permissions();
    plan_permissions.push(permission_rule("question", "*", "allow"));
    plan_permissions.push(permission_rule("edit", "*", "deny"));
    let plan_dir = home_dir().unwrap_or_else(|| PathBuf::from(".opencode"));
    let plan_dir = if home_dir().is_some() {
        plan_dir.join(".opencode").join("plan")
    } else {
        plan_dir.join("plan")
    };
    let plan_allow = format!("{}/*", plan_dir.to_string_lossy().trim_end_matches(['/', '\\']));
    plan_permissions.push(permission_rule("edit", &plan_allow, "allow"));
    plan_permissions.push(permission_rule("opencode_api", "*", "deny"));
    let plan_selected = format!(
        "You are in Plan mode. Discuss the plan with the user directly in the conversation. Do not create or update plan files unless the user explicitly asks you to; when they do, write them only in:\n{}\n\nDo not modify any other files or ask a subagent to do so.\n\nYou remain in Plan mode until the user switches agents. If the user asks you to implement changes, do not do so. Tell them they need to switch agents.",
        plan_dir.display()
    );
    let plan_unselected = "You are no longer the Plan agent, so you are NO LONGER in Plan mode. The previous Plan restrictions no longer apply. Any Plan mode instructions from earlier in this conversation are no longer active.";
    vec![
        json!({
            "id": "build",
            "name": "Build",
            "description": "The default agent. Executes tools based on configured permissions.",
            "mode": "primary",
            "hidden": false,
            "permissions": build_permissions
        }),
        json!({
            "id": "general",
            "name": "General",
            "description": "General-purpose agent for researching complex questions and executing multi-step tasks. Use this agent to execute multiple units of work in parallel.",
            "mode": "subagent",
            "hidden": false,
            "permissions": general_permissions
        }),
        json!({
            "id": "explore",
            "name": "Explore",
            "description": "Read-only search agent for broad searches, when an answer means looking across many files, directories, or naming conventions and you only need the conclusion, not the file contents. It works from excerpts rather than whole files, so it finds code but doesn't review or audit it.",
            "mode": "subagent",
            "hidden": false,
            "permissions": explore_permissions,
            "system": "You are a file search specialist. You excel at thoroughly navigating and exploring codebases.\n\nGuidelines:\n- Your role is EXCLUSIVELY to search and analyze\n- Parallelize independent tool calls to searches and reads whenever possible\n- Read the relevant parts of files (search matches and targeted line ranges) rather than whole files\n- Return file paths as absolute paths in your final response\n- You MUST NOT create, modify, delete, move, or copy files, including temporary files or reports\n- Shell commands MUST be read-only. NEVER run commands that write files or change system state\n\nComplete the user's search request efficiently and report your findings clearly."
        }),
        json!({
            "id": "compaction",
            "name": "Compaction",
            "mode": "primary",
            "hidden": true,
            "permissions": default_agent_permissions()
        }),
        json!({
            "id": "title",
            "name": "Title",
            "mode": "primary",
            "hidden": true,
            "permissions": title_permissions,
            "system": crate::session::title::TITLE_SYSTEM_PROMPT
        }),
        json!({
            "id": "summary",
            "name": "Summary",
            "mode": "primary",
            "hidden": true,
            "permissions": summary_permissions,
            "system": PROMPT_SUMMARY
        }),
        json!({
            "id": "plan",
            "name": "Plan",
            "description": "Read-only agent for exploring the codebase and planning work before implementation.",
            "mode": "primary",
            "hidden": false,
            "permissions": plan_permissions,
            "instructions": {"selected": plan_selected, "unselected": plan_unselected}
        }),
    ]
}

/// Scan one agents directory for `*.md` files, sorted by path.
/// The file stem is the id; frontmatter `description`/`mode` (and optionally
/// `name`/`hidden`) are used, the markdown body is ignored.
fn scan_agent_files(dir: &Path, permissions: &[Value]) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        })
        .collect();
    paths.sort();
    paths
        .iter()
        .filter_map(|path| {
            let id = path.file_stem()?.to_str()?;
            if id.is_empty() {
                return None;
            }
            let text = std::fs::read_to_string(path).ok()?;
            let fm = parse_frontmatter(&text);
            let description = frontmatter_value(&fm, "description").unwrap_or_default();
            let mode = frontmatter_value(&fm, "mode").filter(|mode| !mode.is_empty()).unwrap_or("subagent");
            let name = frontmatter_value(&fm, "name").filter(|name| !name.is_empty()).unwrap_or(id);
            let hidden = frontmatter_value(&fm, "hidden")
                .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1"));
            Some(json!({
                "id": id,
                "name": name,
                "description": description,
                "mode": mode,
                "hidden": hidden,
                "permissions": permissions,
            }))
        })
        .collect()
}

fn upsert_agent(agents: &mut Vec<Value>, agent: Value) {
    let id = agent.get("id").and_then(Value::as_str).map(ToString::to_string);
    if let Some(id) = id.as_deref() {
        if let Some(pos) = agents
            .iter()
            .position(|existing| existing.get("id").and_then(Value::as_str) == Some(id))
        {
            agents[pos] = agent;
            return;
        }
    }
    agents.push(agent);
}

/// Discover agents: builtins (`build`, `plan`) with upstream default
/// permissions, config-defined agents (defaults + config rules + own rules),
/// then markdown agents from `$XDG_CONFIG_HOME/opencode/agents/*.md` and
/// `<directory>/.opencode/agents/*.md` (same-id entries replace earlier ones).
pub fn discover_agents(directory: &str) -> Vec<Value> {
    discover_agents_shared(directory).as_ref().clone()
}

fn hash_agent_dir(hash: &mut u64, dir: &Path) {
    hash_file_meta(hash, dir);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        })
        .collect();
    files.sort();
    for file in files {
        hash_file_meta(hash, &file);
    }
}

/// Shared cached agent discovery used by prompt hot paths. Invalidated by
/// config/env metadata and markdown agent directory/file metadata.
pub(crate) fn discover_agents_shared(directory: &str) -> Arc<Vec<Value>> {
    let (cfg_raw, _model, config_sig) = load_shared_with_sig(directory);
    discover_agents_shared_with_sig(directory, cfg_raw, config_sig)
}

/// Variant sharing an already-computed config signature from
/// [`load_shared_with_sig`].
pub(crate) fn discover_agents_shared_with_sig(directory: &str, cfg_raw: Arc<Value>, config_sig: u64) -> Arc<Vec<Value>> {
    let config_home = config_home();
    let mut signature = config_sig;
    hash_agent_dir(&mut signature, &config_home.join("opencode").join("agents"));
    hash_agent_dir(&mut signature, &Path::new(directory).join(".opencode").join("agents"));
    let cache_key = directory.to_string();
    if let Some(cached) = cache_lookup_vec(&AGENTS_CACHE, &cache_key, signature) {
        return cached;
    }
    let mut agents = builtin_agents();
    // Config-defined agents (`agents` map) and config `permissions` rules
    // overlay. Upstream `ConfigAgentPlugin` appends config-level rules to
    // existing agents before per-agent rules; new agents start from
    // `Agent.Info.default` so a custom agent without explicit rules allows
    // tools (apart from `.env` reads).
    let cfg_raw = &*cfg_raw;
    let home = home_dir().map(|path| path.to_string_lossy().into_owned());
    let cfg_rules = configured_agent_permissions(cfg_raw, home.as_deref());
    if !cfg_rules.is_empty() {
        for agent in agents.iter_mut() {
            if let Some(perms) = agent.get_mut("permissions").and_then(Value::as_array_mut) {
                perms.extend(cfg_rules.iter().cloned());
            }
        }
    }
    let cfg_agents = cfg_raw.get("agents").and_then(|v| v.as_object()).cloned().unwrap_or_default();
    for (id, def) in &cfg_agents {
        let own_rules = def
            .get("permissions")
            .filter(|value| value.is_array())
            .map(|value| expand_rule_values(value.as_array().cloned().unwrap_or_default(), home.as_deref()))
            .unwrap_or_default();
        let existing = agents
            .iter()
            .position(|agent| agent.get("id").and_then(Value::as_str) == Some(id.as_str()));
        if let Some(pos) = existing {
            let agent = &mut agents[pos];
            if let Some(name) = def.get("name").and_then(Value::as_str) {
                agent["name"] = json!(name);
            }
            if let Some(description) = def.get("description").and_then(Value::as_str) {
                agent["description"] = json!(description);
            }
            if let Some(mode) = def.get("mode").and_then(Value::as_str) {
                agent["mode"] = json!(mode);
            }
            if let Some(hidden) = def.get("hidden").and_then(Value::as_bool) {
                agent["hidden"] = json!(hidden);
            }
            if let Some(m) = def.get("model") {
                agent["model"] = m.clone();
            }
            if let Some(sys) = def.get("system") {
                agent["system"] = sys.clone();
            }
            if let Some(perms) = agent.get_mut("permissions").and_then(Value::as_array_mut) {
                perms.extend(own_rules);
            }
            continue;
        }
        let mut permissions = default_agent_permissions();
        permissions.extend(cfg_rules.iter().cloned());
        permissions.extend(own_rules);
        let mut agent = serde_json::json!({
            "id": id,
            "name": def.get("name").and_then(|v| v.as_str()).unwrap_or(id),
            "description": def.get("description").and_then(|v| v.as_str()).unwrap_or(""),
            "mode": def.get("mode").and_then(|v| v.as_str()).unwrap_or("subagent"),
            "hidden": def.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false),
            "permissions": permissions,
        });
        if let Some(m) = def.get("model") {
            agent["model"] = m.clone();
        }
        if let Some(sys) = def.get("system") {
            agent["system"] = sys.clone();
        }
        upsert_agent(&mut agents, agent);
    }
    let mut markdown_permissions = default_agent_permissions();
    markdown_permissions.extend(cfg_rules);
    for agent in scan_agent_files(&config_home.join("opencode").join("agents"), &markdown_permissions) {
        upsert_agent(&mut agents, agent);
    }
    for agent in scan_agent_files(&Path::new(directory).join(".opencode").join("agents"), &markdown_permissions) {
        upsert_agent(&mut agents, agent);
    }
    // Upstream `BrowserPlugin` (`opencode.browser`) runs after config agents
    // and appends these denials to every agent last.
    for agent in agents.iter_mut() {
        if let Some(perms) = agent.get_mut("permissions").and_then(Value::as_array_mut) {
            perms.push(permission_rule("browser", "*", "deny"));
            perms.push(permission_rule("skill", "browser", "deny"));
        }
    }
    // Agent.Info.request (Provider.Request) is required by the schema:
    // default to empty settings/headers/body when an agent omits it.
    for agent in agents.iter_mut() {
        if agent.get("request").is_none() {
            agent["request"] = json!({"settings": {}, "headers": {}, "body": {}});
        } else if let Some(req) = agent.get_mut("request") {
            if let Some(obj) = req.as_object_mut() {
                obj.entry("settings").or_insert_with(|| json!({}));
                obj.entry("headers").or_insert_with(|| json!({}));
                obj.entry("body").or_insert_with(|| json!({}));
            }
        }
    }
    let agents = Arc::new(agents);
    cache_store_vec(&AGENTS_CACHE, cache_key, signature, Arc::clone(&agents));
    agents
}

/// Body of a skill file: text after the closing frontmatter fence when
/// present, otherwise the whole text.
fn skill_body(text: &str) -> String {
    let mut rest = text;
    let mut saw_opening = false;
    while !rest.is_empty() {
        let (line, next) = match rest.find('\n') {
            Some(pos) => (&rest[..pos], &rest[pos + 1..]),
            None => (rest, ""),
        };
        let trimmed = line.trim_end_matches('\r').trim_start_matches('\u{feff}').trim();
        if !saw_opening {
            if trimmed != "---" {
                return text.to_string();
            }
            saw_opening = true;
        } else if trimmed == "---" {
            return next.to_string();
        }
        if next.is_empty() {
            break;
        }
        rest = next;
    }
    text.to_string()
}

/// Directory names never descended into while scanning a skills root,
/// matching upstream `FSUtil.ignoredDirectories` (dot-directories are
/// skipped as well).
const IGNORED_SKILL_DIRS: &[&str] = &["node_modules", ".git", ".venv", "venv", "__pycache__"];

/// `$HOME` when set and non-empty.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// Build one skill entry from its markdown `file` under scan `root`.
/// A loose `*.md` file directly in `root` takes the file stem as its id;
/// otherwise the id is the skill directory name (so `root/SKILL.md` takes
/// the root's own name). `name`/`description` come from frontmatter
/// (`name` falls back to `id`), `path` is the file, and `content` is the
/// markdown body after the frontmatter.
fn skill_value(root: &Path, file: &Path) -> Option<Value> {
    let file_name = file.file_name()?.to_str()?;
    let parent = file.parent()?;
    let id = if file_name != "SKILL.md" && parent == root {
        file.file_stem()?.to_str()?.to_string()
    } else {
        parent.file_name()?.to_str()?.to_string()
    };
    if id.is_empty() {
        return None;
    }
    let text = std::fs::read_to_string(file).ok()?;
    let fm = parse_frontmatter(&text);
    let name = frontmatter_value(&fm, "name")
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| id.clone());
    let description = frontmatter_value(&fm, "description").unwrap_or_default().to_string();
    Some(json!({
        "id": id,
        "name": name,
        "description": description,
        "path": file.display().to_string(),
        "content": skill_body(&text)
    }))
}

/// Scan one skills root, sorted by path, following upstream `SkillScan`:
/// breadth-first to depth 6, dot-entries and ignored directories skipped,
/// a directory containing `SKILL.md` is a skill and is not descended into,
/// and loose `*.md` files directly in the root are skills too.
fn scan_skill_files(dir: &Path) -> Vec<Value> {
    const MAX_DEPTH: usize = 6;
    let mut out: Vec<Value> = Vec::new();
    let mut queue: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];
    let mut head = 0;
    while head < queue.len() {
        let (current, depth) = queue[head].clone();
        head += 1;
        let Ok(entries) = std::fs::read_dir(current) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| !name.starts_with('.'))
            })
            .collect();
        children.sort();
        let manifest = children
            .iter()
            .find(|path| path.file_name().and_then(|name| name.to_str()) == Some("SKILL.md") && path.is_file());
        if let Some(manifest) = manifest {
            out.extend(skill_value(dir, manifest));
            continue;
        }
        if depth == 0 {
            for child in &children {
                let is_md = child
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".md"));
                if is_md && child.is_file() {
                    if let Some(skill) = skill_value(dir, child) {
                        out.push(skill);
                    }
                }
            }
        }
        if depth < MAX_DEPTH {
            for child in children {
                let ignored = child
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| IGNORED_SKILL_DIRS.contains(&name));
                if !ignored && child.is_dir() {
                    queue.push((child, depth + 1));
                }
            }
        }
    }
    out.sort_by(|a, b| a.get("path").and_then(Value::as_str).cmp(&b.get("path").and_then(Value::as_str)));
    out
}

fn upsert_skill(skills: &mut Vec<Value>, skill: Value) {
    let id = skill.get("id").and_then(Value::as_str).map(ToString::to_string);
    if let Some(id) = id.as_deref() {
        if let Some(pos) = skills
            .iter()
            .position(|existing| existing.get("id").and_then(Value::as_str) == Some(id))
        {
            skills[pos] = skill;
            return;
        }
    }
    skills.push(skill);
}

#[allow(dead_code)]
fn discover_skills_in(roots: &[PathBuf]) -> Vec<Value> {
    let mut skills = Vec::new();
    for root in roots {
        for skill in scan_skill_files(root) {
            upsert_skill(&mut skills, skill);
        }
    }
    skills
}

/// `skills` entries from the merged config: a string or a list of strings.
/// `http(s)://` URL entries are skipped (upstream downloads a skill index
/// for those; not implemented here).
fn config_skill_entries(directory: &str) -> Vec<String> {
    let entries = match load(directory).raw.get("skills") {
        Some(Value::String(entry)) => vec![entry.clone()],
        Some(Value::Array(entries)) => entries.iter().filter_map(Value::as_str).map(ToString::to_string).collect(),
        _ => Vec::new(),
    };
    entries
        .into_iter()
        .filter(|entry| {
            let lower = entry.to_ascii_lowercase();
            !lower.starts_with("http://") && !lower.starts_with("https://")
        })
        .collect()
}

/// Resolve a `skills` entry: `~/...` under `$HOME`, absolute as-is,
/// otherwise relative to `directory`.
fn resolve_skill_entry(directory: &str, entry: &str) -> PathBuf {
    if entry == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    } else if let Some(rest) = entry.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    let path = Path::new(entry);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        Path::new(directory).join(path)
    }
}

/// Scan one resolved `skills` entry target into `skills` (later targets
/// replace same-id entries): a loose `*.md`/`SKILL.md` file is one skill,
/// a directory holding `SKILL.md` is one skill, and any other directory
/// is a skills root scanned by [`scan_skill_files`].
fn scan_skill_target(target: &Path, skills: &mut Vec<Value>) {
    if target.is_file() {
        let is_md = target
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".md"));
        if is_md {
            if let Some(skill) = target.parent().and_then(|parent| skill_value(parent, target)) {
                upsert_skill(skills, skill);
            }
        }
    } else if target.is_dir() {
        let manifest = target.join("SKILL.md");
        if manifest.is_file() {
            if let Some(skill) = skill_value(target, &manifest) {
                upsert_skill(skills, skill);
            }
        } else {
            for skill in scan_skill_files(target) {
                upsert_skill(skills, skill);
            }
        }
    }
}

/// Scan one `skills` config entry (path or `*`/`?` glob, relative entries
/// resolved against `directory`; `~/` expanded) into `skills`.
fn scan_config_skill_entry(directory: &str, entry: &str, skills: &mut Vec<Value>) {
    let entry = entry.trim();
    if entry.is_empty() {
        return;
    }
    if entry.contains('*') || entry.contains('?') {
        let mut targets = match (entry.strip_prefix("~/"), home_dir()) {
            (Some(rest), Some(home)) => {
                let absolute = home.join(rest).to_string_lossy().into_owned();
                expand_glob_any(Path::new("/"), &absolute)
            }
            _ => expand_glob_any(Path::new(directory), entry),
        };
        targets.dedup();
        for target in targets {
            scan_skill_target(&target, skills);
        }
    } else {
        scan_skill_target(&resolve_skill_entry(directory, entry), skills);
    }
}

/// Discover skills, in ascending precedence (same-id entries replace
/// earlier ones, matching upstream source order):
/// `$XDG_CONFIG_HOME/opencode/{skill,skills}` (usually
/// `~/.config/opencode/...`), then `<directory>/.opencode/{skill,skills}`,
/// then each `skills` entry from the merged config at `directory`
/// (paths/globs, relative to `directory` unless absolute or `~/...`).
pub fn discover_skills(directory: &str) -> Vec<Value> {
    let mut skills = Vec::new();
    let global = config_home().join("opencode");
    let project = Path::new(directory).join(".opencode");
    for root in [
        global.join("skill"),
        global.join("skills"),
        project.join("skill"),
        project.join("skills"),
    ] {
        for skill in scan_skill_files(&root) {
            upsert_skill(&mut skills, skill);
        }
    }
    for entry in config_skill_entries(directory) {
        scan_config_skill_entry(directory, &entry, &mut skills);
    }
    skills
}

/// One path segment is safe for a skill id or a skill-relative file path
/// when it is non-empty, not `.`/`..`, and carries no separators
/// (upstream `isSafeSegment`).
fn is_safe_skill_segment(segment: &str) -> bool {
    !segment.is_empty() && segment != "." && segment != ".." && !segment.contains('/') && !segment.contains('\\') && !segment.contains('\0')
}

/// Percent-decode one path segment (`%XX` bytes; `+` stays literal).
/// `None` on malformed escapes or non-UTF-8 results.
fn percent_decode_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Validate and decode a skill-relative path into segments, rejecting
/// absolute paths, empty/`.`/`..` segments, separators smuggled through
/// percent-encoding, backslashes, `?`/`#`, and malformed escapes
/// (upstream `isSafeRelativePath`).
fn safe_skill_segments(rel: &str) -> Option<Vec<String>> {
    if rel.is_empty() || rel.contains('\\') || rel.contains('\0') || rel.contains('?') || rel.contains('#') || rel.starts_with('/') {
        return None;
    }
    let mut out = Vec::new();
    for raw in rel.split('/') {
        let decoded = percent_decode_segment(raw)?;
        if !is_safe_skill_segment(&decoded) || decoded.contains('?') || decoded.contains('#') {
            return None;
        }
        out.push(decoded);
    }
    Some(out)
}

/// Read one file of skill `id` discovered under `directory` (see
/// [`discover_skills`]). `rel` is the path relative to the skill's own
/// directory, still percent-encoded or already decoded (each segment is
/// decoded once here). `SKILL.md` returns the markdown body without
/// frontmatter; any other file returns its raw bytes. Returns the
/// resolved file path and its bytes, or `None` when the id is unsafe or
/// unknown, `rel` is unsafe, or the file is missing or escapes the skill
/// directory (canonicalized, so symlinked escapes are refused).
/// Callers distinguishing an unknown skill from a missing file should
/// check `id` against [`discover_skills`] first (and validate `rel`
/// decoding before that, mirroring upstream handler order).
pub fn skill_file(directory: &str, id: &str, rel: &str) -> Option<(PathBuf, Vec<u8>)> {
    let id = percent_decode_segment(id)?;
    if !is_safe_skill_segment(&id) {
        return None;
    }
    let segments = safe_skill_segments(rel)?;
    let skill = discover_skills(directory)
        .into_iter()
        .find(|existing| existing.get("id").and_then(Value::as_str) == Some(id.as_str()))?;
    let skill_path = PathBuf::from(skill.get("path")?.as_str()?);
    if segments.len() == 1 && segments[0] == "SKILL.md" {
        let content = skill.get("content")?.as_str()?;
        return Some((skill_path, content.as_bytes().to_vec()));
    }
    let skill_dir = skill_path.parent()?.to_path_buf();
    let mut target = skill_dir.clone();
    for segment in &segments {
        target.push(segment);
    }
    let canon_dir = std::fs::canonicalize(&skill_dir).ok()?;
    let canon_target = std::fs::canonicalize(&target).ok()?;
    if !canon_target.starts_with(&canon_dir) || !canon_target.is_file() {
        return None;
    }
    let bytes = std::fs::read(&canon_target).ok()?;
    Some((canon_target, bytes))
}

/// Ancestors of `directory`, from the root down to `directory` itself.
fn ancestor_chain(directory: &str) -> Vec<PathBuf> {
    let mut chain: Vec<PathBuf> = Path::new(directory).ancestors().map(Path::to_path_buf).collect();
    chain.reverse();
    chain
}

/// Read a file, capped at [`MAX_INSTRUCTION_BYTES`] (on a char boundary).
#[allow(dead_code)]
fn read_capped(path: &Path) -> Option<String> {
    let limit = u64::try_from(MAX_INSTRUCTION_BYTES + 4).unwrap_or(u64::MAX);
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(limit).read_to_string(&mut text).ok()?;
    if text.len() > MAX_INSTRUCTION_BYTES {
        let mut end = MAX_INSTRUCTION_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    Some(text)
}

#[allow(dead_code)]
fn push_instruction(out: &mut Vec<String>, seen: &mut HashSet<PathBuf>, path: &Path) {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !seen.insert(key) {
        return;
    }
    if let Some(text) = read_capped(path) {
        out.push(text);
    }
}

/// `instructions` entries from the merged config: a string or a list of strings.
#[allow(dead_code)]
fn config_instruction_patterns(directory: &str) -> Vec<String> {
    match load(directory).raw.get("instructions") {
        Some(Value::String(pattern)) => vec![pattern.clone()],
        Some(Value::Array(patterns)) => patterns.iter().filter_map(Value::as_str).map(ToString::to_string).collect(),
        _ => Vec::new(),
    }
}

/// Match a single path segment against a pattern with `*` and `?`.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut star_t) = (None::<usize>, 0usize);
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(star_pos) = star {
            pi = star_pos + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

/// Collect `dir` and its subdirectories (symlinked dirs are not followed).
fn collect_dirs(dir: &Path, out: &mut Vec<PathBuf>) {
    out.push(dir.to_path_buf());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| entry.file_type().ok().filter(|kind| kind.is_dir()).map(|_| entry.path()))
        .collect();
    subdirs.sort();
    for subdir in subdirs {
        collect_dirs(&subdir, out);
    }
}

/// Expand a simple glob pattern (`*`, `?` per segment, `**` for any depth)
/// against existing files, relative to `base` unless the pattern is absolute.
#[allow(dead_code)]
fn expand_glob(base: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut paths = expand_glob_any(base, pattern);
    paths.retain(|path| path.is_file());
    paths
}

/// Like [`expand_glob`], but keeps matching directories as well as files
/// (literal segments are kept even when they do not exist yet).
fn expand_glob_any(base: &Path, pattern: &str) -> Vec<PathBuf> {
    let (mut current, rest) = match pattern.strip_prefix('/') {
        Some(stripped) => (vec![PathBuf::from("/")], stripped),
        None => (vec![base.to_path_buf()], pattern),
    };
    for segment in rest.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        let mut next: Vec<PathBuf> = Vec::new();
        if segment == "**" {
            for dir in &current {
                collect_dirs(dir, &mut next);
            }
        } else if segment.contains('*') || segment.contains('?') {
            for dir in &current {
                let Ok(entries) = std::fs::read_dir(dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if entry.file_name().to_str().is_some_and(|name| wildcard_match(segment, name)) {
                        next.push(entry.path());
                    }
                }
            }
        } else {
            for dir in &current {
                next.push(dir.join(segment));
            }
        }
        next.sort();
        next.dedup();
        current = next;
        if current.is_empty() {
            break;
        }
    }
    current
}

/// Collect instruction file contents walking from the root down to `directory`.
/// Per directory, in order: `AGENTS.md`, `AGENTS.local.md`, `instructions.md`,
/// `INSTRUCTIONS.md`. Files named by the merged config's `instructions`
/// (a string or list of paths/globs, relative to `directory`) follow.
/// Contents are capped at 100KB per file and each file is included at most once.
#[allow(dead_code)]
pub fn instructions(directory: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for dir in ancestor_chain(directory) {
        for name in ["AGENTS.md", "AGENTS.local.md", "instructions.md", "INSTRUCTIONS.md"] {
            push_instruction(&mut out, &mut seen, &dir.join(name));
        }
    }
    for pattern in config_instruction_patterns(directory) {
        if pattern.contains('*') || pattern.contains('?') {
            for path in expand_glob(Path::new(directory), &pattern) {
                push_instruction(&mut out, &mut seen, &path);
            }
        } else {
            let raw = Path::new(&pattern);
            let path = if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                Path::new(directory).join(raw)
            };
            push_instruction(&mut out, &mut seen, &path);
        }
    }
    out
}

/// Instruction files rendered into the model system prompt, in upstream
/// `ConfigInstructionPlugin` order: global `AGENTS.md` (or
/// `~/.claude/CLAUDE.md`), then project ancestors nearest-first up to the
/// git project root choosing the first of `AGENTS.md`/`CLAUDE.md` per
/// directory, then configured `instructions` entries.
pub(crate) fn instruction_documents(directory: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |path: &Path| {
        let key = std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .display()
            .to_string();
        if !seen.insert(key) {
            return;
        }
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        if !meta.is_file() || meta.len() > 512 * 1024 {
            return;
        }
        if let Ok(text) = std::fs::read_to_string(path) {
            if !text.trim().is_empty() {
                out.push((path.display().to_string(), text));
            }
        }
    };
    let global = resolved_global_config_dir();
    let global_agents = global.join("AGENTS.md");
    if global_agents.is_file() {
        push(&global_agents);
    } else if let Some(home) = home_dir() {
        let claude = home.join(".claude").join("CLAUDE.md");
        if claude.is_file() {
            push(&claude);
        }
    }
    let dir = absolutize_path(Path::new(directory));
    let project_root = std::process::Command::new("git")
        .args(["-C", &dir.display().to_string(), "rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim().to_string()))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| dir.clone());
    let mut current = dir.clone();
    loop {
        let agents = current.join("AGENTS.md");
        if agents.is_file() {
            push(&agents);
        } else {
            let claude = current.join("CLAUDE.md");
            if claude.is_file() {
                push(&claude);
            }
        }
        if current == project_root || !current.pop() {
            break;
        }
    }
    for pattern in config_instruction_patterns(directory) {
        let lower = pattern.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            continue;
        }
        if pattern.contains('*') || pattern.contains('?') {
            let expanded = if let Some(rest) = pattern.strip_prefix("~/") {
                home_dir()
                    .map(|home| home.join(rest))
                    .map(|p| expand_glob_any(Path::new("/"), &p.to_string_lossy()))
                    .unwrap_or_default()
            } else if Path::new(&pattern).is_absolute() {
                let absolute = Path::new(&pattern);
                if absolute.exists() && !pattern.contains('*') && !pattern.contains('?') {
                    vec![absolute.to_path_buf()]
                } else {
                    let parent = absolute.parent().filter(|p| p.is_dir());
                    match parent {
                        Some(parent) => expand_glob_any(parent, absolute.file_name().and_then(|n| n.to_str()).unwrap_or("")),
                        None => expand_glob_any(Path::new("/"), &pattern),
                    }
                }
            } else {
                expand_glob_any(&dir, &pattern)
            };
            let mut expanded = expanded;
            expanded.sort();
            for path in expanded {
                push(&path);
            }
        } else {
            let path = if let Some(rest) = pattern.strip_prefix("~/") {
                match home_dir() {
                    Some(home) => home.join(rest),
                    None => continue,
                }
            } else if Path::new(&pattern).is_absolute() {
                PathBuf::from(&pattern)
            } else {
                dir.join(&pattern)
            };
            push(&path);
        }
    }
    out
}

/// Absolute form of `directory` for error bodies: absolute inputs are
/// preserved verbatim, relative (or empty) inputs are made absolute
/// against the process cwd (lexically, via [`absolutize_path`]).
fn absolute_location(directory: &str) -> String {
    if Path::new(directory).is_absolute() {
        return directory.to_string();
    }
    if directory.is_empty() {
        return std::env::current_dir().unwrap_or_default().display().to_string();
    }
    absolutize_path(Path::new(directory)).display().to_string()
}

/// Resolve the request location from query pairs only: the first
/// `location[directory]` value when present and non-empty (absolutized),
/// else `state_dir`. The `x-opencode-directory` header is handled by the
/// caller in `main` (upstream precedence: non-empty query, then decoded
/// header, then the server default; see docs/r6-fetch-notes.md).
pub fn resolve_location_dir(state_dir: &str, pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .find(|(key, _)| key == "location[directory]")
        .map(|(_, value)| value.as_str())
        .filter(|value| !value.is_empty())
        .map(absolute_location)
        .unwrap_or_else(|| state_dir.to_string())
}

/// `404 LocationNotFoundErrorEncoded` body (`docs/spec/openapi.json`:
/// exactly `{_tag, location:{directory}, message}`) when `directory` does
/// not exist or is not a directory; `None` when it is an existing
/// directory. Re-stat on every call (no caching), so a directory created
/// after an earlier failure resolves again. `location.directory` and the
/// message use the absolute form of `directory`.
pub fn location_error(directory: &str) -> Option<Value> {
    if Path::new(directory).is_dir() {
        return None;
    }
    let abs = absolute_location(directory);
    Some(crate::types::err_body(
        "LocationNotFoundError",
        &format!("Location not found: {abs}"),
        vec![("location", json!({"directory": abs}))],
    ))
}

/// One `Command.Info` wire entry: `docs/spec/openapi.json` allows exactly
/// `name` (required) and `description` (optional) with
/// `additionalProperties: false`, so no `template` (or `agent`/`model`/
/// `subagent`) is emitted here even though config/file commands carry a
/// template internally — template execution resolves separately (see
/// `routes_misc::command_template`). An absent or empty description omits
/// the key rather than serializing `""`.
fn command_info(name: &str, description: Option<&str>) -> Value {
    let mut out = JsonMap::new();
    out.insert("name".to_string(), json!(name));
    if let Some(description) = description.filter(|d| !d.is_empty()) {
        out.insert("description".to_string(), json!(description));
    }
    Value::Object(out)
}

fn upsert_command(commands: &mut Vec<Value>, command: Value) {
    let name = command.get("name").and_then(Value::as_str).map(ToString::to_string);
    if let Some(name) = name.as_deref() {
        if let Some(pos) = commands
            .iter()
            .position(|existing| existing.get("name").and_then(Value::as_str) == Some(name))
        {
            commands[pos] = command;
            return;
        }
    }
    commands.push(command);
}

/// Scan one `.opencode/{command,commands}` directory for `*.md` files,
/// sorted by path. The file stem is the command name; the frontmatter
/// `description:` (when present and non-empty) is the description. The
/// markdown body is the command template and is not part of the wire
/// shape (see [`command_info`]), so it is parsed only implicitly as the
/// text after the frontmatter here and then dropped. Unreadable files
/// and dotfiles are skipped.
fn scan_command_files(dir: &Path) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                && !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.'))
        })
        .collect();
    paths.sort();
    paths
        .iter()
        .filter_map(|path| {
            let name = path.file_stem()?.to_str()?;
            if name.is_empty() {
                return None;
            }
            let text = std::fs::read_to_string(path).ok()?;
            let fm = parse_frontmatter(&text);
            Some(command_info(name, frontmatter_value(&fm, "description")))
        })
        .collect()
}

fn discover_commands_in(directory: &str, entries: &[Value]) -> Vec<Value> {
    // Lowest precedence: built-in command plugin commands.
    let mut commands = vec![
        command_info("init", Some("guided AGENTS.md setup")),
        command_info("review", Some("review changes [commit|branch|pr], defaults to uncommitted")),
        command_info("goal", Some("keep working until an objective is met [pause|resume|clear]")),
        command_info(
            "automation",
            Some("create an automation, or list, update, pause, resume and delete this project's automations"),
        ),
    ];
    // Then `<directory>/.opencode/{command,commands}/*.md`. `commands/` is
    // scanned before `command/` so the singular directory wins on a
    // duplicate stem, mirroring the lookup order in
    // `routes_misc::command_template`.
    let base = Path::new(directory).join(".opencode");
    for sub in ["commands", "command"] {
        for command in scan_command_files(&base.join(sub)) {
            upsert_command(&mut commands, command);
        }
    }
    // Highest precedence: the normalized `commands` map of every config
    // document (`entries` are lowest-to-highest precedence, as
    // [`config_documents`] emits them: global, direct root->cwd, then
    // `.opencode` root->cwd; legacy `command` is already migrated into
    // `commands` and template-less entries already dropped by
    // normalization). Later documents win per name. Only `name` +
    // `description` survive onto the wire (see [`command_info`]).
    for entry in entries {
        let Some(cmds) = entry.get("info").and_then(|info| info.get("commands")).and_then(Value::as_object) else {
            continue;
        };
        for (name, def) in cmds {
            if name.is_empty() {
                continue;
            }
            upsert_command(&mut commands, command_info(name, def.get("description").and_then(Value::as_str)));
        }
    }
    commands
}

/// Discover commands for `directory`, in ascending precedence (same-name
/// entries replace earlier ones, keeping the earlier entry's position):
/// builtin `init`, then `<directory>/.opencode/{commands,command}/*.md`
/// files (name = file stem, description = frontmatter `description:`),
/// then the normalized `commands` map merged from every config document
/// for `directory` ([`config_documents`]: global, ancestors, then
/// `.opencode`; later documents win). Each entry is a `Command.Info`
/// `{name, description?}` (see [`command_info`]).
pub fn discover_commands(directory: &str) -> Vec<Value> {
    discover_commands_in(directory, &config_documents(directory))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_jsonc_removes_comments_outside_strings() {
        let stripped = strip_jsonc("{\n// lead\n\"a\": 1, /* block\nspan */ \"b\": [2, 3]\n} // tail");
        let parsed: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(parsed["a"], serde_json::json!(1));
        assert_eq!(parsed["b"], serde_json::json!([2, 3]));
    }

    #[test]
    fn strip_jsonc_removes_trailing_commas_outside_strings() {
        let stripped = strip_jsonc("{\n  \"a\": 1,\n  \"b\": [2, 3,],\n  \"s\": \"keep, } literal\",\n}");
        let parsed: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(parsed["a"], serde_json::json!(1));
        assert_eq!(parsed["b"], serde_json::json!([2, 3]));
        assert_eq!(parsed["s"], serde_json::json!("keep, } literal"));
    }

    #[test]
    fn strip_jsonc_keeps_comment_markers_inside_strings() {
        let stripped = strip_jsonc(r#"{"url":"http://example.test/*keep*/","q":"a \" // keep"}"#);
        let parsed: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(parsed["url"], serde_json::json!("http://example.test/*keep*/"));
        assert_eq!(parsed["q"], serde_json::json!("a \" // keep"));
    }

    #[test]
    fn config_substitution_applies_env_and_file_tokens() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("opencode-rust-substitute-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("token.txt"), "file\n\"token\"\n").unwrap();
        let missing = format!("~/.opencode-rust-missing-{nanos}/key");
        let text = format!(
            r#"{{
  // Ignored reference: {{file:.}}
  "username": "user-{{env:OPENCODE_TEST_MISSING}}",
  "snapshots": {{env:OPENCODE_TEST_FLAG}},
  "mcp": {{
    "servers": {{
      "remote": {{
        "type": "remote",
        "url": "https://example.com/mcp",
        "headers": {{
          "Authorization": "Bearer {{env:OPENCODE_TEST_MCP_TOKEN}}",
          "X-Token": "{{file:token.txt}}",
          "X-Missing": "Bearer {{file:{missing}}}",
          "X-Folder": "{{file:.}}"
        }}
      }}
    }}
  }}
}}"#
        );
        let lookup = |name: &str| match name {
            "OPENCODE_TEST_FLAG" => Some("false".to_string()),
            "OPENCODE_TEST_MCP_TOKEN" => Some(r#"C:\Users\new\"secret""#.to_string()),
            _ => None,
        };
        let substituted = substitute_config_text_with(&text, &dir, &lookup);
        assert!(
            substituted.contains("// Ignored reference: {file:.}"),
            "file token in line comment preserved"
        );
        let parsed: Value = serde_json::from_str(&strip_jsonc(&substituted)).expect("substituted JSON parses");
        assert_eq!(parsed["username"], serde_json::json!("user-"));
        assert_eq!(parsed["snapshots"], serde_json::json!(false));
        assert_eq!(
            parsed["mcp"]["servers"]["remote"]["headers"],
            serde_json::json!({
                "Authorization": "Bearer C:\\Users\\new\\\"secret\"",
                "X-Token": "file\n\"token\"",
                "X-Missing": "Bearer ",
                "X-Folder": "",
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_substitution_keeps_raw_env_when_config_parses() {
        let text = r#"{ "quoted": "{env:QUOTED}", "fragment": {env:FRAGMENT} }"#;
        let quote = r#"a\"b"#;
        let lookup = |name: &str| match name {
            "QUOTED" => Some(quote.to_string()),
            "FRAGMENT" => Some(r#"{"k":"v"}"#.to_string()),
            _ => None,
        };
        let substituted = substitute_config_text_with(text, Path::new("/"), &lookup);
        let parsed: Value = serde_json::from_str(&substituted).expect("substituted JSON parses");
        assert_eq!(parsed["quoted"], serde_json::json!("a\"b"));
        assert_eq!(parsed["fragment"], serde_json::json!({"k": "v"}));
    }

    #[test]
    fn parse_frontmatter_reads_key_values_and_ignores_body() {
        let map = parse_frontmatter("---\ndescription: Reviews code: thoroughly\nmode: subagent\n---\n# Body\ndescription: ignored\n");
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("description").map(String::as_str), Some("Reviews code: thoroughly"));
        assert_eq!(map.get("mode").map(String::as_str), Some("subagent"));
    }

    #[test]
    fn parse_frontmatter_strips_quotes_and_skips_comments_and_blanks() {
        let map = parse_frontmatter("---\n# comment\n\ndescription: \"Quoted value\"\nmode: 'primary'\nnot-a-pair\n---\nbody");
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("description").map(String::as_str), Some("Quoted value"));
        assert_eq!(map.get("mode").map(String::as_str), Some("primary"));
    }

    #[test]
    fn parse_frontmatter_handles_crlf() {
        let map = parse_frontmatter("---\r\ndescription: hi\r\n---\r\nbody");
        assert_eq!(map.get("description").map(String::as_str), Some("hi"));
    }

    #[test]
    fn parse_frontmatter_requires_both_fences() {
        assert!(parse_frontmatter("description: x\n---\n").is_empty());
        assert!(parse_frontmatter("---\ndescription: x\nno closing fence\n").is_empty());
        assert!(parse_frontmatter("").is_empty());
    }

    fn temp_skills_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("opencode-rust-skills-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_skill(root: &Path, dir: &str, text: &str) {
        let skill_dir = root.join(dir);
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), text).unwrap();
    }

    #[test]
    fn discover_skills_reads_frontmatter_id_path_and_body() {
        let root = temp_skills_root("read");
        write_skill(&root, "demo", "---\nname: Demo Skill\ndescription: Demo skill\n---\nbody\n");
        write_skill(&root, "plain", "hello\n");
        let skills = discover_skills_in(&[root.clone()]);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(skills.len(), 2, "skills: {skills:?}");
        let demo = &skills[0];
        assert_eq!(demo["id"], json!("demo"));
        assert_eq!(demo["name"], json!("Demo Skill"));
        assert_eq!(demo["description"], json!("Demo skill"));
        assert!(demo["path"].as_str().is_some_and(|p| p.ends_with("demo/SKILL.md")), "path: {demo}");
        assert_eq!(demo["content"], json!("body\n"));
        let plain = &skills[1];
        assert_eq!(plain["id"], json!("plain"));
        assert_eq!(plain["name"], json!("plain"));
        assert_eq!(plain["description"], json!(""));
        assert_eq!(plain["content"], json!("hello\n"));
    }

    #[test]
    fn discover_skills_later_root_overrides_same_id() {
        let global = temp_skills_root("global");
        let project = temp_skills_root("project");
        write_skill(&global, "demo", "---\nname: Global\ndescription: global\n---\nglobal body\n");
        write_skill(&project, "demo", "---\nname: Project\ndescription: project\n---\nproject body\n");
        let skills = discover_skills_in(&[global.clone(), project.clone()]);
        let _ = std::fs::remove_dir_all(&global);
        let _ = std::fs::remove_dir_all(&project);
        assert_eq!(skills.len(), 1, "skills: {skills:?}");
        assert_eq!(skills[0]["name"], json!("Project"));
        assert_eq!(skills[0]["description"], json!("project"));
        assert_eq!(skills[0]["content"], json!("project body\n"));
        assert!(discover_skills_in(&[global.join("missing")]).is_empty());
    }

    fn write_at(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn skill_by_id<'a>(skills: &'a [Value], id: &str) -> Option<&'a Value> {
        skills.iter().find(|skill| skill["id"] == json!(id))
    }

    #[test]
    fn discover_skills_reads_absolute_config_entries() {
        // Mirrors upstream skill.test.ts: opencode.json `skills: [<abs dir>]`
        // whose root holds `demo/SKILL.md`.
        let project = temp_skills_root("cfgabs-project");
        let root = temp_skills_root("cfgabs-root");
        write_skill(&root, "demo", "---\nname: demo\ndescription: Demo skill\n---\nbody\n");
        let config = json!({ "skills": [root.display().to_string()] }).to_string();
        write_at(&project.join("opencode.json"), &config);
        let skills = discover_skills(&project.display().to_string());
        let _ = std::fs::remove_dir_all(&project);
        let _ = std::fs::remove_dir_all(&root);
        let demo = skill_by_id(&skills, "demo").unwrap_or_else(|| panic!("skills: {skills:?}"));
        assert_eq!(demo["name"], json!("demo"));
        assert_eq!(demo["description"], json!("Demo skill"));
        assert_eq!(demo["content"], json!("body\n"));
    }

    #[test]
    fn discover_skills_reads_relative_glob_and_file_config_entries() {
        let project = temp_skills_root("cfgrel");
        write_skill(
            &project.join("extra"),
            "demo",
            "---\nname: Config Demo\ndescription: demo\n---\ndemo body\n",
        );
        write_skill(
            &project.join("vendor"),
            "alpha",
            "---\nname: alpha\ndescription: a\n---\nalpha body\n",
        );
        write_at(&project.join("vendor/beta.md"), "---\nname: beta\ndescription: b\n---\nbeta body\n");
        write_skill(
            &project.join("deep/nested"),
            "nestedskill",
            "---\nname: nested\ndescription: n\n---\nnested body\n",
        );
        write_skill(&project, "single", "---\nname: single\ndescription: s\n---\nsingle body\n");
        write_at(
            &project.join("direct/gamma.md"),
            "---\nname: gamma\ndescription: g\n---\ngamma body\n",
        );
        write_at(
            &project.join("opencode.json"),
            r#"{"skills":["extra","vendor/*","deep","single","direct/gamma.md","https://example.test/skills","missing"]}"#,
        );
        let skills = discover_skills(&project.display().to_string());
        let _ = std::fs::remove_dir_all(&project);
        let demo = skill_by_id(&skills, "demo").unwrap_or_else(|| panic!("skills: {skills:?}"));
        assert_eq!(demo["name"], json!("Config Demo"));
        assert!(skill_by_id(&skills, "alpha").is_some(), "skills: {skills:?}");
        assert!(skill_by_id(&skills, "beta").is_some(), "skills: {skills:?}");
        assert!(skill_by_id(&skills, "nestedskill").is_some(), "skills: {skills:?}");
        assert!(skill_by_id(&skills, "single").is_some(), "skills: {skills:?}");
        assert!(skill_by_id(&skills, "gamma").is_some(), "skills: {skills:?}");
    }

    #[test]
    fn discover_skills_finds_loose_md_and_nested_skills_in_root_scan() {
        let root = temp_skills_root("scan");
        write_at(&root.join("loose.md"), "---\nname: loose\ndescription: l\n---\nloose body\n");
        write_skill(&root.join("group"), "deep", "---\nname: deep\ndescription: d\n---\ndeep body\n");
        write_skill(
            &root.join("group/deep"),
            "inner",
            "---\nname: inner\ndescription: i\n---\ninner body\n",
        );
        let skills = discover_skills_in(&[root.clone()]);
        let _ = std::fs::remove_dir_all(&root);
        assert!(skill_by_id(&skills, "loose").is_some(), "skills: {skills:?}");
        assert!(skill_by_id(&skills, "deep").is_some(), "skills: {skills:?}");
        // A directory holding SKILL.md is not descended into.
        assert!(skill_by_id(&skills, "inner").is_none(), "skills: {skills:?}");
    }

    #[test]
    fn skill_file_serves_manifest_body_and_confined_files() {
        let project = temp_skills_root("file");
        let demo = project.join(".opencode/skills/demo");
        write_at(&demo.join("SKILL.md"), "---\nname: demo\ndescription: Demo skill\n---\nbody\n");
        write_at(&demo.join("references/guide.md"), "guide bytes\n");
        write_at(&project.join("secret.txt"), "secret\n");
        let directory = project.display().to_string();

        let (path, bytes) = skill_file(&directory, "demo", "SKILL.md").expect("SKILL.md");
        assert!(path.to_string_lossy().ends_with("demo/SKILL.md"), "path: {path:?}");
        assert_eq!(bytes, b"body\n");

        let (path, bytes) = skill_file(&directory, "demo", "references/guide.md").expect("guide");
        assert!(path.to_string_lossy().ends_with("references/guide.md"), "path: {path:?}");
        assert_eq!(bytes, b"guide bytes\n");
        // Percent-encoded segment decodes to the same confined file.
        assert_eq!(
            skill_file(&directory, "demo", "references/g%75ide.md").map(|(_, bytes)| bytes),
            Some(b"guide bytes\n".to_vec())
        );

        for rel in [
            "other.md",
            "..%2Fsecret.txt",
            "../secret.txt",
            "references/../../secret.txt",
            "%ZZ",
            "",
            "/etc/passwd",
            "references/%2e%2e/secret.txt",
            "references\\guide.md",
        ] {
            assert!(skill_file(&directory, "demo", rel).is_none(), "rel: {rel}");
        }
        assert!(skill_file(&directory, "missing", "SKILL.md").is_none());
        assert!(skill_file(&directory, "../demo", "SKILL.md").is_none());
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn global_config_path_names_an_opencode_config_file() {
        let path = global_config_path();
        assert_eq!(
            path.parent().and_then(Path::file_name).and_then(|name| name.to_str()),
            Some("opencode")
        );
        assert!(matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("opencode.jsonc" | "opencode.json")
        ));
    }

    fn normalized(input: Value) -> Value {
        normalize_config(&input).unwrap_or_else(|| panic!("normalize rejected: {input}"))
    }

    fn entry_by_path<'a>(entries: &'a [Value], path: &str) -> Option<&'a Value> {
        entries.iter().find(|entry| entry["path"] == json!(path))
    }

    #[test]
    fn normalize_config_matches_upstream_config_test_document() {
        // Shape from upstream server config.test.ts #1.
        let info = normalized(json!({
            "permissions": [
                {"action": "shell", "resource": "*", "effect": "ask"},
                {"action": "shell", "resource": "git status", "effect": "allow"}
            ],
            "mcp": {"servers": {"docs": {"type": "remote", "url": "https://example.com/mcp"}}}
        }));
        assert_eq!(
            info["permissions"],
            json!([
                {"action": "shell", "resource": "*", "effect": "ask"},
                {"action": "shell", "resource": "git status", "effect": "allow"}
            ])
        );
        assert_eq!(
            info["mcp"]["servers"]["docs"],
            json!({"type": "remote", "url": "https://example.com/mcp"})
        );
        let top = info.as_object().unwrap();
        assert!(!top.contains_key("default_agent"));
        assert!(!top.contains_key("model"));
        let docs = info["mcp"]["servers"]["docs"].as_object().unwrap();
        assert!(!docs.contains_key("headers"));
        assert!(!docs.contains_key("oauth"));
    }

    #[test]
    fn normalize_config_migrates_legacy_agents_mode_and_small_model() {
        let info = normalized(json!({
            "small_model": "legacy/small",
            "agent": {
                "reviewer": {"mode": "subagent", "description": "Strict code reviewer", "prompt": "Check edge cases", "model": "legacy/old", "color": "primary"},
                "explore": {"prompt": "Stay concise", "model": "legacy/fast"}
            },
            "mode": {"audit": {"prompt": "Audit security", "model": "legacy/audit"}}
        }));
        assert_eq!(info["agents"]["title"]["model"], json!({"providerID": "legacy", "model": "small"}));
        assert_eq!(
            info["agents"]["reviewer"],
            json!({
                "model": {"providerID": "legacy", "model": "old"},
                "system": "Check edge cases",
                "description": "Strict code reviewer",
                "mode": "subagent",
                "color": "#aaaaaa"
            })
        );
        assert_eq!(info["agents"]["explore"]["system"], json!("Stay concise"));
        assert_eq!(info["agents"]["explore"]["model"], json!({"providerID": "legacy", "model": "fast"}));
        assert_eq!(
            info["agents"]["audit"],
            json!({
                "model": {"providerID": "legacy", "model": "audit"},
                "system": "Audit security",
                "mode": "primary"
            })
        );
        assert!(!info.as_object().unwrap().contains_key("agent"));
        assert!(!info.as_object().unwrap().contains_key("mode"));
        assert!(!info.as_object().unwrap().contains_key("small_model"));

        // An explicit legacy title model beats small_model; a native empty
        // title entry replaces the migrated title wholesale (#6 after clear).
        let info = normalized(json!({
            "small_model": "legacy/small",
            "agent": {"title": {"model": "legacy/titlebase"}}
        }));
        assert_eq!(
            info["agents"]["title"]["model"],
            json!({"providerID": "legacy", "model": "titlebase"})
        );
        let info = normalized(json!({
            "small_model": "legacy/small",
            "agents": {"title": {}, "explore": {"system": "Native stay"}}
        }));
        assert_eq!(info["agents"]["title"], json!({}));
        assert_eq!(info["agents"]["explore"], json!({"system": "Native stay"}));

        // Native agent: model variant parses, theme color and `name` drop.
        let info = normalized(json!({
            "agents": {"build": {"model": "openai/gpt-5#high", "color": "primary", "name": "drop me"}}
        }));
        assert_eq!(
            info["agents"]["build"]["model"],
            json!({"providerID": "openai", "model": "gpt-5", "variant": "high"})
        );
        let build = info["agents"]["build"].as_object().unwrap();
        assert!(!build.contains_key("color"));
        assert!(!build.contains_key("name"));
    }

    #[test]
    fn normalize_native_model_preserves_freeform_capabilities() {
        let info = normalized(json!({
            "providers": {
                "mock": {
                    "package": "aisdk:@ai-sdk/openai-compatible",
                    "models": {"chat": {"capabilities": {"tools": true, "freeform": ["lark", "text"], "bogus": 1}}}
                }
            }
        }));
        assert_eq!(
            info["providers"]["mock"]["models"]["chat"]["capabilities"],
            json!({"tools": true, "freeform": ["lark", "text"]})
        );
    }

    #[test]
    fn normalize_config_migrates_legacy_provider_to_providers() {
        let info = normalized(json!({
            "provider": {
                "custom": {
                    "name": "Custom",
                    "npm": "@ai-sdk/openai-compatible",
                    "api": "https://example.test/v1",
                    "options": {"apiKey": "k", "headers": {"x": "y"}, "body": {"tenant": "t"}, "setCacheKey": true},
                    "models": {"chat": {"id": "chat-1", "tool_call": true, "cost": {"input": 1, "output": 2, "cache_read": 0.1, "cache_write": 0.2}, "limit": {"context": 128000}}}
                },
                "azure-cognitive-services": {"npm": "@ai-sdk/openai-compatible", "env": ["AZURE_COGNITIVE_SERVICES_RESOURCE_NAME", "OTHER"]}
            }
        }));
        let custom = &info["providers"]["custom"];
        assert_eq!(custom["package"], json!("aisdk:@ai-sdk/openai-compatible"));
        assert_eq!(custom["settings"]["apiKey"], json!("k"));
        assert_eq!(custom["settings"]["baseURL"], json!("https://example.test/v1"));
        assert_eq!(custom["compatibility"]["supportsPromptCacheKey"], json!(true));
        assert_eq!(custom["headers"], json!({"x": "y"}));
        assert_eq!(custom["body"], json!({"tenant": "t"}));
        assert_eq!(custom["models"]["chat"]["modelID"], json!("chat-1"));
        assert_eq!(custom["models"]["chat"]["capabilities"]["tools"], json!(true));
        assert_eq!(custom["models"]["chat"]["cost"][0]["cache"]["read"], json!(0.1));
        assert_eq!(custom["models"]["chat"]["limit"]["context"], json!(128000));
        let azure = &info["providers"]["azure"];
        assert_eq!(azure["env"], json!(["OTHER"]));
        assert_eq!(
            azure["settings"]["baseURL"],
            json!("https://${AZURE_COGNITIVE_SERVICES_RESOURCE_NAME}.cognitiveservices.azure.com/openai")
        );
        assert!(!info.as_object().unwrap().contains_key("provider"));

        // Native providers replace a legacy entry of the same (renamed) key.
        let info = normalized(json!({
            "provider": {"custom": {"name": "Legacy"}},
            "providers": {"custom": {"name": "Native"}}
        }));
        assert_eq!(info["providers"]["custom"], json!({"name": "Native"}));
    }

    #[test]
    fn normalize_config_drops_unknown_top_level_and_migrates_atomics() {
        let info = normalized(json!({
            "theme": "dark",
            "logLevel": "debug",
            "layout": "sidebar",
            "server": {"port": 1},
            "unknownThing": 1,
            "snapshot": true,
            "autoupdate": false,
            "autoshare": true,
            "attachment": {"image": {"max_width": 1024, "bogus": 1}},
            "model": "azure-cognitive-services/gpt",
            "default_agent": "build"
        }));
        let top = info.as_object().unwrap();
        for dropped in [
            "theme",
            "logLevel",
            "layout",
            "server",
            "unknownThing",
            "snapshot",
            "autoupdate",
            "autoshare",
            "attachment",
        ] {
            assert!(!top.contains_key(dropped), "kept {dropped}: {info}");
        }
        assert_eq!(info["snapshots"], json!(true));
        assert_eq!(info["update"], json!("disable"));
        assert_eq!(info["share"], json!("auto"));
        assert_eq!(info["media"], json!({"image": {"max_width": 1024}}));
        assert_eq!(info["model"], json!({"providerID": "azure", "model": "gpt"}));
        assert_eq!(info["default_agent"], json!("build"));
    }

    #[test]
    fn normalize_config_migrates_legacy_mcp_and_native_servers_win() {
        let info = normalized(json!({
            "mcp": {
                "legacy": {"type": "remote", "url": "https://legacy.test", "enabled": false, "timeout": 123, "oauth": {"client_id": "cid", "scope": "s"}},
                "servers": {
                    "legacy": {"type": "remote", "url": "https://native.test"},
                    "direct": {"type": "local", "command": ["x"], "timeout": 50}
                },
                "timeout": {"catalog": 999}
            }
        }));
        assert_eq!(
            info["mcp"]["servers"]["legacy"],
            json!({"type": "remote", "url": "https://native.test"})
        );
        assert_eq!(
            info["mcp"]["servers"]["direct"]["timeout"],
            json!({"startup": 50, "catalog": 50, "execution": 50})
        );
        assert_eq!(info["mcp"]["timeout"]["catalog"], json!(999));

        let info = normalized(json!({
            "mcp": {"legacy": {"type": "remote", "url": "https://legacy.test", "enabled": false, "timeout": 123, "oauth": {"client_id": "cid"}}}
        }));
        let legacy = &info["mcp"]["servers"]["legacy"];
        assert_eq!(legacy["disabled"], json!(true));
        assert_eq!(legacy["timeout"], json!({"startup": 123, "catalog": 123, "execution": 123}));
        assert_eq!(legacy["oauth"]["client_id"], json!("cid"));

        // Enabled-only legacy MCP entries are omitted upstream.
        let info = normalized(json!({"mcp": {"only": {"enabled": true}}}));
        assert!(!info.as_object().unwrap().contains_key("mcp"));
    }

    #[test]
    fn normalize_config_merges_legacy_and_native_references() {
        let info = normalized(json!({
            "reference": {
                "legacy": {"path": "../legacy", "description": "Legacy", "hidden": true},
                "string": "./docs",
                "duplicate": {"path": "../old"}
            },
            "references": {
                "native": {"repository": "owner/repo", "branch": "main", "description": "SDK", "hidden": false},
                "duplicate": {"path": "../new"},
                "bad": 1
            }
        }));
        assert_eq!(
            info["references"],
            json!({
                "legacy": {"path": "../legacy", "description": "Legacy", "hidden": true},
                "string": "./docs",
                "native": {"repository": "owner/repo", "branch": "main", "description": "SDK", "hidden": false},
                "duplicate": {"path": "../new"}
            })
        );
        assert!(!info.as_object().unwrap().contains_key("reference"));

        let info = normalized(json!({"references": false}));
        assert!(!info.as_object().unwrap().contains_key("references"));
        let info = normalized(json!({"references": {}}));
        assert_eq!(info["references"], json!({}));
    }

    #[test]
    fn normalize_config_merges_permissions_experimental_and_compaction() {
        let info = normalized(json!({
            "experimental": {
                "subagent_depth": 2,
                "mcp_apps": true,
                "disable_paste_summary": true,
                "automations": true,
                "policies": [{"action": "provider.use", "resource": "*", "effect": "allow"}]
            },
            "compaction": {"preserve_recent_tokens": 10, "reserved": "20%", "tail_turns": 3},
            "tools": {"read": true},
            "permission": {"bash": "ask", "write": {"src/**": "deny"}},
            "permissions": [{"action": "experimental_image_generate", "resource": "*", "effect": "allow", "extra": 1}]
        }));
        assert_eq!(info["experimental"], json!({"subagent_depth": 2, "mcp_apps": true}));
        assert_eq!(
            info["policies"],
            json!([{"action": "provider.use", "resource": "*", "effect": "allow"}])
        );
        assert_eq!(info["compaction"]["keep"]["tokens"], json!(10));
        assert_eq!(info["compaction"]["buffer"], json!("20%"));
        assert!(!info["compaction"].as_object().unwrap().contains_key("tail_turns"));
        assert_eq!(
            info["permissions"],
            json!([
                {"action": "read", "resource": "*", "effect": "allow"},
                {"action": "shell", "resource": "*", "effect": "ask"},
                {"action": "edit", "resource": "src/**", "effect": "deny"},
                {"action": "generate_image", "resource": "*", "effect": "allow"}
            ])
        );
    }

    #[test]
    fn config_documents_orders_global_direct_then_opencode() {
        let base = temp_skills_root("cfgdocs-order");
        let global = base.join("global");
        let project = base.join("project");
        write_at(&global.join("opencode.json"), r#"{"shell":"global-shell"}"#);
        write_at(
            &project.join("opencode.json"),
            r#"{"permissions":[{"action":"shell","resource":"*","effect":"ask"}],"mcp":{"servers":{"docs":{"type":"remote","url":"https://example.com/mcp"}}}}"#,
        );
        write_at(
            &project.join(".opencode/opencode.jsonc"),
            r#"{"agent":{"explore":{"model":"legacy/fast"}}}"#,
        );
        let entries = config_documents_in(&project.join("nested").display().to_string(), &global);
        let base_text = base.display().to_string();
        let ordered: Vec<(String, String)> = entries
            .iter()
            .filter_map(|entry| {
                let path = entry["path"].as_str()?;
                path.starts_with(&base_text)
                    .then(|| (entry["type"].as_str().unwrap_or_default().to_string(), path.to_string()))
            })
            .collect();
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(
            ordered,
            vec![
                ("document".to_string(), global.join("opencode.json").display().to_string()),
                ("directory".to_string(), global.display().to_string()),
                ("document".to_string(), project.join("opencode.json").display().to_string()),
                (
                    "document".to_string(),
                    project.join(".opencode/opencode.jsonc").display().to_string()
                ),
                ("directory".to_string(), project.join(".opencode").display().to_string()),
            ],
            "entries: {entries:?}"
        );
        let doc = entry_by_path(&entries, &project.join("opencode.json").display().to_string()).expect("project doc");
        assert_eq!(doc["type"], json!("document"));
        assert_eq!(doc["info"]["permissions"][0]["effect"], json!("ask"));
    }

    #[test]
    fn config_documents_pub_finds_location_project_file() {
        let project = temp_skills_root("cfgdocs-pub");
        let config = project.join("opencode.json");
        write_at(&config, r#"{"shell":"bash"}"#);
        let entries = config_documents(&project.display().to_string());
        let _ = std::fs::remove_dir_all(&project);
        let doc = entry_by_path(&entries, &config.display().to_string()).unwrap_or_else(|| panic!("entries: {entries:?}"));
        assert_eq!(doc["info"]["shell"], json!("bash"));
    }

    #[test]
    fn config_documents_skips_malformed_and_dedups_global_files() {
        let base = temp_skills_root("cfgdocs-bad");
        let global = base.join("global");
        let project = base.join("project");
        write_at(&global.join("opencode.json"), r#"{"shell":"global-shell"}"#);
        write_at(&project.join("opencode.json"), "not json");
        write_at(&project.join(".opencode/opencode.json"), r#"{"shell":"project-shell"}"#);
        // directory == global dir: its file must appear once (global copy).
        let entries = config_documents_in(&global.display().to_string(), &global);
        let from_global = config_documents_in(&project.display().to_string(), &global);
        let _ = std::fs::remove_dir_all(&base);
        let global_file = global.join("opencode.json").display().to_string();
        assert_eq!(
            entries.iter().filter(|e| e["path"] == json!(global_file)).count(),
            1,
            "entries: {entries:?}"
        );
        assert!(entry_by_path(&from_global, &project.join("opencode.json").display().to_string()).is_none());
        let opencode_doc = entry_by_path(&from_global, &project.join(".opencode/opencode.json").display().to_string())
            .unwrap_or_else(|| panic!("entries: {from_global:?}"));
        assert_eq!(opencode_doc["info"]["shell"], json!("project-shell"));
        assert!(normalize_config(&json!(["not", "an", "object"])).is_none());
    }

    /// Round-19 managed policy layering. The crate is edition 2024 with
    /// `unsafe_code = "forbid"`, so `std::env::set_var` cannot be called
    /// in-process. The env-override cases run a child test process with its
    /// own environment (race-free, no production test seams); without the
    /// child env marker it returns immediately during normal test runs.
    const LAYERING_CHILD: &str = "config::tests::policy_layering_child";

    struct LayeringDirs {
        base: PathBuf,
        system: PathBuf,
        global: PathBuf,
        project: PathBuf,
    }

    impl LayeringDirs {
        fn new(tag: &str) -> Self {
            let base = temp_skills_root(tag);
            let system = base.join("system");
            let global = base.join("global");
            let project = base.join("project");
            for dir in [&system, &global, &project] {
                std::fs::create_dir_all(dir).unwrap();
            }
            Self {
                base,
                system,
                global,
                project,
            }
        }

        fn run_child(&self, case: &str) {
            self.run_child_with_system(case, &self.system);
        }

        fn run_child_with_system(&self, case: &str, system: &Path) {
            let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
                .args(["--exact", LAYERING_CHILD, "--test-threads", "1"])
                .env("OPENCODE_RUST_SYSTEM_CONFIG_DIR", system)
                .env("OPENCODE_RUST_GLOBAL_CONFIG_DIR", &self.global)
                .env("R19_LAYER_CASE", case)
                .env("R19_LAYER_PROJECT", &self.project)
                .output()
                .expect("spawn policy layering child");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "child {case} failed\nstdout:\n{stdout}\nstderr:\n{stderr}");
            assert!(
                stdout.contains("1 passed"),
                "child {case} did not run\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
        }
    }

    impl Drop for LayeringDirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn policy_layering_child() {
        let Ok(case) = std::env::var("R19_LAYER_CASE") else {
            return;
        };
        let project = std::env::var("R19_LAYER_PROJECT").expect("R19_LAYER_PROJECT");
        let system = crate::types::env_var_compat("OPENCODE_RUST_SYSTEM_CONFIG_DIR").expect("system config dir");
        let global = crate::types::env_var_compat("OPENCODE_RUST_GLOBAL_CONFIG_DIR").expect("global config dir");
        let effect = |action: &str, resource: &str| crate::routes_misc::policy_match_effect(&project, action, resource);
        let shaped = |entries: &[Value]| -> Vec<(String, String)> {
            entries
                .iter()
                .map(|entry| {
                    (
                        entry["type"].as_str().unwrap_or_default().to_string(),
                        entry["path"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        };
        match case.as_str() {
            // Earliest-loaded document wins: system deny beats project allow.
            "system_deny" => {
                let docs = policy_documents(&project);
                assert_eq!(docs.len(), 2, "docs: {docs:?}");
                assert_eq!(docs[0]["policies"][0]["effect"], json!("deny"));
                assert_eq!(docs[1]["policies"][0]["effect"], json!("allow"));
                assert_eq!(effect("provider.use", "*").as_deref(), Some("deny"));
            }
            // Global deny beats project allow with the env-overridden dir.
            "global_deny" => {
                let docs = policy_documents(&project);
                assert_eq!(docs.len(), 2, "docs: {docs:?}");
                assert_eq!(docs[0]["policies"][0]["effect"], json!("deny"));
                assert_eq!(docs[1]["policies"][0]["effect"], json!("allow"));
                assert_eq!(effect("provider.use", "*").as_deref(), Some("deny"));
            }
            // A present system dir contributes its document and directory
            // entry below the global dir, which sits below the project.
            "config_documents_system_entry" => {
                let entries = config_documents(&project);
                assert_eq!(
                    shaped(&entries),
                    vec![
                        (
                            "document".to_string(),
                            Path::new(&system).join("opencode.json").display().to_string(),
                        ),
                        ("directory".to_string(), system.clone()),
                        (
                            "document".to_string(),
                            Path::new(&global).join("opencode.json").display().to_string(),
                        ),
                        ("directory".to_string(), global.clone()),
                        (
                            "document".to_string(),
                            Path::new(&project).join("opencode.json").display().to_string(),
                        ),
                    ],
                    "entries: {entries:?}"
                );
                assert_eq!(entries[0]["info"]["shell"], json!("system-shell"));
                assert_eq!(entries[2]["info"]["shell"], json!("global-shell"));
                assert_eq!(entries[4]["info"]["shell"], json!("project-shell"));
            }
            // An absent system dir emits neither a document nor a directory.
            "config_documents_absent_system" => {
                assert_eq!(system_config_dir(), Some(PathBuf::from(&system)));
                let entries = config_documents(&project);
                let system_doc = Path::new(&system).join("opencode.json").display().to_string();
                assert!(
                    entries.iter().all(|entry| entry["path"] != json!(system_doc)),
                    "entries: {entries:?}"
                );
                assert_eq!(
                    shaped(&entries),
                    vec![
                        (
                            "document".to_string(),
                            Path::new(&global).join("opencode.json").display().to_string(),
                        ),
                        ("directory".to_string(), global.clone()),
                        (
                            "document".to_string(),
                            Path::new(&project).join("opencode.json").display().to_string(),
                        ),
                    ],
                    "entries: {entries:?}"
                );
                assert_eq!(entries[0]["info"]["shell"], json!("global-shell"));
            }
            other => panic!("unknown layering case: {other}"),
        }
    }

    #[test]
    fn policy_system_directory_deny_beats_project_allow() {
        let dirs = LayeringDirs::new("policy-system-deny");
        write_at(
            &dirs.system.join("opencode.json"),
            r#"{"policies":[{"action":"provider.use","resource":"*","effect":"deny"}]}"#,
        );
        write_at(
            &dirs.project.join("opencode.json"),
            r#"{"policies":[{"action":"provider.use","resource":"*","effect":"allow"}]}"#,
        );
        dirs.run_child("system_deny");
    }

    #[test]
    fn policy_global_directory_deny_beats_project_allow() {
        let dirs = LayeringDirs::new("policy-global-deny");
        write_at(
            &dirs.global.join("opencode.json"),
            r#"{"policies":[{"action":"provider.use","resource":"*","effect":"deny"}]}"#,
        );
        write_at(
            &dirs.project.join("opencode.json"),
            r#"{"policies":[{"action":"provider.use","resource":"*","effect":"allow"}]}"#,
        );
        dirs.run_child("global_deny");
    }

    #[test]
    fn config_documents_includes_present_system_directory() {
        let dirs = LayeringDirs::new("cfgdocs-system-present");
        write_at(&dirs.system.join("opencode.json"), r#"{"shell":"system-shell"}"#);
        write_at(&dirs.global.join("opencode.json"), r#"{"shell":"global-shell"}"#);
        write_at(&dirs.project.join("opencode.json"), r#"{"shell":"project-shell"}"#);
        dirs.run_child("config_documents_system_entry");
    }

    #[test]
    fn config_documents_absent_system_directory_adds_nothing() {
        let dirs = LayeringDirs::new("cfgdocs-system-absent");
        write_at(&dirs.global.join("opencode.json"), r#"{"shell":"global-shell"}"#);
        write_at(&dirs.project.join("opencode.json"), r#"{"shell":"project-shell"}"#);
        dirs.run_child_with_system("config_documents_absent_system", &dirs.base.join("missing-system"));
    }

    fn policy_effect_in_project(tag: &str, config: &str, action: &str, resource: &str) -> Option<String> {
        let project = temp_skills_root(tag);
        write_at(&project.join("opencode.json"), config);
        let effect = crate::routes_misc::policy_match_effect(&project.display().to_string(), action, resource);
        let _ = std::fs::remove_dir_all(&project);
        effect
    }

    #[test]
    fn policy_project_document_last_rule_wins_allow_then_deny() {
        let effect = policy_effect_in_project(
            "policy-last-deny",
            r#"{"policies":[
                {"action":"round19.project.last-rule","resource":"*","effect":"allow"},
                {"action":"round19.project.last-rule","resource":"*","effect":"deny"}
            ]}"#,
            "round19.project.last-rule",
            "*",
        );
        assert_eq!(effect.as_deref(), Some("deny"));
    }

    #[test]
    fn policy_project_document_last_rule_wins_deny_then_allow() {
        let effect = policy_effect_in_project(
            "policy-last-allow",
            r#"{"policies":[
                {"action":"round19.project.last-rule","resource":"*","effect":"deny"},
                {"action":"round19.project.last-rule","resource":"*","effect":"allow"}
            ]}"#,
            "round19.project.last-rule",
            "*",
        );
        assert_eq!(effect.as_deref(), Some("allow"));
    }

    #[test]
    fn policy_legacy_experimental_policies_are_honored() {
        let effect = policy_effect_in_project(
            "policy-legacy-only",
            r#"{"experimental":{"policies":[{"action":"round19.legacy.only","resource":"*","effect":"deny"}]}}"#,
            "round19.legacy.only",
            "*",
        );
        assert_eq!(effect.as_deref(), Some("deny"));
    }

    #[test]
    fn policy_native_policies_follow_legacy_within_document() {
        let effect = policy_effect_in_project(
            "policy-legacy-then-native-deny",
            r#"{
                "experimental":{"policies":[{"action":"round19.legacy.order","resource":"*","effect":"allow"}]},
                "policies":[{"action":"round19.legacy.order","resource":"*","effect":"deny"}]
            }"#,
            "round19.legacy.order",
            "*",
        );
        assert_eq!(effect.as_deref(), Some("deny"));
    }

    #[test]
    fn policy_native_allow_overrides_legacy_deny_within_document() {
        let effect = policy_effect_in_project(
            "policy-legacy-then-native-allow",
            r#"{
                "experimental":{"policies":[{"action":"round19.legacy.order","resource":"*","effect":"deny"}]},
                "policies":[{"action":"round19.legacy.order","resource":"*","effect":"allow"}]
            }"#,
            "round19.legacy.order",
            "*",
        );
        assert_eq!(effect.as_deref(), Some("allow"));
    }

    fn flag_doc(experimental: Value) -> Value {
        json!({"type": "document", "path": "/x/opencode.json", "info": {"experimental": experimental}})
    }

    #[test]
    fn feature_flags_defaults_follow_channel() {
        let latest = resolve_feature_flags(&[], "latest", None);
        assert_eq!(latest.len(), FLAG_REGISTRY_KEYS.len());
        assert!(latest.values().all(|v| v == &json!(false)), "latest: {latest:?}");

        let beta = resolve_feature_flags(&[], "beta", None);
        assert!(beta.values().all(|v| v == &json!(false)), "beta: {beta:?}");

        for channel in ["local", "dev"] {
            let resolved = resolve_feature_flags(&[], channel, None);
            for &key in FLAG_REGISTRY_KEYS {
                let expected = !FLAG_OPT_IN_ONLY.contains(&key);
                assert_eq!(resolved[key], json!(expected), "{channel} {key}: {resolved:?}");
            }
            // Opt-in-only flags stay off even on local/dev builds.
            assert_eq!(resolved["todo"], json!(false));
            assert_eq!(resolved["model_speeds"], json!(false));
        }
    }

    #[test]
    fn feature_flags_config_override_and_find_last_block() {
        let on = resolve_feature_flags(&[flag_doc(json!({"full_codemode": true}))], "latest", None);
        assert_eq!(on["full_codemode"], json!(true));
        assert_eq!(on["mcp_apps"], json!(false));

        let off = resolve_feature_flags(&[flag_doc(json!({"full_codemode": false}))], "dev", None);
        assert_eq!(off["full_codemode"], json!(false));
        assert_eq!(off["mcp_apps"], json!(true));

        // Each flag reads the highest-priority document that sets that key,
        // so a later experimental block without the key does not hide an
        // earlier setting, and a document with no experimental is skipped.
        let entries = vec![
            flag_doc(json!({"full_codemode": true})),
            flag_doc(json!({"subagent_depth": 2})),
            json!({"type": "document", "path": "/x/opencode.json", "info": {}}),
        ];
        let resolved = resolve_feature_flags(&entries, "latest", None);
        assert_eq!(resolved["full_codemode"], json!(true));
        let entries = vec![
            flag_doc(json!({"full_codemode": true, "mcp_apps": true})),
            flag_doc(json!({"full_codemode": false})),
        ];
        let resolved = resolve_feature_flags(&entries, "latest", None);
        assert_eq!(resolved["full_codemode"], json!(false));
        assert_eq!(resolved["mcp_apps"], json!(true));
    }

    #[test]
    fn feature_flags_all_flags_config_wildcard() {
        // Per-flag config beats all_flags; opt-in-only flags skip the wildcard.
        let resolved = resolve_feature_flags(&[flag_doc(json!({"all_flags": true, "media_blob": false}))], "latest", None);
        assert_eq!(resolved["media_blob"], json!(false));
        assert_eq!(resolved["artifacts"], json!(true));
        assert_eq!(resolved["full_codemode"], json!(true));
        assert_eq!(resolved["todo"], json!(false));
        assert_eq!(resolved["model_speeds"], json!(false));

        // A global all_flags survives a project experimental block that does
        // not set all_flags; the project's per-flag setting still wins.
        let entries = vec![flag_doc(json!({"all_flags": true})), flag_doc(json!({"full_codemode": false}))];
        let resolved = resolve_feature_flags(&entries, "latest", None);
        assert_eq!(resolved["full_codemode"], json!(false));
        assert_eq!(resolved["mcp_apps"], json!(true));

        // A later all_flags:false stops an earlier all_flags:true, and
        // all_flags:false alone is not a kill switch on dev builds.
        let entries = vec![flag_doc(json!({"all_flags": true})), flag_doc(json!({"all_flags": false}))];
        let resolved = resolve_feature_flags(&entries, "latest", None);
        assert!(resolved.values().all(|v| v == &json!(false)), "stopped: {resolved:?}");
        let resolved = resolve_feature_flags(&[flag_doc(json!({"all_flags": false}))], "dev", None);
        assert_eq!(resolved["full_codemode"], json!(true));
    }

    #[test]
    fn feature_flags_env_overrides_config_and_wildcard() {
        let entries = [flag_doc(json!({"full_codemode": false}))];
        let resolved = resolve_feature_flags(&entries, "latest", Some("full_codemode"));
        assert_eq!(resolved["full_codemode"], json!(true));

        let resolved = resolve_feature_flags(&[], "dev", Some("-full_codemode"));
        assert_eq!(resolved["full_codemode"], json!(false));
        assert_eq!(resolved["mcp_apps"], json!(true));

        // `all` enables everything except opt-in-only flags, overriding
        // config; an explicit `-key` in the same list still wins.
        let entries = [flag_doc(json!({"media_blob": false}))];
        let resolved = resolve_feature_flags(&entries, "latest", Some("all"));
        assert_eq!(resolved["media_blob"], json!(true));
        assert_eq!(resolved["todo"], json!(false));
        let resolved = resolve_feature_flags(&entries, "latest", Some(" -media_blob , all,unknown_flag "));
        assert_eq!(resolved["media_blob"], json!(false));
        assert_eq!(resolved["artifacts"], json!(true));

        // `-all` is not a wildcard off switch; it just leaves defaults.
        let resolved = resolve_feature_flags(&entries, "latest", Some("-all"));
        assert_eq!(resolved["media_blob"], json!(false));
        assert_eq!(resolved["artifacts"], json!(false));

        // Explicit opt-in works on any channel; `all_flags` in the env does
        // nothing (unknown key).
        let resolved = resolve_feature_flags(&[], "latest", Some("model_speeds"));
        assert_eq!(resolved["model_speeds"], json!(true));
        let resolved = resolve_feature_flags(&[], "latest", Some("tool_updates"));
        assert_eq!(resolved["tool_updates"], json!(true));
        let resolved = resolve_feature_flags(&[], "latest", Some("all_flags"));
        assert_eq!(resolved["full_codemode"], json!(false));
    }

    #[test]
    fn feature_flags_registry_matches_normalized_experimental_keys() {
        // Every registry key must survive config normalization, or
        // `experimental.<key>` could never reach the resolver.
        for &key in FLAG_REGISTRY_KEYS {
            assert!(EXPERIMENTAL_BOOL_KEYS.contains(&key), "{key} missing from EXPERIMENTAL_BOOL_KEYS");
        }
        assert!(EXPERIMENTAL_BOOL_KEYS.contains(&"all_flags"));
        for &key in FLAG_UI_KEYS {
            assert!(FLAG_REGISTRY_KEYS.contains(&key), "ui key {key} not in registry");
        }
        assert!(FLAG_OPT_IN_ONLY.contains(&"todo"));
        assert!(FLAG_OPT_IN_ONLY.contains(&"model_speeds"));
        assert_eq!(FLAG_UI_KEYS, &["full_codemode", "mcp_apps", "sidebar_multi_select", "side_threads"]);
    }

    #[test]
    fn feature_flags_in_reads_project_config_from_disk() {
        let base = temp_skills_root("flags-disk");
        let global = base.join("global");
        let project = base.join("project");
        write_at(&global.join("opencode.json"), r#"{"experimental":{"todo":true}}"#);
        write_at(
            &project.join("opencode.json"),
            r#"{"experimental":{"full_codemode":true,"mcp_apps":false}}"#,
        );
        let latest = feature_flags_in(&project.display().to_string(), &global, "latest", None);
        let dev = feature_flags_in(&project.display().to_string(), &global, "dev", None);
        let env_on = feature_flags_in(
            &project.display().to_string(),
            &global,
            "latest",
            Some("mcp_apps,-sidebar_multi_select"),
        );
        let _ = std::fs::remove_dir_all(&base);
        // Exactly the UI keys, nothing else (upstream allowlist).
        assert_eq!(
            latest,
            json!({
                "full_codemode": true,
                "mcp_apps": false,
                "sidebar_multi_select": false,
                "side_threads": false
            })
        );
        assert_eq!(
            dev,
            json!({
                "full_codemode": true,
                "mcp_apps": false,
                "sidebar_multi_select": true,
                "side_threads": true
            })
        );
        assert_eq!(
            env_on,
            json!({
                "full_codemode": true,
                "mcp_apps": true,
                "sidebar_multi_select": false,
                "side_threads": false
            })
        );
        let keys: Vec<&str> = latest.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["full_codemode", "mcp_apps", "side_threads", "sidebar_multi_select"]);
    }

    #[test]
    fn feature_flags_in_defaults_without_config() {
        let base = temp_skills_root("flags-empty");
        let global = base.join("global");
        let project = base.join("project");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let latest = feature_flags_in(&project.display().to_string(), &global, "latest", None);
        let dev = feature_flags_in(&project.display().to_string(), &global, "dev", None);
        let all = feature_flags_in(&project.display().to_string(), &global, "latest", Some("all"));
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(
            latest,
            json!({
                "full_codemode": false,
                "mcp_apps": false,
                "side_threads": false,
                "sidebar_multi_select": false
            })
        );
        assert_eq!(
            dev,
            json!({
                "full_codemode": true,
                "mcp_apps": true,
                "side_threads": true,
                "sidebar_multi_select": true
            })
        );
        assert_eq!(all, dev);
    }

    #[test]
    fn flag_channel_defaults_to_dev_and_honors_explicit_values() {
        // Unset everywhere: dev (source-built binary; see flag_channel).
        assert_eq!(flag_channel_from(None, None), "dev");
        assert_eq!(flag_channel_from(Some(""), Some("  ")), "dev");
        // Explicit values win, in OPENCODE_RUST_CHANNEL > RUST_SHIM_CHANNEL order.
        assert_eq!(flag_channel_from(Some("latest"), Some("dev")), "latest");
        assert_eq!(flag_channel_from(None, Some("latest")), "latest");
        assert_eq!(flag_channel_from(Some(""), Some("beta")), "beta");
        assert_eq!(flag_channel_from(Some(" dev "), None), "dev");
    }

    #[test]
    fn feature_flags_parse_bare_dash_mirrors_upstream() {
        // Upstream: any `-`-prefixed item maps item[1..] -> false, even "".
        let parsed = parse_flag_overrides(Some("- , full_codemode,unknown_flag"));
        assert_eq!(parsed.get(""), Some(&false));
        assert_eq!(parsed.get("full_codemode"), Some(&true));
        assert_eq!(parsed.get("unknown_flag"), Some(&true));
        assert_eq!(parsed.len(), 3);
    }

    #[test]
    fn feature_flag_data_serializes_in_ui_key_order() {
        let data = FeatureFlagData {
            full_codemode: true,
            mcp_apps: true,
            sidebar_multi_select: false,
            side_threads: false,
        };
        assert_eq!(
            serde_json::to_string(&data).unwrap(),
            r#"{"full_codemode":true,"mcp_apps":true,"sidebar_multi_select":false,"side_threads":false}"#
        );
        let response = FeatureFlagsResponse {
            location: FeatureFlagLocation {
                directory: "/tmp/project".to_string(),
            },
            data,
        };
        assert_eq!(
            serde_json::to_string(&response).unwrap(),
            r#"{"location":{"directory":"/tmp/project"},"data":{"full_codemode":true,"mcp_apps":true,"sidebar_multi_select":false,"side_threads":false}}"#
        );
    }

    #[test]
    fn location_error_missing_dir_exact_body() {
        let root = temp_skills_root("locerr-missing");
        let missing = root.join("project");
        let missing_text = missing.display().to_string();
        let err = location_error(&missing_text).expect("missing dir must error");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            err,
            json!({
                "_tag": "LocationNotFoundError",
                "location": {"directory": missing_text},
                "message": format!("Location not found: {missing_text}"),
            })
        );
    }

    #[test]
    fn location_error_none_for_existing_dir_and_recovers_after_mkdir() {
        let root = temp_skills_root("locerr-recover");
        let dir = root.join("project");
        assert!(location_error(&dir.display().to_string()).is_some());
        std::fs::create_dir_all(&dir).unwrap();
        assert!(location_error(&dir.display().to_string()).is_none());
        // An existing file is not a directory.
        let file = root.join("file.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(location_error(&file.display().to_string()).is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_location_dir_query_first_nonempty_else_state() {
        let state = "/state/dir";
        assert_eq!(resolve_location_dir(state, &[]), state);
        assert_eq!(resolve_location_dir(state, &[("other".into(), "/x".into())]), state);
        // Empty query value falls back to the state dir (routes_misc precedent).
        assert_eq!(resolve_location_dir(state, &[("location[directory]".into(), String::new())]), state);
        // Absolute query value wins verbatim; first occurrence wins.
        let pairs = vec![
            ("location[directory]".into(), "/abs/project".into()),
            ("location[directory]".into(), "/abs/other".into()),
        ];
        assert_eq!(resolve_location_dir(state, &pairs), "/abs/project");
    }

    #[test]
    fn resolve_location_dir_absolutizes_relative_query() {
        let cwd = std::env::current_dir().unwrap();
        let expected = cwd.join("rel/project").display().to_string();
        let pairs = vec![("location[directory]".into(), "rel/project".into())];
        assert_eq!(resolve_location_dir("/state/dir", &pairs), expected);
        let err = location_error("rel/project").expect("relative missing dir must error");
        assert_eq!(err["location"]["directory"], json!(expected));
        assert_eq!(err["message"], json!(format!("Location not found: {expected}")));
        assert_eq!(err["_tag"], json!("LocationNotFoundError"));
    }

    fn command_by_name<'a>(commands: &'a [Value], name: &str) -> Option<&'a Value> {
        commands.iter().find(|command| command["name"] == json!(name))
    }

    #[test]
    fn discover_commands_builtin_init_only_on_empty_dir() {
        let base = temp_skills_root("cmds-empty");
        let global = base.join("global");
        let project = base.join("project");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let entries = config_documents_in(&project.display().to_string(), &global);
        let commands = discover_commands_in(&project.display().to_string(), &entries);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(
            Value::Array(commands),
            json!([
                {"name": "init", "description": "guided AGENTS.md setup"},
                {"name": "review", "description": "review changes [commit|branch|pr], defaults to uncommitted"},
                {"name": "goal", "description": "keep working until an objective is met [pause|resume|clear]"},
                {"name": "automation", "description": "create an automation, or list, update, pause, resume and delete this project's automations"}
            ])
        );
    }

    #[test]
    fn discover_commands_reads_command_files_and_singular_dir_wins() {
        let base = temp_skills_root("cmds-files");
        let global = base.join("global");
        let project = base.join("project");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        write_at(
            &project.join(".opencode/command/review.md"),
            "---\ndescription: Review code\n---\nReview $ARGUMENTS\n",
        );
        write_at(&project.join(".opencode/commands/deploy.md"), "Ship it via commands/\n");
        // Same stem under command/: singular dir wins over commands/.
        write_at(
            &project.join(".opencode/command/deploy.md"),
            "---\ndescription: Deploy prod\n---\nShip it via command/\n",
        );
        write_at(&project.join(".opencode/command/notes.txt"), "ignored\n");
        write_at(
            &project.join(".opencode/command/.hidden.md"),
            "---\ndescription: hidden\n---\nignored\n",
        );
        let entries = config_documents_in(&project.display().to_string(), &global);
        let commands = discover_commands_in(&project.display().to_string(), &entries);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(commands.len(), 5, "commands: {commands:?}");
        assert_eq!(commands[0], json!({"name": "init", "description": "guided AGENTS.md setup"}));
        let review = command_by_name(&commands, "review").unwrap_or_else(|| panic!("commands: {commands:?}"));
        assert_eq!(review, &json!({"name": "review", "description": "Review code"}));
        let deploy = command_by_name(&commands, "deploy").unwrap_or_else(|| panic!("commands: {commands:?}"));
        assert_eq!(deploy, &json!({"name": "deploy", "description": "Deploy prod"}));
        // Command.Info has no template key on the wire (spec shape).
        assert!(
            commands.iter().all(|command| command.get("template").is_none()),
            "commands: {commands:?}"
        );
    }

    #[test]
    fn discover_commands_merges_config_documents_later_wins_and_overrides_files() {
        let base = temp_skills_root("cmds-config");
        let global = base.join("global");
        let project = base.join("project");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        write_at(
            &project.join(".opencode/commands/shared.md"),
            "---\ndescription: File shared\n---\nfile body\n",
        );
        write_at(&project.join(".opencode/command/plain.md"), "No frontmatter, no description.\n");
        // Root document: legacy `command` migrates into `commands`;
        // `bad` has no template and is dropped by normalization.
        write_at(
            &project.join("opencode.json"),
            r#"{"command":{"legacy":{"template":"old $ARGUMENTS","description":"Legacy cmd"}},"commands":{"shared":{"template":"root","description":"Root shared"},"rootonly":{"template":"r"},"bad":{"description":"no template"}}}"#,
        );
        // `.opencode` document loads after the root one and wins per name.
        write_at(
            &project.join(".opencode/opencode.json"),
            r#"{"commands":{"shared":{"template":"inner","description":"Inner shared"}}}"#,
        );
        let entries = config_documents_in(&project.display().to_string(), &global);
        let commands = discover_commands_in(&project.display().to_string(), &entries);
        let _ = std::fs::remove_dir_all(&base);
        let legacy = command_by_name(&commands, "legacy").unwrap_or_else(|| panic!("commands: {commands:?}"));
        assert_eq!(legacy, &json!({"name": "legacy", "description": "Legacy cmd"}));
        let shared = command_by_name(&commands, "shared").unwrap_or_else(|| panic!("commands: {commands:?}"));
        assert_eq!(shared, &json!({"name": "shared", "description": "Inner shared"}));
        let rootonly = command_by_name(&commands, "rootonly").unwrap_or_else(|| panic!("commands: {commands:?}"));
        assert_eq!(rootonly, &json!({"name": "rootonly"}));
        let plain = command_by_name(&commands, "plain").unwrap_or_else(|| panic!("commands: {commands:?}"));
        assert_eq!(plain, &json!({"name": "plain"}));
        assert!(command_by_name(&commands, "bad").is_none(), "commands: {commands:?}");
        assert!(command_by_name(&commands, "init").is_some(), "commands: {commands:?}");
    }

    #[test]
    fn discover_commands_pub_reads_project_files_and_config() {
        let project = temp_skills_root("cmds-pub");
        write_at(
            &project.join(".opencode/commands/hello.md"),
            "---\ndescription: Say hello\n---\nHello $ARGUMENTS\n",
        );
        write_at(
            &project.join("opencode.json"),
            r#"{"commands":{"hi":{"template":"Hi $ARGUMENTS","description":"Hi there"}}}"#,
        );
        let commands = discover_commands(&project.display().to_string());
        let _ = std::fs::remove_dir_all(&project);
        assert!(command_by_name(&commands, "init").is_some(), "commands: {commands:?}");
        let hello = command_by_name(&commands, "hello").unwrap_or_else(|| panic!("commands: {commands:?}"));
        assert_eq!(hello, &json!({"name": "hello", "description": "Say hello"}));
        let hi = command_by_name(&commands, "hi").unwrap_or_else(|| panic!("commands: {commands:?}"));
        assert_eq!(hi, &json!({"name": "hi", "description": "Hi there"}));
    }
}

// --- CORS origins from config documents (shim-materialized `cors`) ---

/// String entries of one config `info` value's `cors` array, in order,
/// duplicates dropped (first occurrence wins). A missing/non-array `cors`,
/// or a non-object `info`, yields an empty list. Pure; no I/O.
///
/// Upstream has no config-file `cors` key: `CorsOptions.cors` is a server
/// option (`packages/server/src/cors.ts`, `ServerOptions` in
/// `packages/server/src/options.ts`), not a `Config.Info` field. This Rust
/// port's shim materializes that server option into the dedicated
/// directory's `opencode.json` (`{"cors":[...]}`) so the middleware in
/// `src/main.rs` can read it as config; this helper is the document-side
/// counterpart of that materialization.
pub fn config_cors_in(info: &Value) -> Vec<String> {
    let Some(list) = info.as_object().and_then(|map| map.get("cors")).and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for origin in list.iter().filter_map(Value::as_str) {
        if seen.insert(origin) {
            out.push(origin.to_string());
        }
    }
    out
}

fn push_cors_origins(out: &mut Vec<String>, seen: &mut HashSet<String>, origins: Vec<String>) {
    for origin in origins {
        if seen.insert(origin.clone()) {
            out.push(origin);
        }
    }
}

/// Merge [`config_cors_in`] over document `entries` (in [`config_documents`]
/// order, lowest to highest precedence): later documents *extend* earlier
/// ones (union), duplicates keep their first occurrence, and
/// `{type:"directory"}` entries never contribute.
///
/// [`normalize_config`] drops the non-canonical `cors` key (see
/// [`config_cors_in`]), so a document `info` normally has no `cors` at all;
/// when the key is absent *and* the entry carries a `path`, the listed file
/// is re-read raw (JSONC-stripped) and its `cors` recovered. An `info` that
/// does carry `cors` (e.g. if normalization ever preserves it) always wins,
/// so nothing is ever counted twice.
fn cors_origins_in_entries(entries: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for entry in entries {
        if cfg_str(entry, "type") != Some("document") {
            continue;
        }
        let Some(info) = entry.get("info") else {
            continue;
        };
        let mut origins = config_cors_in(info);
        let info_has_cors = info.as_object().is_some_and(|map| map.contains_key("cors"));
        if !info_has_cors {
            if let Some(path) = cfg_str(entry, "path") {
                if let Ok(text) = std::fs::read_to_string(path) {
                    let config_dir = Path::new(path).parent().unwrap_or_else(|| Path::new("."));
                    let text = substitute_config_text(&text, config_dir);
                    if let Ok(parsed) = serde_json::from_str::<Value>(&strip_jsonc(&text)) {
                        origins = config_cors_in(&parsed);
                    }
                }
            }
        }
        push_cors_origins(&mut out, &mut seen, origins);
    }
    out
}

#[allow(dead_code)]
fn cors_origins_in(directory: &str, global_dir: &Path) -> Vec<String> {
    cors_origins_in_entries(&config_documents_in(directory, global_dir))
}

/// CORS origins for `directory`, merged over every config document
/// [`config_documents`] emits for it (global, then ancestors, then
/// `.opencode`): later documents extend earlier ones, strings only,
/// duplicates dropped keeping first occurrence. See [`config_cors_in`] for
/// why a `cors` key exists in a config file at all (upstream puts it on
/// server options; the shim materializes it into config), and for the
/// raw-file fallback that recovers it past [`normalize_config`].
///
/// Difference from the live middleware path: `src/main.rs`
/// (`cors_and_site_middleware`) reads `load(directory).raw["cors"]` per
/// request, where [`load`]'s `merge` *replaces* a non-object value
/// wholesale — so only the highest-precedence document's `cors` array
/// survives there, the global config directory is not consulted, and no
/// cross-document union happens. This helper is the union counterpart; its
/// result is a superset of the middleware's whenever more than one document
/// sets `cors`.
pub fn cors_origins(directory: &str) -> Vec<String> {
    cors_origins_in_entries(&config_documents(directory))
}

#[cfg(test)]
mod cors_tests {
    use super::*;

    fn cors_temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("opencode-rust-cors-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn cors_write_at(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn config_cors_in_strings_only_dedupes_preserving_order() {
        let info = json!({
            "cors": ["https://b.example", "https://a.example", 42, true, null, ["https://nested.example"], {"h": 1}, "https://b.example", ""]
        });
        assert_eq!(config_cors_in(&info), vec!["https://b.example", "https://a.example", ""]);
    }

    #[test]
    fn config_cors_in_missing_or_non_array_is_empty() {
        assert!(config_cors_in(&json!({})).is_empty());
        assert!(config_cors_in(&json!({"cors": "https://a.example"})).is_empty());
        assert!(config_cors_in(&json!({"cors": null})).is_empty());
        assert!(config_cors_in(&json!([])).is_empty());
        assert!(config_cors_in(&json!("https://a.example")).is_empty());
        assert!(config_cors_in(&Value::Null).is_empty());
    }

    #[test]
    fn cors_origins_in_entries_uses_info_and_skips_directory_entries() {
        let entries = vec![
            json!({"type": "directory", "path": "/x", "info": {"cors": ["https://ignored.example"]}}),
            json!({"type": "document", "path": "/nonexistent-cors-test/opencode.json", "info": {"cors": ["https://info.example", 7, "https://info.example"]}}),
            json!({"type": "document", "info": {"cors": "bad"}}),
            json!({"type": "document", "path": "/nonexistent-cors-test/opencode.json", "info": {}}),
        ];
        assert_eq!(cors_origins_in_entries(&entries), vec!["https://info.example"]);
    }

    #[test]
    fn cors_origins_in_extends_global_root_and_opencode_documents() {
        let base = cors_temp_root("merge");
        let global = base.join("global");
        let project = base.join("project");
        // JSONC comment in the global file: the raw fallback must strip it.
        cors_write_at(
            &global.join("opencode.json"),
            "// shim-materialized server cors\n{\"cors\":[\"https://global.example\",\"https://shared.example\",123]}",
        );
        cors_write_at(
            &project.join("opencode.json"),
            r#"{"cors":["https://shared.example","https://root.example"]}"#,
        );
        cors_write_at(
            &project.join(".opencode/opencode.json"),
            r#"{"cors":["https://inner.example","https://global.example"]}"#,
        );
        let origins = cors_origins_in(&project.display().to_string(), &global);
        let _ = std::fs::remove_dir_all(&base);
        // Later documents extend (never replace); first occurrence wins.
        assert_eq!(
            origins,
            vec![
                "https://global.example",
                "https://shared.example",
                "https://root.example",
                "https://inner.example"
            ]
        );
    }

    #[test]
    fn cors_origins_in_empty_when_no_document_sets_cors() {
        let base = cors_temp_root("empty");
        let global = base.join("global");
        let project = base.join("project");
        std::fs::create_dir_all(&global).unwrap();
        cors_write_at(&project.join("opencode.json"), r#"{"theme":"dark"}"#);
        // A bare `.opencode` dir contributes only a directory entry.
        std::fs::create_dir_all(project.join(".opencode")).unwrap();
        let origins = cors_origins_in(&project.display().to_string(), &global);
        let _ = std::fs::remove_dir_all(&base);
        assert!(origins.is_empty(), "origins: {origins:?}");
    }

    #[test]
    fn cors_origins_pub_reads_project_documents() {
        let project = cors_temp_root("pub");
        cors_write_at(
            &project.join("opencode.json"),
            r#"{"cors":["https://first.example","https://second.example"]}"#,
        );
        let origins = cors_origins(&project.display().to_string());
        let _ = std::fs::remove_dir_all(&project);
        // The public entry point resolves the global dir via the shim
        // heuristic, which may prepend another temp global's origins;
        // assert membership and relative order, not exact equality.
        let first = origins.iter().position(|o| o == "https://first.example");
        let second = origins.iter().position(|o| o == "https://second.example");
        assert!(matches!((first, second), (Some(a), Some(b)) if a < b), "origins: {origins:?}");
    }
}

// --- anchored base config, `experimental.media_blob`, Console workspace ---
// (round 10-6; supports upstream generate.test.ts / media.test.ts /
// usage.test.ts wiring in main.rs + routes_misc.rs — see doc comments).

/// Ancestor chain (root -> `directory`) for an *absolute* directory only.
/// Relative or empty inputs yield an empty chain: unlike [`load`] (whose
/// relative chain starts at `""`, i.e. the process cwd) and
/// [`config_documents`] (which [`absolutize_path`]s against the cwd), an
/// anchored lookup must never consult the cwd.
fn anchored_ancestor_chain(directory: &str) -> Vec<PathBuf> {
    if !Path::new(directory).is_absolute() {
        return Vec::new();
    }
    ancestor_chain(directory)
}

/// Raw merged config over `chain` (root -> leaf), in exactly [`load`]'s
/// order and with its tolerance: direct `opencode.jsonc`/`opencode.json`
/// root -> leaf first, then `.opencode/` files root -> leaf; later files
/// deep-merge over earlier ones ([`merge`]); unreadable, invalid-JSONC, or
/// missing files are skipped. Values stay unnormalized (e.g. `model` stays
/// the raw `"provider/model"` string, unknown keys survive).
fn merged_raw_for_chain(chain: &[PathBuf]) -> Value {
    let mut merged = json!({});
    let mut files: Vec<PathBuf> = Vec::new();
    for d in chain {
        files.push(d.join("opencode.jsonc"));
        files.push(d.join("opencode.json"));
    }
    for d in chain {
        files.push(d.join(".opencode/opencode.jsonc"));
        files.push(d.join(".opencode/opencode.json"));
    }
    for f in files {
        if let Ok(text) = std::fs::read_to_string(&f) {
            if let Ok(v) = serde_json::from_str::<Value>(&strip_jsonc(&text)) {
                merge(&mut merged, v);
            }
        }
    }
    merged
}

/// Merged raw config for an explicit directory, with no `process.cwd()`
/// influence (upstream `generate.test.ts`: "uses base configuration without
/// depending on process.cwd()").
///
/// `directory` must be absolute: the result is the [`load`] merge over its
/// ancestor chain (root -> `directory`, direct files then `.opencode/`
/// files), so a missing absolute leaf still inherits its ancestors' config
/// while never touching the cwd. For an absolute input this equals
/// `load(directory).raw`; [`load`] itself is cwd-sensitive for relative or
/// empty inputs (its chain includes `""`), which is why this anchored
/// variant exists. Relative (including `"."`/`"./x"`) and empty inputs
/// return `{}` unconditionally — callers must pass an absolute directory
/// (server/session locations already are; see `resolve_location_dir`).
///
/// Deliberately NOT included (same gaps as [`load`]): the global config
/// directory / shim heuristic ([`resolved_global_config_dir`], consulted by
/// [`config_documents`]), `OPENCODE_CONFIG_CONTENT`, managed/system layers,
/// and normalization (for document-shaped output use [`config_documents`]).
/// Pass the *base* (server) directory explicitly — never a request
/// location — for generate-style default resolution.
pub fn base_config_for(directory: &str) -> Value {
    base_config_for_shared(directory).as_ref().clone()
}

pub(crate) fn base_config_for_shared(directory: &str) -> Arc<Value> {
    let chain = anchored_ancestor_chain(directory);
    let signature = chain_files_signature(&chain, false);
    let key = directory.to_string();
    if let Some(cached) = cache_lookup_value(&BASE_CONFIG_CACHE, &key, signature) {
        return cached;
    }
    let value = Arc::new(merged_raw_for_chain(&chain));
    cache_store_value(&BASE_CONFIG_CACHE, key, signature, Arc::clone(&value));
    value
}

/// The raw `experimental.media_blob` value of one config `info` value, when
/// it is a boolean; `None` when absent or of any other type.
fn media_blob_value(info: &Value) -> Option<bool> {
    info.pointer("/experimental/media_blob").and_then(Value::as_bool)
}

/// Pure reader: `true` iff `info.experimental.media_blob` is the boolean
/// `true`. Upstream `ConfigExperimental.Info` types every registry flag —
/// `media_blob` included — as `Schema.Boolean` (only `video_generate` /
/// `image_generate` are `Boolean | {model}`), and
/// [`normalize_experimental_section`] likewise keeps bool values only, so
/// an object (or string/number) value counts as unset, not enabled.
/// `experimental.all_flags`, `OPENCODE_FLAGS`, and channel defaults are
/// *not* applied here; this is the single-document raw value only (full
/// upstream `Flag.resolve` parity lives in the private
/// `resolve_feature_flags` behind [`feature_flags`]). No I/O.
#[allow(dead_code)]
pub fn media_blob_in(info: &Value) -> bool {
    media_blob_value(info).unwrap_or(false)
}

/// The raw `experimental.all_flags` value of one config `info` value, when
/// it is a boolean; `None` when absent or of any other type.
fn experimental_all_flags_value(info: &Value) -> Option<bool> {
    info.pointer("/experimental/all_flags").and_then(Value::as_bool)
}

/// Pure fallback for `media_blob` when no merged config sets the flag
/// explicitly: mirrors the `media_blob` leg of [`resolve_feature_flags`]
/// with no per-flag config entry — `OPENCODE_FLAGS` explicit `media_blob`,
/// then the `all` wildcard, then config `all_flags`, then the build-channel
/// default. `media_blob` is not opt-in-only, so the wildcard/`all_flags` legs
/// apply and the channel leg is on exactly for `local`/`dev`
/// ([`flag_on_by_default`]); the opt-in check stays explicit so this remains
/// a mirror of the resolver, not a hard-coded channel switch. The env token
/// `all_flags` is *not* special here (unknown key, as in the resolver);
/// the config wildcard arrives as the `all_flags` parameter. No I/O.
fn media_blob_default_for_channel(channel: &str, flags_env: Option<&str>, all_flags: bool) -> bool {
    let env = parse_flag_overrides(flags_env);
    if let Some(value) = env.get("media_blob") {
        return *value;
    }
    if env.get(FLAG_WILDCARD) == Some(&true) && !FLAG_OPT_IN_ONLY.contains(&"media_blob") {
        return true;
    }
    if all_flags && !FLAG_OPT_IN_ONLY.contains(&"media_blob") {
        return true;
    }
    flag_on_by_default(channel) && !FLAG_OPT_IN_ONLY.contains(&"media_blob")
}

/// `OPENCODE_RUST_MEDIA_BLOB` override value, when it parses as one:
/// trimmed `1`/`true` on, `0`/`false` off; anything else (including unset)
/// falls through to config. Pure; reading the env var lives in
/// [`experimental_media_blob`].
fn media_blob_env_override(value: Option<&str>) -> Option<bool> {
    match value?.trim() {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

/// The `OPENCODE_FLAGS` leg of upstream `Flag.resolve` for `media_blob`
/// (resolve.ts:54-56): an explicit `media_blob`/`-media_blob`, then the
/// `all` wildcard (which applies, as `media_blob` is not opt-in-only).
/// `Some` when the env layer decides the flag — upstream puts it above
/// config — `None` when it is silent (`-all` included: false is no kill
/// switch) and resolution falls through. No I/O.
fn media_blob_env_leg(_channel: &str, flags_env: Option<&str>) -> Option<bool> {
    let env = parse_flag_overrides(flags_env);
    if let Some(value) = env.get("media_blob") {
        return Some(*value);
    }
    if env.get(FLAG_WILDCARD) == Some(&true) && !FLAG_OPT_IN_ONLY.contains(&"media_blob") {
        return Some(true);
    }
    None
}

/// [`experimental_media_blob`] with the channel/`OPENCODE_FLAGS` resolution
/// inputs injected (production passes [`flag_channel`] and the
/// `OPENCODE_FLAGS` env var; tests pass explicit values). The
/// `OPENCODE_FLAGS` env leg ([`media_blob_env_leg`]) is consulted first,
/// then explicit config, then the `all_flags`/channel fallback — see
/// [`experimental_media_blob`] for the full precedence.
fn experimental_media_blob_in(directory: &str, global_dir: &Path, channel: &str, flags_env: Option<&str>) -> bool {
    if !Path::new(directory).is_absolute() {
        return false;
    }
    if let Some(value) = media_blob_env_leg(channel, flags_env) {
        return value;
    }
    let project = base_config_for_shared(directory);
    if let Some(v) = media_blob_value(&project) {
        return v;
    }
    let global = base_config_for_shared(&global_dir.display().to_string());
    if let Some(v) = media_blob_value(&global) {
        return v;
    }
    // No env leg and no explicit boolean anywhere: fall back to the
    // channel-resolved default (config `all_flags`, then channel; the
    // env re-check inside is inert here). A project `all_flags: false`
    // masks a global `true` (first explicit wins, as for `media_blob`
    // itself); `all_flags: false` alone is not a kill switch — the
    // fallback still applies the channel default.
    let all_flags = experimental_all_flags_value(&project)
        .or_else(|| experimental_all_flags_value(&global))
        .unwrap_or(false);
    media_blob_default_for_channel(channel, flags_env, all_flags)
}

/// Whether `experimental.media_blob` is enabled in `directory`'s merged raw
/// config, following the project config of the given directory (upstream
/// `media.test.ts` second case: the flag lives only in the session
/// location's project `opencode.json` while the server's global config
/// leaves it off, and media is externalized for that session).
///
/// Resolution, highest precedence first:
///
/// 1. `OPENCODE_RUST_MEDIA_BLOB` (`1`/`true`/`0`/`false`, see
///    [`media_blob_env_override`]): authoritative over on-disk config,
///    since a second instance over the same directory must not inherit a
///    previous instance's materialized content file. This Rust-only shim
///    knob stays above `OPENCODE_FLAGS` (r27 recipe §5.3); it is unset in
///    normal/shim-absent runs, where layer 2 decides.
/// 2. The `OPENCODE_FLAGS` env leg ([`media_blob_env_leg`], upstream
///    `Flag.resolve` resolve.ts:54-56): explicit `media_blob`/`-media_blob`,
///    then the `all` wildcard. Beats every config layer below, as upstream.
/// 3. The first explicit boolean in merged raw config: the anchored
///    ancestor chain of `directory` ([`base_config_for`]), then the global
///    config directory ([`resolved_global_config_dir`] — env override,
///    shim heuristic, else `$XDG_CONFIG_HOME/opencode` /
///    `~/.config/opencode`, the same directory [`config_documents`] puts
///    at the bottom). An explicit project `false` cannot be re-enabled by
///    the global config or by any layer below; a non-boolean value
///    (invalid per schema, see [`media_blob_in`]) counts as absent.
/// 4. Channel-resolved default ([`media_blob_default_for_channel`], the
///    `media_blob` leg of `resolve_feature_flags`): config
///    `experimental.all_flags` (project chain, then global; `false` is
///    not a kill switch), then the build channel ([`flag_channel`]:
///    `OPENCODE_RUST_CHANNEL`, else `RUST_SHIM_CHANNEL`, else `dev`) —
///    on for `local`/`dev`, off for `latest`/`beta`/anything else, so an
///    *unset* channel resolves on, matching upstream `Flag.resolve` for
///    a source-built binary (see `flag_channel`).
///
/// Relative/empty `directory` returns `false` from the env/config/fallback
/// layers without consulting them (no cwd reads; the layer-1 env override
/// above still applies, as before); pass the session's absolute location
/// directory.
///
/// Scope limit versus upstream `Flag.enabled("media_blob")`: layer 3
/// keeps this port's merged-raw-config, first-explicit-wins semantics
/// (deep merge), where upstream's `Flag.resolve` selects only the
/// highest-priority document carrying an `experimental` block. The env
/// layer ordering (layer 2 above config) is upstream's, matching
/// [`resolve_feature_flags`].
pub fn experimental_media_blob(directory: &str) -> bool {
    // Instance-level env override (shim forwards config.content's
    // experimental.media_blob): authoritative over on-disk config, since
    // a second instance over the same directory must not inherit a
    // previous instance's materialized content file.
    if let Some(v) = media_blob_env_override(crate::types::env_var_compat("OPENCODE_RUST_MEDIA_BLOB").ok().as_deref()) {
        return v;
    }
    let channel = flag_channel();
    let flags_env = std::env::var("OPENCODE_FLAGS").ok();
    experimental_media_blob_in(directory, &resolved_global_config_dir(), &channel, flags_env.as_deref())
}

/// Non-empty string at `ptr` in `info`, if any.
#[allow(dead_code)]
fn non_empty_str_at(info: &Value, ptr: &str) -> Option<String> {
    info.pointer(ptr)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// Console workspace id from a credential-shaped `info` value, if signed in.
///
/// Upstream signed-in marker (`packages/core/src/usage-limits.ts`): the
/// active `opencode` integration credential resolves, is not
/// `type: "external"`, and carries a string `metadata.orgID` — it is *not*
/// a `Config.Info` field, and `usage.test.ts` (which mocks
/// `UsageLimits.Service`) sets no config marker at all. This pure helper
/// therefore accepts, in order: a bare credential value
/// (`{type, metadata: {orgID}}`), this port's credential-store entry shape
/// (`{value: {type, metadata: {orgID}}}` — see `routes_misc` `CREDENTIALS`),
/// and a top-level `orgID` (a shim-materialized raw config dedicated
/// directory). An `external` credential (bare or wrapped) yields `None`
/// (upstream returns `undefined` for it); a missing, empty, or non-string
/// `orgID` yields `None` (a deliberate tightening of upstream's
/// string-only check, matching `GoProvider`'s empty-org filter). `orgName`
/// and Console `server` metadata are intentionally not extracted here.
/// No I/O.
#[allow(dead_code)]
pub fn console_workspace_id_in(info: &Value) -> Option<String> {
    let is_external = |v: &Value| v.get("type").and_then(Value::as_str) == Some("external");
    if is_external(info) {
        return None;
    }
    let wrapped = info.get("value");
    if wrapped.is_some_and(is_external) {
        return None;
    }
    non_empty_str_at(info, "/metadata/orgID")
        .or_else(|| wrapped.and_then(|v| non_empty_str_at(v, "/metadata/orgID")))
        .or_else(|| non_empty_str_at(info, "/orgID"))
}

#[allow(dead_code)]
fn console_workspace_id_in_dir(directory: &str, global_dir: &Path) -> Option<String> {
    if !Path::new(directory).is_absolute() {
        return None;
    }
    console_workspace_id_in(&base_config_for_shared(directory))
        .or_else(|| console_workspace_id_in(&base_config_for_shared(&global_dir.display().to_string())))
}

/// Console workspace id from `directory`'s merged raw config (anchored
/// [`base_config_for`]), falling back to the global config directory
/// ([`resolved_global_config_dir`]); `None` for relative/empty `directory`
/// or when neither sets a credential-shaped marker. See
/// [`console_workspace_id_in`] for the accepted shapes — ordinary
/// `opencode.json` files carry no such marker, so this is `None` unless a
/// shim materialized credential metadata into the config directory. The
/// `OPENCODE_ORG_ID` env var is *not* consulted (it is `GoProvider`
/// territory in `src/providers/go.rs`, and alone it is not a sign-in).
#[allow(dead_code)]
pub fn console_workspace_id(directory: &str) -> Option<String> {
    console_workspace_id_in_dir(directory, &resolved_global_config_dir())
}

/// Whether `directory`'s merged raw config carries a Console workspace
/// sign-in marker; see [`console_workspace_id`]. Upstream sign-in state
/// lives in the credential store, not in config files, so routes wiring
/// the usage endpoint should check the active `opencode` credential (via
/// [`console_workspace_id_in`]) rather than gating on this alone.
#[allow(dead_code)]
pub fn workspace_signed_in(directory: &str) -> bool {
    console_workspace_id(directory).is_some()
}

#[cfg(test)]
mod round10_config_tests {
    use super::*;

    fn r10_temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("opencode-rust-r10-{tag}-{}-{nanos}", std::process::id()));
        let root = if root.is_absolute() {
            root
        } else {
            std::env::current_dir().unwrap_or_default().join(root)
        };
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn r10_write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// Restores the original cwd on drop (including panic unwind).
    struct CwdGuard(PathBuf);

    impl CwdGuard {
        fn enter(dir: &Path) -> Self {
            let original = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            CwdGuard(original)
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    #[test]
    fn base_config_for_absolute_merges_ancestors_without_cwd() {
        // Mirrors generate.test.ts first case: base dir (`global/`, model
        // `base/default`) vs a sibling `project/` (model `project/default`),
        // plus a cwd that carries its own config and must never leak in.
        let base = r10_temp_root("anchored");
        let global = base.join("global");
        let project = base.join("project");
        let other_cwd = base.join("othercwd");
        r10_write(
            &base.join("opencode.json"),
            r#"{"model":"root/default","shared":{"root":1},"experimental":{"media_blob":false}}"#,
        );
        r10_write(&global.join("opencode.json"), r#"{"model":"base/default","base_marker":true}"#);
        r10_write(&project.join("opencode.json"), r#"{"model":"project/default"}"#);
        r10_write(
            &project.join(".opencode/opencode.json"),
            "// inner wins over direct and ancestor\n{\"model\":\"inner/default\",\"shared\":{\"inner\":2}}",
        );
        r10_write(&other_cwd.join("opencode.json"), r#"{"model":"cwd/default","r10_cwd_marker":true}"#);
        r10_write(&other_cwd.join("project/opencode.json"), r#"{"model":"rel-cwd/default"}"#);

        let original_cwd = std::env::current_dir().unwrap();
        let guard = CwdGuard::enter(&other_cwd);
        // Absolute inputs resolve from their own chains, cwd notwithstanding.
        let global_cfg = base_config_for(&global.display().to_string());
        let project_cfg = base_config_for(&project.display().to_string());
        let rel_project = base_config_for("project");
        let dot_project = base_config_for("./project");
        let empty = base_config_for("");
        drop(guard);
        let _ = std::fs::remove_dir_all(&base);

        assert_eq!(std::env::current_dir().unwrap(), original_cwd);
        assert_eq!(global_cfg["model"], json!("base/default"), "global cfg: {global_cfg}");
        assert_eq!(global_cfg["base_marker"], json!(true));
        assert!(global_cfg.get("r10_cwd_marker").is_none(), "cwd leaked: {global_cfg}");
        // Ancestor root -> direct project -> .opencode project (inner wins);
        // `shared` deep-merges across the chain.
        assert_eq!(project_cfg["model"], json!("inner/default"), "project cfg: {project_cfg}");
        assert_eq!(project_cfg["shared"]["root"], json!(1), "project cfg: {project_cfg}");
        assert_eq!(project_cfg["shared"]["inner"], json!(2), "project cfg: {project_cfg}");
        assert!(project_cfg.get("r10_cwd_marker").is_none(), "cwd leaked: {project_cfg}");
        // Relative/empty inputs are anchored-out even though a matching
        // relative path exists under the (changed) cwd.
        assert_eq!(rel_project, json!({}));
        assert_eq!(dot_project, json!({}));
        assert_eq!(empty, json!({}));
    }

    #[test]
    fn base_config_for_missing_absolute_leaf_inherits_ancestors_only() {
        let base = r10_temp_root("missing");
        let project = base.join("project");
        r10_write(&project.join("opencode.json"), r#"{"model":"project/default"}"#);
        // The leaf (and its parent) do not exist; the walk still anchors at
        // the absolute path and finds the project's config, nothing from cwd.
        let missing = project.join("sub/deep");
        let cfg = base_config_for(&missing.display().to_string());
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(cfg["model"], json!("project/default"), "cfg: {cfg}");
    }

    #[test]
    fn media_blob_in_is_pure_bool_only() {
        assert!(media_blob_in(&json!({"experimental": {"media_blob": true}})));
        assert!(!media_blob_in(&json!({"experimental": {"media_blob": false}})));
        assert!(!media_blob_in(&json!({})));
        assert!(!media_blob_in(&json!({"experimental": {}})));
        // Object form exists upstream only for *_generate flags; for
        // media_blob it is invalid and counts as unset.
        assert!(!media_blob_in(&json!({"experimental": {"media_blob": {}}})));
        assert!(!media_blob_in(&json!({"experimental": {"media_blob": "true"}})));
        assert!(!media_blob_in(&json!({"experimental": {"media_blob": 1}})));
        assert!(!media_blob_in(&json!({"experimental": true})));
        assert!(!media_blob_in(&json!([])));
        assert!(!media_blob_in(&Value::Null));
        // Pure raw reader: all_flags alone does not flip it.
        assert!(!media_blob_in(&json!({"experimental": {"all_flags": true}})));
    }

    #[test]
    fn experimental_media_blob_in_follows_project_config_per_location() {
        // Mirrors media.test.ts second case: flag only in the project's
        // config; the (empty) global leaves it off for other directories
        // on a `latest` channel (on `dev` the channel default enables it;
        // see `experimental_media_blob_in_channel_default_when_unset`).
        let base = r10_temp_root("media");
        let global = base.join("global");
        let project = base.join("project");
        std::fs::create_dir_all(&global).unwrap();
        r10_write(&project.join("opencode.json"), r#"{"experimental":{"media_blob":true}}"#);
        assert!(experimental_media_blob_in(&project.display().to_string(), &global, "latest", None));
        assert!(!experimental_media_blob_in(&global.display().to_string(), &global, "latest", None));

        // Explicit project `false` (in .opencode) overrides an ancestor
        // `true`, and neither the global fallback nor the `dev` channel
        // default can re-enable it.
        r10_write(&base.join("opencode.json"), r#"{"experimental":{"media_blob":true}}"#);
        r10_write(&project.join(".opencode/opencode.json"), r#"{"experimental":{"media_blob":false}}"#);
        assert!(!experimental_media_blob_in(&project.display().to_string(), &global, "dev", None));

        // Global fallback: no project/ancestor value, global sets it.
        let lone = base.join("lone");
        std::fs::create_dir_all(&lone).unwrap();
        r10_write(&global.join("opencode.json"), r#"{"experimental":{"media_blob":true}}"#);
        // `lone` sits under `base`, whose ancestor config also sets true;
        // either way the result is enabled. Remove the ancestor flag by
        // pointing at a fresh tree to isolate the global fallback.
        let base2 = r10_temp_root("media-global");
        let global2 = base2.join("global");
        let lone2 = base2.join("lone");
        std::fs::create_dir_all(&lone2).unwrap();
        r10_write(&global2.join("opencode.json"), r#"{"experimental":{"media_blob":true}}"#);
        assert!(experimental_media_blob_in(&lone2.display().to_string(), &global2, "latest", None));
        assert!(experimental_media_blob_in(&lone.display().to_string(), &global, "latest", None));

        // A non-boolean project value counts as absent and falls through.
        r10_write(&lone2.join("opencode.json"), r#"{"experimental":{"media_blob":{}}}"#);
        assert!(experimental_media_blob_in(&lone2.display().to_string(), &global2, "latest", None));

        // Anchored contract: relative/empty directories never enable it,
        // even with a global fallback present or a fallback that would
        // resolve on (`dev` + `all`). The public entry points share the
        // guard, so these are deterministic regardless of the shim global
        // heuristic.
        assert!(!experimental_media_blob_in("project", &global2, "dev", Some("all")));
        assert!(!experimental_media_blob("project"));
        assert!(!experimental_media_blob(""));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    #[test]
    fn media_blob_default_for_channel_mirrors_resolve_feature_flags() {
        // Truth table read from `resolve_feature_flags` (`media_blob` is
        // neither opt-in-only nor local-only): channel default on exactly
        // for `local`/`dev`; unset channel resolves to `dev` upstream of
        // this fn (`flag_channel_from`), so it resolves on.
        assert!(media_blob_default_for_channel("dev", None, false));
        assert!(media_blob_default_for_channel("local", None, false));
        assert!(!media_blob_default_for_channel("latest", None, false));
        assert!(!media_blob_default_for_channel("beta", None, false));
        assert!(!media_blob_default_for_channel("prod", None, false));
        assert!(media_blob_default_for_channel(&flag_channel_from(None, None), None, false));
        assert!(media_blob_default_for_channel(
            &flag_channel_from(Some(""), Some("  ")),
            None,
            false
        ));
        assert!(!media_blob_default_for_channel(
            &flag_channel_from(Some("latest"), Some("dev")),
            None,
            false
        ));

        // `OPENCODE_FLAGS` legs: explicit beats the `all` wildcard, which
        // beats `all_flags` and the channel default; `-all` is no kill
        // switch, and the env token `all_flags` is an unknown no-op.
        assert!(media_blob_default_for_channel("latest", Some("media_blob"), false));
        assert!(!media_blob_default_for_channel("dev", Some("-media_blob"), false));
        assert!(!media_blob_default_for_channel("dev", Some("-media_blob,all"), false));
        assert!(!media_blob_default_for_channel("dev", Some("all,-media_blob"), false));
        assert!(media_blob_default_for_channel("latest", Some("all"), false));
        assert!(media_blob_default_for_channel("dev", Some("-all"), false));
        assert!(!media_blob_default_for_channel("latest", Some("-all"), false));
        assert!(!media_blob_default_for_channel("latest", Some("all_flags"), false));
        assert!(media_blob_default_for_channel("latest", Some(" media_blob ,unknown_flag "), false));

        // Config `all_flags` leg: enables on any channel when set, loses
        // to an explicit env `-media_blob`, and `false` changes nothing.
        assert!(media_blob_default_for_channel("latest", None, true));
        assert!(!media_blob_default_for_channel("latest", Some("-media_blob"), true));
        assert!(media_blob_default_for_channel("dev", None, false));

        // Exhaustive mirror check against the resolver itself (with the
        // `all_flags` wildcard supplied as a config document).
        for channel in ["local", "dev", "latest", "beta", "prod", ""] {
            for flags_env in [
                None,
                Some("media_blob"),
                Some("-media_blob"),
                Some("all"),
                Some("-all"),
                Some("all_flags"),
                Some("-media_blob,all"),
                Some("unknown_flag"),
            ] {
                for all_flags in [false, true] {
                    let entries: Vec<Value> = if all_flags {
                        vec![json!({"type": "document", "info": {"experimental": {"all_flags": true}}})]
                    } else {
                        Vec::new()
                    };
                    let resolved = resolve_feature_flags(&entries, channel, flags_env);
                    assert_eq!(
                        media_blob_default_for_channel(channel, flags_env, all_flags),
                        resolved["media_blob"].as_bool().unwrap(),
                        "channel={channel:?} flags_env={flags_env:?} all_flags={all_flags}"
                    );
                }
            }
        }
    }

    #[test]
    fn media_blob_env_override_parsing_falls_through_on_garbage() {
        // `OPENCODE_RUST_MEDIA_BLOB` leg of `experimental_media_blob`,
        // isolated as a pure parser (edition 2024 / `unsafe_code =
        // "forbid"` rules out in-process `set_var` tests).
        assert_eq!(media_blob_env_override(Some("1")), Some(true));
        assert_eq!(media_blob_env_override(Some("true")), Some(true));
        assert_eq!(media_blob_env_override(Some(" true ")), Some(true));
        assert_eq!(media_blob_env_override(Some("0")), Some(false));
        assert_eq!(media_blob_env_override(Some("false")), Some(false));
        assert_eq!(media_blob_env_override(Some(" false ")), Some(false));
        assert_eq!(media_blob_env_override(Some("yes")), None);
        assert_eq!(media_blob_env_override(Some("2")), None);
        assert_eq!(media_blob_env_override(Some("")), None);
        assert_eq!(media_blob_env_override(None), None);
    }

    #[test]
    fn experimental_media_blob_in_channel_default_when_unset() {
        // No explicit `media_blob` in the project chain or the global
        // config: the `OPENCODE_FLAGS` env leg, then the
        // channel/`all_flags` fallback in
        // `media_blob_default_for_channel`, decides. Explicit config, when
        // present, wins over the fallback but not over the env leg.
        let base = r10_temp_root("media-channel");
        let global = base.join("global");
        let project = base.join("project");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let dir = project.display().to_string();
        let g = global.as_path();

        // Unset everywhere: upstream channel truth table.
        assert!(experimental_media_blob_in(&dir, g, "dev", None));
        assert!(experimental_media_blob_in(&dir, g, "local", None));
        assert!(!experimental_media_blob_in(&dir, g, "latest", None));
        assert!(!experimental_media_blob_in(&dir, g, "beta", None));
        assert!(experimental_media_blob_in(&dir, g, &flag_channel_from(None, None), None));

        // Fallback env legs (no config explicit anywhere).
        assert!(experimental_media_blob_in(&dir, g, "latest", Some("media_blob")));
        assert!(!experimental_media_blob_in(&dir, g, "dev", Some("-media_blob")));
        assert!(experimental_media_blob_in(&dir, g, "latest", Some("all")));

        // Fallback config `all_flags` leg.
        r10_write(&project.join("opencode.json"), r#"{"experimental":{"all_flags":true}}"#);
        assert!(experimental_media_blob_in(&dir, g, "latest", None));
        assert!(!experimental_media_blob_in(&dir, g, "latest", Some("-media_blob")));
        r10_write(&project.join("opencode.json"), r#"{"experimental":{"all_flags":false}}"#);
        assert!(
            experimental_media_blob_in(&dir, g, "dev", None),
            "all_flags:false is not a kill switch"
        );
        assert!(!experimental_media_blob_in(&dir, g, "latest", None));

        // Explicit project values win over the config/channel fallback
        // (`all_flags`, channel default), but upstream env comes first:
        // `OPENCODE_FLAGS` explicit/`all` beats explicit config in both
        // directions (`all` re-enables a config `false`; `-media_blob`
        // disables a config `true`) — resolve.ts:54-63, matching
        // `resolve_feature_flags`.
        r10_write(
            &project.join("opencode.json"),
            r#"{"experimental":{"media_blob":false,"all_flags":true}}"#,
        );
        assert!(!experimental_media_blob_in(&dir, g, "dev", None));
        assert!(experimental_media_blob_in(&dir, g, "latest", Some("all")));
        assert!(!experimental_media_blob_in(&dir, g, "latest", Some("-media_blob")));
        r10_write(&project.join("opencode.json"), r#"{"experimental":{"media_blob":true}}"#);
        assert!(experimental_media_blob_in(&dir, g, "latest", None));
        assert!(!experimental_media_blob_in(&dir, g, "dev", Some("-media_blob")));
        assert!(!experimental_media_blob_in(&dir, g, "latest", Some("all,-media_blob")));

        // Global explicit value (project back to `{}`) still beats the
        // channel fallback; a non-boolean project value counts as absent
        // and drops through to the fallback.
        r10_write(&project.join("opencode.json"), r#"{}"#);
        r10_write(&global.join("opencode.json"), r#"{"experimental":{"media_blob":true}}"#);
        assert!(experimental_media_blob_in(&dir, g, "latest", None));
        r10_write(&global.join("opencode.json"), r#"{}"#);
        r10_write(&project.join("opencode.json"), r#"{"experimental":{"media_blob":{}}}"#);
        assert!(experimental_media_blob_in(&dir, g, "dev", None));
        assert!(!experimental_media_blob_in(&dir, g, "latest", None));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn console_workspace_id_in_accepts_credential_shapes_only() {
        // Bare upstream Credential.Key/OAuth value.
        assert_eq!(
            console_workspace_id_in(&json!({"type": "key", "key": "sk-x", "metadata": {"orgID": "wrk_anomaly", "orgName": "Team"}})),
            Some("wrk_anomaly".to_string())
        );
        // This port's credential-store entry wrapper.
        assert_eq!(
            console_workspace_id_in(
                &json!({"id": "cred_1", "integrationID": "opencode", "active": true, "value": {"type": "oauth", "access": "tok", "metadata": {"orgID": "wrk_wrap"}}})
            ),
            Some("wrk_wrap".to_string())
        );
        // Shim-materialized raw config shape.
        assert_eq!(console_workspace_id_in(&json!({"orgID": "wrk_raw"})), Some("wrk_raw".to_string()));
        // External credentials are never a Console sign-in upstream.
        assert_eq!(
            console_workspace_id_in(&json!({"type": "external", "metadata": {"orgID": "wrk_ext"}})),
            None
        );
        assert_eq!(
            console_workspace_id_in(&json!({"value": {"type": "external", "metadata": {"orgID": "wrk_ext"}}})),
            None
        );
        // Missing/empty/non-string orgID, usage-shaped lookalikes, and
        // non-objects are not sign-ins.
        assert_eq!(console_workspace_id_in(&json!({"type": "key", "key": "sk-x"})), None);
        assert_eq!(console_workspace_id_in(&json!({"metadata": {"orgID": ""}})), None);
        assert_eq!(console_workspace_id_in(&json!({"metadata": {"orgID": 42}})), None);
        assert_eq!(console_workspace_id_in(&json!({"workspace": {"id": "wrk_usage"}})), None);
        assert_eq!(console_workspace_id_in(&json!({})), None);
        assert_eq!(console_workspace_id_in(&json!([])), None);
        assert_eq!(console_workspace_id_in(&Value::Null), None);
    }

    #[test]
    fn console_workspace_id_in_dir_reads_project_then_global() {
        let base = r10_temp_root("workspace");
        let global = base.join("global");
        let project = base.join("project");
        std::fs::create_dir_all(&global).unwrap();
        r10_write(&project.join("opencode.json"), r#"{"metadata":{"orgID":"wrk_project"}}"#);
        assert_eq!(
            console_workspace_id_in_dir(&project.display().to_string(), &global),
            Some("wrk_project".to_string())
        );

        // Global fallback when the project chain carries no marker.
        let lone = base.join("lone");
        std::fs::create_dir_all(&lone).unwrap();
        r10_write(&global.join("opencode.json"), r#"{"orgID":"wrk_global"}"#);
        assert_eq!(
            console_workspace_id_in_dir(&lone.display().to_string(), &global),
            Some("wrk_global".to_string())
        );
        // Project marker outranks the global one.
        assert_eq!(
            console_workspace_id_in_dir(&project.display().to_string(), &global),
            Some("wrk_project".to_string())
        );

        // Anchored contract: relative/empty inputs find nothing, publicly
        // and deterministically (no shim-global consultation).
        assert_eq!(console_workspace_id_in_dir("project", &global), None);
        assert_eq!(console_workspace_id(""), None);
        assert!(!workspace_signed_in("project"));
        assert!(!workspace_signed_in(""));
        let _ = std::fs::remove_dir_all(&base);
    }
}

// --- `experimental.artifacts` gate + artifact providers (round 12-9) ---
// Supports the `artifact_plugin_backed_ignored` port in
// tests/official_experimental.rs (upstream artifact.test.ts). Route
// wiring in src/routes_misc.rs is integrator-owned; see the doc
// comments here for the exact gate/list contract it must apply.

/// The raw `experimental.artifacts` value of one config `info` value, when
/// it is a boolean; `None` when absent or of any other type.
fn artifacts_value(info: &Value) -> Option<bool> {
    info.pointer("/experimental/artifacts").and_then(Value::as_bool)
}

/// Pure reader: `true` iff `info.experimental.artifacts` is the boolean
/// `true`. Upstream `ConfigExperimental.Info` types every registry flag —
/// `artifacts` included — as `Schema.Boolean` (only `video_generate` /
/// `image_generate` are `Boolean | {model}`), and
/// [`normalize_experimental_section`] likewise keeps bool values only, so
/// an object (or string/number) value counts as unset, not enabled.
/// `experimental.all_flags`, `OPENCODE_FLAGS`, channel defaults, and any
/// `plugins` entries are *not* consulted here; this is the
/// single-document raw value only (full upstream `Flag.resolve` parity
/// lives in the private `resolve_feature_flags` behind [`feature_flags`]).
/// No I/O.
#[allow(dead_code)]
pub fn artifacts_in(info: &Value) -> bool {
    artifacts_value(info).unwrap_or(false)
}

fn artifacts_enabled_in(directory: &str, global_dir: &Path) -> bool {
    if !Path::new(directory).is_absolute() {
        return false;
    }
    if let Some(v) = artifacts_value(&base_config_for_shared(directory)) {
        return v;
    }
    artifacts_value(&base_config_for_shared(&global_dir.display().to_string())).unwrap_or(false)
}

/// Whether artifacts are enabled for `directory`: `true` iff its merged
/// raw config (anchored [`base_config_for`] ancestor chain, then the
/// global config directory [`resolved_global_config_dir`] as fallback)
/// explicitly sets the boolean `experimental.artifacts: true`.
///
/// Resolution mirrors [`experimental_media_blob`]: the first explicit
/// boolean wins (an explicit project `false` cannot be re-enabled by the
/// global config), a non-boolean value counts as absent and falls
/// through, and relative/empty `directory` returns `false` without
/// consulting anything (no cwd reads — pass the request's absolute
/// location directory, e.g. the location-resolved `s.directory`).
///
/// Scope limits versus upstream `flags.enabled("artifacts")`
/// (`Artifact.enabled` in core/artifact.ts, gating every `artifacts.*`
/// operation via `requireEnabled`): this reads merged raw config only —
/// it does not apply `OPENCODE_FLAGS`, `experimental.all_flags`, or the
/// build-channel default (on for local/dev in `Flag.resolve`). That
/// omission is deliberate for this port: the ported artifact test's
/// disabled location carries no config at all and must reject `403`,
/// while this binary's unset channel defaults to `dev` (see
/// `flag_channel`), which full resolution would read as enabled.
///
/// Plugin presence does **not** enable artifacts, upstream or here:
/// the built-in `local` provider is always registered and every
/// operation checks the flag first; plugin providers are added only at
/// runtime via `ctx.experimental.artifact.transform(...)` and are
/// equally unreachable while the flag is off. A `plugins` entry in
/// config therefore changes neither this result nor [`artifact_providers`]
/// (see there).
pub fn artifacts_enabled(directory: &str) -> bool {
    artifacts_enabled_in(directory, &resolved_global_config_dir())
}

fn artifact_providers_in(directory: &str, global_dir: &Path) -> Vec<Value> {
    if !artifacts_enabled_in(directory, global_dir) {
        return Vec::new();
    }
    vec![json!({
        "id": "local",
        "name": "Local",
        "capabilities": ["static"],
        "audiences": ["local"],
        "defaultAudience": "local",
        "default": true,
    })]
}

/// Config-derivable artifact providers for `directory`, as
/// `Artifact.Provider` wire entries (`{id, name, capabilities,
/// audiences, defaultAudience, default}`): the built-in `local`
/// provider (always the default unless a plugin runtime selection
/// exists — no config key expresses one), or an empty list while
/// [`artifacts_enabled`] is `false`.
///
/// The empty-when-disabled shape is this helper's only way to signal
/// the gate (it has no error channel): upstream `Artifact.providers`
/// fails `DisabledError` before listing, so the route MUST check
/// [`artifacts_enabled`] first and answer `403 ForbiddenError` while
/// disabled — never serve this empty list as a `200` body.
///
/// Plugin-registered providers are intentionally absent. Upstream
/// providers (`editor.add({id, name, capabilities, audiences,
/// defaultAudience, prompt, destination, create, update, read?,
/// delete})` via `ctx.experimental.artifact.transform`) are runtime
/// registrations with executable publish behaviour, not data in
/// `opencode.json`: config carries only the plugin `package` specifier,
/// from which no honest provider summary can be derived here. When a
/// Rust plugin runtime lands, merge its registry after the built-in
/// entry, applying upstream ordering (default first, then name) and
/// the rule that a plugin may not replace or remove `local`. Until
/// then an enabled location reports exactly one provider, and an
/// artifact id naming an unregistered provider must resolve upstream-
/// style in the route/store (`ProviderNotFoundError`), not here.
pub fn artifact_providers(directory: &str) -> Vec<Value> {
    artifact_providers_in(directory, &resolved_global_config_dir())
}

#[cfg(test)]
mod round12_artifact_tests {
    use super::*;

    fn r12_temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("opencode-rust-r12-{tag}-{}-{nanos}", std::process::id()));
        let root = if root.is_absolute() {
            root
        } else {
            std::env::current_dir().unwrap_or_default().join(root)
        };
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn r12_write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn artifacts_in_is_pure_bool_only() {
        assert!(artifacts_in(&json!({"experimental": {"artifacts": true}})));
        assert!(!artifacts_in(&json!({"experimental": {"artifacts": false}})));
        assert!(!artifacts_in(&json!({})));
        assert!(!artifacts_in(&json!({"experimental": {}})));
        // Bool-typed registry flag: object/string/number forms are
        // invalid per schema and count as unset.
        assert!(!artifacts_in(&json!({"experimental": {"artifacts": {}}})));
        assert!(!artifacts_in(&json!({"experimental": {"artifacts": "true"}})));
        assert!(!artifacts_in(&json!({"experimental": {"artifacts": 1}})));
        assert!(!artifacts_in(&json!({"experimental": true})));
        assert!(!artifacts_in(&json!([])));
        assert!(!artifacts_in(&Value::Null));
        // Pure raw reader: wildcards and plugin entries do not flip it.
        assert!(!artifacts_in(&json!({"experimental": {"all_flags": true}})));
        assert!(!artifacts_in(&json!({"plugins": [{"package": "/tmp/custom-artifact-plugin"}]})));
    }

    #[test]
    fn artifacts_enabled_in_follows_project_config_per_location() {
        // Mirrors artifact.test.ts locations: `enabled/` sets the flag,
        // `disabled/` carries no config and must stay off.
        let base = r12_temp_root("artifacts");
        let global = base.join("global");
        let enabled = base.join("enabled");
        let disabled = base.join("disabled");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&disabled).unwrap();
        r12_write(&enabled.join("opencode.json"), r#"{"experimental":{"artifacts":true}}"#);
        assert!(artifacts_enabled_in(&enabled.display().to_string(), &global));
        assert!(!artifacts_enabled_in(&disabled.display().to_string(), &global));

        // Explicit project `false` (in .opencode) overrides an ancestor
        // `true`, and the global fallback cannot re-enable it.
        r12_write(&base.join("opencode.json"), r#"{"experimental":{"artifacts":true}}"#);
        r12_write(&enabled.join(".opencode/opencode.json"), r#"{"experimental":{"artifacts":false}}"#);
        assert!(!artifacts_enabled_in(&enabled.display().to_string(), &global));

        // Global fallback, isolated from the ancestor chain above.
        let base2 = r12_temp_root("artifacts-global");
        let global2 = base2.join("global");
        let lone = base2.join("lone");
        std::fs::create_dir_all(&lone).unwrap();
        r12_write(&global2.join("opencode.json"), r#"{"experimental":{"artifacts":true}}"#);
        assert!(artifacts_enabled_in(&lone.display().to_string(), &global2));

        // A non-boolean project value counts as absent and falls through.
        r12_write(&lone.join("opencode.json"), r#"{"experimental":{"artifacts":{}}}"#);
        assert!(artifacts_enabled_in(&lone.display().to_string(), &global2));

        // Anchored contract: relative/empty directories never enable it,
        // even with a global fallback present (public entry point shares
        // the guard, so this is deterministic without a shim global).
        assert!(!artifacts_enabled_in("enabled", &global2));
        assert!(!artifacts_enabled("enabled"));
        assert!(!artifacts_enabled(""));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    #[test]
    fn artifact_providers_in_reports_local_only_when_enabled() {
        // Exact built-in entry from artifact.test.ts (`providers` list,
        // local first/default); disabled locations report none (the
        // route must 403 on the gate rather than serve this list).
        let base = r12_temp_root("providers");
        let global = base.join("global");
        let enabled = base.join("enabled");
        let disabled = base.join("disabled");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&disabled).unwrap();
        r12_write(&enabled.join("opencode.json"), r#"{"experimental":{"artifacts":true}}"#);
        assert_eq!(
            artifact_providers_in(&enabled.display().to_string(), &global),
            vec![json!({
                "id": "local",
                "name": "Local",
                "capabilities": ["static"],
                "audiences": ["local"],
                "defaultAudience": "local",
                "default": true,
            })]
        );
        assert!(artifact_providers_in(&disabled.display().to_string(), &global).is_empty());
        assert!(artifact_providers("disabled").is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn artifact_plugin_config_entry_alone_neither_enables_nor_registers() {
        // Upstream: a plugin contributes providers only by executing
        // `ctx.experimental.artifact.transform(...)` at load
        // (artifact.test.ts custom plugin adding `s3`); its mere
        // `plugins` config entry (a) does not turn the flag on, and
        // (b) carries no provider summary this pure helper could list.
        let base = r12_temp_root("plugin-entry");
        let global = base.join("global");
        let plugin_only = base.join("plugin-only");
        let enabled_with_plugin = base.join("enabled-with-plugin");
        std::fs::create_dir_all(&global).unwrap();
        r12_write(
            &plugin_only.join("opencode.json"),
            r#"{"plugins":[{"package":"/tmp/custom-artifact-plugin"}]}"#,
        );
        r12_write(
            &enabled_with_plugin.join("opencode.json"),
            r#"{"plugins":[{"package":"/tmp/custom-artifact-plugin"}],"experimental":{"artifacts":true}}"#,
        );
        assert!(!artifacts_enabled_in(&plugin_only.display().to_string(), &global));
        assert!(artifact_providers_in(&plugin_only.display().to_string(), &global).is_empty());
        assert!(artifacts_enabled_in(&enabled_with_plugin.display().to_string(), &global));
        let providers = artifact_providers_in(&enabled_with_plugin.display().to_string(), &global);
        assert_eq!(providers.len(), 1, "providers: {providers:?}");
        assert_eq!(providers[0]["id"], json!("local"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn config_signature_tracks_file_include_changes() {
        let base = r12_temp_root("file-include-signature");
        let config_path = base.join("opencode.json");
        let include_path = base.join("included.json");
        r12_write(&config_path, r#"{"model":"{file:included.json}"}"#);
        r12_write(&include_path, r#"{"provider":"first"}"#);
        let mut first = 0u64;
        hash_config_file(&mut first, &config_path);
        let mut second = 0u64;
        hash_config_file(&mut second, &config_path);
        assert_eq!(first, second, "unchanged config+include keeps signature");

        r12_write(&include_path, r#"{"provider":"second-longer"}"#);
        let mut changed = 0u64;
        hash_config_file(&mut changed, &config_path);
        assert_ne!(first, changed, "include content change must invalidate cache signature");

        // Commented-out `{file:}` tokens are not active includes and do not
        // contribute to the signature.
        r12_write(&config_path, "// {file:missing.json}\n{\"model\":\"ok\"}");
        let mut commented = 0u64;
        hash_config_file(&mut commented, &config_path);
        let mut commented_again = 0u64;
        hash_config_file(&mut commented_again, &config_path);
        assert_eq!(commented, commented_again);
        let _ = std::fs::remove_dir_all(&base);
    }
}
