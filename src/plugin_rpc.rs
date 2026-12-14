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
//! other `ctx` domains, `ctx.rpc.register`, `ctx.rpc.client` stub.
//! Effect-flavour plugins (an `effect` import or an `{id, effect}`
//! module) are refused at load and skipped; no Effect emulation.
//!
//! Register accepts both the upstream Promise shape
//! `register(definition, handlers)` and the combined shorthand
//! `register(id, {method: fn | {input?, output?, errors?, handler}})`;
//! the trio fixture uses the upstream shape (§8.2 of the slice spec).

use rquickjs::{
    Context, Ctx, Error as JsError, Function, Module, Promise, Runtime, Value,
    loader::{ImportAttributes, Loader, Resolver},
};
use serde_json::{Value as JsonValue, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, mpsc},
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

/// One local plugin file to load on a location's JS thread.
#[derive(Clone, Debug)]
pub(crate) struct PluginTarget {
    /// Absolute path of the module entrypoint file.
    pub(crate) entrypoint: PathBuf,
    /// Containment root for relative imports (`root` of the target tree).
    pub(crate) root: PathBuf,
    /// `options` from a `{package, options}` config entry (`Null` otherwise).
    pub(crate) options: JsonValue,
}

enum Request {
    Call {
        id: String,
        method: String,
        input: JsonValue,
        reply: mpsc::Sender<PluginOutcome>,
    },
}

/// Process-wide per-location registry. Kept out of `AppState` (the slice
/// owns only the module declaration in `main.rs`); handles live for the
/// process lifetime, matching upstream's never-evicted service (§6.2).
struct LocationHandle {
    tx: Option<Mutex<mpsc::Sender<Request>>>,
    /// Meta mirror written by the JS thread through the
    /// `__opencode_rpc_meta` host callback: rpcID -> top-of-stack
    /// method names. Read by `dispatch` without entering JS.
    meta: Arc<Mutex<HashMap<String, HashSet<String>>>>,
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

fn plugin_version() -> String {
    std::env::var("OPENCODE_RUST_VERSION")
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
    let key = location_key(location);
    let mut map = locations().lock().unwrap_or_else(|err| err.into_inner());
    if let Some(handle) = map.get(&key) {
        return Arc::clone(handle);
    }
    let targets = discover(location);
    let handle = spawn_location(location, targets);
    map.insert(key, Arc::clone(&handle));
    handle
}

/// Test seam: load an explicit target list for `location` (bypassing
/// config discovery). Same joining semantics as [`ensure_loaded`].
fn ensure_loaded_with_targets(location: &str, targets: Vec<PluginTarget>) -> Arc<LocationHandle> {
    let mut map = locations().lock().unwrap_or_else(|err| err.into_inner());
    if let Some(handle) = map.get(location) {
        return Arc::clone(handle);
    }
    let handle = spawn_location(location, targets);
    map.insert(location.to_string(), Arc::clone(&handle));
    handle
}

fn spawn_location(location: &str, targets: Vec<PluginTarget>) -> Arc<LocationHandle> {
    let meta = Arc::new(Mutex::new(HashMap::new()));
    if targets.is_empty() {
        return Arc::new(LocationHandle { tx: None, meta });
    }
    let (tx, rx) = mpsc::channel::<Request>();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let thread_meta = Arc::clone(&meta);
    let thread_location = location.to_string();
    let spawned = std::thread::Builder::new()
        .name("plugin-rpc".to_string())
        .spawn(move || thread_main(rx, targets, thread_meta, thread_location, ready_tx));
    match spawned {
        Ok(_) => {
            // Load-to-settlement before any lookup proceeds (§6.2).
            let _ = ready_rx.recv();
            Arc::new(LocationHandle {
                tx: Some(Mutex::new(tx)),
                meta,
            })
        }
        Err(error) => {
            tracing::error!(target: "plugin_rpc", location, error = %error, "failed to spawn plugin rpc thread");
            Arc::new(LocationHandle { tx: None, meta })
        }
    }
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
    match reply_rx.recv() {
        Ok(outcome) => PluginDispatch::Outcome(outcome),
        Err(_) => PluginDispatch::Outcome(PluginOutcome::Defect("plugin rpc thread unavailable".to_string())),
    }
}

// ---------------------------------------------------------------------------
// JS thread: engine ownership, prelude, plugin loading, call execution.
// ---------------------------------------------------------------------------

fn thread_main(
    rx: mpsc::Receiver<Request>,
    targets: Vec<PluginTarget>,
    meta: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    location: String,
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
        install_host_fns(&ctx, &meta);
        if let Err(error) = ctx.eval::<(), _>(PRELUDE) {
            tracing::error!(target: "plugin_rpc", location, error = %err_message(&ctx, &error), "plugin rpc prelude failed");
            let _ = ready.send(());
            return;
        }
        let mut seen_plugin_ids: HashSet<String> = HashSet::new();
        for (index, target) in targets.iter().enumerate() {
            load_plugin(&ctx, target, index, &location, &mut seen_plugin_ids);
        }
        let _ = ready.send(());
        while let Ok(request) = rx.recv() {
            let Request::Call { id, method, input, reply } = request;
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute_call(&ctx, &id, &method, &input)))
                .unwrap_or_else(|_| PluginOutcome::Defect("plugin rpc engine panic".to_string()));
            let _ = reply.send(outcome);
        }
    });
}

