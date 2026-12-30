//! E-min plugin RPC (docs/r47-rpc-slice.md §6, docs/r47-js-engine.md §6):
//! Promise-flavour JS plugins loaded from local config `plugins` entries
//! into a per-location embedded rquickjs engine.
//!
//! Threading model (§6.2): one dedicated `std::thread` per location owns
//! the `Runtime`/`Context` and every JS value; the engine never crosses a
//! thread boundary. Only `serde_json::Value` inputs and outcome values
//! cross the `mpsc` channel. Calls are serialised per location. There is
//! no reload: registrations live for the process lifetime, and location
//! handles are never evicted (they end when the process does — threads
//! block on a channel whose sender is held by the process-wide registry).
//!
//! Host shim (§6.1) implemented in the JS prelude below: module
//! default/`setup` export, `Plugin.define` / `Rpc.define` identity
//! stubs for `@opencode/plugin` and `@opencode/schema/rpc`, relative
//! imports contained in the plugin target tree, hostile fakes for all
//! other `ctx` domains, `ctx.rpc.register`, and a real in-process
//! `ctx.rpc.client` (calls the top-of-stack registration for the
//! definition id on the location's JS thread; system/declared failures
//! reject with `Error` carrying `.type`/`.message`/`.data`).
//!
//! `registration.events.emit(name, data)` validates the declared event
//! and schema, publishes to same-location `ctx.rpc.client(...).events`
//! subscribers (basic `subscribe`/`on` over an in-JS queue; no
//! cross-location subscriptions yet), and queues a [`PluginEvent`] in the
//! location's host-side pending queue (bounded: oldest dropped on
//! overflow). The route layer drains the queue with [`drain_events`]
//! after every plugin dispatch and publishes each event onto the host
//! `EventBus` as `rpc.{id}.{name}`; no poll thread or `main.rs` wiring is
//! needed.
//! Effect-flavour plugins (an `effect` import or an `{id, effect}`
//! module) are refused at load and skipped; no Effect emulation.
//!
//! Register accepts both the upstream Promise shape
//! `register(definition, handlers)` and the combined shorthand
//! `register(id, {method: fn | {input?, output?, errors?, handler}})`;
//! the trio fixture uses the upstream shape (§8.2 of the slice spec).

use rquickjs::{
    Context, Ctx, Error as JsError, Function, Module, Runtime, Value,
    loader::{ImportAttributes, Loader, Resolver},
};
use serde_json::{Value as JsonValue, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

/// Outcome of one plugin RPC execution, mapped to HTTP by `routes_misc`
/// (§2.1 of the slice spec). `Defect` carries the handler/parse throw
/// text for server-side logging only; the HTTP body for a defect is the
/// fixed generic `rpc.internal` body and never contains this string.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PluginOutcome {
    /// Success; `Some(value)` is the encoded output, `None` is
    /// `undefined` (wire `{}` with no `output` key).
    Ok(Option<JsonValue>),
    /// Declared error via `ctx.error(type, message, data?)` where
    /// `type` is declared in the method's `errors` schemas.
    DeclaredError {
        error_type: String,
        message: String,
        data: Option<JsonValue>,
    },
    /// Typed input failure (schema `issues` / JSON-Schema mismatch).
    InvalidInput(String),
    /// Typed output failure (schema mismatch / unserialisable output).
    InvalidOutput(String),
    /// Handler throw/reject, schema validate throw, undeclared error,
    /// or engine failure. Text is log-only.
    Defect(String),
}

/// Result of a full `dispatch` (lookup + body parse + call), in upstream
/// dispatch order: id check, then method check, then body parse.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PluginDispatch {
    UnknownId,
    UnknownMethod,
    InvalidInput(String),
    Outcome(PluginOutcome),
}

/// One RPC event queued by `registration.events.emit(name, data)` on a
/// location's JS thread, drained by [`drain_events`].
///
/// `event_type` is the upstream bus type `rpc.{rpc_id}.{name}`
/// (`core/src/rpc.ts` `eventType`). `data` is the schema-encoded payload
/// serialised across the JS/Rust boundary as JSON. `location` is the
/// location directory seen by the plugin (`ctx.location.directory`),
/// included as the V2 event's top-level `location: {directory}`. The
/// route layer drains after each dispatch and publishes onto the host
/// bus; there is no poll thread.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PluginEvent {
    pub(crate) event_type: String,
    pub(crate) rpc_id: String,
    pub(crate) name: String,
    pub(crate) location: String,
    pub(crate) data: JsonValue,
}

/// One local plugin file to load on a location's JS thread.
#[derive(Clone, Debug)]
pub(crate) struct PluginTarget {
    /// Absolute path of the module entrypoint file.
    pub(crate) entrypoint: PathBuf,
    /// Containment root for relative imports (`root` of the target tree).
    pub(crate) root: PathBuf,
    /// `options` from a `{package, options}` config entry (`Null` otherwise).
    pub(crate) options: JsonValue,
    /// True when config/auto-discovery resolved a directory target, so
    /// `root` is the plugin directory and its `package.json` exports apply.
    pub(crate) is_directory: bool,
}

/// Safe inventory snapshot of one active local Promise plugin. Exposed for
/// `GET /api/plugin` without spawning a JS thread or re-reading config.
#[derive(Clone, Debug)]
pub(crate) struct LoadedPlugin {
    pub(crate) id: String,
    /// Absolute local target path: plugin directory for directory targets,
    /// entrypoint file for standalone file targets (upstream `Source.local.path`).
    pub(crate) source_path: PathBuf,
    pub(crate) options: JsonValue,
    /// Resolved Psychoscript `./gui-experimental` `plugin.toml` manifest, when present.
    pub(crate) gui_manifest: Option<PathBuf>,
}

/// One local plugin target that failed to load or activate. Reported by
/// `GET /api/plugin` with `state: {status: "failed", ...}` while healthy
/// plugins stay active.
#[derive(Clone, Debug)]
pub(crate) struct FailedPlugin {
    pub(crate) id: Option<String>,
    pub(crate) source_path: PathBuf,
    pub(crate) options: JsonValue,
    pub(crate) error: String,
    pub(crate) ref_id: Option<String>,
}

/// One source/asset file inside a Psychoscript GUI plugin folder.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GuiFile {
    pub(crate) path: String,
    pub(crate) content: String,
}

/// Result of reading an active plugin's GUI bundle (upstream `Plugin.gui`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum GuiBundleLookup {
    Found {
        directory: String,
        manifest: String,
        revision: String,
        options: JsonValue,
        files: Option<Vec<GuiFile>>,
        files_error: Option<String>,
    },
    NotFound,
    ReadFailed(String),
}

enum Request {
    Call {
        id: String,
        method: String,
        input: JsonValue,
        reply: mpsc::Sender<PluginOutcome>,
    },
    Host {
        op: String,
        payload: JsonValue,
        reply: mpsc::Sender<Result<JsonValue, String>>,
    },
    BusEvent {
        event_json: String,
    },
}

/// Process-wide per-location registry. Kept out of `AppState` (the slice
/// owns only the module declaration in `main.rs`); handles live for the
/// process lifetime, matching upstream's never-evicted service (§6.2).
struct LocationHandle {
    tx: Option<Mutex<mpsc::Sender<Request>>>,
    /// Canonicalised location key (`location_key(location)`), used to scope
    /// bus events with an explicit top-level `location`.
    location_key: String,
    /// Meta mirror written by the JS thread through the
    /// `__opencode_rpc_meta` host callback: rpcID -> top-of-stack
    /// method names. Read by `dispatch` without entering JS.
    meta: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    /// Pending `registration.events.emit` payloads in emission order
    /// (bounded, oldest dropped on overflow), drained by [`drain_events`].
    events: Arc<Mutex<VecDeque<PluginEvent>>>,
    /// Active local Promise plugins loaded on this location, in discovery
    /// order. Written by the JS thread during initial load and read by the
    /// plugin inventory/GUI routes.
    plugins: Arc<Mutex<Vec<LoadedPlugin>>>,
    /// Failed local plugin targets reported alongside active entries.
    failures: Arc<Mutex<Vec<FailedPlugin>>>,
    /// Active `ctx.event.subscribe` filters: subscription id -> event types
    /// (`None` = all events). Used to avoid forwarding unrelated bus traffic
    /// into the JS thread.
    bus_subs: Arc<Mutex<HashMap<u64, Option<HashSet<String>>>>>,
    next_bus_sub: Arc<AtomicU64>,
    /// Registered hook keys (`domain\0name`) mirrored from the JS host
    /// registry on every register/dispose/rollback. Lets Rust skip building
    /// rich hook payloads when the location has plugins but none listens to
    /// that specific hook (e.g. tool-only plugins and `session.context`).
    hooks: Arc<Mutex<HashSet<String>>>,
    /// Cached `host_request("tools")` result. Prompt runs query the plugin
    /// tool catalog on every wake/step; invalidated whenever any other host
    /// request executes (and naturally fresh after `reload_location` replaces
    /// the handle).
    tools_cache: Arc<Mutex<Option<JsonValue>>>,
}

fn locations() -> &'static Mutex<HashMap<String, Arc<LocationHandle>>> {
    static LOCATIONS: OnceLock<Mutex<HashMap<String, Arc<LocationHandle>>>> = OnceLock::new();
    LOCATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Location key: canonicalised when the path exists, else as-resolved
/// (§6.2).
fn location_key(location: &str) -> String {
    std::fs::canonicalize(location)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| location.to_string())
}

/// Look up a loaded location, trying the caller's string verbatim before
/// canonicalizing the filesystem path. Session hot paths already pass the
/// canonical directory, so this avoids a `canonicalize` walk on every hook
/// probe while preserving symlink alias reuse.
fn find_loaded_location(location: &str) -> Option<Arc<LocationHandle>> {
    {
        let map = locations().lock().unwrap_or_else(|err| err.into_inner());
        if let Some(handle) = map.get(location) {
            return Some(Arc::clone(handle));
        }
    }
    let key = location_key(location);
    let map = locations().lock().unwrap_or_else(|err| err.into_inner());
    map.get(&key).or_else(|| map.get(location)).cloned()
}

fn plugin_version() -> String {
    crate::types::env_var_compat("OPENCODE_RUST_VERSION")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

/// Ensure the location's JS thread is spawned and plugin loading has
/// settled, returning the location handle. Discovery runs on the
/// calling thread; loading runs on the JS thread. Concurrent first
/// calls join the one in-flight load (the registry lock is held across
/// the load handshake).
fn ensure_loaded(location: &str) -> Arc<LocationHandle> {
    ensure_loaded_with_boot(location, None)
}

fn ensure_loaded_with_boot(location: &str, boot: Option<JsonValue>) -> Arc<LocationHandle> {
    if let Some(handle) = find_loaded_location(location) {
        return handle;
    }
    let key = location_key(location);
    let targets = discover(location);
    // Spawn outside the registry lock so a plugin setup that publishes a bus
    // event cannot deadlock against a publisher acquiring the registry.
    let handle = spawn_location(location, targets, boot);
    let mut map = locations().lock().unwrap_or_else(|err| err.into_inner());
    if let Some(existing) = map.get(&key) {
        return Arc::clone(existing);
    }
    map.insert(key, Arc::clone(&handle));
    handle
}

/// Test seam: load an explicit target list for `location` (bypassing
/// config discovery). Same joining semantics as [`ensure_loaded`] and the
/// same canonicalised registry key as [`dispatch`].
fn ensure_loaded_with_targets(location: &str, targets: Vec<PluginTarget>) -> Arc<LocationHandle> {
    if let Some(handle) = find_loaded_location(location) {
        return handle;
    }
    let key = location_key(location);
    let handle = spawn_location(location, targets, None);
    let mut map = locations().lock().unwrap_or_else(|err| err.into_inner());
    if let Some(existing) = map.get(&key) {
        return Arc::clone(existing);
    }
    map.insert(key, Arc::clone(&handle));
    handle
}

/// If `location` is already resolved in the plugin registry, whether it has
/// active loaded plugins. `None` means the location has not been loaded yet.
pub(crate) fn loaded_location_has_active_plugins(location: &str) -> Option<bool> {
    if location.trim().is_empty() {
        return None;
    }
    let existing = find_loaded_location(location)?;
    let active = existing.plugins.lock().unwrap_or_else(|err| err.into_inner());
    Some(!active.is_empty())
}

/// Load `location` (discover + initialize configured plugins once) and report
/// whether any plugin actually became active. Discovering targets without
/// loading them would treat broken plugins as active and force every hook
/// caller to build rich JSON payloads for a host that never registers.
pub(crate) fn location_has_active_plugins(location: &str) -> bool {
    if location.trim().is_empty() {
        return false;
    }
    let handle = ensure_loaded(location);
    let active = handle.plugins.lock().unwrap_or_else(|err| err.into_inner());
    !active.is_empty()
}

fn hook_key(domain: &str, name: &str) -> String {
    format!("{domain}\0{name}")
}

/// If `location` is already resolved, whether any active plugin registered a
/// hook for `(domain, name)`. `None` means the location has not been loaded.
pub(crate) fn loaded_location_has_hook(location: &str, domain: &str, name: &str) -> Option<bool> {
    if location.trim().is_empty() {
        return None;
    }
    let existing = find_loaded_location(location)?;
    let hooks = existing.hooks.lock().unwrap_or_else(|err| err.into_inner());
    Some(hooks.contains(&hook_key(domain, name)))
}

/// Load `location` once and report whether any active plugin registered a
/// hook for `(domain, name)`.
pub(crate) fn location_has_hook(location: &str, domain: &str, name: &str) -> bool {
    if location.trim().is_empty() {
        return false;
    }
    let handle = ensure_loaded(location);
    let hooks = handle.hooks.lock().unwrap_or_else(|err| err.into_inner());
    hooks.contains(&hook_key(domain, name))
}

/// Send a host operation to the location's JS thread. Public within the
/// crate for `plugin_host`'s tool/hook/command/artifact APIs. Returns
/// [`crate::plugin_host::NO_PLUGIN_HOST`] when the location has no loaded
/// plugin thread.
pub(crate) fn host_request(location: &str, op: &str, payload: JsonValue) -> Result<JsonValue, String> {
    let handle = ensure_loaded(location);
    send_host_request(&handle, op, payload)
}

/// Like [`host_request`], but injects worktree boot metadata into the JS
/// context before plugins load (needed when a plugin's setup calls
/// `ctx.worktree.create` using project location/roots). If the location's
/// thread already exists the boot payload is ignored here and later
/// `worktree_boot` host ops update the JS engine state.
pub(crate) fn host_request_with_boot(location: &str, boot: Option<JsonValue>, op: &str, payload: JsonValue) -> Result<JsonValue, String> {
    let handle = ensure_loaded_with_boot(location, boot);
    send_host_request(&handle, op, payload)
}

fn send_host_request(handle: &Arc<LocationHandle>, op: &str, payload: JsonValue) -> Result<JsonValue, String> {
    if op == "tools" {
        let cached = handle.tools_cache.lock().unwrap_or_else(|err| err.into_inner()).clone();
        if let Some(cached) = cached {
            return Ok(cached);
        }
    } else {
        *handle.tools_cache.lock().unwrap_or_else(|err| err.into_inner()) = None;
    }
    let Some(tx) = &handle.tx else {
        return Err(crate::plugin_host::NO_PLUGIN_HOST.to_string());
    };
    let (reply_tx, reply_rx) = mpsc::channel();
    let sent = {
        let sender = tx.lock().unwrap_or_else(|err| err.into_inner());
        sender.send(Request::Host {
            op: op.to_string(),
            payload,
            reply: reply_tx,
        })
    };
    if sent.is_err() {
        return Err("plugin host thread unavailable".to_string());
    }
    let result = match reply_rx.recv_timeout(std::time::Duration::from_secs(35)) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err("plugin host request timed out".to_string()),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err("plugin host thread unavailable".to_string()),
    };
    if op == "tools"
        && let Ok(value) = &result
    {
        *handle.tools_cache.lock().unwrap_or_else(|err| err.into_inner()) = Some(value.clone());
    }
    result
}

fn spawn_location(location: &str, targets: Vec<PluginTarget>, boot: Option<JsonValue>) -> Arc<LocationHandle> {
    let meta = Arc::new(Mutex::new(HashMap::new()));
    let events = Arc::new(Mutex::new(VecDeque::new()));
    let plugins = Arc::new(Mutex::new(Vec::new()));
    let failures = Arc::new(Mutex::new(Vec::new()));
    let bus_subs = Arc::new(Mutex::new(HashMap::new()));
    let next_bus_sub = Arc::new(AtomicU64::new(1));
    let hooks = Arc::new(Mutex::new(HashSet::new()));
    let key = location_key(location);
    if targets.is_empty() {
        return Arc::new(LocationHandle {
            tx: None,
            location_key: key,
            meta,
            events,
            plugins,
            failures,
            bus_subs,
            next_bus_sub,
            hooks,
            tools_cache: Arc::new(Mutex::new(None)),
        });
    }
    let (tx, rx) = mpsc::channel::<Request>();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let thread_meta = Arc::clone(&meta);
    let thread_events = Arc::clone(&events);
    let thread_plugins = Arc::clone(&plugins);
    let thread_failures = Arc::clone(&failures);
    let thread_bus_subs = Arc::clone(&bus_subs);
    let thread_next_sub = Arc::clone(&next_bus_sub);
    let thread_hooks = Arc::clone(&hooks);
    let thread_location = location.to_string();
    let thread_boot = boot;
    let spawned = std::thread::Builder::new().name("plugin-rpc".to_string()).spawn(move || {
        thread_main(
            rx,
            targets,
            thread_meta,
            thread_events,
            thread_plugins,
            thread_failures,
            thread_bus_subs,
            thread_next_sub,
            thread_hooks,
            thread_location,
            thread_boot,
            ready_tx,
        )
    });
    match spawned {
        Ok(_) => {
            // Load-to-settlement before any lookup proceeds (§6.2).
            let _ = ready_rx.recv_timeout(std::time::Duration::from_secs(35));
            Arc::new(LocationHandle {
                tx: Some(Mutex::new(tx)),
                location_key: key,
                meta,
                events,
                plugins,
                failures,
                bus_subs,
                next_bus_sub,
                hooks,
                tools_cache: Arc::new(Mutex::new(None)),
            })
        }
        Err(error) => {
            tracing::error!(target: "plugin_rpc", location, error = %error, "failed to spawn plugin rpc thread");
            Arc::new(LocationHandle {
                tx: None,
                location_key: key,
                meta,
                events,
                plugins,
                failures,
                bus_subs,
                next_bus_sub,
                hooks,
                tools_cache: Arc::new(Mutex::new(None)),
            })
        }
    }
}

/// Drain queued `registration.events.emit` events for `location` in
/// emission order, clearing the per-location queue. Does not spawn or
/// load a location: an unknown/unloaded location yields an empty vector.
/// Called by `routes_misc::rpc_plugin_dispatch` after every plugin
/// dispatch (including setup-time events and non-success outcomes) to
/// publish onto the host bus (`PluginEvent::event_type` is
/// `rpc.{id}.{name}`); there is no poll thread.
pub(crate) fn drain_events(location: &str) -> Vec<PluginEvent> {
    let Some(handle) = find_loaded_location(location) else {
        return Vec::new();
    };
    let mut queued = handle.events.lock().unwrap_or_else(|err| err.into_inner());
    std::mem::take(&mut *queued).into_iter().collect()
}

static BUS_SUBSCRIBERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Fast no-subscriber check: lets the event hot path skip plugin bus fanout
/// (locations lock + handle scan) when no plugin has registered a subscription.
pub(crate) fn has_bus_subscribers() -> bool {
    BUS_SUBSCRIBERS.load(std::sync::atomic::Ordering::Relaxed) > 0
}

