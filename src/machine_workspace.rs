//! In-memory workspace registry for experimental machine file access.
//!
//! A process-local `Mutex<HashMap<String, PathBuf>>` mapping workspace
//! ids (`wrk_...`) to on-disk roots, plus confined file reads under a
//! registered root. This is the local disk-provider slice only: there
//! is no memory/broken driver registry (upstream injects those via
//! `WorkspaceDriver.node.replace` in `machine-workspace-routes.test.ts`,
//! which stays class-C/ignored), and a restart loses all registrations.
//!
//! Handler-shaped surface (status is a bare `u16` so the route layer
//! maps it to its own `StatusCode`):
//!
//! - [`WorkspaceRegistry::create`] takes the parsed request body
//!   `{name?, directory, provider?}` (`id` accepted as a `name` alias;
//!   `provider` must be `"disk"` when present) and returns
//!   `(200, info)`, or `400`/`409` error bodies. A missing `name`
//!   generates a `wrk_...` id. `info` is `{"id", "name", "directory"}`.
//! - [`WorkspaceRegistry::list`] returns `(200, [info, ...])`, bare
//!   array sorted by id (the route layer wraps it, e.g. in `data`).
//! - [`WorkspaceRegistry::get`] returns `(200, info)` or the upstream
//!   workspace `404` (`MachineNotFoundError`, "No workspace named …").
//! - [`WorkspaceRegistry::read_workspace_file`] returns
//!   `(200, WorkspaceFileOutcome::Bytes)` with the raw file contents,
//!   or `(status, WorkspaceFileOutcome::Error)` with an error body.
//!   [`WorkspaceRegistry::read_workspace_file_value`] is the same read
//!   in `(u16, Value)` form (lossy UTF-8 string on success) for callers
//!   that want JSON only; the route layer should serve the bytes
//!   outcome directly (and keep `serve_file` for range requests).
//!
//! Read paths mirror `machine_resolve`/`confine` in `routes_misc.rs`:
//! the rest must start with `/` or `~` (relative rests are `400`
//! `InvalidRequestError` with `field: "path"`); `/x` and `~/x` are
//! root-relative (`~` alone is the root itself); lexical `..` escapes
//! and symlink escapes (nearest existing ancestor canonicalised) are
//! answered with the same `404 FileNotFoundError` as a missing file,
//! unknown workspaces with `404` `MachineNotFoundError`. Range
//! requests are not handled here (raw bytes are returned whole).

use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// `^wrk_[A-Za-z0-9_-]+$` (upstream `Workspace.isID`; mirrors
/// `valid_workspace_prefix` in `routes_misc.rs`).
#[must_use]
pub fn is_valid_workspace_id(name: &str) -> bool {
    name.strip_prefix("wrk_")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

fn workspace_wire(name: &str, directory: &Path) -> Value {
    json!({"id": name, "name": name, "directory": directory.display().to_string()})
}

fn invalid_field(message: &str, field: &str) -> Value {
    crate::types::err_body("InvalidRequestError", message, vec![("field", json!(field))])
}

/// `FileNotFoundError` body for `text` (`<name>:<rest>`), mirroring
/// `file_not_found` in `routes_misc.rs`.
fn file_not_found_value(text: &str) -> Value {
    crate::types::err_body("FileNotFoundError", &format!("File not found: {text}"), vec![("path", json!(text))])
}

/// `400` body for a rest that is not `/…` or `~/…`, mirroring
/// `machine_path_invalid` in `routes_misc.rs`.
fn invalid_path_value(text: &str) -> Value {
    crate::types::err_body(
        "InvalidRequestError",
        &format!("Not a machine path: {text:?}. Write <machine>:/… or <machine>:~/…"),
        vec![("field", json!("path"))],
    )
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push(Path::new("/")),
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

/// Resolve `rel` inside `root`; reject `..`/absolute/symlink escapes.
/// Walks ancestors with `symlink_metadata` so dangling symlinks cannot be
/// mistaken for not-yet-existing path components.
fn confine_workspace(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let base_abs = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(root)
    };
    let base = normalize_lexically(&base_abs);
    let canonicalize_nearest = |path: &Path| -> Result<PathBuf, String> {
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
                    None => return Err(format!("path escapes directory: {rel}")),
                },
            }
        }
        let mut resolved = ancestor.canonicalize().map_err(|_| format!("path escapes directory: {rel}"))?;
        for part in suffix.iter().rev() {
            resolved.push(part);
        }
        Ok(normalize_lexically(&resolved))
    };
    let base_canon = canonicalize_nearest(&base)?;
    let input_path = Path::new(rel.trim());
    let candidate_raw = if input_path.is_absolute() {
        input_path.to_path_buf()
    } else {
        base.join(input_path)
    };
    let candidate = normalize_lexically(&candidate_raw);
    if !candidate.starts_with(&base) && !candidate.starts_with(&base_canon) {
        return Err(format!("path escapes directory: {rel}"));
    }
    let resolved = canonicalize_nearest(&candidate)?;
    if !resolved.starts_with(&base_canon) && !resolved.starts_with(&base) {
        return Err(format!("path escapes directory: {rel}"));
    }
    Ok(resolved)
}