fn rpc_host_log(level: String, message: String) {
    match level.as_str() {
        "error" => tracing::error!(target: "plugin_rpc", "{message}"),
        "warn" => tracing::warn!(target: "plugin_rpc", "{message}"),
        _ => tracing::info!(target: "plugin_rpc", "{message}"),
    }
}

fn install_host_fns(ctx: &Ctx<'_>, meta: &Arc<Mutex<HashMap<String, HashSet<String>>>>) {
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
    let literal = serde_json::to_string(&text).map_err(|error| error.to_string())?;
    ctx.eval(format!("JSON.parse({literal})")).map_err(|error| err_message(ctx, &error))
}

/// Settle a JS call result: resolve Promises by pumping jobs to
/// settlement (`Promise::finish`), pass sync values through.
fn settle_value<'js>(ctx: &Ctx<'js>, result: Value<'js>) -> Result<Value<'js>, String> {
    if let Ok(promise) = Promise::from_value(result.clone()) {
        return promise.finish::<Value<'js>>().map_err(|error| err_message(ctx, &error));
    }
    Ok(result)
}

fn rollback_plugin(ctx: &Ctx<'_>, index: usize) {
    let _ = ctx.eval::<(), _>(format!("globalThis.__opencode_rollback_plugin({index})"));
}

fn set_current_plugin(ctx: &Ctx<'_>, index: i64) {
    let _ = ctx.eval::<(), _>(format!("globalThis.__opencode_set_current_plugin({index})"));
}