/// Forward one published host bus event to loaded plugin locations whose
/// plugins subscribed to this type through `ctx.event.subscribe`. Delivery is
/// non-blocking (queued to each location's JS thread); location-scoped events
/// only reach the matching location.
pub(crate) fn publish_bus_event(event: &JsonValue) {
    let Some(event_type) = event.get("type").and_then(JsonValue::as_str) else {
        return;
    };
    if event_type == "server.connected" || event_type.starts_with("experimental.space.") {
        return;
    }
    if !has_bus_subscribers() {
        return;
    }
    let event_location = event.pointer("/location/directory").and_then(JsonValue::as_str).map(location_key);
    let handles: Vec<Arc<LocationHandle>> = locations()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .values()
        .cloned()
        .collect();
    let interested_handles: Vec<Arc<LocationHandle>> = handles
        .into_iter()
        .filter(|handle| {
            if let Some(scope) = &event_location
                && &handle.location_key != scope
            {
                return false;
            }
            let subs = handle.bus_subs.lock().unwrap_or_else(|err| err.into_inner());
            subs.values().any(|types| match types {
                None => true,
                Some(types) => types
                    .iter()
                    .any(|wanted| wanted == event_type || wanted.strip_suffix(".*").is_some_and(|prefix| event_type.starts_with(prefix))),
            })
        })
        .collect();
    if interested_handles.is_empty() {
        return;
    }
    let event_json = match serde_json::to_string(event) {
        Ok(text) => text,
        Err(_) => return,
    };
    for handle in interested_handles {
        let Some(tx) = &handle.tx else {
            continue;
        };
        let sender = tx.lock().unwrap_or_else(|err| err.into_inner());
        let _ = sender.send(Request::BusEvent {
            event_json: event_json.clone(),
        });
    }
}

fn deliver_bus_event(ctx: &Ctx<'_>, event_json: &str) {
    let Ok(function) = ctx.globals().get::<_, Function>("__opencode_deliver_bus_event") else {
        return;
    };
    if let Err(error) = function.call::<_, Value>((event_json.to_string(),)) {
        tracing::warn!(target: "plugin_rpc", error = %err_message(ctx, &error), "plugin event delivery failed");
        let _ = ctx.drain_jobs();
        return;
    }
    if let Err(error) = ctx.drain_jobs() {
        tracing::warn!(target: "plugin_rpc", error = ?error, "plugin event job failed");
    }
}

/// Active local Promise plugins loaded for `location`, without spawning a JS
/// thread or triggering discovery. Never-loaded locations yield an empty
/// list; the route layer adds the built-in browser plugin.
/// Paths whose content/mtime changes must trigger a plugin/config reload
/// for `location`: config documents, the local `.opencode` tree and every
/// discovered local plugin target root (including helper files).
fn watched_plugin_roots(location: &str) -> Vec<PathBuf> {
    let location_key = normalize_lexical(&absolutize_path(Path::new(location)));
    let explicit_global = crate::types::env_var_compat("OPENCODE_RUST_GLOBAL_CONFIG_DIR")
        .ok()
        .filter(|value| !value.is_empty())
        .map(|value| normalize_lexical(&absolutize_path(Path::new(&value))));
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        let key = normalize_lexical(&absolutize_path(&path));
        // Watch the location tree, its config-chain ancestors, and an
        // explicitly configured global config dir. Heuristic (`/tmp`) global
        // config discovery can resolve to another parallel test's temp dir
        // between polls; ignoring those roots keeps the fingerprint stable.
        let local = key.starts_with(&location_key) || key.parent().is_some_and(|parent| location_key.starts_with(parent));
        let global = explicit_global.as_ref().is_some_and(|global| key.starts_with(global));
        if (local || global) && !roots.contains(&key) {
            roots.push(key);
        }
    };
    for target in discover(location) {
        push(target.root);
    }
    let local_opencode = Path::new(location).join(".opencode");
    if local_opencode.is_dir() {
        push(local_opencode);
    }
    for entry in crate::config::config_documents(location) {
        if entry.get("type").and_then(JsonValue::as_str) != Some("document") {
            continue;
        }
        let Some(path) = entry.get("path").and_then(JsonValue::as_str) else {
            continue;
        };
        let path = Path::new(path);
        push(path.to_path_buf());
        if let Some(parent) = path.parent() {
            let env_plugins = parent.join("plugins");
            if env_plugins.is_dir() {
                push(env_plugins);
            }
        }
    }
    roots
}

fn collect_watch_files(root: &Path, out: &mut Vec<(String, u128, u64)>, depth: usize) {
    if out.len() >= 4000 || depth > 12 {
        return;
    }
    let Ok(meta) = std::fs::metadata(root) else {
        // Missing config/plugin file: record its absence so creation is noticed.
        out.push((root.display().to_string(), 0, 0));
        return;
    };
    if meta.is_file() {
        let modified = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        out.push((root.display().to_string(), modified, meta.len()));
        return;
    }
    if !meta.is_dir() {
        return;
    }
    let Ok(read) = std::fs::read_dir(root) else {
        return;
    };
    let mut children: Vec<PathBuf> = read.flatten().map(|entry| entry.path()).collect();
    children.sort();
    for child in children {
        if out.len() >= 4000 {
            break;
        }
        let name = child.file_name().and_then(|name| name.to_str()).unwrap_or("");
        if name == "node_modules" || name == "target" || name == ".git" {
            continue;
        }
        collect_watch_files(&child, out, depth + 1);
    }
}

/// Stable fingerprint of watched plugin/config/agent/skill inputs for a
/// location. Polled by the background location watcher.
pub(crate) fn watch_snapshot(location: &str) -> String {
    let mut entries: Vec<(String, u128, u64)> = Vec::new();
    for root in watched_plugin_roots(location) {
        collect_watch_files(&root, &mut entries, 0);
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut material = String::new();
    for (path, modified, len) in entries {
        material.push_str(&format!("{path}\t{modified}\t{len}\n"));
    }
    material
}

/// Drop the location's JS engine/registrations and load the current plugin
/// set from disk again (upstream location reload / plugin watcher). Returns
/// true when a fresh load was attempted.
pub(crate) fn reload_location(location: &str) -> bool {
    let key = location_key(location);
    if location.trim().is_empty() {
        let mut map = locations().lock().unwrap_or_else(|err| err.into_inner());
        map.remove(&key);
        map.remove(location);
        return false;
    }
    let previous = {
        let map = locations().lock().unwrap_or_else(|err| err.into_inner());
        map.get(&key).or_else(|| map.get(location)).cloned()
    };
    let targets = discover(location);
    let candidate = spawn_location(location, targets, None);
    let candidate_failures = candidate.failures.lock().unwrap_or_else(|err| err.into_inner()).clone();
    // A reload attempt that fails to load/activate an already running target
    // keeps the previous generation in place while reporting the new failure.
    let keep_previous = previous.as_ref().is_some_and(|handle| {
        if candidate_failures.is_empty() {
            return false;
        }
        let active = handle.plugins.lock().unwrap_or_else(|err| err.into_inner());
        active
            .iter()
            .any(|plugin| candidate_failures.iter().any(|failure| failure.source_path == plugin.source_path))
    });
    let chosen = if keep_previous {
        let old = previous.expect("checked above");
        *old.failures.lock().unwrap_or_else(|err| err.into_inner()) = candidate_failures;
        old
    } else {
        candidate
    };
    let mut map = locations().lock().unwrap_or_else(|err| err.into_inner());
    if location != key {
        map.remove(location);
    }
    map.insert(key, chosen);
    true
}

pub(crate) fn failed_plugins(location: &str) -> Vec<FailedPlugin> {
    let Some(handle) = find_loaded_location(location) else {
        return Vec::new();
    };
    let mut failures = handle.failures.lock().unwrap_or_else(|err| err.into_inner()).clone();
    failures.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.source_path.cmp(&b.source_path)));
    failures
}

pub(crate) fn loaded_plugins(location: &str) -> Vec<LoadedPlugin> {
    let Some(handle) = find_loaded_location(location) else {
        return Vec::new();
    };
    let mut plugins = handle.plugins.lock().unwrap_or_else(|err| err.into_inner()).clone();
    plugins.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.source_path.cmp(&b.source_path)));
    plugins
}

/// Resolve and read an active plugin's Psychoscript `./gui-experimental`
/// manifest for `location`, optionally including its folder files.
pub(crate) fn gui_bundle(location: &str, plugin_id: &str, include_files: bool, client_revision: Option<&str>) -> GuiBundleLookup {
    let Some(plugin) = loaded_plugins(location).into_iter().find(|plugin| plugin.id == plugin_id) else {
        return GuiBundleLookup::NotFound;
    };
    let Some(path) = plugin.gui_manifest.clone() else {
        return GuiBundleLookup::NotFound;
    };
    let manifest = match std::fs::canonicalize(&path) {
        Ok(path) => path,
        Err(error) => return GuiBundleLookup::ReadFailed(error.to_string()),
    };
    let content = match std::fs::read_to_string(&manifest) {
        Ok(content) => content,
        Err(error) => return GuiBundleLookup::ReadFailed(error.to_string()),
    };
    let directory = manifest.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    let options = match &plugin.options {
        JsonValue::Object(_) => plugin.options.clone(),
        _ => json!({}),
    };
    let revision = gui_revision(&plugin, &options, &content);
    let base = GuiBundleLookup::Found {
        directory: directory.display().to_string(),
        manifest: manifest.display().to_string(),
        revision: revision.clone(),
        options,
        files: None,
        files_error: None,
    };
    if !include_files {
        return base;
    }
    match read_gui_files(&directory) {
        Err(error) => match base {
            GuiBundleLookup::Found {
                directory,
                manifest,
                revision,
                options,
                ..
            } => GuiBundleLookup::Found {
                directory,
                manifest,
                revision,
                options,
                files: None,
                files_error: Some(error),
            },
            other => other,
        },
        Ok(files) => {
            let mut material = String::from("[");
            material.push_str(&serde_json::to_string(&revision).unwrap_or_default());
            material.push(',');
            material.push('[');
            for (index, file) in files.iter().enumerate() {
                if index > 0 {
                    material.push(',');
                }
                material.push_str(&serde_json::to_string(&json!({"path": file.path, "content": file.content})).unwrap_or_default());
            }
            material.push_str("]]");
            let files_revision = crate::storage::sha256_hex(material.as_bytes());
            if client_revision.is_some_and(|value| value == files_revision) {
                return match base {
                    GuiBundleLookup::Found {
                        directory,
                        manifest,
                        options,
                        ..
                    } => GuiBundleLookup::Found {
                        directory,
                        manifest,
                        revision: files_revision,
                        options,
                        files: None,
                        files_error: None,
                    },
                    other => other,
                };
            }
            match base {
                GuiBundleLookup::Found {
                    directory,
                    manifest,
                    options,
                    ..
                } => GuiBundleLookup::Found {
                    directory,
                    manifest,
                    revision: files_revision,
                    options,
                    files: Some(files),
                    files_error: None,
                },
                other => other,
            }
        }
    }
}

fn gui_revision(plugin: &LoadedPlugin, options: &JsonValue, manifest_content: &str) -> String {
    let material = json!([plugin.id, plugin.source_path.display().to_string(), options, manifest_content,]);
    crate::storage::sha256_hex(serde_json::to_string(&material).unwrap_or_default().as_bytes())
}

const MAX_GUI_WALK_DEPTH: usize = 16;
const MAX_GUI_FILES: usize = 512;
const MAX_GUI_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_GUI_TOTAL_BYTES: usize = 16 * 1024 * 1024;

fn is_kept_gui_file(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let Some(name) = parts.last().copied() else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    let dirs = &parts[..parts.len() - 1];
    if dirs
        .iter()
        .any(|dir| dir.starts_with('.') || *dir == "node_modules" || *dir == "target")
    {
        return false;
    }
    if dirs.first().copied() == Some("icons") && dirs.len() <= 3 && name.ends_with(".svg") {
        return true;
    }
    if name == "plugin.toml" {
        return true;
    }
    if name.ends_with(".d.ts") {
        return false;
    }
    [".js", ".jsx", ".ts", ".tsx", ".json", ".html", ".css", ".wgsl"]
        .iter()
        .any(|ext| name.ends_with(ext))
}

fn read_gui_files(directory: &Path) -> Result<Vec<GuiFile>, String> {
    let Ok(root) = std::fs::canonicalize(directory) else {
        return Ok(Vec::new());
    };
    let mut visited: HashSet<PathBuf> = HashSet::new();
    visited.insert(root.clone());
    let mut out: Vec<GuiFile> = Vec::new();
    let mut total_bytes: usize = 0;
    fn walk(
        root: &Path,
        dir: &Path,
        depth: usize,
        visited: &mut HashSet<PathBuf>,
        out: &mut Vec<GuiFile>,
        total_bytes: &mut usize,
    ) -> Result<(), String> {
        if depth >= MAX_GUI_WALK_DEPTH {
            return Ok(());
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return Ok(()),
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let full = dir.join(&name);
            let symlink = entry.file_type().is_ok_and(|ty| ty.is_symlink());
            let resolved = if symlink {
                match std::fs::canonicalize(&full) {
                    Ok(path) if path.starts_with(root) => path,
                    _ => continue,
                }
            } else {
                full.clone()
            };
            let meta = if symlink {
                match std::fs::metadata(&resolved) {
                    Ok(meta) => meta,
                    Err(_) => continue,
                }
            } else {
                match entry.metadata() {
                    Ok(meta) => meta,
                    Err(_) => continue,
                }
            };
            if meta.is_dir() {
                if name.starts_with('.') || name == "node_modules" || name == "target" {
                    continue;
                }
                let canon_dir = if symlink {
                    resolved.clone()
                } else {
                    match std::fs::canonicalize(&full) {
                        Ok(path) if path.starts_with(root) => path,
                        _ => continue,
                    }
                };
                if !visited.insert(canon_dir) {
                    continue;
                }
                walk(root, &full, depth + 1, visited, out, total_bytes)?;
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let Ok(rel_path) = full.strip_prefix(root) else {
                continue;
            };
            let rel = rel_path
                .components()
                .map(|component| component.as_os_str().to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("/");
            if !is_kept_gui_file(&rel) {
                continue;
            }
            if out.len() >= MAX_GUI_FILES {
                return Err(format!("plugin folder exceeds {MAX_GUI_FILES} file limit"));
            }
            if meta.len() > MAX_GUI_FILE_BYTES {
                return Err(format!("plugin file exceeds {} MiB limit", MAX_GUI_FILE_BYTES / (1024 * 1024)));
            }
            let bytes = match std::fs::read(&resolved) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            if bytes.len() as u64 > MAX_GUI_FILE_BYTES {
                return Err(format!("plugin file exceeds {} MiB limit", MAX_GUI_FILE_BYTES / (1024 * 1024)));
            }
            let Ok(content) = String::from_utf8(bytes.clone()) else {
                continue;
            };
            let next_total = *total_bytes + bytes.len();
            if next_total > MAX_GUI_TOTAL_BYTES {
                return Err(format!(
                    "plugin folder exceeds {} MiB total size limit",
                    MAX_GUI_TOTAL_BYTES / (1024 * 1024)
                ));
            }
            *total_bytes = next_total;
            out.push(GuiFile { path: rel, content });
        }
        Ok(())
    }
    walk(&root, &root, 0, &mut visited, &mut out, &mut total_bytes)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Full dispatch for one non-browser RPC call: lookup (id, then method)
/// against the meta mirror, body JSON parse, then execution on the
/// location's JS thread. Called from `routes_misc::rpc_call` off the
/// async worker (blocking channel wait).
pub(crate) fn dispatch(location: &str, rpc_id: &str, method: &str, body: &[u8]) -> PluginDispatch {
    let handle = ensure_loaded(location);
    {
        let meta = handle.meta.lock().unwrap_or_else(|err| err.into_inner());
        match meta.get(rpc_id) {
            None => return PluginDispatch::UnknownId,
            Some(methods) if !methods.contains(method) => return PluginDispatch::UnknownMethod,
            Some(_) => {}
        }
    }
    let payload: JsonValue = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<JsonValue>(body) {
            Ok(value) => value,
            Err(error) => return PluginDispatch::InvalidInput(format!("Invalid RPC input: {error}")),
        }
    };
    let input = payload.get("input").cloned().unwrap_or(JsonValue::Null);
    let Some(tx) = &handle.tx else {
        return PluginDispatch::UnknownId;
    };
    let (reply_tx, reply_rx) = mpsc::channel::<PluginOutcome>();
    let sent = {
        let sender = tx.lock().unwrap_or_else(|err| err.into_inner());
        sender.send(Request::Call {
            id: rpc_id.to_string(),
            method: method.to_string(),
            input,
            reply: reply_tx,
        })
    };
    if sent.is_err() {
        return PluginDispatch::Outcome(PluginOutcome::Defect("plugin rpc thread unavailable".to_string()));
    }
    match reply_rx.recv_timeout(std::time::Duration::from_secs(35)) {
        Ok(outcome) => PluginDispatch::Outcome(outcome),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            PluginDispatch::Outcome(PluginOutcome::Defect("plugin rpc call timed out".to_string()))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            PluginDispatch::Outcome(PluginOutcome::Defect("plugin rpc thread unavailable".to_string()))
        }
    }
}

// ---------------------------------------------------------------------------
// JS thread: engine ownership, prelude, plugin loading, call execution.
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn thread_main(
    rx: mpsc::Receiver<Request>,
    targets: Vec<PluginTarget>,
    meta: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    events: Arc<Mutex<VecDeque<PluginEvent>>>,
    plugins: Arc<Mutex<Vec<LoadedPlugin>>>,
    failures: Arc<Mutex<Vec<FailedPlugin>>>,
    bus_subs: Arc<Mutex<HashMap<u64, Option<HashSet<String>>>>>,
    next_bus_sub: Arc<AtomicU64>,
    hooks: Arc<Mutex<HashSet<String>>>,
    location: String,
    boot: Option<JsonValue>,
    ready: mpsc::Sender<()>,
) {
    let roots: Vec<PathBuf> = targets.iter().map(|target| target.root.clone()).collect();
    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(target: "plugin_rpc", location, error = %error, "failed to create JS runtime");
            let _ = ready.send(());
            return;
        }
    };
    // Bound plugin JS memory/stack and interrupt runaway scripts. The deadline
    // is refreshed around each request; 0 disables interruption between calls.
    runtime.set_memory_limit(256 * 1024 * 1024);
    runtime.set_max_stack_size(2 * 1024 * 1024);
    let deadline = Arc::new(AtomicU64::new(0));
    let handler_deadline = Arc::clone(&deadline);
    runtime.set_interrupt_handler(Some(Box::new(move || {
        let value = handler_deadline.load(Ordering::Relaxed);
        value != 0 && u64::try_from(crate::types::now_ms()).unwrap_or(0) >= value
    })));
    let plugin_timeout_ms: u64 = crate::types::env_var_compat("OPENCODE_RUST_PLUGIN_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(10_000);
    runtime.set_loader(PluginResolver { roots }, PluginLoader);
    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => {
            tracing::error!(target: "plugin_rpc", location, error = %error, "failed to create JS context");
            let _ = ready.send(());
            return;
        }
    };
    context.with(|ctx| {
        install_host_fns(&ctx, &meta, &events, &bus_subs, &next_bus_sub, &hooks, &location);
        if let Some(boot) = boot.as_ref() {
            match serde_json::to_string(boot) {
                Ok(text) => {
                    let literal = serde_json::to_string(&text).unwrap_or_else(|_| "\"{}\"".to_string());
                    if let Err(error) = ctx.eval::<(), _>(format!("globalThis.__opencode_boot_meta = JSON.parse({literal})")) {
                        tracing::warn!(target: "plugin_rpc", location, error = %err_message(&ctx, &error), "plugin worktree boot metadata eval failed");
                    }
                }
                Err(error) => {
                    tracing::warn!(target: "plugin_rpc", location, error = %error, "plugin worktree boot metadata encode failed");
                }
            }
        }
        if let Err(error) = ctx.eval::<(), _>(PRELUDE) {
            tracing::error!(target: "plugin_rpc", location, error = %err_message(&ctx, &error), "plugin rpc prelude failed");
            let _ = ready.send(());
            return;
        }
        if let Err(error) = ctx.eval::<(), _>(crate::plugin_host::HOST_PRELUDE) {
            tracing::error!(target: "plugin_rpc", location, error = %err_message(&ctx, &error), "plugin host prelude failed");
            let _ = ready.send(());
            return;
        }
        let mut seen_plugin_ids: HashSet<String> = HashSet::new();
        for (index, target) in targets.iter().enumerate() {
            load_plugin(&ctx, target, index, &location, &mut seen_plugin_ids, &plugins, &failures);
        }
        let _ = ready.send(());
        let arm_deadline = |deadline: &Arc<AtomicU64>| {
            let now = u64::try_from(crate::types::now_ms()).unwrap_or(0);
            deadline.store(now.saturating_add(plugin_timeout_ms), Ordering::Relaxed);
        };
        while let Ok(request) = rx.recv() {
            arm_deadline(&deadline);
            match request {
                Request::Call { id, method, input, reply } => {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute_call(&ctx, &id, &method, &input)))
                        .unwrap_or_else(|_| PluginOutcome::Defect("plugin rpc engine panic".to_string()));
                    deadline.store(0, Ordering::Relaxed);
                    let _ = reply.send(outcome);
                }
                Request::Host { op, payload, reply } => {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        crate::plugin_host::handle_host_request(&ctx, &op, &payload)
                    }))
                    .unwrap_or_else(|_| Err("plugin host engine panic".to_string()));
                    deadline.store(0, Ordering::Relaxed);
                    let _ = reply.send(result);
                }
                Request::BusEvent { event_json } => {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        deliver_bus_event(&ctx, &event_json);
                    }));
                    deadline.store(0, Ordering::Relaxed);
                }
            }
        }
    });
}