/// Outcome of [`WorkspaceRegistry::read_workspace_file`]: raw bytes on
/// success, an error body (`{_tag, message, …}`) on failure.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum WorkspaceFileOutcome {
    /// File contents, verbatim.
    Bytes(Vec<u8>),
    /// Error body for the returned status.
    Error(Value),
}

#[allow(dead_code)]
impl WorkspaceFileOutcome {
    /// The bytes on success, `None` on error.
    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            WorkspaceFileOutcome::Bytes(bytes) => Some(bytes),
            WorkspaceFileOutcome::Error(_) => None,
        }
    }

    /// The error body on failure, `None` on success.
    #[must_use]
    pub fn error(&self) -> Option<&Value> {
        match self {
            WorkspaceFileOutcome::Bytes(_) => None,
            WorkspaceFileOutcome::Error(body) => Some(body),
        }
    }
}

/// Registry of workspaces by id (`wrk_...` → on-disk root directory).
pub struct WorkspaceRegistry {
    /// Registered roots by workspace id.
    pub workspaces: Mutex<HashMap<String, PathBuf>>,
}

impl Default for WorkspaceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

static GLOBAL: std::sync::LazyLock<WorkspaceRegistry> = std::sync::LazyLock::new(WorkspaceRegistry::new);

/// Process-wide registry for the route layer (avoids an `AppState`
/// field; same pattern as `location_tracker::global`).
#[must_use]
pub fn global() -> &'static WorkspaceRegistry {
    &GLOBAL
}