/// Detect Effect-flavour imports without executing the module. The
/// module loader refuses them too; this pre-check gives the refusal a
/// precise log line and covers modules that would only touch `Effect`
/// after a syntax-valid load.
fn source_refuses_effect(source: &str) -> bool {
    if source.contains("@opencode/plugin/effect") {
        return true;
    }
    for quote in ['"', '\''] {
        let bare = format!("{quote}effect{quote}");
        let subpath = format!("{quote}effect/");
        if source.contains(&format!("from {bare}"))
            || source.contains(&format!("import {bare}"))
            || source.contains(&format!("import({bare}"))
            || source.contains(&format!("from{bare}"))
            || source.contains(&format!("from {subpath}"))
            || source.contains(&format!("import({subpath}"))
        {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_lines)]
fn load_plugin(ctx: &Ctx<'_>, target: &PluginTarget, index: usize, location: &str, seen_plugin_ids: &mut HashSet<String>) {
    let entrypoint = target.entrypoint.display().to_string();
    set_current_plugin(ctx, index as i64);
    let source = match std::fs::read_to_string(&target.entrypoint) {
        Ok(source) => source,
        Err(error) => {
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %error, "plugin rpc: entrypoint read failed, plugin skipped");
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    if source_refuses_effect(&source) {
        tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, "plugin rpc: effect plugins unsupported in rpc slice, plugin skipped");
        rollback_plugin(ctx, index);
        set_current_plugin(ctx, -1);
        return;
    }
    let declared = match Module::declare(ctx.clone(), entrypoint.clone(), source) {
        Ok(module) => module,
        Err(error) => {
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %err_message(ctx, &error), "plugin rpc: module parse failed, plugin skipped");
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    let (evaluated, promise) = match declared.eval() {
        Ok(pair) => pair,
        Err(error) => {
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %err_message(ctx, &error), "plugin rpc: module eval failed, plugin skipped");
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    if let Err(error) = promise.finish::<()>() {
        tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %err_message(ctx, &error), "plugin rpc: module eval failed, plugin skipped");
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
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %err_message(ctx, &error), "plugin rpc: wrong-shape module, plugin skipped");
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    let default_value: Value<'_> = namespace.get("default").unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
    let (plugin_id, setup_fn): (String, Option<Function<'_>>) = if let Some(object) = default_value.clone().into_object() {
        let setup: Option<Function<'_>> = object.get::<_, Value<'_>>("setup").ok().and_then(|value| value.into_function());
        if setup.is_none() {
            let has_effect = object
                .get::<_, Value<'_>>("effect")
                .ok()
                .and_then(|value| value.into_function())
                .is_some();
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, effect = has_effect, "plugin rpc: module has no setup export (effect plugins unsupported in rpc slice), plugin skipped");
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
        let id: Option<String> = object.get::<_, String>("id").ok().filter(|value| !value.is_empty());
        match id {
            Some(id) => (id, setup),
            None => {
                tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, "plugin rpc: module setup without id, plugin skipped");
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
        rollback_plugin(ctx, index);
        set_current_plugin(ctx, -1);
        return;
    };
    if seen_plugin_ids.contains(&plugin_id) {
        tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, id = %plugin_id, "plugin rpc: duplicate plugin id, plugin skipped");
        rollback_plugin(ctx, index);
        set_current_plugin(ctx, -1);
        return;
    }
    let options_js = match json_to_js(ctx, &target.options) {
        Ok(value) => value,
        Err(message) => {
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %message, "plugin rpc: options encode failed, plugin skipped");
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    let version = plugin_version();
    let make_ctx: Function<'_> = match ctx.globals().get("__opencode_make_ctx") {
        Ok(function) => function,
        Err(error) => {
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %err_message(ctx, &error), "plugin rpc: ctx factory missing, plugin skipped");
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    let plugin_ctx: Value<'_> = match make_ctx.call((options_js, location.to_string(), version)) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %err_message(ctx, &error), "plugin rpc: ctx creation failed, plugin skipped");
            rollback_plugin(ctx, index);
            set_current_plugin(ctx, -1);
            return;
        }
    };
    match setup_fn.call((plugin_ctx,)) {
        Ok(result) => match settle_value(ctx, result) {
            Ok(_) => {
                seen_plugin_ids.insert(plugin_id);
            }
            Err(message) => {
                tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %message, "plugin rpc: setup rejected, plugin registrations rolled back");
                rollback_plugin(ctx, index);
            }
        },
        Err(error) => {
            tracing::warn!(target: "plugin_rpc", plugin = %entrypoint, error = %err_message(ctx, &error), "plugin rpc: setup threw, plugin registrations rolled back");
            rollback_plugin(ctx, index);
        }
    }
    set_current_plugin(ctx, -1);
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
    if ctx.globals().set("__opencode_last_outcome", settled.clone()).is_err() {
        return PluginOutcome::InvalidOutput("Invalid RPC output".to_string());
    }
    let text: String = match ctx.eval("JSON.stringify(globalThis.__opencode_last_outcome)") {
        Ok(text) => text,
        Err(_) => return PluginOutcome::InvalidOutput("Invalid RPC output".to_string()),
    };
    if text == "undefined" {
        return PluginOutcome::InvalidOutput("Invalid RPC output".to_string());
    }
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
export const Plugin = {
  define: (plugin) => plugin,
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
    for suffix in ["js", "mjs"] {
        let with_extension = candidate.with_extension(suffix);
        if with_extension.is_file() {
            return with_extension;
        }
    }
    for index_name in ["index.js", "index.mjs"] {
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
        match name {
            "@opencode/plugin" | "@opencode/plugin/promise" | "@opencode/plugin/promise/plugin" => {
                return Ok("opencode-shim:plugin".to_string());
            }
            "@opencode/schema/rpc" => {
                return Ok("opencode-shim:schema-rpc".to_string());
            }
            _ => {}
        }
        if name == "effect" || name.starts_with("effect/") {
            return Err(JsError::new_loading_message(name, "effect plugins unsupported in rpc slice"));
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
        match resolved {
            Some(path) if self.contained(&path) => Ok(path.display().to_string()),
            Some(_) => Err(JsError::new_loading_message(name, "rpc plugin import outside plugin directory")),
            None => Err(JsError::new_loading_message(name, "unsupported bare specifier in rpc slice")),
        }
    }
}

struct PluginLoader;

impl Loader for PluginLoader {
    fn load<'js>(&mut self, ctx: &Ctx<'js>, name: &str, _attributes: Option<ImportAttributes<'js>>) -> rquickjs::Result<Module<'js>> {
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
            .is_some_and(|ext| ext == "js" || ext == "mjs");
        if !extension_ok {
            return Err(JsError::new_loading_message(name, "unsupported plugin module type"));
        }
        let source = std::fs::read(path).map_err(|_| JsError::new_loading_message(name, "plugin module read failed"))?;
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
let __currentPlugin = -1;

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
    return { id: arg0, defMethods, handlers };
  }
  if (!arg0 || typeof arg0 !== "object") throw new Error("rpc register: definition required");
  const defs = arg0.methods || {};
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
  return { id: arg0.id, defMethods, handlers };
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
      emit: async () => {
        if (globalThis.console && globalThis.console.warn) {
          globalThis.console.warn("rpc events.emit unsupported in rpc slice");
        }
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
};
globalThis.__opencode_make_ctx = (options, locationDirectory, version) => {
  const rpcFn = function () {
    return Promise.reject(new Error("rpc.client unsupported in rpc slice"));
  };
  rpcFn.register = __rpcRegister;
  rpcFn.client = () => new Proxy({}, {
    get: (_target, prop) => {
      if (typeof prop !== "string") return undefined;
      return () => Promise.reject(new Error("rpc.client unsupported in rpc slice"));
    },
  });
  return {
    rpc: rpcFn,
    location: { directory: locationDirectory },
    options: options === undefined ? {} : options,
    app: { version: version || "0.1.0" },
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
globalThis.__opencode_rpc_call = async (id, method, input) => {
  const entry = __top(id);
  if (!entry) return { kind: "defect", detail: "unknown rpc id: " + id };
  const def = entry.defMethods[method] || {};
  const handler = entry.handlers[method];
  if (typeof handler !== "function") return { kind: "defect", detail: "missing rpc handler: " + id + "." + method };
  let parsed;
  try {
    parsed = await __applySchema(def.input, input);
  } catch (error) {
    if (error && error.__isIssues) return { kind: "invalid_input", message: String(error.message) };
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
    if (!Object.prototype.hasOwnProperty.call(errors, result.type)) {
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
    if (error && error.__isIssues) return { kind: "invalid_output", message: String(error.message) };
    return { kind: "defect", detail: __truncate(__errMsg(error)) };
  }
  if (encoded === undefined) return { kind: "ok" };
  if (typeof encoded === "function" || typeof encoded === "symbol" || typeof encoded === "bigint") {
    return { kind: "invalid_output", message: "Invalid RPC output" };
  }
  return { kind: "ok", output: encoded };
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
fn resolve_spec(spec: &str, document_dir: &Path) -> Option<PathBuf> {
    if let Some(rest) = spec.strip_prefix("file://") {
        let without_host = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode_minimal(without_host);
        let path = PathBuf::from(&decoded);
        let joined = if path.is_absolute() { path } else { document_dir.join(path) };
        return Some(normalize_lexical(&joined));
    }
    if spec.starts_with("./") || spec.starts_with("../") || spec == "." || spec == ".." {
        return Some(normalize_lexical(&document_dir.join(spec)));
    }
    if spec.starts_with('/') {
        return Some(normalize_lexical(Path::new(spec)));
    }
    None
}

/// Entrypoint for a directory target: `package.json` `exports["."]`
/// (string, or `server`/`default`/`import`/`node` condition) resolved
/// inside the directory, else the first existing of `server.js`,
/// `server.mjs`, `index.js`, `index.mjs`.
fn directory_entrypoint(directory: &Path) -> Option<PathBuf> {
    let package_json = directory.join("package.json");
    if let Ok(text) = std::fs::read_to_string(&package_json)
        && let Ok(parsed) = serde_json::from_str::<JsonValue>(&text)
        && let Some(dot) = parsed.pointer("/exports/.")
    {
        let candidate_text: Option<&str> = match dot {
            JsonValue::String(value) => Some(value.as_str()),
            JsonValue::Object(map) => ["server", "default", "import", "node", "require"]
                .iter()
                .find_map(|key| map.get(*key).and_then(JsonValue::as_str)),
            _ => None,
        };
        if let Some(candidate_text) = candidate_text {
            let candidate = normalize_lexical(&directory.join(candidate_text));
            if candidate.starts_with(directory) && candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for name in ["server.js", "server.mjs", "index.js", "index.mjs"] {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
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
                let extension = child.extension().and_then(|value| value.to_str()).unwrap_or("").to_string();
                if extension == "ts" {
                    tracing::warn!(target: "plugin_rpc", path = %child.display(), "plugin rpc: typescript plugin sources unsupported in rpc slice, skipped");
                    continue;
                }
                if child.is_file() && (extension == "js" || extension == "mjs") {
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
                tracing::debug!(target: "plugin_rpc", spec = %spec, "plugin rpc: npm/remote plugin specifier skipped in rpc slice");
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
        let resolved: Option<(PathBuf, PathBuf)> = if fold.path.is_file() {
            let extension_ok = fold
                .path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|ext| ext == "js" || ext == "mjs");
            if extension_ok {
                let root = fold.path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
                Some((fold.path.clone(), root))
            } else {
                tracing::warn!(target: "plugin_rpc", plugin_target = %target_display, "plugin rpc: unsupported plugin file type, skipped");
                None
            }
        } else if fold.path.is_dir() {
            match directory_entrypoint(&fold.path) {
                Some(entrypoint) => Some((entrypoint, fold.path.clone())),
                None => {
                    tracing::warn!(target: "plugin_rpc", plugin_target = %target_display, "plugin rpc: no server entrypoint, plugin skipped");
                    None
                }
            }
        } else {
            tracing::warn!(target: "plugin_rpc", plugin_target = %target_display, configured = fold.configured, "plugin rpc: plugin target missing, skipped");
            None
        };
        if let Some((entrypoint, root)) = resolved {
            if !seen_entrypoints.insert(entrypoint.clone()) {
                continue;
            }
            targets.push(PluginTarget {
                entrypoint,
                root,
                options: fold.options,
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
    fn effect_import_plugin_refused() {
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
        assert_eq!(dispatch(&key, "eff", "m", &body(json!("hello"))), PluginDispatch::UnknownId);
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
}