/// Bound per-location pending RPC events so a plugin emitting without
/// host drains cannot grow memory without limit. Oldest events are
/// dropped first (newest events are kept), with a warning logged.
const MAX_PENDING_EVENTS: usize = 1024;

fn enqueue_event(events: &Arc<Mutex<VecDeque<PluginEvent>>>, event: PluginEvent) {
    let mut queued = events.lock().unwrap_or_else(|err| err.into_inner());
    if queued.len() >= MAX_PENDING_EVENTS {
        let overflow = queued.len() + 1 - MAX_PENDING_EVENTS;
        queued.drain(..overflow);
        tracing::warn!(
            target: "plugin_rpc",
            location = %event.location,
            event = %event.event_type,
            capacity = MAX_PENDING_EVENTS,
            dropped = overflow,
            "plugin rpc: pending event queue full, dropped oldest events"
        );
    }
    queued.push_back(event);
}

fn rpc_host_log(level: String, message: String) {
    match level.as_str() {
        "error" => tracing::error!(target: "plugin_rpc", "{message}"),
        "warn" => tracing::warn!(target: "plugin_rpc", "{message}"),
        _ => tracing::info!(target: "plugin_rpc", "{message}"),
    }
}

fn install_host_fns(
    ctx: &Ctx<'_>,
    meta: &Arc<Mutex<HashMap<String, HashSet<String>>>>,
    events: &Arc<Mutex<VecDeque<PluginEvent>>>,
    bus_subs: &Arc<Mutex<HashMap<u64, Option<HashSet<String>>>>>,
    next_bus_sub: &Arc<AtomicU64>,
    hooks: &Arc<Mutex<HashSet<String>>>,
    location: &str,
) {
    let hooks_for_cb = Arc::clone(hooks);
    let sync_hooks_fn = Function::new(ctx.clone(), move |keys: Vec<String>| {
        let mut guard = hooks_for_cb.lock().unwrap_or_else(|err| err.into_inner());
        guard.clear();
        guard.extend(keys);
    });
    if let Ok(func) = sync_hooks_fn {
        let _ = ctx.globals().set("__opencode_sync_hooks", func);
    }
    if let Ok(log_fn) = Function::new(ctx.clone(), rpc_host_log) {
        let _ = ctx.globals().set("__opencode_log", log_fn);
    }
    let meta_for_cb = Arc::clone(meta);
    let meta_fn = Function::new(ctx.clone(), move |id: String, methods: Vec<String>| {
        let mut guard = meta_for_cb.lock().unwrap_or_else(|err| err.into_inner());
        if methods.is_empty() {
            guard.remove(&id);
        } else {
            guard.insert(id, methods.into_iter().collect());
        }
    });
    if let Ok(meta_fn) = meta_fn {
        let _ = ctx.globals().set("__opencode_rpc_meta", meta_fn);
    }
    let events_for_cb = Arc::clone(events);
    let location_for_cb = location.to_string();
    let event_fn = Function::new(ctx.clone(), move |rpc_id: String, name: String, data_json: String| -> bool {
        match serde_json::from_str::<JsonValue>(&data_json) {
            Ok(data) => {
                let event = PluginEvent {
                    event_type: format!("rpc.{rpc_id}.{name}"),
                    rpc_id,
                    name,
                    location: location_for_cb.clone(),
                    data,
                };
                enqueue_event(&events_for_cb, event);
                true
            }
            Err(error) => {
                tracing::warn!(
                    target: "plugin_rpc",
                    location = %location_for_cb,
                    error = %error,
                    "plugin rpc: event payload encode failed"
                );
                false
            }
        }
    });
    if let Ok(event_fn) = event_fn {
        let _ = ctx.globals().set("__opencode_rpc_event", event_fn);
    }
    // Worktree plugin host filesystem/process callbacks. These are direct
    // synchronous calls on the JS thread (never through the location channel),
    // so plugin setup/callbacks can create worktrees or spawn local git while
    // already inside a host dispatch.
    if let Ok(func) = Function::new(ctx.clone(), |path: String| crate::plugin_host::host_fs_mkdir(&path)) {
        let _ = ctx.globals().set("__opencode_fs_mkdir", func);
    }
    if let Ok(func) = Function::new(ctx.clone(), |path: String| crate::plugin_host::host_fs_realpath(&path)) {
        let _ = ctx.globals().set("__opencode_fs_realpath", func);
    }
    if let Ok(func) = Function::new(ctx.clone(), |path: String| crate::plugin_host::host_fs_exists(&path)) {
        let _ = ctx.globals().set("__opencode_fs_exists", func);
    }
    if let Ok(func) = Function::new(ctx.clone(), |args: String, options: String| {
        crate::plugin_host::host_spawn(&args, &options)
    }) {
        let _ = ctx.globals().set("__opencode_spawn", func);
    }
    let storage_location = location.to_string();
    if let Ok(func) = Function::new(
        ctx.clone(),
        move |op: String, plugin_id: String, key: String, value: String| -> String {
            plugin_storage_host_op(&storage_location, &op, &plugin_id, &key, &value)
        },
    ) {
        let _ = ctx.globals().set("__opencode_storage", func);
    }
    let session_location = location.to_string();
    if let Ok(func) = Function::new(ctx.clone(), move |op: String, payload: String| -> String {
        plugin_session_host_op(&session_location, &op, &payload)
    }) {
        let _ = ctx.globals().set("__opencode_session", func);
    }
    // Known server event types for `ctx.event.subscribe` validation/filtering.
    let known_types = serde_json::to_string(crate::events::SUBSCRIBE_EVENT_TYPES).unwrap_or_else(|_| "[]".to_string());
    let known_literal = serde_json::to_string(&known_types).unwrap_or_else(|_| "\"[]\"".to_string());
    let _ = ctx.eval::<(), _>(format!("globalThis.__opencode_known_event_types = JSON.parse({known_literal});"));
    // `ctx.storage` behaves as a real backing store when the server app state
    // exists; standalone host fixtures keep the in-memory fallback.
    let storage_available = crate::app_state_for_location(location).is_some();
    let _ = ctx.globals().set("__opencode_storage_available", storage_available);
    let subs_for_register = Arc::clone(bus_subs);
    let counter_for_register = Arc::clone(next_bus_sub);
    if let Ok(func) = Function::new(ctx.clone(), move |types_json: String| -> u64 {
        let id = counter_for_register.fetch_add(1, Ordering::Relaxed);
        let parsed: Option<HashSet<String>> = if types_json.trim().is_empty() {
            None
        } else {
            serde_json::from_str::<Vec<String>>(&types_json)
                .ok()
                .map(|types| types.into_iter().collect())
        };
        let previous = subs_for_register.lock().unwrap_or_else(|err| err.into_inner()).insert(id, parsed);
        if previous.is_none() {
            BUS_SUBSCRIBERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        id
    }) {
        let _ = ctx.globals().set("__opencode_event_register", func);
    }
    let subs_for_unregister = Arc::clone(bus_subs);
    if let Ok(func) = Function::new(ctx.clone(), move |id: u64| {
        if subs_for_unregister
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&id)
            .is_some()
        {
            BUS_SUBSCRIBERS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }) {
        let _ = ctx.globals().set("__opencode_event_unregister", func);
    }
}

fn plugin_storage_host_op(location: &str, op: &str, plugin_id: &str, key: &str, value_json: &str) -> String {
    let unavailable = || json!({"error": "plugin storage is unavailable"}).to_string();
    let Some(state) = crate::app_state_for_location(location) else {
        return unavailable();
    };
    let namespace = crate::goal::storage_prefix(plugin_id);
    match op {
        "get" => {
            let full = format!("{namespace}{key}");
            match state.engine.db.get_kv(&full) {
                Ok(Some(value)) => json!({"found": true, "value": value}).to_string(),
                Ok(None) => json!({"found": false}).to_string(),
                Err(error) => json!({"error": error.to_string()}).to_string(),
            }
        }
        "set" => {
            let value: JsonValue = match serde_json::from_str(value_json) {
                Ok(value) => value,
                Err(error) => return json!({"error": error.to_string()}).to_string(),
            };
            let full = format!("{namespace}{key}");
            match state.engine.db.put_kv(&full, &value) {
                Ok(()) => "{}".to_string(),
                Err(error) => json!({"error": error.to_string()}).to_string(),
            }
        }
        "remove" => {
            let full = format!("{namespace}{key}");
            match state.engine.db.delete_kv(&full) {
                Ok(()) => "{}".to_string(),
                Err(error) => json!({"error": error.to_string()}).to_string(),
            }
        }
        "scan" => {
            let options: JsonValue = serde_json::from_str(key).unwrap_or_else(|_| json!({}));
            let prefix = options.get("prefix").and_then(JsonValue::as_str).unwrap_or("");
            let after = options.get("after").and_then(JsonValue::as_str);
            let limit = options.get("limit").and_then(JsonValue::as_u64).unwrap_or(100).clamp(1, 1000) as usize;
            let full_prefix = format!("{namespace}{prefix}");
            let entries = match state.engine.db.list_kv_prefix(&full_prefix) {
                Ok(entries) => entries,
                Err(error) => return json!({"error": error.to_string()}).to_string(),
            };
            let filtered: Vec<(String, JsonValue)> = entries
                .into_iter()
                .filter_map(|(full_key, value)| {
                    let suffix = full_key.strip_prefix(&namespace)?.to_string();
                    if after.is_some_and(|after| suffix.as_str() <= after) {
                        return None;
                    }
                    Some((suffix, value))
                })
                .collect();
            let has_more = filtered.len() > limit;
            let page: Vec<JsonValue> = filtered
                .into_iter()
                .take(limit)
                .map(|(key, value)| json!({"key": key, "value": value}))
                .collect();
            let mut out = json!({"entries": page});
            if has_more {
                if let Some(last) = out
                    .get("entries")
                    .and_then(JsonValue::as_array)
                    .and_then(|entries| entries.last())
                    .and_then(|entry| entry.get("key"))
                    .cloned()
                {
                    out["next"] = last;
                }
            }
            out.to_string()
        }
        _ => json!({"error": format!("unknown storage op: {op}")}).to_string(),
    }
}

fn spawn_plugin_session_wake(state: &crate::AppState, session_id: String, text: Option<String>) {
    let engine = state.engine.clone();
    let jobs = state.jobs.clone();
    let bus = state.bus.clone();
    tokio::spawn(async move {
        engine.wait_until_idle(&session_id).await;
        if !engine.exists(&session_id) {
            return;
        }
        let result = match text {
            Some(text) => engine.run_prompt_supervised(&session_id, text, Vec::new(), Vec::new()).await,
            None => engine.run_prompt_wake_supervised(&session_id).await,
        };
        crate::job::finish_subagent(&engine, &jobs, &bus, &session_id, result.is_ok());
    });
}

fn plugin_session_host_op(location: &str, op: &str, payload_json: &str) -> String {
    let payload: JsonValue = serde_json::from_str(payload_json).unwrap_or_else(|_| json!({}));
    let Some(state) = crate::app_state_for_location(location) else {
        return json!({"error": "session host is unavailable"}).to_string();
    };
    let Some(handle) = crate::server_runtime() else {
        return json!({"error": "server runtime is unavailable"}).to_string();
    };
    let op_owned = op.to_string();
    let result = handle.block_on(async move { plugin_session_op_async(state, &op_owned, payload).await });
    match result {
        Ok(value) => json!({"value": value}).to_string(),
        Err(error) => json!({"error": error}).to_string(),
    }
}

async fn plugin_session_op_async(state: crate::AppState, op: &str, payload: JsonValue) -> Result<JsonValue, String> {
    let engine = state.engine.clone();
    let session_id = payload.get("sessionID").and_then(JsonValue::as_str).unwrap_or("").to_string();
    match op {
        "get" => {
            let info = engine
                .find_info_public(&session_id)
                .ok_or_else(|| format!("Session not found: {session_id}"))?;
            Ok(crate::types::session_info_wire(&info))
        }
        "list" => {
            let data: Vec<JsonValue> = engine
                .list_filtered(crate::session::ParentFilter::Any, None)
                .iter()
                .map(crate::types::session_info_wire)
                .collect();
            Ok(json!({"location": {"directory": state.directory}, "data": data}))
        }
        "create" => {
            let input = crate::session::CreateSessionInput {
                parent_id: payload.get("parentID").and_then(JsonValue::as_str).map(str::to_string),
                location: payload.get("location").cloned().filter(|value| !value.is_null()),
                agent: payload.get("agent").and_then(JsonValue::as_str).map(str::to_string),
                model: payload.get("model").cloned().filter(|value| !value.is_null()),
                title: payload.get("title").and_then(JsonValue::as_str).map(str::to_string),
                metadata: payload.get("metadata").cloned().filter(|value| !value.is_null()),
                permissions: payload.get("permissions").cloned().filter(|value| !value.is_null()),
            };
            let explicit_id = payload
                .get("id")
                .and_then(JsonValue::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let info = engine
                .create_session_with_id(explicit_id, input)
                .map_err(|error| error.to_string())?;
            if let Some(parent_id) = info.get("parentID").and_then(JsonValue::as_str).map(str::to_string) {
                crate::job::start_subagent(&engine, &state.jobs, &state.bus, &parent_id, &info);
            }
            Ok(crate::types::session_info_wire(&info))
        }
        "remove" => {
            engine.delete(&session_id).map_err(|error| error.to_string())?;
            Ok(JsonValue::Null)
        }
        "switchAgent" => {
            let agent = payload
                .get("agent")
                .or_else(|| payload.get("agentID"))
                .cloned()
                .ok_or_else(|| "agent is required".to_string())?;
            engine.switch_agent(&session_id, agent).map_err(|error| error.to_string())?;
            Ok(JsonValue::Null)
        }
        "switchModel" => {
            let model = payload.get("model").cloned().ok_or_else(|| "model is required".to_string())?;
            engine.switch_model(&session_id, model).map_err(|error| error.to_string())?;
            Ok(JsonValue::Null)
        }
        "update" => {
            let mut patch = serde_json::Map::new();
            for key in ["title", "metadata", "permissions", "archived", "agent", "model"] {
                if let Some(value) = payload.get(key) {
                    patch.insert(key.to_string(), value.clone());
                }
            }
            engine
                .patch_session(&session_id, &JsonValue::Object(patch))
                .map_err(|error| error.to_string())?;
            Ok(JsonValue::Null)
        }
        "move" => {
            let directory = payload
                .get("directory")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "directory is required".to_string())?
                .to_string();
            engine.move_session(&session_id, directory).map_err(|error| error.to_string())?;
            Ok(JsonValue::Null)
        }
        "synthetic" => {
            if !engine.exists(&session_id) {
                return Err(format!("Session not found: {session_id}"));
            }
            let text = payload.get("text").and_then(JsonValue::as_str).unwrap_or("").to_string();
            let description = payload.get("description").and_then(JsonValue::as_str);
            let metadata = payload.get("metadata").cloned();
            let delivery = payload.get("delivery").and_then(JsonValue::as_str).unwrap_or("steer");
            let resume = payload.get("resume").and_then(JsonValue::as_bool) != Some(false);
            let explicit_id = payload.get("id").and_then(JsonValue::as_str).filter(|value| !value.is_empty());
            let msg = engine
                .add_synthetic_full(explicit_id, &session_id, text.clone(), description, metadata.clone())
                .map_err(|error| error.to_string())?;
            let msg_id = msg.get("id").and_then(JsonValue::as_str).unwrap_or("").to_string();
            let mut inbox_payload = json!({"text": text});
            if let Some(description) = description {
                inbox_payload["description"] = json!(description);
            }
            if let Some(metadata) = metadata {
                inbox_payload["metadata"] = metadata;
            }
            let item = engine
                .enqueue_with_id_checked_wake(&session_id, &msg_id, "synthetic", inbox_payload, delivery, resume)
                .map_err(|error| error.to_string())?;
            let revert = engine
                .find_info_public(&session_id)
                .is_some_and(|info| info.get("revert").is_some_and(|revert| !revert.is_null()));
            if resume && !revert {
                spawn_plugin_session_wake(&state, session_id.clone(), None);
            }
            Ok(item.to_wire())
        }
        "prompt" => {
            if !engine.exists(&session_id) {
                return Err(format!("Session not found: {session_id}"));
            }
            let text = payload
                .get("text")
                .and_then(JsonValue::as_str)
                .or_else(|| payload.pointer("/prompt/text").and_then(JsonValue::as_str))
                .unwrap_or("")
                .to_string();
            let delivery = payload.get("delivery").and_then(JsonValue::as_str).unwrap_or("steer");
            let resume = payload.get("resume").and_then(JsonValue::as_bool) != Some(false);
            let message_id = payload
                .get("id")
                .and_then(JsonValue::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| crate::types::gen_id("msg"));
            let mut inbox_payload = json!({"text": text});
            if let Some(metadata) = payload.get("metadata").filter(|value| value.is_object()) {
                inbox_payload["metadata"] = metadata.clone();
            }
            if let Some(agents) = payload.get("agents").filter(|value| value.is_array()) {
                inbox_payload["agents"] = agents.clone();
            }
            if let Some(files) = payload.get("files").filter(|value| value.is_array()) {
                inbox_payload["files"] = files.clone();
            }
            if let Some(skills) = payload.get("skills").and_then(JsonValue::as_array) {
                let directory = engine
                    .find_info_public(&session_id)
                    .and_then(|info| info.pointer("/location/directory").and_then(JsonValue::as_str).map(str::to_string))
                    .unwrap_or_else(|| state.directory.clone());
                let mut resolved = Vec::new();
                for skill in skills {
                    let id = skill
                        .get("id")
                        .and_then(JsonValue::as_str)
                        .ok_or_else(|| "skills[].id is required".to_string())?;
                    let arguments = skill.get("arguments").cloned();
                    let loaded = crate::mcp_runtime::resolve_skill_blocking(&directory, id, arguments.as_ref())?
                        .ok_or_else(|| format!("Skill not found: {id}"))?;
                    resolved.push(json!({"id": loaded.id, "name": loaded.name, "text": loaded.text}));
                }
                inbox_payload["skills"] = JsonValue::Array(resolved);
            }
            let item = engine
                .enqueue_with_id_checked(&session_id, &message_id, "user", inbox_payload, delivery)
                .map_err(|error| error.to_string())?;
            if resume {
                crate::routes_misc::spawn_session_run(engine.clone(), state.jobs.clone(), session_id.clone(), text);
            }
            Ok(item.to_wire())
        }
        "compact" => {
            if !engine.exists(&session_id) {
                return Err(format!("Session not found: {session_id}"));
            }
            let delivery = payload
                .get("delivery")
                .and_then(JsonValue::as_str)
                .filter(|value| *value == "queue")
                .unwrap_or("steer");
            let compaction_id = payload
                .get("id")
                .and_then(JsonValue::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| crate::types::gen_id("msg"));
            engine
                .enqueue_with_id_checked_wake(&session_id, &compaction_id, "compaction", json!({}), delivery, true)
                .map_err(|error| error.to_string())?;
            let created = engine
                .compact_async(&session_id, "manual", Some(&compaction_id), delivery, false)
                .await
                .map_err(|error| error.to_string())?;
            let created_at = created
                .pointer("/time/created")
                .cloned()
                .unwrap_or_else(|| json!(crate::types::now_ms()));
            Ok(json!({
                "id": compaction_id,
                "sessionID": session_id,
                "time": {"created": created_at},
                "type": "compaction",
                "payload": {},
                "delivery": delivery,
            }))
        }
        "generate" => {
            let prompt = payload.get("prompt").and_then(JsonValue::as_str).unwrap_or("").to_string();
            let files = payload.get("files").and_then(JsonValue::as_array).cloned().unwrap_or_default();
            let skills = payload.get("skills").and_then(JsonValue::as_array).cloned().unwrap_or_default();
            let outcome = crate::session::generate::generate(&engine, &session_id, &prompt, &files, &skills, &[])
                .await
                .map_err(|error| format!("{error:?}"))?;
            Ok(json!({"text": outcome.text, "tokens": outcome.tokens, "cost": outcome.cost}))
        }
        "context" => {
            let messages: Vec<JsonValue> = engine
                .context_messages(&session_id)
                .iter()
                .map(crate::types::message_wire)
                .collect();
            Ok(JsonValue::Array(messages))
        }
        "wait" => {
            engine.wait_until_idle(&session_id).await;
            Ok(JsonValue::Null)
        }
        "interrupt" => {
            if !engine.exists(&session_id) {
                return Err(format!("Session not found: {session_id}"));
            }
            let interrupted = engine.is_running(&session_id);
            if interrupted {
                engine.mark_cancelled(&session_id);
                let _ = engine.db.set_doorbell(&session_id, false);
            }
            Ok(json!({"interrupted": interrupted}))
        }
        "command" => {
            let name = payload
                .get("name")
                .or_else(|| payload.get("command"))
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let text = payload
                .get("text")
                .and_then(JsonValue::as_str)
                .or_else(|| payload.pointer("/prompt/text").and_then(JsonValue::as_str))
                .unwrap_or("");
            let delivery = payload.get("delivery").and_then(JsonValue::as_str).unwrap_or("steer");
            if name == "goal" {
                crate::goal::handle_command(&state, &session_id, &payload, text, delivery)?;
                return Ok(JsonValue::Null);
            }
            Err(format!("Command not found: {name}"))
        }
        _ => Err(format!("unsupported session op: {op}")),
    }
}

/// Extract a thrown value's message (probe pattern,
/// `/tmp/opencode/r47-js/rquickjs/src/main.rs`).
fn err_message(ctx: &Ctx<'_>, error: &JsError) -> String {
    match error {
        JsError::Exception => {
            let value = ctx.catch();
            if let Some(object) = value.as_object() {
                if let Ok(message) = object.get::<_, String>("message") {
                    return message;
                }
            }
            match value.into_string() {
                Some(text) => text.to_string().unwrap_or_else(|_| format!("{error}")),
                None => format!("{error}"),
            }
        }
        other => format!("{other}"),
    }
}

/// JSON value -> JS value via `JSON.parse` of the JSON text encoded
/// as a JS string literal (probe boundary pattern).
fn json_to_js<'js>(ctx: &Ctx<'js>, value: &JsonValue) -> Result<Value<'js>, String> {
    let text = serde_json::to_string(value).map_err(|error| error.to_string())?;
    ctx.json_parse(text).map_err(|error| err_message(ctx, &error))
}