#[allow(dead_code)]
impl WorkspaceRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            workspaces: Mutex::new(HashMap::new()),
        }
    }

    /// Create a workspace from a parsed body `{name?, directory,
    /// provider?}` (`id` aliases `name`). Returns `(200, info)` where
    /// `info` is `{"id", "name", "directory"}`; `400` for a non-object
    /// body, unknown fields, an invalid `name`/`directory`/`provider`,
    /// and `409 ConflictError` (`resource` = id) for a duplicate id.
    /// A missing `name` generates a fresh `wrk_...` id. On error the
    /// registry is unchanged. The directory need not exist yet;
    /// confinement is enforced at read time.
    pub fn create(&self, body: &Value) -> (u16, Value) {
        let Some(obj) = body.as_object() else {
            return (400, crate::types::invalid_request("request body must be a JSON object"));
        };
        for key in obj.keys() {
            if !matches!(key.as_str(), "name" | "id" | "directory" | "provider") {
                return (400, crate::types::invalid_request(&format!("unknown field: {key}")));
            }
        }
        let requested: Option<String> = match obj.get("name").or_else(|| obj.get("id")) {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => Some(name.clone()),
            Some(_) => return (400, invalid_field("name must be a string", "name")),
        };
        if let Some(name) = &requested {
            if !is_valid_workspace_id(name) {
                return (
                    400,
                    invalid_field(
                        &format!("\"{name}\" is not a workspace id. Use \"wrk_\" followed by letters, digits, \"_\" or \"-\"."),
                        "name",
                    ),
                );
            }
        }
        let directory = match obj.get("directory") {
            Some(Value::String(dir)) if !dir.is_empty() => dir.clone(),
            _ => {
                return (
                    400,
                    invalid_field("directory is required and must be a non-empty string", "directory"),
                );
            }
        };
        if let Some(provider) = obj.get("provider") {
            if provider.is_null() || provider.as_str() == Some("disk") {
                // Absent-equivalent or the only supported provider.
            } else if provider.is_string() {
                return (400, invalid_field("provider must be \"disk\"", "provider"));
            } else {
                return (400, invalid_field("provider must be a string", "provider"));
            }
        }
        loop {
            let name = match &requested {
                Some(name) => name.clone(),
                None => crate::types::gen_id("wrk"),
            };
            let mut workspaces = lock(&self.workspaces);
            if workspaces.contains_key(&name) {
                if requested.is_some() {
                    return (
                        409,
                        crate::types::err_body(
                            "ConflictError",
                            &format!("Workspace already exists: {name}"),
                            vec![("resource", json!(name))],
                        ),
                    );
                }
                continue;
            }
            workspaces.insert(name.clone(), PathBuf::from(directory.as_str()));
            return (200, workspace_wire(&name, Path::new(&directory)));
        }
    }

    /// All workspaces as `(200, [info, …])` bare array, sorted by id.
    #[must_use]
    pub fn list(&self) -> (u16, Value) {
        let workspaces = lock(&self.workspaces);
        let mut entries: Vec<(&String, &PathBuf)> = workspaces.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        let infos: Vec<Value> = entries.into_iter().map(|(name, dir)| workspace_wire(name, dir)).collect();
        (200, Value::Array(infos))
    }

    /// One workspace as `(200, info)`, or the upstream workspace `404`
    /// `MachineNotFoundError` ("No workspace named …", `machine` = id).
    pub fn get(&self, name: &str) -> (u16, Value) {
        match lock(&self.workspaces).get(name) {
            Some(directory) => (200, workspace_wire(name, directory)),
            None => (404, crate::types::machine_not_found(name, Some(name))),
        }
    }

    /// Remove a workspace. Returns `false` when the id is unknown.
    pub fn remove(&self, name: &str) -> bool {
        lock(&self.workspaces).remove(name).is_some()
    }

    /// Registered root for `name`, if any.
    #[must_use]
    /// Whether `dir` is exactly a registered workspace root
    /// (W8 attached-workspace routing under the workerd profile).
    #[must_use]
    pub fn is_registered_root(&self, dir: &str) -> bool {
        let target = normalize_lexically(Path::new(dir));
        lock(&self.workspaces).values().any(|root| normalize_lexically(root) == target)
    }

    pub fn root(&self, name: &str) -> Option<PathBuf> {
        lock(&self.workspaces).get(name).cloned()
    }

    /// Number of registered workspaces.
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.workspaces).len()
    }

    /// Whether no workspaces are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        lock(&self.workspaces).is_empty()
    }

    /// Resolve `path` (the rest after `<name>:`) to a confined path
    /// under the workspace root. `Err((status, body))` mirrors
    /// `machine_resolve` in `routes_misc.rs`: unknown workspace →
    /// `404 MachineNotFoundError`; a rest not starting with `/` or
    /// `~` (or containing NUL, or starting `//`) → `400` with
    /// `field: "path"`; an escape → `404 FileNotFoundError`.
    pub fn resolve(&self, name: &str, path: &str) -> Result<PathBuf, (u16, Value)> {
        let root = match lock(&self.workspaces).get(name).cloned() {
            Some(root) => root,
            None => return Err((404, crate::types::machine_not_found(name, Some(name)))),
        };
        let text = format!("{name}:{path}");
        if path.contains('\0') || path.starts_with("//") || !(path.starts_with('/') || path.starts_with('~')) {
            return Err((400, invalid_path_value(&text)));
        }
        // `/x`, `~/x` and `~` are all root-relative.
        let after_tilde = path.strip_prefix('~').unwrap_or(path);
        let rel = after_tilde.strip_prefix('/').unwrap_or(after_tilde);
        match confine_workspace(&root, rel) {
            Ok(target) => Ok(target),
            Err(_) => Err((404, file_not_found_value(&text))),
        }
    }

    /// Read the workspace file at `path` (see [`WorkspaceRegistry::resolve`]
    /// for path rules and error statuses). Success is
    /// `(200, Bytes(contents))`. A missing file or a directory is the
    /// `404 FileNotFoundError`; `PermissionDenied` maps to `403
    /// ForbiddenError` and other IO errors to `409 ConflictError`,
    /// mirroring `machine_serve_error` in `routes_misc.rs`.
    pub fn read_workspace_file(&self, name: &str, path: &str) -> (u16, WorkspaceFileOutcome) {
        let text = format!("{name}:{path}");
        let target = match self.resolve(name, path) {
            Ok(target) => target,
            Err((status, body)) => return (status, WorkspaceFileOutcome::Error(body)),
        };
        let serve_error = |err: &std::io::Error| -> (u16, WorkspaceFileOutcome) {
            let message = format!("{name} could not serve {text}: {err}");
            match err.kind() {
                std::io::ErrorKind::PermissionDenied => (
                    403,
                    WorkspaceFileOutcome::Error(crate::types::err_body("ForbiddenError", &message, Vec::new())),
                ),
                std::io::ErrorKind::NotFound => (404, WorkspaceFileOutcome::Error(file_not_found_value(&text))),
                _ => (
                    409,
                    WorkspaceFileOutcome::Error(crate::types::err_body("ConflictError", &message, vec![("resource", json!(text))])),
                ),
            }
        };
        match std::fs::metadata(&target) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return (404, WorkspaceFileOutcome::Error(file_not_found_value(&text))),
            Err(err) => return serve_error(&err),
        }
        match std::fs::read(&target) {
            Ok(bytes) => (200, WorkspaceFileOutcome::Bytes(bytes)),
            Err(err) => serve_error(&err),
        }
    }

    /// [`WorkspaceRegistry::read_workspace_file`] in `(u16, Value)`
    /// form: the contents as a lossy UTF-8 string on success, the
    /// error body otherwise. Prefer the bytes outcome for serving.
    pub fn read_workspace_file_value(&self, name: &str, path: &str) -> (u16, Value) {
        let (status, outcome) = self.read_workspace_file(name, path);
        match outcome {
            WorkspaceFileOutcome::Bytes(bytes) => (status, Value::String(crate::simd::lossy_utf8_owned(&bytes))),
            WorkspaceFileOutcome::Error(body) => (status, body),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("opencode-machine-workspace-{tag}-{}-{nanos}-{seq}", std::process::id()))
    }

    fn registry_with_file() -> (WorkspaceRegistry, PathBuf, String) {
        let root = unique_temp_dir("read");
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        std::fs::write(root.join("workspace").join("a.txt"), "hello workspace").unwrap();
        let registry = WorkspaceRegistry::new();
        let name = "wrk_test123".to_owned();
        let (status, info) = registry.create(&json!({"name": name, "directory": root.display().to_string()}));
        assert_eq!(status, 200, "create: {info}");
        (registry, root, name)
    }

    #[test]
    fn create_get_list_and_duplicate() {
        let root = unique_temp_dir("crud");
        let registry = WorkspaceRegistry::new();
        assert!(registry.is_empty());

        let (status, info) = registry.create(&json!({"name": "wrk_test123", "directory": root.display().to_string()}));
        assert_eq!(status, 200);
        assert_eq!(info["id"], "wrk_test123");
        assert_eq!(info["name"], "wrk_test123");
        assert_eq!(info["directory"], root.display().to_string());

        let (status, got) = registry.get("wrk_test123");
        assert_eq!(status, 200);
        assert_eq!(got, info);
        assert_eq!(registry.root("wrk_test123"), Some(root.clone()));

        let (status, body) = registry.create(&json!({"name": "wrk_test123", "directory": root.display().to_string()}));
        assert_eq!(status, 409, "duplicate id: {body}");
        assert_eq!(body["_tag"], "ConflictError");
        assert_eq!(body["resource"], "wrk_test123");

        let (status, _) = registry.create(&json!({"name": "wrk_aaa", "directory": root.display().to_string()}));
        assert_eq!(status, 200);
        let (status, listed) = registry.list();
        assert_eq!(status, 200);
        let ids: Vec<&str> = listed.as_array().unwrap().iter().map(|v| v["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["wrk_aaa", "wrk_test123"], "list is sorted by id");
        assert_eq!(registry.len(), 2);

        assert!(registry.remove("wrk_aaa"));
        assert!(!registry.remove("wrk_aaa"));
        assert_eq!(registry.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn create_validation_and_generated_name() {
        let registry = WorkspaceRegistry::new();
        let root = unique_temp_dir("create");

        let (status, body) = registry.create(&json!("not an object"));
        assert_eq!(status, 400);
        assert_eq!(body["_tag"], "InvalidRequestError");

        let (status, body) = registry.create(&json!({"name": "nope", "directory": root.display().to_string()}));
        assert_eq!(status, 400, "non-wrk name: {body}");
        assert_eq!(body["field"], "name");

        let (status, body) = registry.create(&json!({"name": "wrk_ok"}));
        assert_eq!(status, 400, "missing directory: {body}");
        assert_eq!(body["field"], "directory");

        let (status, body) = registry.create(&json!({"directory": root.display().to_string(), "provider": "memory"}));
        assert_eq!(status, 400, "memory provider: {body}");
        assert_eq!(body["field"], "provider");

        let (status, body) = registry.create(&json!({"directory": root.display().to_string(), "bogus": 1}));
        assert_eq!(status, 400, "unknown field: {body}");

        let (status, info) = registry.create(&json!({"directory": root.display().to_string(), "provider": "disk"}));
        assert_eq!(status, 200, "generated name: {info}");
        let generated = info["id"].as_str().unwrap();
        assert!(is_valid_workspace_id(generated), "generated id shape: {generated}");
        assert_eq!(registry.get(generated).0, 200);
        assert!(!registry.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn get_unknown_workspace_is_machine_not_found() {
        let registry = WorkspaceRegistry::new();
        let (status, body) = registry.get("wrk_nope");
        assert_eq!(status, 404);
        assert_eq!(body["_tag"], "MachineNotFoundError");
        assert_eq!(body["machine"], "wrk_nope");
        assert_eq!(body["message"], "No workspace named \"wrk_nope\".");
    }

    #[test]
    fn read_file_root_relative_and_tilde() {
        let (registry, root, name) = registry_with_file();

        let (status, outcome) = registry.read_workspace_file(&name, "/workspace/a.txt");
        assert_eq!(status, 200);
        assert_eq!(outcome.as_bytes(), Some(b"hello workspace".as_slice()));
        assert!(outcome.error().is_none());

        let (status, outcome) = registry.read_workspace_file(&name, "~/workspace/a.txt");
        assert_eq!(status, 200, "tilde rest resolves under the root");
        assert_eq!(outcome.as_bytes(), Some(b"hello workspace".as_slice()));

        let (status, value) = registry.read_workspace_file_value(&name, "/workspace/a.txt");
        assert_eq!(status, 200);
        assert_eq!(value, json!("hello workspace"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_file_errors() {
        let (registry, root, name) = registry_with_file();

        let (status, outcome) = registry.read_workspace_file("wrk_nope", "/workspace/a.txt");
        assert_eq!(status, 404);
        let body = outcome.error().expect("error outcome");
        assert_eq!(body["_tag"], "MachineNotFoundError");
        assert_eq!(body["machine"], "wrk_nope");

        let (status, outcome) = registry.read_workspace_file(&name, "workspace/a.txt");
        assert_eq!(status, 400, "relative rest rejected");
        let body = outcome.error().expect("error outcome");
        assert_eq!(body["_tag"], "InvalidRequestError");
        assert_eq!(body["field"], "path");

        let (status, outcome) = registry.read_workspace_file(&name, "/workspace/nope.txt");
        assert_eq!(status, 404);
        let body = outcome.error().expect("error outcome");
        assert_eq!(body["_tag"], "FileNotFoundError");
        assert_eq!(body["path"], "wrk_test123:/workspace/nope.txt");

        let (status, outcome) = registry.read_workspace_file(&name, "/workspace");
        assert_eq!(status, 404, "reading a directory is not found");
        assert_eq!(outcome.error().unwrap()["_tag"], "FileNotFoundError");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_file_escape_is_not_found() {
        let (registry, root, name) = registry_with_file();
        // Sibling of the root: reachable only by escaping it.
        let secret = root
            .parent()
            .unwrap()
            .join(format!("opencode-machine-workspace-secret-{}", std::process::id()));
        std::fs::write(&secret, "secret").unwrap();

        for path in ["/../secret.txt", "/workspace/../../etc/passwd"] {
            let (status, outcome) = registry.read_workspace_file(&name, path);
            assert_eq!(status, 404, "escape {path} must not serve");
            assert_eq!(outcome.error().unwrap()["_tag"], "FileNotFoundError", "escape {path}");
            assert!(outcome.as_bytes().is_none());
        }
        let _ = std::fs::remove_file(&secret);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn read_file_symlink_escape_is_not_found() {
        let (registry, root, name) = registry_with_file();
        let outside = unique_temp_dir("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("link.txt")).unwrap();

        let (status, outcome) = registry.read_workspace_file(&name, "/link.txt");
        assert_eq!(status, 404, "symlink escape must not serve");
        assert_eq!(outcome.error().unwrap()["_tag"], "FileNotFoundError");

        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }
}