/// Settle a JS call result: resolve Promises by pumping jobs to
/// settlement (`Promise::finish`), run Effects through the scoped
/// Effect emulation, and pass sync values through.
fn settle_value<'js>(ctx: &Ctx<'js>, result: Value<'js>) -> Result<Value<'js>, String> {
    crate::plugin_host::settle_effect_value(ctx, result)
}

fn rollback_plugin(ctx: &Ctx<'_>, index: usize) {
    let _ = ctx.eval::<(), _>(format!("globalThis.__opencode_rollback_plugin({index})"));
}

fn set_current_plugin(ctx: &Ctx<'_>, index: i64) {
    let _ = ctx.eval::<(), _>(format!("globalThis.__opencode_set_current_plugin({index})"));
}

fn target_source_path(target: &PluginTarget) -> PathBuf {
    let root = normalize_lexical(&absolutize_path(&target.root));
    if target.is_directory {
        root
    } else {
        normalize_lexical(&absolutize_path(&target.entrypoint))
    }
}

fn record_failed_plugin(failures: &Arc<Mutex<Vec<FailedPlugin>>>, target: &PluginTarget, id: Option<String>, message: String) {
    let entrypoint = target.entrypoint.display().to_string();
    let (error, ref_id) = plugin_failure_message(&message, &entrypoint);
    failures.lock().unwrap_or_else(|err| err.into_inner()).push(FailedPlugin {
        id,
        source_path: target_source_path(target),
        options: target.options.clone(),
        error,
        ref_id,
    });
}

fn plugin_failure_message(message: &str, entrypoint: &str) -> (String, Option<String>) {
    for domain in ["tool", "command", "artifact", "worktree"] {
        let needle = format!("{domain}.transform failed");
        if message.contains(&needle) {
            let digest = crate::storage::sha256_hex(format!("{entrypoint}:{message}").as_bytes());
            return (
                format!("Plugin disabled after {domain}.transform failed. Check server logs for details."),
                Some(format!("err_{}", &digest[..8])),
            );
        }
    }
    // Untrusted JS error messages beside Expected/TypeError keep their useful
    // setup text (upstream reports setup failure causes); otherwise trim huge
    // engine traces to the first line.
    let trimmed = message.trim();
    let text = if trimmed.len() > 2000 {
        let mut end = 2000;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        trimmed[..end].to_string()
    } else {
        trimmed.to_string()
    };
    (text, None)
}

#[allow(clippy::too_many_lines)]
fn load_plugin(
    ctx: &Ctx<'_>,
    target: &PluginTarget,
    index: usize,
    location: &str,
    seen_plugin_ids: &mut HashSet<String>,
    plugins: &Arc<Mutex<Vec<LoadedPlugin>>>,
    failures: &Arc<Mutex<Vec<FailedPlugin>>>,
) {
    let entrypoint = target.entrypoint.display().to_string();
    set_current_plugin(ctx, index as i64);
    let source = match std::fs::read_to_string(&target.entrypoint) {
        Ok(source) => source,
        Err(error) => {
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %error, "plugin rpc: entrypoint read failed, plugin skipped");
            record_failed_plugin(failures, target, None, format!("Plugin failed to load: {error}"));
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    let source = if crate::plugin_host::is_typescript_file(&target.entrypoint) {
        match crate::plugin_host::transpile_typescript(&source) {
            Ok(transpiled) => transpiled,
            Err(error) => {
                tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %error, "plugin rpc: typescript transpile failed, plugin skipped");
                record_failed_plugin(failures, target, None, format!("Plugin failed to load: {error}"));
                rollback_plugin(ctx, index);
                set_current_plugin(ctx, -1);
                return;
            }
        }
    } else {
        source
    };
    let declared = match Module::declare(ctx.clone(), entrypoint.clone(), source) {
        Ok(module) => module,
        Err(error) => {
            let message = err_message(ctx, &error);
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %message, "plugin rpc: module parse failed, plugin skipped");
            record_failed_plugin(failures, target, None, format!("Plugin failed to load: {message}"));
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    let (evaluated, promise) = match declared.eval() {
        Ok(pair) => pair,
        Err(error) => {
            let message = err_message(ctx, &error);
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %message, "plugin rpc: module eval failed, plugin skipped");
            record_failed_plugin(failures, target, None, format!("Plugin failed to load: {message}"));
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    if let Err(error) = promise.finish::<()>() {
        let message = err_message(ctx, &error);
        tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %message, "plugin rpc: module eval failed, plugin skipped");
        record_failed_plugin(failures, target, None, format!("Plugin failed to load: {message}"));
        rollback_plugin(ctx, index);
        set_current_plugin(ctx, -1);
        return;
    }
    // Resolve the module shape: default export {id, setup} (or a bare
    // setup function), falling back to a named `setup` export. An
    // {id, effect} default is the Effect flavour: refused.
    let stem = target
        .entrypoint
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "plugin".to_string());
    let namespace = match evaluated.namespace() {
        Ok(namespace) => namespace,
        Err(error) => {
            let message = err_message(ctx, &error);
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %message, "plugin rpc: wrong-shape module, plugin skipped");
            record_failed_plugin(failures, target, None, format!("Plugin failed to load: {message}"));
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    let default_value: Value<'_> = namespace.get("default").unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
    let (plugin_id, setup_fn): (String, Option<Function<'_>>) = if let Some(object) = default_value.clone().into_object() {
        let setup: Option<Function<'_>> = object
            .get::<_, Value<'_>>("setup")
            .ok()
            .and_then(|value| value.into_function())
            .or_else(|| {
                // Effect-flavour plugin: `{id, effect(ctx)}`.
                object.get::<_, Value<'_>>("effect").ok().and_then(|value| value.into_function())
            });
        let id: Option<String> = object.get::<_, String>("id").ok().filter(|value| !value.is_empty());
        if setup.is_none() {
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, "plugin rpc: module has no setup/effect export, plugin skipped");
            record_failed_plugin(
                failures,
                target,
                id,
                "Plugin failed to load: module has no setup/effect export".to_string(),
            );
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
        match id {
            Some(id) => (id, setup),
            None => {
                tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, "plugin rpc: module setup without id, plugin skipped");
                record_failed_plugin(failures, target, None, "Plugin failed to load: module setup without id".to_string());
                rollback_plugin(ctx, index);
                set_current_plugin(ctx, -1);
                return;
            }
        }
    } else if let Some(function) = default_value.clone().into_function() {
        (stem.clone(), Some(function))
    } else {
        let named_setup: Option<Function<'_>> = namespace.get::<_, Value<'_>>("setup").ok().and_then(|value| value.into_function());
        (stem.clone(), named_setup)
    };
    let Some(setup_fn) = setup_fn else {
        tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, "plugin rpc: wrong-shape module (no setup export), plugin skipped");
        record_failed_plugin(
            failures,
            target,
            Some(plugin_id.clone()),
            "Plugin failed to load: module has no setup export".to_string(),
        );
        rollback_plugin(ctx, index);
        set_current_plugin(ctx, -1);
        return;
    };
    if seen_plugin_ids.contains(&plugin_id) {
        tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, id = %plugin_id, "plugin rpc: duplicate plugin id, plugin skipped");
        record_failed_plugin(
            failures,
            target,
            Some(plugin_id.clone()),
            format!("Duplicate plugin ID: {plugin_id}"),
        );
        rollback_plugin(ctx, index);
        set_current_plugin(ctx, -1);
        return;
    }
    let options_js = match json_to_js(ctx, &target.options) {
        Ok(value) => value,
        Err(message) => {
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %message, "plugin rpc: options encode failed, plugin skipped");
            record_failed_plugin(
                failures,
                target,
                Some(plugin_id.clone()),
                format!("Plugin failed to load: {message}"),
            );
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    let version = plugin_version();
    let make_ctx: Function<'_> = match ctx.globals().get("__opencode_make_ctx") {
        Ok(function) => function,
        Err(error) => {
            let message = err_message(ctx, &error);
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %message, "plugin rpc: ctx factory missing, plugin skipped");
            record_failed_plugin(
                failures,
                target,
                Some(plugin_id.clone()),
                format!("Plugin failed to load: {message}"),
            );
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    let plugin_ctx: Value<'_> = match make_ctx.call((options_js, location.to_string(), version, plugin_id.clone())) {
        Ok(value) => value,
        Err(error) => {
            let message = err_message(ctx, &error);
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %message, "plugin rpc: ctx creation failed, plugin skipped");
            record_failed_plugin(
                failures,
                target,
                Some(plugin_id.clone()),
                format!("Plugin failed to load: {message}"),
            );
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    match setup_fn.call((plugin_ctx,)) {
        Ok(result) => match settle_value(ctx, result) {
            Ok(_) => {
                let loaded = loaded_plugin_info(target, &plugin_id);
                plugins.lock().unwrap_or_else(|err| err.into_inner()).push(loaded);
                seen_plugin_ids.insert(plugin_id);
            }
            Err(message) => {
                tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %message, "plugin rpc: setup rejected, plugin registrations rolled back");
                record_failed_plugin(failures, target, Some(plugin_id.clone()), message);
                rollback_plugin(ctx, index);
            }
        },
        Err(error) => {
            let message = err_message(ctx, &error);
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %message, "plugin rpc: setup threw, plugin registrations rolled back");
            record_failed_plugin(failures, target, Some(plugin_id.clone()), message);
            rollback_plugin(ctx, index);
        }
    }
    set_current_plugin(ctx, -1);
}

fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    }
}

fn loaded_plugin_info(target: &PluginTarget, plugin_id: &str) -> LoadedPlugin {
    let root = normalize_lexical(&absolutize_path(&target.root));
    let source_path = if target.is_directory {
        root.clone()
    } else {
        normalize_lexical(&absolutize_path(&target.entrypoint))
    };
    let gui_manifest = if target.is_directory { resolve_gui_manifest(&root) } else { None };
    LoadedPlugin {
        id: plugin_id.to_string(),
        source_path,
        options: target.options.clone(),
        gui_manifest,
    }
}

/// Resolve the Psychoscript `plugin.toml` GUI entrypoint for a local
/// directory target, mirroring upstream `Host.resolve` at v2.6:
/// a named package.json with `exports` resolves `./gui-experimental`
/// through those exports (and never falls back to root files);
/// otherwise a root `plugin.toml` is used. Legacy `.cjs`/`.js` GUI
/// bundles are no longer exposed.
fn resolve_gui_manifest(root: &Path) -> Option<PathBuf> {
    let manifest = std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<JsonValue>(&text).ok());
    let named_with_exports = manifest.as_ref().is_some_and(|manifest| {
        manifest
            .get("name")
            .and_then(JsonValue::as_str)
            .is_some_and(|name| !name.is_empty())
            && manifest.get("exports").is_some()
    });
    let candidate = if named_with_exports {
        let exports = manifest.as_ref()?.get("exports")?;
        let target = resolve_export_target(exports.get("./gui-experimental")?)?;
        normalize_lexical(&root.join(target))
    } else {
        root.join("plugin.toml")
    };
    (candidate.starts_with(root) && candidate.file_name().is_some_and(|name| name == "plugin.toml") && candidate.is_file())
        .then_some(candidate)
}

fn resolve_export_target(value: &JsonValue) -> Option<&str> {
    match value {
        JsonValue::String(target) => Some(target.as_str()),
        JsonValue::Object(conditions) => ["import", "node", "default", "require", "browser"]
            .iter()
            .find_map(|key| conditions.get(*key).and_then(resolve_export_target)),
        JsonValue::Array(options) => options.iter().find_map(resolve_export_target),
        _ => None,
    }
}

fn execute_call(ctx: &Ctx<'_>, id: &str, method: &str, input: &JsonValue) -> PluginOutcome {
    let input_js = match json_to_js(ctx, input) {
        Ok(value) => value,
        Err(message) => return PluginOutcome::Defect(message),
    };
    let function: Function<'_> = match ctx.globals().get("__opencode_rpc_call") {
        Ok(function) => function,
        Err(error) => return PluginOutcome::Defect(err_message(ctx, &error)),
    };
    let result: Value<'_> = match function.call((id.to_string(), method.to_string(), input_js)) {
        Ok(value) => value,
        Err(error) => return PluginOutcome::Defect(err_message(ctx, &error)),
    };
    let settled = match settle_value(ctx, result) {
        Ok(value) => value,
        Err(message) => return PluginOutcome::Defect(message),
    };
    // Outcome crosses back as JSON text (probe boundary). A non-JSON
    // handler output (circular, BigInt) fails stringify here and maps
    // to invalid_output, per §6.5.
    let text: String = match ctx.json_stringify(settled) {
        Ok(Some(text)) => match text.to_string() {
            Ok(text) => text,
            Err(_) => return PluginOutcome::InvalidOutput("Invalid RPC output".to_string()),
        },
        _ => return PluginOutcome::InvalidOutput("Invalid RPC output".to_string()),
    };
    let value: JsonValue = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => return PluginOutcome::InvalidOutput("Invalid RPC output".to_string()),
    };
    outcome_from_json(&value)
}

fn outcome_from_json(value: &JsonValue) -> PluginOutcome {
    let text = |key: &str| value.get(key).and_then(JsonValue::as_str).map(str::to_string);
    match text("kind").as_deref() {
        Some("ok") => PluginOutcome::Ok(value.get("output").cloned()),
        Some("declared_error") => PluginOutcome::DeclaredError {
            error_type: text("type").unwrap_or_else(|| "error".to_string()),
            message: text("message").unwrap_or_default(),
            data: value.get("data").cloned(),
        },
        Some("invalid_input") => PluginOutcome::InvalidInput(text("message").unwrap_or_else(|| "Invalid RPC input".to_string())),
        Some("invalid_output") => PluginOutcome::InvalidOutput(text("message").unwrap_or_else(|| "Invalid RPC output".to_string())),
        _ => PluginOutcome::Defect(text("detail").unwrap_or_else(|| "rpc handler failed".to_string())),
    }
}

// ---------------------------------------------------------------------------
// Module loader: bare-specifier interception + contained relative imports.
// ---------------------------------------------------------------------------

const SHIM_PLUGIN_SOURCE: &str = r"
const shim = globalThis.__opencode_shim || {};
export const Plugin = shim.Plugin || {
  define: (plugin) => plugin,
};
export const Worktree = shim.Worktree || {
  OperationError: class OperationError extends Error {
    constructor(options) {
      const value = typeof options === 'string' ? { message: options } : (options || {});
      super(value.message === undefined ? 'Worktree operation failed' : String(value.message));
      this.name = 'Worktree.OperationError';
      this._tag = 'Worktree.OperationError';
      if (value.forceRequired !== undefined) this.forceRequired = value.forceRequired;
    }
  },
  StrategyID: { make: (value) => String(value) },
};
export function definePlugin(plugin) {
  return plugin;
}
export default Plugin;
";

const SHIM_SCHEMA_RPC_SOURCE: &str = r"
function checkReserved(definition) {
  const methods = (definition && definition.methods) || {};
  for (const method of Object.values(methods)) {
    const errors = (method && typeof method === 'object' && method.errors) || {};
    for (const name of Object.keys(errors)) {
      if (name.startsWith('rpc.')) {
        throw new Error('rpc error name reserved: ' + name);
      }
    }
  }
  return definition;
}
export const Rpc = {
  define: checkReserved,
};
export default Rpc;
";

/// Normalise `.`/`..` lexically (no filesystem access).
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn percent_decode_minimal(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(pair) = std::str::from_utf8(&bytes[index + 1..index + 3])
            && let Ok(byte) = u8::from_str_radix(pair, 16)
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolve a relative import candidate to an existing `.js`/`.mjs`
/// file, tolerating an omitted extension or a directory index.
fn resolve_relative_file(candidate: &Path) -> PathBuf {
    if candidate.is_file() {
        return candidate.to_path_buf();
    }
    for suffix in ["js", "mjs", "ts", "tsx"] {
        // Only append an extension when there is no explicit one, or when
        // the extension is absent (mirrors TS/Node resolution for imports
        // like `./helper`).
        if candidate.extension().is_none() {
            let with_extension = candidate.with_extension(suffix);
            if with_extension.is_file() {
                return with_extension;
            }
        }
    }
    for index_name in ["index.js", "index.mjs", "index.ts", "index.tsx"] {
        let index = candidate.join(index_name);
        if index.is_file() {
            return index;
        }
    }
    candidate.to_path_buf()
}

struct PluginResolver {
    roots: Vec<PathBuf>,
}

impl PluginResolver {
    fn contained(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| path.starts_with(root))
    }
}

impl Resolver for PluginResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        if let Some(shim) = crate::plugin_host::resolve_shim(name) {
            return Ok(shim.to_string());
        }
        let resolved: Option<PathBuf> = if name.starts_with("./") || name.starts_with("../") || name == "." || name == ".." {
            let base_dir = Path::new(base)
                .parent()
                .ok_or_else(|| JsError::new_loading_message(name, "cannot resolve relative import"))?;
            Some(resolve_relative_file(&normalize_lexical(&base_dir.join(name))))
        } else if let Some(rest) = name.strip_prefix("file://") {
            let decoded = percent_decode_minimal(rest.strip_prefix("localhost").unwrap_or(rest));
            let path = PathBuf::from(decoded.trim_start_matches('/').to_string());
            let absolute = if Path::new(&decoded).is_absolute() {
                PathBuf::from(decoded)
            } else {
                path
            };
            Some(resolve_relative_file(&normalize_lexical(&absolute)))
        } else if name.starts_with('/') {
            Some(resolve_relative_file(&normalize_lexical(Path::new(name))))
        } else {
            None
        };
        if let Some(path) = resolved {
            if self.contained(&path) || path.components().any(|part| part.as_os_str() == "node_modules") {
                return Ok(path.display().to_string());
            }
            return Err(JsError::new_loading_message(name, "rpc plugin import outside plugin directory"));
        }
        // Bare specifier: resolve from local node_modules / caches; no
        // network install. Shims were handled above.
        if let Some(path) = crate::plugin_host::resolve_bare_import(Path::new(base), name) {
            return Ok(path.display().to_string());
        }
        Err(JsError::new_loading_message(
            name,
            &format!("unsupported bare specifier (not installed locally, no network install): {name}"),
        ))
    }
}

struct PluginLoader;

impl Loader for PluginLoader {
    fn load<'js>(&mut self, ctx: &Ctx<'js>, name: &str, _attributes: Option<ImportAttributes<'js>>) -> rquickjs::Result<Module<'js>> {
        if let Some(source) = crate::plugin_host::shim_source(name) {
            return Module::declare(ctx.clone(), name, source);
        }
        if name == "opencode-shim:plugin" {
            return Module::declare(ctx.clone(), name, SHIM_PLUGIN_SOURCE);
        }
        if name == "opencode-shim:schema-rpc" {
            return Module::declare(ctx.clone(), name, SHIM_SCHEMA_RPC_SOURCE);
        }
        let path = Path::new(name);
        let extension_ok = path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|ext| matches!(ext, "js" | "mjs" | "ts" | "tsx"));
        if !extension_ok {
            return Err(JsError::new_loading_message(
                name,
                "unsupported plugin module type (ESM js/mjs/ts/tsx only)",
            ));
        }
        let source = std::fs::read_to_string(path).map_err(|_| JsError::new_loading_message(name, "plugin module read failed"))?;
        let source = if crate::plugin_host::is_typescript_file(path) {
            crate::plugin_host::transpile_typescript(&source)
                .map_err(|error| JsError::new_loading_message(name, &format!("typescript transpile failed: {error}")))?
        } else {
            source
        };
        Module::declare(ctx.clone(), name, source)
    }
}

// ---------------------------------------------------------------------------
// JS prelude: ctx factory, registry, schema application, call protocol.
// Runs as a plain script on the location thread (probe pattern: host
// globals injected, plugin modules evaluated as ES modules on top).
// ---------------------------------------------------------------------------

const PRELUDE: &str = r#"
"use strict";
if (typeof TextEncoder === "undefined") {
  globalThis.TextEncoder = class TextEncoder {
    encode(input) {
      const text = String(input === undefined ? "" : input);
      const out = [];
      for (const ch of text) {
        const cp = ch.codePointAt(0);
        if (cp < 0x80) out.push(cp);
        else if (cp < 0x800) out.push(0xc0 | (cp >> 6), 0x80 | (cp & 0x3f));
        else if (cp < 0x10000) out.push(0xe0 | (cp >> 12), 0x80 | ((cp >> 6) & 0x3f), 0x80 | (cp & 0x3f));
        else out.push(0xf0 | (cp >> 18), 0x80 | ((cp >> 12) & 0x3f), 0x80 | ((cp >> 6) & 0x3f), 0x80 | (cp & 0x3f));
      }
      return new Uint8Array(out);
    }
  };
}
if (typeof TextDecoder === "undefined") {
  globalThis.TextDecoder = class TextDecoder {
    constructor(label) { this.encoding = label || "utf-8"; }
    decode(input) {
      if (!input) return "";
      const bytes = input instanceof Uint8Array ? input : new Uint8Array(input.buffer || input);
      let out = "";
      let i = 0;
      while (i < bytes.length) {
        const b = bytes[i];
        let cp = 0;
        let n = 1;
        if (b < 0x80) { cp = b; n = 1; }
        else if ((b & 0xe0) === 0xc0) { cp = b & 0x1f; n = 2; }
        else if ((b & 0xf0) === 0xe0) { cp = b & 0x0f; n = 3; }
        else if ((b & 0xf8) === 0xf0) { cp = b & 0x07; n = 4; }
        else { cp = 0xfffd; n = 1; }
        for (let j = 1; j < n && i + j < bytes.length; j++) cp = (cp << 6) | (bytes[i + j] & 0x3f);
        out += String.fromCodePoint(cp);
        i += n;
      }
      return out;
    }
  };
}
if (typeof AbortSignal === "undefined") {
  globalThis.AbortSignal = class AbortSignal {
    constructor() { this.aborted = false; }
    addEventListener() {}
    removeEventListener() {}
    throwIfAborted() { if (this.aborted) throw new Error("aborted"); }
  };
  globalThis.AbortController = class AbortController {
    constructor() { this.signal = new AbortSignal(); }
    abort() { this.signal.aborted = true; }
  };
}
if (typeof globalThis.__opencode_log === "function") {
  const joinArgs = (args) => args.map((a) => { try { return String(a); } catch (_) { return ""; } }).join(" ");
  globalThis.console = {
    log: (...a) => globalThis.__opencode_log("info", joinArgs(a)),
    info: (...a) => globalThis.__opencode_log("info", joinArgs(a)),
    warn: (...a) => globalThis.__opencode_log("warn", joinArgs(a)),
    error: (...a) => globalThis.__opencode_log("error", joinArgs(a)),
  };
}

const __rpcRegistry = new Map();
const __rpcEventSubscribers = new Map();
const __pluginEventStreams = new Map();
const __MAX_LOCAL_EVENT_QUEUE = 1024;
let __currentPlugin = -1;
let __locationDirectory = ".";

class __ReturnedRpcError extends Error {
  constructor(type, message, data) {
    super(message === undefined ? String(type) : String(message));
    this.name = "ReturnedRpcError";
    this.type = String(type);
    this.data = data;
    this.__isReturnedRpcError = true;
  }
}
class __IssuesError extends Error {
  constructor(message) {
    super(message);
    this.__isIssues = true;
  }
}
function __isReturned(value) {
  return !!value && (value instanceof __ReturnedRpcError || value.__isReturnedRpcError === true);
}
function __hasOwn(object, key) {
  return Object.prototype.hasOwnProperty.call(object, key);
}
function __errMsg(error) {
  if (error && typeof error === "object" && "message" in error) return String(error.message);
  try { return String(error); } catch (_) { return "error"; }
}
function __truncate(text) {
  const value = String(text);
  return value.length > 500 ? value.slice(0, 500) : value;
}
function __top(id) {
  const stack = __rpcRegistry.get(id);
  return stack && stack.length ? stack[stack.length - 1] : undefined;
}
function __publishMeta(id) {
  if (typeof globalThis.__opencode_rpc_meta !== "function") return;
  const top = __top(id);
  try {
    globalThis.__opencode_rpc_meta(id, top ? top.handlersInDef.slice() : []);
  } catch (_) {}
}
function __normalizeRegister(arg0, arg1) {
  if (typeof arg0 === "string") {
    const methods = arg1 || {};
    const defMethods = {};
    const handlers = {};
    for (const [name, method] of Object.entries(methods)) {
      if (typeof method === "function") {
        handlers[name] = method;
        defMethods[name] = {};
      } else if (method && typeof method === "object") {
        if (typeof method.handler !== "function") throw new Error("rpc handler missing for method " + name);
        handlers[name] = method.handler;
        defMethods[name] = { input: method.input, output: method.output, errors: method.errors };
      } else {
        throw new Error("rpc method invalid: " + name);
      }
    }
    return { id: arg0, defMethods, handlers, events: {} };
  }
  if (!arg0 || typeof arg0 !== "object") throw new Error("rpc register: definition required");
  const defs = arg0.methods || {};
  const eventDefs = arg0.events && typeof arg0.events === "object" ? arg0.events : {};
  const handlerSrc = arg1 && typeof arg1 === "object" ? arg1 : null;
  const defMethods = {};
  const handlers = {};
  for (const [name, method] of Object.entries(defs)) {
    let handler = handlerSrc ? handlerSrc[name] : undefined;
    let def = {};
    if (typeof method === "function") {
      if (!handler) handler = method;
    } else if (method && typeof method === "object") {
      def = { input: method.input, output: method.output, errors: method.errors };
      if (!handler && typeof method.handler === "function") handler = method.handler;
    }
    if (handler !== undefined && typeof handler !== "function") throw new Error("rpc handler must be a function: " + name);
    defMethods[name] = def;
    if (typeof handler === "function") handlers[name] = handler;
  }
  return { id: arg0.id, defMethods, handlers, events: eventDefs };
}
async function __rpcRegister(arg0, arg1) {
  const normalized = __normalizeRegister(arg0, arg1);
  const id = normalized.id;
  if (typeof id !== "string" || !id) throw new Error("rpc register: definition id required");
  for (const method of Object.values(normalized.defMethods)) {
    if (method.errors) {
      for (const errorName of Object.keys(method.errors)) {
        if (errorName.startsWith("rpc.")) throw new Error("rpc error name reserved: " + errorName);
      }
    }
  }
  const entry = {
    id,
    defMethods: normalized.defMethods,
    handlers: normalized.handlers,
    events: normalized.events || {},
    handlersInDef: Object.keys(normalized.defMethods).filter((name) => typeof normalized.handlers[name] === "function"),
    plugin: __currentPlugin,
  };
  let stack = __rpcRegistry.get(id);
  if (!stack) {
    stack = [];
    __rpcRegistry.set(id, stack);
  }
  stack.push(entry);
  __publishMeta(id);
  return {
    dispose: async () => {
      const current = __rpcRegistry.get(id);
      if (current) {
        const at = current.indexOf(entry);
        if (at >= 0) current.splice(at, 1);
        if (!current.length) __rpcRegistry.delete(id);
      }
      __publishMeta(id);
    },
    events: {
      emit: async (name, data) => {
        const declared = entry.events || {};
        if (typeof name !== "string" || !__hasOwn(declared, name)) {
          throw new Error("Unknown RPC event: " + id + "." + String(name));
        }
        const eventDef = declared[name];
        const schema = eventDef && typeof eventDef === "object" && __hasOwn(eventDef, "schema") ? eventDef.schema : eventDef;
        let encoded;
        try {
          encoded = await __applySchema(schema, data);
        } catch (error) {
          if (error instanceof Error) throw error;
          throw new Error(__errMsg(error));
        }
        let text;
        try {
          text = JSON.stringify(encoded);
        } catch (error) {
          throw new Error("Invalid RPC event data: " + __errMsg(error));
        }
        if (text === undefined) text = "null";
        if (typeof globalThis.__opencode_rpc_event === "function") {
          const queued = globalThis.__opencode_rpc_event(String(id), name, text);
          if (queued === false) throw new Error("failed to queue RPC event: " + id + "." + name);
        }
        const localEvent = {
          type: "rpc." + id + "." + name,
          data: encoded,
          location: { directory: __locationDirectory },
        };
        __publishLocalEvent(localEvent);
      },
    },
  };
}
function __hostile(domain) {
  const reject = () => Promise.reject(new Error("plugin domain not available in rpc slice: " + domain));
  return new Proxy({}, {
    get: (_target, prop) => (prop === Symbol.toPrimitive ? undefined : reject),
  });
}
function __publishLocalEvent(event) {
  const subscribers = __rpcEventSubscribers.get(event.type);
  if (!subscribers) return;
  for (const subscriber of Array.from(subscribers)) {
    try {
      subscriber(event);
    } catch (error) {
      if (globalThis.console && globalThis.console.error) globalThis.console.error(error);
    }
  }
}
function __subscribeLocalEvent(type, listener) {
  let subscribers = __rpcEventSubscribers.get(type);
  if (!subscribers) {
    subscribers = new Set();
    __rpcEventSubscribers.set(type, subscribers);
  }
  subscribers.add(listener);
  return () => {
    const current = __rpcEventSubscribers.get(type);
    if (!current) return;
    current.delete(listener);
    if (!current.size) __rpcEventSubscribers.delete(type);
  };
}
// Internal count used by plugin_rpc unit tests; not part of the plugin ctx.
globalThis.__opencode_rpc_event_subscriber_count = (type) => {
  const subscribers = __rpcEventSubscribers.get(type);
  return subscribers ? subscribers.size : 0;
};
function __makeEventStream(type) {
  const ownerPlugin = __currentPlugin;
  const queue = [];
  const waiters = [];
  let done = false;
  const remove = __subscribeLocalEvent(type, (event) => {
    if (done) return;
    if (waiters.length) {
      const resolve = waiters.shift();
      resolve({ value: event, done: false });
      return;
    }
    if (queue.length >= __MAX_LOCAL_EVENT_QUEUE) {
      const dropped = queue.length + 1 - __MAX_LOCAL_EVENT_QUEUE;
      queue.splice(0, dropped);
      if (globalThis.console && globalThis.console.warn) {
        globalThis.console.warn(
          "RPC event subscriber queue full for " + type + "; dropped " + dropped + " oldest event(s)",
        );
      }
    }
    queue.push(event);
  });
  const finish = () => {
    if (done) return;
    done = true;
    remove();
    queue.length = 0;
    if (ownerPlugin >= 0) {
      const streams = __pluginEventStreams.get(ownerPlugin);
      if (streams) {
        streams.delete(finish);
        if (!streams.size) __pluginEventStreams.delete(ownerPlugin);
      }
    }
    while (waiters.length) {
      const resolve = waiters.shift();
      resolve({ value: undefined, done: true });
    }
  };
  if (ownerPlugin >= 0) {
    let streams = __pluginEventStreams.get(ownerPlugin);
    if (!streams) {
      streams = new Set();
      __pluginEventStreams.set(ownerPlugin, streams);
    }
    streams.add(finish);
  }
  const iterator = {
    next() {
      if (done) return Promise.resolve({ value: undefined, done: true });
      if (queue.length) return Promise.resolve({ value: queue.shift(), done: false });
      return new Promise((resolve) => { waiters.push(resolve); });
    },
    return() {
      finish();
      return Promise.resolve({ value: undefined, done: true });
    },
    [Symbol.asyncIterator]() { return this; },
  };
  return {
    [Symbol.asyncIterator]() { return iterator; },
  };
}
function __makeClientEvents(definitionId, declaredEvents) {
  const check = (name) => {
    if (typeof name !== "string" || !__hasOwn(declaredEvents, name)) {
      throw new Error("Unknown RPC event: " + definitionId + "." + String(name));
    }
  };
  const subscribe = (name) => {
    check(name);
    return __makeEventStream("rpc." + definitionId + "." + name);
  };
  const on = (name, handler) => {
    check(name);
    if (typeof handler !== "function") throw new Error("RPC event handler must be a function");
    const iterator = __makeEventStream("rpc." + definitionId + "." + name)[Symbol.asyncIterator]();
    let stopped = false;
    (async () => {
      try {
        while (!stopped) {
          const item = await iterator.next();
          if (item.done || stopped) break;
          await handler(item.value);
        }
      } catch (error) {
        if (globalThis.console && globalThis.console.error) globalThis.console.error(error);
      } finally {
        stopped = true;
        try {
          await iterator.return();
        } catch (_) {}
      }
    })();
    return () => {
      stopped = true;
      iterator.return();
    };
  };
  return { subscribe, on };
}
function __makeRpcClient(definition) {
  const def = definition && typeof definition === "object" ? definition : {};
  const id = def.id;
  const methods = def.methods && typeof def.methods === "object" ? def.methods : {};
  const events = def.events && typeof def.events === "object" ? def.events : {};
  const client = {};
  for (const name of Object.keys(methods)) {
    client[name] = (input) => __rpcClientCall(id, name, input);
  }
  client.events = __makeClientEvents(id, events);
  return client;
}
globalThis.__opencode_set_current_plugin = (index) => { __currentPlugin = Number(index); };
globalThis.__opencode_rollback_plugin = (index) => {
  const wanted = Number(index);
  for (const id of Array.from(__rpcRegistry.keys())) {
    const stack = __rpcRegistry.get(id);
    const kept = stack.filter((entry) => entry.plugin !== wanted);
    if (kept.length) __rpcRegistry.set(id, kept);
    else __rpcRegistry.delete(id);
    __publishMeta(id);
  }
  const streams = __pluginEventStreams.get(wanted);
  if (streams) {
    __pluginEventStreams.delete(wanted);
    for (const finish of Array.from(streams)) {
      try {
        finish();
      } catch (_) {}
    }
  }
};
globalThis.__opencode_make_ctx = (options, locationDirectory, version) => {
  __locationDirectory = locationDirectory || ".";
  const rpcFn = function (definition) {
    return __makeRpcClient(definition);
  };
  rpcFn.register = __rpcRegister;
  rpcFn.client = __makeRpcClient;
  return {
    rpc: rpcFn,
    location: { directory: locationDirectory },
    options: options === undefined ? {} : options,
    app: { version: version || "2.7.0" },
    session: __hostile("session"),
    storage: __hostile("storage"),
    agent: __hostile("agent"),
    provider: __hostile("provider"),
    command: __hostile("command"),
    tool: __hostile("tool"),
    event: __hostile("event"),
    bus: __hostile("bus"),
    mcp: __hostile("mcp"),
    permission: __hostile("permission"),
    todo: __hostile("todo"),
    skill: __hostile("skill"),
    config: __hostile("config"),
  };
};

function __jsonTypeOf(value) {
  if (value === null) return "null";
  if (Array.isArray(value)) return "array";
  return typeof value;
}
function __validateJson(value, schema, path, errs) {
  if (!schema || typeof schema !== "object") return;
  if ("const" in schema && JSON.stringify(value) !== JSON.stringify(schema.const)) {
    errs.push(path + ": must equal constant");
  }
  if (Array.isArray(schema.enum) && !schema.enum.some((option) => JSON.stringify(option) === JSON.stringify(value))) {
    errs.push(path + ": must be one of enum");
  }
  if (schema.type !== undefined) {
    const types = Array.isArray(schema.type) ? schema.type : [schema.type];
    const ok = types.some((type) => {
      if (type === "integer") return typeof value === "number" && Number.isInteger(value);
      if (type === "number") return typeof value === "number";
      return __jsonTypeOf(value) === type;
    });
    if (!ok) errs.push(path + ": expected type " + types.join("|"));
  }
  if (typeof value === "string") {
    if (schema.minLength !== undefined && value.length < schema.minLength) errs.push(path + ": shorter than minLength");
    if (schema.maxLength !== undefined && value.length > schema.maxLength) errs.push(path + ": longer than maxLength");
    if (schema.pattern !== undefined && !(new RegExp(schema.pattern)).test(value)) errs.push(path + ": does not match pattern");
  }
  if (typeof value === "number") {
    if (schema.minimum !== undefined && value < schema.minimum) errs.push(path + ": below minimum");
    if (schema.maximum !== undefined && value > schema.maximum) errs.push(path + ": above maximum");
  }
  if (Array.isArray(value) && schema.items) {
    value.forEach((item, at) => __validateJson(item, schema.items, path + "[" + at + "]", errs));
  }
  if (value && typeof value === "object" && !Array.isArray(value)) {
    if (Array.isArray(schema.required)) {
      for (const required of schema.required) {
        if (!(required in value)) errs.push(path + ": missing required property " + required);
      }
    }
    if (schema.properties) {
      for (const [key, sub] of Object.entries(schema.properties)) {
        if (key in value) __validateJson(value[key], sub, path + "." + key, errs);
      }
    }
  }
}
function __looksJsonSchema(schema) {
  return ("type" in schema) || ("properties" in schema) || ("required" in schema)
    || ("items" in schema) || ("enum" in schema) || ("const" in schema)
    || ("$schema" in schema) || ("minLength" in schema) || ("maxLength" in schema)
    || ("minimum" in schema) || ("maximum" in schema) || ("pattern" in schema);
}
function __standardResult(result, value) {
  if (result && typeof result === "object") {
    if (Array.isArray(result.issues) && result.issues.length) {
      throw new __IssuesError(result.issues.map((issue) => String(issue && issue.message !== undefined ? issue.message : issue)).join("\n"));
    }
    if ("value" in result) return result.value;
    return result;
  }
  if (result === false) throw new __IssuesError("invalid value");
  if (result === true || result === undefined) return value;
  return result;
}
async function __applySchema(schema, value) {
  if (schema === undefined || schema === null) return value;
  if (typeof schema === "function") return await schema(value);
  if (typeof schema === "string") {
    if (["string", "number", "integer", "boolean", "object", "array", "null"].includes(schema)) {
      const errs = [];
      __validateJson(value, { type: schema }, "$", errs);
      if (errs.length) throw new __IssuesError(errs.join("\n"));
    }
    return value;
  }
  if (typeof schema === "object") {
    const standard = schema["~standard"];
    if (standard && typeof standard.validate === "function") {
      return __standardResult(await standard.validate(value), value);
    }
    if (typeof schema.parse === "function") return await schema.parse(value);
    if (typeof schema.validate === "function") {
      return __standardResult(await schema.validate(value), value);
    }
    if (__looksJsonSchema(schema)) {
      const errs = [];
      __validateJson(value, schema, "$", errs);
      if (errs.length) throw new __IssuesError(errs.join("\n"));
      return value;
    }
    return value;
  }
  return value;
}
function __rpcMethodExists(entry, method) {
  return __hasOwn(entry.defMethods, method)
    && __hasOwn(entry.handlers, method)
    && typeof entry.handlers[method] === "function";
}
function __schemaErrorMessage(error, fallback) {
  if (error && error.__isIssues) {
    const text = error.message === undefined || error.message === null ? "" : String(error.message);
    return text.length ? text : fallback;
  }
  return fallback;
}
async function __invokeRpc(id, method, input) {
  const entry = __top(id);
  if (!entry) return { kind: "unavailable", message: "RPC is unavailable: " + id };
  if (!__rpcMethodExists(entry, method)) {
    return { kind: "method_not_found", message: "Unknown RPC method: " + id + "." + method };
  }
  const def = entry.defMethods[method] || {};
  const handler = entry.handlers[method];
  let parsed;
  try {
    parsed = await __applySchema(def.input, input);
  } catch (error) {
    if (error && error.__isIssues) return { kind: "invalid_input", message: __schemaErrorMessage(error, "Invalid RPC input") };
    return { kind: "defect", detail: __truncate(__errMsg(error)) };
  }
  const callCtx = {
    signal: { aborted: false, addEventListener() {}, removeEventListener() {}, throwIfAborted() {} },
    error: (type, message, data) => new __ReturnedRpcError(type, message, data),
  };
  let result;
  try {
    result = await handler(parsed, callCtx);
  } catch (error) {
    if (__isReturned(error)) result = error;
    else return { kind: "defect", detail: __truncate(__errMsg(error)) };
  }
  if (__isReturned(result)) {
    const errors = def.errors || {};
    if (!__hasOwn(errors, result.type)) {
      return { kind: "defect", detail: "undeclared rpc error: " + result.type };
    }
    let data;
    try {
      data = await __applySchema(errors[result.type], result.data);
    } catch (error) {
      return { kind: "defect", detail: __truncate(__errMsg(error)) };
    }
    const out = {
      kind: "declared_error",
      type: String(result.type),
      message: String(result.message !== undefined ? result.message : result.type),
    };
    if (data !== undefined) out.data = data;
    return out;
  }
  let encoded;
  try {
    encoded = await __applySchema(def.output, result);
  } catch (error) {
    if (error && error.__isIssues) return { kind: "invalid_output", message: __schemaErrorMessage(error, "Invalid RPC output") };
    return { kind: "defect", detail: __truncate(__errMsg(error)) };
  }
  if (encoded === undefined) return { kind: "ok" };
  if (typeof encoded === "function" || typeof encoded === "symbol" || typeof encoded === "bigint") {
    return { kind: "invalid_output", message: "Invalid RPC output" };
  }
  return { kind: "ok", output: encoded };
}
class __RpcCallError extends Error {
  constructor(type, message, data) {
    super(message === undefined ? String(type) : String(message));
    this.name = "RpcCallError";
    this.type = String(type);
    if (data !== undefined) this.data = data;
  }
}
async function __rpcClientCall(definitionId, methodName, input) {
  const outcome = await __invokeRpc(definitionId, methodName, input);
  switch (outcome.kind) {
    case "ok":
      return outcome.output;
    case "declared_error":
      throw new __RpcCallError(outcome.type, outcome.message, outcome.data);
    case "invalid_input":
      throw new __RpcCallError("rpc.invalid_input", outcome.message || "Invalid RPC input");
    case "invalid_output":
      throw new __RpcCallError("rpc.invalid_output", outcome.message || "Invalid RPC output");
    case "unavailable":
      throw new __RpcCallError("rpc.unavailable", outcome.message || ("RPC is unavailable: " + definitionId));
    case "method_not_found":
      throw new __RpcCallError("rpc.method_not_found", outcome.message || ("Unknown RPC method: " + definitionId + "." + methodName));
    default:
      throw new __RpcCallError("rpc.internal", "RPC call failed");
  }
}
globalThis.__opencode_rpc_call = async (id, method, input) => {
  const outcome = await __invokeRpc(id, method, input);
  if (outcome.kind === "unavailable" || outcome.kind === "method_not_found") {
    return { kind: "defect", detail: outcome.message };
  }
  return outcome;
};
"#;

// ---------------------------------------------------------------------------
// Discovery (spec §6.3): config_documents fold, local paths only.
// ---------------------------------------------------------------------------

struct FoldTarget {
    path: PathBuf,
    raw: String,
    options: JsonValue,
    configured: bool,
}

/// Resolve a configured specifier to a local path. `./`/`../` resolve
/// against the owning document's directory, `file://` strips to a path,
/// absolute paths stay absolute. Bare specifiers (npm names, scopes,
/// `git:`/`https:` URLs) return `None` and are skipped — the rpc slice
/// installs nothing and touches no network.
fn plugin_home() -> PathBuf {
    std::env::var_os("OPENCODE_TEST_HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn expand_plugin_home(spec: &str) -> Option<PathBuf> {
    if spec == "~" {
        return Some(plugin_home());
    }
    if let Some(rest) = spec.strip_prefix("~/") {
        return Some(plugin_home().join(rest));
    }
    if cfg!(windows)
        && let Some(rest) = spec.strip_prefix("~\\")
    {
        return Some(plugin_home().join(rest.replace('\\', "/")));
    }
    None
}

fn resolve_spec(spec: &str, document_dir: &Path) -> Option<PathBuf> {
    if let Some(rest) = spec.strip_prefix("file://") {
        let without_host = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode_minimal(without_host);
        let path = PathBuf::from(&decoded);
        let joined = if path.is_absolute() { path } else { document_dir.join(path) };
        return Some(normalize_lexical(&joined));
    }
    if let Some(home_path) = expand_plugin_home(spec) {
        return Some(normalize_lexical(&home_path));
    }
    if spec.starts_with("./") || spec.starts_with("../") || spec == "." || spec == ".." {
        return Some(normalize_lexical(&document_dir.join(spec)));
    }
    if Path::new(spec).is_absolute() {
        return Some(normalize_lexical(Path::new(spec)));
    }
    if crate::plugin_host::is_remote_plugin_spec(spec) {
        return None;
    }
    // Bare npm package specifier: local node_modules / global cache only.
    crate::plugin_host::resolve_package_directory_in(spec, &[document_dir.to_path_buf()])
}

/// Entrypoint for a directory target: `package.json` `exports`/`main`/
/// `module` (including .ts/.tsx) resolved inside the directory, else the
/// first existing server/index source file.
fn directory_entrypoint(directory: &Path) -> Option<PathBuf> {
    crate::plugin_host::directory_entrypoint_enhanced(directory)
}

/// Discover local plugin targets for `location` (§6.3): auto-discovered
/// `plugin`/`plugins` directory children first, then configured
/// `plugins` entries folded in document order (a `-target` entry
/// removes). Configured absolute *file* targets load as files in this
/// slice (upstream drops them; directory form is the portable shape).
/// `plugin.use` policy denies skip. npm/remote specifiers, `.ts`
/// sources, missing targets, and targets without an entrypoint are
/// skipped with a log line; other plugins are unaffected.
fn discover(location: &str) -> Vec<PluginTarget> {
    let documents = crate::config::config_documents(location);
    let mut folded: Vec<FoldTarget> = Vec::new();
    // Auto-discovery over directory entries.
    for entry in &documents {
        if entry.get("type").and_then(JsonValue::as_str) != Some("directory") {
            continue;
        }
        let Some(base) = entry.get("path").and_then(JsonValue::as_str) else {
            continue;
        };
        for sub in ["plugin", "plugins"] {
            let dir = Path::new(base).join(sub);
            let Ok(read) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut children: Vec<PathBuf> = read.flatten().map(|item| item.path()).collect();
            children.sort();
            for child in children {
                if child.is_file() && crate::plugin_host::is_supported_plugin_file(&child) {
                    let raw = child.display().to_string();
                    folded.push(FoldTarget {
                        path: child,
                        raw,
                        options: JsonValue::Null,
                        configured: false,
                    });
                } else if child.is_dir() {
                    let raw = child.display().to_string();
                    folded.push(FoldTarget {
                        path: child,
                        raw,
                        options: JsonValue::Null,
                        configured: false,
                    });
                }
            }
        }
    }
    // Configured ops, in document order.
    for entry in &documents {
        if entry.get("type").and_then(JsonValue::as_str) != Some("document") {
            continue;
        }
        let document_path = entry.get("path").and_then(JsonValue::as_str).unwrap_or(location);
        let document_dir = Path::new(document_path)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(location));
        let Some(plugins) = entry.pointer("/info/plugins").and_then(JsonValue::as_array) else {
            continue;
        };
        for plugin_entry in plugins {
            let (spec, options) = match plugin_entry {
                JsonValue::String(value) => (value.clone(), JsonValue::Null),
                JsonValue::Object(_) => {
                    let Some(package) = plugin_entry.get("package").and_then(JsonValue::as_str) else {
                        continue;
                    };
                    (package.to_string(), plugin_entry.get("options").cloned().unwrap_or(JsonValue::Null))
                }
                _ => continue,
            };
            if let Some(removed) = spec.strip_prefix('-').filter(|rest| !rest.is_empty()) {
                let Some(remove_path) = resolve_spec(removed, &document_dir) else {
                    continue;
                };
                folded.retain(|target| normalize_lexical(&target.path) != remove_path && target.raw != removed);
                continue;
            }
            let Some(path) = resolve_spec(&spec, &document_dir) else {
                tracing::warn!(target: "plugin_rpc", spec = %spec, reason = %crate::plugin_host::describe_unresolved_plugin_spec(&spec), "plugin rpc: plugin specifier unresolved, skipped");
                continue;
            };
            folded.push(FoldTarget {
                path,
                raw: spec,
                options,
                configured: true,
            });
        }
    }
    // Filter: policy, entrypoint resolution, dedupe by entrypoint.
    let mut targets: Vec<PluginTarget> = Vec::new();
    let mut seen_entrypoints: HashSet<PathBuf> = HashSet::new();
    for fold in folded {
        let target_display = fold.path.display().to_string();
        if crate::routes_misc::policy_match_effect(location, "plugin.use", &target_display).as_deref() == Some("deny")
            || (fold.raw != target_display
                && crate::routes_misc::policy_match_effect(location, "plugin.use", &fold.raw).as_deref() == Some("deny"))
        {
            tracing::warn!(target: "plugin_rpc", plugin_target = %target_display, "plugin rpc: plugin.use policy deny, plugin skipped");
            continue;
        }
        let resolved: Option<(PathBuf, PathBuf, bool)> = if fold.path.is_file() {
            let extension_ok = crate::plugin_host::is_supported_plugin_file(&fold.path);
            if extension_ok {
                let root = fold.path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
                Some((fold.path.clone(), root, false))
            } else {
                tracing::warn!(target: "plugin_rpc", plugin_target = %target_display, "plugin rpc: unsupported plugin file type, skipped");
                None
            }
        } else if fold.path.is_dir() {
            match directory_entrypoint(&fold.path) {
                Some(entrypoint) => {
                    // The server entrypoint must resolve inside the plugin directory.
                    let contained = match (std::fs::canonicalize(&fold.path), std::fs::canonicalize(&entrypoint)) {
                        (Ok(root), Ok(entrypoint)) => entrypoint.starts_with(&root),
                        _ => false,
                    };
                    if contained {
                        Some((entrypoint, fold.path.clone(), true))
                    } else {
                        tracing::warn!(
                            target: "plugin_rpc",
                            plugin_target = %target_display,
                            entrypoint = %entrypoint.display(),
                            "ignoring plugin whose server entrypoint resolves outside its directory"
                        );
                        None
                    }
                }
                None => {
                    tracing::warn!(target: "plugin_rpc", plugin_target = %target_display, "plugin rpc: no server entrypoint, plugin skipped");
                    None
                }
            }
        } else {
            tracing::warn!(target: "plugin_rpc", plugin_target = %target_display, configured = fold.configured, "plugin rpc: plugin target missing, skipped");
            None
        };
        if let Some((entrypoint, root, is_directory)) = resolved {
            if !seen_entrypoints.insert(entrypoint.clone()) {
                continue;
            }
            targets.push(PluginTarget {
                entrypoint,
                root,
                options: fold.options,
                is_directory,
            });
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_key(label: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("plugin-rpc-test-{label}-{}-{nanos}", std::process::id())
    }

    fn temp_root(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("opencode-rust-plugin-rpc-test-{}-{label}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create plugin test root");
        root
    }

    fn write_plugin(root: &Path, relative: &str, source: &str) -> PluginTarget {
        let entrypoint = root.join(relative);
        if let Some(parent) = entrypoint.parent() {
            std::fs::create_dir_all(parent).expect("create plugin parent");
        }
        std::fs::write(&entrypoint, source).expect("write plugin source");
        let root_dir = if entrypoint.parent().is_some_and(|parent| parent != root) {
            entrypoint.parent().expect("parent").to_path_buf()
        } else {
            root.to_path_buf()
        };
        PluginTarget {
            entrypoint,
            root: root_dir,
            options: JsonValue::Null,
            is_directory: false,
        }
    }

    fn body(input: JsonValue) -> Vec<u8> {
        serde_json::to_vec(&json!({ "input": input })).expect("encode body")
    }

    fn load_single(label: &str, relative: &str, source: &str) -> (String, PathBuf) {
        let root = temp_root(label);
        let target = write_plugin(&root, relative, source);
        let key = unique_key(label);
        ensure_loaded_with_targets(&key, vec![target]);
        (key, root)
    }

    fn probe_value(key: &str, method: &str) -> JsonValue {
        match dispatch(key, "probe", method, &body(JsonValue::Null)) {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected probe {method} ok, got {other:?}"),
        }
    }

    const ECHO_PLUGIN: &str = r#"
export default {
  id: "echo-plugin",
  setup: async (ctx) => {
    await ctx.rpc.register(
      {
        id: "echo",
        methods: { echo: { input: { type: "string" }, output: { type: "string" } } },
        events: {},
      },
      { echo: async (input) => input },
    );
  },
};
"#;

    #[test]
    fn register_and_call_success_json_roundtrip() {
        let (key, root) = load_single("echo", "index.js", ECHO_PLUGIN);
        let outcome = dispatch(&key, "echo", "echo", &body(json!("hello")));
        assert_eq!(outcome, PluginDispatch::Outcome(PluginOutcome::Ok(Some(json!("hello")))));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn async_and_combined_register_shape() {
        let source = r#"
export default {
  id: "combo-plugin",
  setup: async (ctx) => {
    await ctx.rpc.register("combo", {
      greet: {
        input: { parse: (value) => String(value).toUpperCase() },
        handler: async (value) => {
          await Promise.resolve();
          return value;
        },
      },
    });
  },
};
"#;
        let (key, root) = load_single("combo", "index.js", source);
        let outcome = dispatch(&key, "combo", "greet", &body(json!("hello")));
        assert_eq!(outcome, PluginDispatch::Outcome(PluginOutcome::Ok(Some(json!("HELLO")))));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_throw_is_defect_detail_only_server_side() {
        let source = r#"
export default {
  id: "throw-plugin",
  setup: async (ctx) => {
    await ctx.rpc.register(
      { id: "broken", methods: { handler: { input: { type: "string" }, output: { type: "string" } } }, events: {} },
      { handler: () => { throw new Error("private handler detail"); } },
    );
  },
};
"#;
        let (key, root) = load_single("throw", "index.js", source);
        let outcome = dispatch(&key, "broken", "handler", &body(json!("hello")));
        match &outcome {
            PluginDispatch::Outcome(PluginOutcome::Defect(detail)) => {
                assert!(detail.contains("private handler detail"), "{detail}");
                // The detail exists only for server-side logging (and
                // Debug here); the routes layer maps every defect to
                // the fixed generic 500 body — proven by the
                // black-box trio in tests/official_mcp.rs.
                assert!(format!("{outcome:?}").contains("private handler detail"));
            }
            other => panic!("expected defect, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_throw_is_defect() {
        let source = r#"
export default {
  id: "parse-plugin",
  setup: async (ctx) => {
    await ctx.rpc.register("broken", {
      schema: {
        input: { parse: () => { throw new Error("private schema detail"); } },
        handler: (value) => value,
      },
    });
  },
};
"#;
        let (key, root) = load_single("parse", "index.js", source);
        let outcome = dispatch(&key, "broken", "schema", &body(json!("hello")));
        match &outcome {
            PluginDispatch::Outcome(PluginOutcome::Defect(detail)) => {
                assert!(detail.contains("private schema detail"), "{detail}");
            }
            other => panic!("expected defect, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn standard_schema_issues_is_invalid_input_not_defect() {
        let source = r#"
export default {
  id: "std-plugin",
  setup: async (ctx) => {
    await ctx.rpc.register(
      {
        id: "std",
        methods: {
          check: {
            input: { "~standard": { version: 1, vendor: "test", validate: () => ({ issues: [{ message: "bad input" }] }) } },
            output: { type: "string" },
          },
        },
        events: {},
      },
      { check: async (value) => value },
    );
  },
};
"#;
        let (key, root) = load_single("standard", "index.js", source);
        let outcome = dispatch(&key, "std", "check", &body(json!("hello")));
        assert_eq!(
            outcome,
            PluginDispatch::Outcome(PluginOutcome::InvalidInput("bad input".to_string()))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn json_schema_input_mismatch_is_invalid_input() {
        let (key, root) = load_single("jsonschema", "index.js", ECHO_PLUGIN);
        let outcome = dispatch(&key, "echo", "echo", &body(json!(42)));
        match &outcome {
            PluginDispatch::Outcome(PluginOutcome::InvalidInput(message)) => {
                assert!(message.contains("string"), "{message}");
            }
            other => panic!("expected invalid input, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn output_schema_mismatch_is_invalid_output() {
        let source = r#"
export default {
  id: "out-plugin",
  setup: async (ctx) => {
    await ctx.rpc.register(
      { id: "out", methods: { make: { input: { type: "string" }, output: { type: "string" } } }, events: {} },
      { make: async () => 42 },
    );
  },
};
"#;
        let (key, root) = load_single("output", "index.js", source);
        let outcome = dispatch(&key, "out", "make", &body(json!("hello")));
        match &outcome {
            PluginDispatch::Outcome(PluginOutcome::InvalidOutput(message)) => {
                assert!(message.contains("string"), "{message}");
            }
            other => panic!("expected invalid output, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn declared_error_outcome() {
        let source = r#"
export default {
  id: "decl-plugin",
  setup: async (ctx) => {
    await ctx.rpc.register(
      {
        id: "decl",
        methods: { fail: { input: { type: "string" }, output: { type: "string" }, errors: { oops: { type: "string" } } } },
        events: {},
      },
      { fail: async (_value, callCtx) => callCtx.error("oops", "nope", "detail") },
    );
  },
};
"#;
        let (key, root) = load_single("declared", "index.js", source);
        let outcome = dispatch(&key, "decl", "fail", &body(json!("hello")));
        assert_eq!(
            outcome,
            PluginDispatch::Outcome(PluginOutcome::DeclaredError {
                error_type: "oops".to_string(),
                message: "nope".to_string(),
                data: Some(json!("detail")),
            })
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_id_and_method() {
        let (key, root) = load_single("unknown", "index.js", ECHO_PLUGIN);
        assert_eq!(dispatch(&key, "echo", "nope", &body(json!("hello"))), PluginDispatch::UnknownMethod);
        assert_eq!(dispatch(&key, "nope", "echo", &body(json!("hello"))), PluginDispatch::UnknownId);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn effect_import_plugin_scoped_emulation() {
        let source = r#"
import { Effect } from "effect";
export default {
  id: "effect-plugin",
  setup: async (ctx) => {
    await ctx.rpc.register({ id: "eff", methods: { m: {} }, events: {} }, { m: async () => Effect.succeed(1) });
  },
};
"#;
        let (key, root) = load_single("effect", "index.js", source);
        assert_eq!(
            dispatch(&key, "eff", "m", &body(json!("hello"))),
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(json!(1))))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wrong_shape_module_skipped() {
        let (key, root) = load_single("wrongshape", "index.js", "export default 42;\n");
        assert_eq!(dispatch(&key, "anything", "m", &body(json!("hello"))), PluginDispatch::UnknownId);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_file_skipped_no_panic() {
        let root = temp_root("missing");
        let key = unique_key("missing");
        ensure_loaded_with_targets(
            &key,
            vec![PluginTarget {
                entrypoint: root.join("does-not-exist.js"),
                root: root.clone(),
                options: JsonValue::Null,
                is_directory: false,
            }],
        );
        assert_eq!(dispatch(&key, "anything", "m", &body(json!("hello"))), PluginDispatch::UnknownId);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn npm_specifiers_skipped_discovery_finds_local() {
        let root = temp_root("discover");
        let target = write_plugin(
            &root,
            "ok-plugin/index.js",
            "export default { id: \"ok\", setup: async () => {} };\n",
        );
        std::fs::write(
            root.join("opencode.json"),
            r#"{"plugins":["some-npm-package","@scope/pkg","./ok-plugin","./gone-plugin","https://example.com/x.js"]}"#,
        )
        .expect("write config");
        let targets = discover(&root.display().to_string());
        assert!(
            targets.iter().any(|t| t.entrypoint == target.entrypoint),
            "local dir plugin discovered: {targets:?}"
        );
        assert!(
            targets.iter().all(|t| !t.entrypoint.display().to_string().contains("gone-plugin")),
            "missing plugin skipped: {targets:?}"
        );
        assert_eq!(resolve_spec("some-npm-package", &root), None);
        assert_eq!(resolve_spec("@scope/pkg", &root), None);
        assert_eq!(resolve_spec("https://example.com/x.js", &root), None);
        assert_eq!(resolve_spec("./ok-plugin", &root), Some(normalize_lexical(&root.join("ok-plugin"))));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plugin_spec_home_expansion_and_entrypoint_containment() {
        let home = plugin_home();
        assert_eq!(resolve_spec("~", Path::new("/cfg")), Some(normalize_lexical(&home)));
        assert_eq!(
            resolve_spec("~/rel/p", Path::new("/cfg")),
            Some(normalize_lexical(&home.join("rel/p")))
        );
        // `~other` stays a bare package specifier, not a local path.
        assert_eq!(resolve_spec("~other/p", Path::new("/cfg")), None);

        let root = temp_root("escape");
        std::fs::create_dir_all(root.join("escape-plugin")).expect("plugin dir");
        std::fs::write(root.join("outside.js"), "export default { id: 'outside', setup() {} };\n").expect("outside");
        std::fs::write(root.join("escape-plugin/package.json"), r#"{"exports":{".":"../outside.js"}}"#).expect("package json");
        std::fs::write(root.join("opencode.json"), r#"{"plugins":["./escape-plugin"]}"#).expect("config");
        let targets = discover(&root.display().to_string());
        assert!(
            !targets
                .iter()
                .any(|target| target.root.starts_with(&root) || target.entrypoint.starts_with(&root)),
            "entrypoint outside plugin dir must be ignored: {targets:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shim_imports_and_relative_import() {
        let root = temp_root("shim");
        std::fs::create_dir_all(root.join("plug")).expect("plug dir");
        std::fs::write(root.join("plug/helper.js"), "export const greeting = \"hi\";\n").expect("write helper");
        let key = unique_key("shim");
        let target = write_plugin(
            &root,
            "plug/index.js",
            r#"
import { Plugin } from "@opencode/plugin";
import { Rpc } from "@opencode/schema/rpc";
import { greeting } from "./helper.js";
const Broken = Rpc.define({
  id: "shimmed",
  methods: { say: { input: { type: "string" }, output: { type: "string" } } },
  events: {},
});
export default Plugin.define({
  id: "shim-plugin",
  setup: async (ctx) => {
    await ctx.rpc.register(Broken, { say: async (value) => greeting + ":" + value });
  },
});
"#,
        );
        // write_plugin put the entrypoint root at plug/ (its parent).
        ensure_loaded_with_targets(&key, vec![target]);
        let outcome = dispatch(&key, "shimmed", "say", &body(json!("there")));
        assert_eq!(outcome, PluginDispatch::Outcome(PluginOutcome::Ok(Some(json!("hi:there")))));
        let _ = std::fs::remove_dir_all(&root);
    }

    const CLIENT_PROVIDER_PLUGIN: &str = r#"
const def = {
  id: "a",
  methods: {
    add: {
      input: {
        type: "object",
        properties: { left: { type: "number" }, right: { type: "number" } },
        required: ["left", "right"],
      },
      output: { type: "number" },
    },
    slow: { input: { type: "number" }, output: { type: "number" } },
    fail: {
      input: { type: "string" },
      output: { type: "string" },
      errors: { oops: { type: "string" }, bare: { type: "string" } },
    },
    failThrow: {
      input: { type: "string" },
      output: { type: "string" },
      errors: { oops: { type: "string" } },
    },
    failBare: {
      input: { type: "string" },
      output: { type: "string" },
      errors: { bare: {} },
    },
    boom: { input: { type: "string" }, output: { type: "string" } },
    schemaBoom: {
      input: {
        "~standard": {
          version: 1,
          vendor: "test",
          validate: () => { throw new Error("private schema detail"); },
        },
      },
      output: { type: "string" },
    },
    multiIssue: {
      input: {
        "~standard": {
          version: 1,
          vendor: "test",
          validate: () => ({ issues: [{ message: "first issue" }, { message: "second issue" }] }),
        },
      },
      output: { type: "string" },
    },
    emptyIssue: {
      input: {
        "~standard": {
          version: 1,
          vendor: "test",
          validate: () => ({ issues: [{ message: "" }] }),
        },
      },
      output: { type: "string" },
    },
    badOutput: { input: { type: "number" }, output: { type: "string" } },
  },
  events: {},
};
export default {
  id: "provider-plugin",
  setup: async (ctx) => {
    await ctx.rpc.register(def, {
      add: async (input) => input.left + input.right,
      slow: async (value) => {
        await Promise.resolve();
        await new Promise((resolve) => Promise.resolve().then(() => Promise.resolve().then(() => resolve())));
        return value * 2;
      },
      fail: async (value, callCtx) => callCtx.error("oops", "nope", value),
      failThrow: async (value, callCtx) => { throw callCtx.error("oops", "thrown", value); },
      failBare: async (_value, callCtx) => callCtx.error("bare", "no data"),
      boom: async () => { throw new Error("private handler detail"); },
      schemaBoom: async (value) => value,
      multiIssue: async (value) => value,
      emptyIssue: async (value) => value,
      badOutput: async () => 42,
    });
  },
};
"#;

    const CLIENT_CONSUMER_PLUGIN: &str = r#"
const def = {
  id: "a",
  methods: {
    add: {},
    slow: {},
    fail: {},
    failThrow: {},
    failBare: {},
    boom: {},
    schemaBoom: {},
    multiIssue: {},
    emptyIssue: {},
    badOutput: {},
  },
  events: {},
};
const describe = (error) => {
  const out = {
    isError: error instanceof Error,
    type: error && error.type !== undefined ? String(error.type) : null,
    message: error && error.message !== undefined ? String(error.message) : String(error),
    hasData: !!(error && Object.prototype.hasOwnProperty.call(error, "data")),
  };
  if (error && error.data !== undefined) out.data = error.data;
  return out;
};
const capture = async (fn) => {
  try {
    const value = await fn();
    return { ok: true, value };
  } catch (error) {
    return { ok: false, error: describe(error) };
  }
};
export default {
  id: "consumer-plugin",
  setup: async (ctx) => {
    const client = ctx.rpc.client(def);
    const initial = await client.slow(21);
    await ctx.rpc.register("probe", {
      success: async () => capture(() => client.add({ left: 2, right: 3 })),
      successFromSetup: async () => ({ ok: true, value: initial }),
      invalidInput: async () => capture(() => client.add({ left: "two", right: 3 })),
      multiIssue: async () => capture(() => client.multiIssue("x")),
      emptyIssue: async () => capture(() => client.emptyIssue("x")),
      declared: async () => capture(() => client.fail("detail-value")),
      declaredThrow: async () => capture(() => client.failThrow("thrown-value")),
      declaredBare: async () => capture(() => client.failBare("ignored")),
      defect: async () => capture(() => client.boom("x")),
      schemaDefect: async () => capture(() => client.schemaBoom("x")),
      badOutput: async () => capture(() => client.badOutput(1)),
      unknownId: async () => capture(() => {
        const missing = ctx.rpc.client({ id: "missing", methods: { nope: {} }, events: {} });
        return missing.nope("x");
      }),
      unknownMethod: async () => capture(() => {
        const wrong = ctx.rpc.client({ id: "a", methods: { nope: {} }, events: {} });
        return wrong.nope("x");
      }),
      asyncResult: async () => capture(() => client.slow(5)),
    });
  },
};
"#;

    #[test]
    fn rpc_client_cross_plugin_calls_and_error_shapes() {
        let root = temp_root("client");
        let provider = write_plugin(&root, "provider/index.js", CLIENT_PROVIDER_PLUGIN);
        let consumer = write_plugin(&root, "consumer/index.js", CLIENT_CONSUMER_PLUGIN);
        let key = unique_key("client");
        ensure_loaded_with_targets(&key, vec![provider, consumer]);

        assert_eq!(probe_value(&key, "success"), json!({ "ok": true, "value": 5 }));
        // Setup itself awaited a nested async client call (rquickjs pumping).
        assert_eq!(probe_value(&key, "successFromSetup"), json!({ "ok": true, "value": 42 }));
        assert_eq!(probe_value(&key, "asyncResult"), json!({ "ok": true, "value": 10 }));

        let invalid = probe_value(&key, "invalidInput");
        assert_eq!(invalid.pointer("/error/type"), Some(&json!("rpc.invalid_input")), "{invalid}");
        assert_eq!(invalid.pointer("/error/isError"), Some(&json!(true)), "{invalid}");
        assert!(
            invalid
                .pointer("/error/message")
                .and_then(JsonValue::as_str)
                .is_some_and(|message| message.contains("expected type number")),
            "{invalid}"
        );

        let multi = probe_value(&key, "multiIssue");
        assert_eq!(
            multi.pointer("/error/message"),
            Some(&json!("first issue\nsecond issue")),
            "{multi}"
        );
        let empty = probe_value(&key, "emptyIssue");
        assert_eq!(empty.pointer("/error/message"), Some(&json!("Invalid RPC input")), "{empty}");

        let declared = probe_value(&key, "declared");
        assert_eq!(declared.pointer("/error/type"), Some(&json!("oops")), "{declared}");
        assert_eq!(declared.pointer("/error/message"), Some(&json!("nope")), "{declared}");
        assert_eq!(declared.pointer("/error/data"), Some(&json!("detail-value")), "{declared}");
        assert_eq!(declared.pointer("/error/hasData"), Some(&json!(true)), "{declared}");

        let declared_throw = probe_value(&key, "declaredThrow");
        assert_eq!(declared_throw.pointer("/error/type"), Some(&json!("oops")), "{declared_throw}");
        assert_eq!(declared_throw.pointer("/error/message"), Some(&json!("thrown")), "{declared_throw}");
        assert_eq!(
            declared_throw.pointer("/error/data"),
            Some(&json!("thrown-value")),
            "{declared_throw}"
        );

        let bare = probe_value(&key, "declaredBare");
        assert_eq!(bare.pointer("/error/type"), Some(&json!("bare")), "{bare}");
        assert_eq!(bare.pointer("/error/message"), Some(&json!("no data")), "{bare}");
        assert_eq!(bare.pointer("/error/hasData"), Some(&json!(false)), "{bare}");

        let defect = probe_value(&key, "defect");
        assert_eq!(defect.pointer("/error/type"), Some(&json!("rpc.internal")), "{defect}");
        assert_eq!(defect.pointer("/error/message"), Some(&json!("RPC call failed")), "{defect}");
        assert!(!defect.to_string().contains("private handler detail"), "{defect}");

        let schema_defect = probe_value(&key, "schemaDefect");
        assert_eq!(
            schema_defect.pointer("/error/type"),
            Some(&json!("rpc.internal")),
            "{schema_defect}"
        );
        assert_eq!(
            schema_defect.pointer("/error/message"),
            Some(&json!("RPC call failed")),
            "{schema_defect}"
        );
        assert!(!schema_defect.to_string().contains("private schema detail"), "{schema_defect}");

        let bad_output = probe_value(&key, "badOutput");
        assert_eq!(
            bad_output.pointer("/error/type"),
            Some(&json!("rpc.invalid_output")),
            "{bad_output}"
        );
        assert!(
            bad_output
                .pointer("/error/message")
                .and_then(JsonValue::as_str)
                .is_some_and(|message| message.contains("expected type string")),
            "{bad_output}"
        );

        let unknown_id = probe_value(&key, "unknownId");
        assert_eq!(unknown_id.pointer("/error/type"), Some(&json!("rpc.unavailable")), "{unknown_id}");
        assert_eq!(
            unknown_id.pointer("/error/message"),
            Some(&json!("RPC is unavailable: missing")),
            "{unknown_id}"
        );

        let unknown_method = probe_value(&key, "unknownMethod");
        assert_eq!(
            unknown_method.pointer("/error/type"),
            Some(&json!("rpc.method_not_found")),
            "{unknown_method}"
        );
        assert_eq!(
            unknown_method.pointer("/error/message"),
            Some(&json!("Unknown RPC method: a.nope")),
            "{unknown_method}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    const EVENTS_PLUGIN: &str = r#"
const def = {
  id: "events-rpc",
  methods: {
    noop: { input: { type: "string" }, output: { type: "string" } },
  },
  events: {
    ping: {
      schema: {
        type: "object",
        properties: { value: { type: "number" } },
        required: ["value"],
      },
    },
  },
};
export default {
  id: "events-plugin",
  setup: async (ctx) => {
    const reg = await ctx.rpc.register(def, { noop: async (value) => value });
    await ctx.rpc.register("events-probe", {
      emitPing: async () => {
        await reg.events.emit("ping", { value: 7 });
        return "emitted";
      },
      emitUnknown: async () => {
        try {
          await reg.events.emit("nope", { value: 1 });
          return { rejected: false };
        } catch (error) {
          return {
            rejected: true,
            isError: error instanceof Error,
            message: String(error.message),
          };
        }
      },
      emitBadData: async () => {
        try {
          await reg.events.emit("ping", { value: "not-a-number" });
          return { rejected: false };
        } catch (error) {
          return {
            rejected: true,
            isError: error instanceof Error,
            message: String(error.message),
          };
        }
      },
      emitAndSubscribe: async () => {
        const client = ctx.rpc.client(def);
        const iterator = client.events.subscribe("ping")[Symbol.asyncIterator]();
        const pending = iterator.next();
        await reg.events.emit("ping", { value: 9 });
        const item = await pending;
        await iterator.return();
        return { type: item.value.type, value: item.value.data.value };
      },
      subscribeUnknown: async () => {
        const client = ctx.rpc.client(def);
        try {
          client.events.subscribe("nope");
          return { rejected: false };
        } catch (error) {
          return { rejected: true, message: String(error.message) };
        }
      },
      queueCap: async () => {
        const client = ctx.rpc.client(def);
        const iterator = client.events.subscribe("ping")[Symbol.asyncIterator]();
        for (let n = 0; n < 1025; n++) {
          await reg.events.emit("ping", { value: n });
        }
        const first = await iterator.next();
        const second = await iterator.next();
        await iterator.return();
        return { first: first.value.data.value, second: second.value.data.value };
      },
      concurrentNext: async () => {
        const client = ctx.rpc.client(def);
        const iterator = client.events.subscribe("ping")[Symbol.asyncIterator]();
        const first = iterator.next();
        const second = iterator.next();
        await reg.events.emit("ping", { value: 10 });
        await reg.events.emit("ping", { value: 11 });
        const a = await first;
        const b = await second;
        await iterator.return();
        return { first: a.value.data.value, second: b.value.data.value };
      },
      onThrowCleanup: async () => {
        const client = ctx.rpc.client(def);
        let calls = 0;
        const off = client.events.on("ping", () => {
          calls += 1;
          throw new Error("handler boom");
        });
        const subscribed = globalThis.__opencode_rpc_event_subscriber_count("rpc.events-rpc.ping");
        await reg.events.emit("ping", { value: 1 });
        for (let i = 0; i < 8; i++) await Promise.resolve();
        const afterThrow = globalThis.__opencode_rpc_event_subscriber_count("rpc.events-rpc.ping");
        await reg.events.emit("ping", { value: 2 });
        for (let i = 0; i < 8; i++) await Promise.resolve();
        const afterSecond = globalThis.__opencode_rpc_event_subscriber_count("rpc.events-rpc.ping");
        off();
        return { calls, subscribed, afterThrow, afterSecond };
      },
      onOffBeforeEvent: async () => {
        const client = ctx.rpc.client(def);
        let calls = 0;
        const off = client.events.on("ping", () => { calls += 1; });
        const before = globalThis.__opencode_rpc_event_subscriber_count("rpc.events-rpc.ping");
        off();
        const after = globalThis.__opencode_rpc_event_subscriber_count("rpc.events-rpc.ping");
        await reg.events.emit("ping", { value: 1 });
        for (let i = 0; i < 8; i++) await Promise.resolve();
        return { before, after, calls };
      },
      onOffDuringHandler: async () => {
        const client = ctx.rpc.client(def);
        let calls = 0;
        let off;
        off = client.events.on("ping", () => {
          calls += 1;
          off();
        });
        await reg.events.emit("ping", { value: 2 });
        for (let i = 0; i < 8; i++) await Promise.resolve();
        const afterFirst = globalThis.__opencode_rpc_event_subscriber_count("rpc.events-rpc.ping");
        await reg.events.emit("ping", { value: 3 });
        for (let i = 0; i < 8; i++) await Promise.resolve();
        const afterSecond = globalThis.__opencode_rpc_event_subscriber_count("rpc.events-rpc.ping");
        return { calls, afterFirst, afterSecond };
      },
      returnResolvesWaiters: async () => {
        const client = ctx.rpc.client(def);
        const iterator = client.events.subscribe("ping")[Symbol.asyncIterator]();
        const first = iterator.next();
        const second = iterator.next();
        const before = globalThis.__opencode_rpc_event_subscriber_count("rpc.events-rpc.ping");
        await iterator.return();
        const a = await first;
        const b = await second;
        const after = globalThis.__opencode_rpc_event_subscriber_count("rpc.events-rpc.ping");
        const post = await iterator.next();
        return {
          before,
          after,
          aDone: a.done,
          bDone: b.done,
          aEmpty: a.value === undefined,
          bEmpty: b.value === undefined,
          postDone: post.done,
        };
      },
    });
  },
};
"#;

    #[test]
    fn events_emit_queues_declared_payload_and_rejects_unknown() {
        let root = temp_root("events");
        let target = write_plugin(&root, "index.js", EVENTS_PLUGIN);
        let key = unique_key("events");
        ensure_loaded_with_targets(&key, vec![target]);

        let emitted = dispatch(&key, "events-probe", "emitPing", &body(JsonValue::Null));
        assert_eq!(emitted, PluginDispatch::Outcome(PluginOutcome::Ok(Some(json!("emitted")))));
        let drained = drain_events(&key);
        assert_eq!(
            drained,
            vec![PluginEvent {
                event_type: "rpc.events-rpc.ping".to_string(),
                rpc_id: "events-rpc".to_string(),
                name: "ping".to_string(),
                location: key.clone(),
                data: json!({ "value": 7 }),
            }]
        );
        assert!(drain_events(&key).is_empty(), "drain clears the queue");

        let unknown = match dispatch(&key, "events-probe", "emitUnknown", &body(JsonValue::Null)) {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected probe outcome, got {other:?}"),
        };
        assert_eq!(
            unknown,
            json!({
                "rejected": true,
                "isError": true,
                "message": "Unknown RPC event: events-rpc.nope",
            })
        );
        assert!(drain_events(&key).is_empty());

        let bad_data = match dispatch(&key, "events-probe", "emitBadData", &body(JsonValue::Null)) {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected probe outcome, got {other:?}"),
        };
        assert_eq!(bad_data.get("rejected"), Some(&json!(true)), "{bad_data}");
        assert!(
            bad_data
                .get("message")
                .and_then(JsonValue::as_str)
                .is_some_and(|message| message.contains("expected type number")),
            "{bad_data}"
        );
        assert!(drain_events(&key).is_empty());

        let subscribed = match dispatch(&key, "events-probe", "emitAndSubscribe", &body(JsonValue::Null)) {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected probe outcome, got {other:?}"),
        };
        assert_eq!(subscribed, json!({ "type": "rpc.events-rpc.ping", "value": 9 }));
        let drained = drain_events(&key);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].data, json!({ "value": 9 }));

        let subscribe_unknown = match dispatch(&key, "events-probe", "subscribeUnknown", &body(JsonValue::Null)) {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected probe outcome, got {other:?}"),
        };
        assert_eq!(
            subscribe_unknown,
            json!({
                "rejected": true,
                "message": "Unknown RPC event: events-rpc.nope",
            })
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn local_event_streams_are_bounded_support_concurrent_next_and_clean_on_throw() {
        let root = temp_root("events-bounded");
        let target = write_plugin(&root, "index.js", EVENTS_PLUGIN);
        let key = unique_key("events-bounded");
        ensure_loaded_with_targets(&key, vec![target]);

        let queued = match dispatch(&key, "events-probe", "queueCap", &body(JsonValue::Null)) {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected queueCap outcome, got {other:?}"),
        };
        assert_eq!(queued, json!({ "first": 1, "second": 2 }));
        let drained = drain_events(&key);
        assert_eq!(drained.len(), MAX_PENDING_EVENTS);
        assert_eq!(drained[0].data, json!({ "value": 1 }));
        assert_eq!(drained[MAX_PENDING_EVENTS - 1].data, json!({ "value": MAX_PENDING_EVENTS }));
        assert!(drain_events(&key).is_empty());

        let concurrent = match dispatch(&key, "events-probe", "concurrentNext", &body(JsonValue::Null)) {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected concurrentNext outcome, got {other:?}"),
        };
        assert_eq!(concurrent, json!({ "first": 10, "second": 11 }));
        assert_eq!(drain_events(&key).len(), 2);

        let cleanup = match dispatch(&key, "events-probe", "onThrowCleanup", &body(JsonValue::Null)) {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected onThrowCleanup outcome, got {other:?}"),
        };
        assert_eq!(cleanup, json!({ "calls": 1, "subscribed": 1, "afterThrow": 0, "afterSecond": 0 }));
        assert_eq!(drain_events(&key).len(), 2);

        let off_before = match dispatch(&key, "events-probe", "onOffBeforeEvent", &body(JsonValue::Null)) {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected onOffBeforeEvent outcome, got {other:?}"),
        };
        assert_eq!(off_before, json!({ "before": 1, "after": 0, "calls": 0 }));
        assert_eq!(drain_events(&key).len(), 1);

        let off_during = match dispatch(&key, "events-probe", "onOffDuringHandler", &body(JsonValue::Null)) {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected onOffDuringHandler outcome, got {other:?}"),
        };
        assert_eq!(off_during, json!({ "calls": 1, "afterFirst": 0, "afterSecond": 0 }));
        assert_eq!(drain_events(&key).len(), 2);

        let waiters = match dispatch(&key, "events-probe", "returnResolvesWaiters", &body(JsonValue::Null)) {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected returnResolvesWaiters outcome, got {other:?}"),
        };
        assert_eq!(
            waiters,
            json!({
                "before": 1,
                "after": 0,
                "aDone": true,
                "bDone": true,
                "aEmpty": true,
                "bEmpty": true,
                "postDone": true,
            })
        );
        assert!(drain_events(&key).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pending_events_queue_drops_oldest_when_full() {
        let events: Arc<Mutex<VecDeque<PluginEvent>>> = Arc::new(Mutex::new(VecDeque::new()));
        for index in 0..MAX_PENDING_EVENTS + 3 {
            enqueue_event(
                &events,
                PluginEvent {
                    event_type: "rpc.bounded.ping".to_string(),
                    rpc_id: "bounded".to_string(),
                    name: "ping".to_string(),
                    location: "loc".to_string(),
                    data: json!({ "n": index }),
                },
            );
        }
        let queued = events.lock().unwrap_or_else(|err| err.into_inner());
        assert_eq!(queued.len(), MAX_PENDING_EVENTS);
        assert_eq!(queued.front().map(|event| event.data.clone()), Some(json!({ "n": 3 })));
        assert_eq!(
            queued.back().map(|event| event.data.clone()),
            Some(json!({ "n": MAX_PENDING_EVENTS + 2 }))
        );
    }

    #[test]
    fn drain_events_matches_canonical_location_key() {
        let root = temp_root("canonical");
        std::fs::create_dir_all(root.join("sub")).expect("create subdir");
        let target = write_plugin(&root, "index.js", EVENTS_PLUGIN);
        let noncanonical = root.join("sub").join("..").display().to_string();
        ensure_loaded_with_targets(&noncanonical, vec![target]);
        let canonical = std::fs::canonicalize(&root).expect("canonicalize root").display().to_string();

        let emitted = dispatch(&canonical, "events-probe", "emitPing", &body(JsonValue::Null));
        assert_eq!(emitted, PluginDispatch::Outcome(PluginOutcome::Ok(Some(json!("emitted")))));
        let drained = drain_events(&canonical);
        assert_eq!(drained.len(), 1, "drained: {drained:?}");
        assert_eq!(drained[0].event_type, "rpc.events-rpc.ping");
        assert_eq!(drained[0].data, json!({ "value": 7 }));
        assert!(drain_events(&noncanonical).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_setup_rolls_back_event_listeners_and_streams() {
        let root = temp_root("rollback-events");
        let leaky = write_plugin(
            &root,
            "leaky/index.js",
            r#"
export default {
  id: "leaky-plugin",
  setup: async (ctx) => {
    globalThis.__leak_calls = 0;
    const def = {
      id: "events-rpc",
      methods: {},
      events: {
        ping: {
          schema: {
            type: "object",
            properties: { value: { type: "number" } },
            required: ["value"],
          },
        },
      },
    };
    const client = ctx.rpc.client(def);
    client.events.on("ping", () => { globalThis.__leak_calls += 1; });
    const waiter = client.events.subscribe("ping")[Symbol.asyncIterator]().next();
    globalThis.__leak_waiter = waiter;
    throw new Error("setup fails after subscribing");
  },
};
"#,
        );
        let probe = write_plugin(
            &root,
            "probe/index.js",
            r#"
const def = {
  id: "events-rpc",
  methods: { noop: { input: { type: "string" }, output: { type: "string" } } },
  events: {
    ping: {
      schema: {
        type: "object",
        properties: { value: { type: "number" } },
        required: ["value"],
      },
    },
  },
};
export default {
  id: "probe-plugin",
  setup: async (ctx) => {
    const reg = await ctx.rpc.register(def, { noop: async (value) => value });
    await ctx.rpc.register("probe-check", {
      check: async () => {
        const subs = globalThis.__opencode_rpc_event_subscriber_count("rpc.events-rpc.ping");
        await reg.events.emit("ping", { value: 1 });
        for (let i = 0; i < 8; i++) await Promise.resolve();
        const waiter = await globalThis.__leak_waiter;
        return { subs, calls: globalThis.__leak_calls, waiterDone: waiter.done };
      },
    });
  },
};
"#,
        );
        let key = unique_key("rollback-events");
        ensure_loaded_with_targets(&key, vec![leaky, probe]);
        let outcome = dispatch(&key, "probe-check", "check", &body(JsonValue::Null));
        assert_eq!(
            outcome,
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(json!({
                "subs": 0,
                "calls": 0,
                "waiterDone": true,
            }))))
        );
        assert_eq!(drain_events(&key).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn event_subscribe_receives_forwarded_bus_events_with_location_scope() {
        let root = temp_root("bus-sub");
        let target = write_plugin(
            &root,
            "index.js",
            r#"
export default {
  id: "bus-sub-plugin",
  setup: async (ctx) => {
    globalThis.__bus_events = [];
    const stream = ctx.event.subscribe({ types: ["rpc.bus.probe", "session.created", "test.unknown"] });
    (async () => {
      for await (const event of stream) {
        globalThis.__bus_events.push({ type: event.type, data: event.data });
      }
    })();
    await ctx.rpc.register("bus-probe", {
      list: async () => JSON.stringify(globalThis.__bus_events),
    });
  },
};
"#,
        );
        let key = unique_key("bus-sub");
        ensure_loaded_with_targets(&key, vec![target]);
        // Location-scoped event for a different location is dropped.
        publish_bus_event(&json!({
            "id": "evt_other", "created": 1, "type": "rpc.bus.probe", "data": {"n": 0},
            "location": {"directory": "/definitely/other/location"}
        }));
        publish_bus_event(&json!({
            "id": "evt_local", "created": 2, "type": "rpc.bus.probe", "data": {"n": 1},
            "location": {"directory": key}
        }));
        publish_bus_event(&json!({
            "id": "evt_session", "created": 3, "type": "session.created", "data": {"sessionID": "ses_x"}
        }));
        let outcome = dispatch(&key, "bus-probe", "list", &body(JsonValue::Null));
        let value = match outcome {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(value))) => value,
            other => panic!("expected probe outcome, got {other:?}"),
        };
        let list: JsonValue = match value {
            JsonValue::String(text) => serde_json::from_str(&text).expect("events json"),
            other => panic!("expected string payload, got {other:?}"),
        };
        assert_eq!(
            list,
            json!([
                {"type": "rpc.bus.probe", "data": {"n": 1}},
                {"type": "session.created", "data": {"sessionID": "ses_x"}}
            ])
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn effect_event_subscribe_stream_delivers_bus_events() {
        let root = temp_root("effect-bus");
        let target = write_plugin(
            &root,
            "index.js",
            r#"
import { Plugin } from "@opencode/plugin/effect";
import { Effect, Stream } from "effect";
export default Plugin.define({
  id: "effect-bus-plugin",
  effect: (ctx) =>
    Effect.gen(function* () {
      globalThis.__effect_events = [];
      yield* ctx.event
        .subscribe({ types: ["session.created"] })
        .pipe(
          Stream.runForEach((event) =>
            Effect.sync(() => {
              globalThis.__effect_events.push(event.type);
            }),
          ),
          Effect.forkScoped,
        );
      yield* ctx.rpc.register("effect-bus-probe", {
        list: async () => JSON.stringify(globalThis.__effect_events),
      });
    }).pipe(Effect.asVoid, Effect.orDie),
});
"#,
        );
        let key = unique_key("effect-bus");
        ensure_loaded_with_targets(&key, vec![target]);
        publish_bus_event(&json!({
            "id": "evt_effect", "created": 1, "type": "session.created", "data": {"sessionID": "ses_effect"}
        }));
        let outcome = dispatch(&key, "effect-bus-probe", "list", &body(JsonValue::Null));
        let value = match outcome {
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(JsonValue::String(text)))) => text,
            other => panic!("expected string output, got {other:?}"),
        };
        assert_eq!(value, r#"["session.created"]"#);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_setup_is_reported_and_reload_keeps_previous_generation() {
        let root = temp_root("reload-retain");
        let plugin_dir = root.join("p");
        std::fs::create_dir_all(&plugin_dir).expect("plugin dir");
        let write = |body: &str| {
            std::fs::write(
                plugin_dir.join("index.js"),
                format!("export default {{ id: \"retain-plugin\", setup: async (ctx) => {{ {body} }} }};\n"),
            )
            .expect("write plugin");
        };
        std::fs::write(root.join("opencode.json"), r#"{"plugins":["./p"]}"#).expect("config");
        write(r#"await ctx.rpc.register("retain", { foo: async () => "v1" });"#);
        let location = root.display().to_string();
        let _ = ensure_loaded(&location);
        assert_eq!(
            dispatch(&location, "retain", "foo", &body(JsonValue::Null)),
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(json!("v1"))))
        );
        assert!(loaded_plugins(&location).iter().any(|plugin| plugin.id == "retain-plugin"));

        // Broken replacement: previous active generation is retained and the
        // failure is reported beside it.
        write(r#"throw new Error("boom setup");"#);
        assert!(reload_location(&location));
        assert_eq!(
            dispatch(&location, "retain", "foo", &body(JsonValue::Null)),
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(json!("v1"))))
        );
        let failures = failed_plugins(&location);
        let failure = failures
            .iter()
            .find(|failure| failure.id.as_deref() == Some("retain-plugin"))
            .expect("failed reload entry");
        assert!(failure.error.contains("boom setup"), "{failure:?}");

        // Fixed replacement takes over and clears the failure.
        write(r#"await ctx.rpc.register("retain", { foo: async () => "v2" });"#);
        assert!(reload_location(&location));
        assert_eq!(
            dispatch(&location, "retain", "foo", &body(JsonValue::Null)),
            PluginDispatch::Outcome(PluginOutcome::Ok(Some(json!("v2"))))
        );
        assert!(
            !failed_plugins(&location)
                .iter()
                .any(|failure| failure.id.as_deref() == Some("retain-plugin"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn transform_failure_reports_sanitized_error_and_ref() {
        let root = temp_root("transform-fail");
        let target = write_plugin(
            &root,
            "index.js",
            r#"
export default {
  id: "bad-transform",
  setup: async (ctx) => {
    await ctx.command.transform((editor) => {
      editor.add({ name: "never", execute: async () => {} });
      throw new Error("private failure detail");
    });
  },
};
"#,
        );
        let key = unique_key("transform-fail");
        ensure_loaded_with_targets(&key, vec![target]);
        let failures = failed_plugins(&key);
        let failure = failures
            .iter()
            .find(|failure| failure.id.as_deref() == Some("bad-transform"))
            .expect("failed transform entry");
        assert_eq!(
            failure.error,
            "Plugin disabled after command.transform failed. Check server logs for details."
        );
        assert!(!failure.error.contains("private failure detail"));
        assert!(
            failure.ref_id.as_deref().is_some_and(|value| value.starts_with("err_")),
            "{failure:?}"
        );
        assert!(!loaded_plugins(&key).iter().any(|plugin| plugin.id == "bad-transform"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
