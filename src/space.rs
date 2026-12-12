//! Experimental space sync store (MVS), per
//! `docs/r5-space-notes.md` section 3. State is in-memory unless
//! `OPENCODE_RUST_DB` is set (the server's DB path), in which case a
//! JSON sidecar (`<db>.space.json`) persists epoch/heads/tombstones
//! across restarts; see [`SpaceStore::with_persist_path`].
//!
//! Wire shapes are spec-exact (`docs/spec/openapi.json`, `Space.*`),
//! which differ from the round-6 brief shorthand:
//!
//! - `write` / [`SpaceStore::write_batch`] return the spec body
//!   `{"spaces":[{"space","revision","cursor"}]}` (first-appearance
//!   space order), not a page or a `changes` list.
//! - `sync` returns one spec `Space.Page` value:
//!   snapshot `{"type":"snapshot","space","epoch","revision",
//!   "entries":[{"key","value"}],"cursor","next"?}` or delta
//!   `{"type":"delta",...,"entries":[...],"deleted":[key...],
//!   "cursor","next"?}` (`additionalProperties:false`: no `deleted`
//!   on snapshots, no per-entry revision on the wire).
//!   [`SpaceStore::sync_page`] exposes the same page typed, with
//!   per-change revisions in `changes` (the brief's
//!   `{key,value?,rev,deleted?}` view; spec `revision` is the field
//!   name).
//! - `reset` is global and takes no space (spec request has no
//!   body): it replaces only the epoch.
//!
//! Errors are plain strings so the HTTP layer can map them onto
//! `InvalidRequestErrorEncoded` (`{_tag,message,kind?,field?}`):
//! over-size writes fail before any state changes (atomic), and an
//! unknown/closed stream fails with exactly [`STREAM_NOT_FOUND`]
//! (map to `kind:"stream_not_found", field:"stream"`).

use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use tokio::sync::mpsc;

/// Max total UTF-8 bytes of non-null values in one write (keys not
/// counted). Exactly this many bytes is allowed.
pub const MAX_WRITE_BYTES: usize = 1024 * 1024;
/// Max changes in one write request.
pub const MAX_CHANGES_PER_WRITE: usize = 1024;
/// Max spaces in one sync/subscribe/unsubscribe request.
pub const MAX_SPACES_PER_REQUEST: usize = 100;
/// Shared row budget for one sync request / subscribe catch-up batch.
pub const SYNC_ROW_BUDGET: usize = 500;
/// Error string for subscribe/unsubscribe on an unknown stream.
pub const STREAM_NOT_FOUND: &str = "stream_not_found";

/// `Space.Revision` maximum (2^53 - 1).
const MAX_REVISION: u64 = 9_007_199_254_740_991;

/// One incoming change: `value: None` is wire `null` (delete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteChange {
    pub space: String,
    pub key: String,
    pub value: Option<String>,
}

impl WriteChange {
    pub fn new(space: impl Into<String>, key: impl Into<String>, value: Option<String>) -> Self {
        Self {
            space: space.into(),
            key: key.into(),
            value,
        }
    }
}

/// One requested sync space (`Space.Name` + optional cursor).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRequest {
    pub space: String,
    pub cursor: Option<String>,
}

/// One requested subscription space (cursor required by spec).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribeRequest {
    pub space: String,
    pub cursor: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKind {
    Snapshot,
    Delta,
}

/// One row of a typed page: a set (`deleted: false`, `value: Some`)
/// or a tombstone (`deleted: true`, `value: None`) at `revision`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageChange {
    pub key: String,
    pub value: Option<String>,
    pub revision: u64,
    pub deleted: bool,
}

/// Typed `Space.Page`. [`Self::to_value`] renders the exact spec
/// shape (per-entry revisions are dropped there, as the spec's
/// `Space.Entry` is only `{key,value}` and pages are
/// `additionalProperties:false`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpacePage {
    pub kind: PageKind,
    pub space: String,
    pub epoch: String,
    pub revision: u64,
    pub cursor: String,
    pub next: Option<String>,
    pub changes: Vec<PageChange>,
}

impl SpacePage {
    #[must_use]
    pub fn to_value(&self) -> Value {
        let entries: Vec<Value> = self
            .changes
            .iter()
            .filter(|c| !c.deleted)
            .map(|c| json!({"key": c.key, "value": c.value.clone().unwrap_or_default()}))
            .collect();
        let mut page = match self.kind {
            PageKind::Snapshot => json!({
                "type": "snapshot",
                "space": self.space,
                "epoch": self.epoch,
                "revision": self.revision,
                "entries": entries,
                "cursor": self.cursor,
            }),
            PageKind::Delta => {
                let deleted: Vec<&str> = self.changes.iter().filter(|c| c.deleted).map(|c| c.key.as_str()).collect();
                json!({
                    "type": "delta",
                    "space": self.space,
                    "epoch": self.epoch,
                    "revision": self.revision,
                    "entries": entries,
                    "cursor": self.cursor,
                    "deleted": deleted,
                })
            }
        };
        if let Some(next) = &self.next {
            page["next"] = json!(next);
        }
        page
    }
}

#[derive(Default)]
struct SpaceState {
    head: u64,
    live: BTreeMap<String, (String, u64)>,
    dead: BTreeMap<String, u64>,
    /// Keys in first-appearance order for this space.
    order: Vec<String>,
}

struct Attached {
    tx: mpsc::UnboundedSender<Value>,
    covered: HashMap<String, u64>,
    /// Set by [`SpaceStore::attach_bus_stream`]: live frames arrive
    /// via the bus-forwarding task, so `write_batch` must not also
    /// deliver them directly on this channel (duplicates). Catch-up
    /// from `subscribe` still uses this channel directly.
    bus_forwarded: bool,
}

struct Inner {
    epoch: String,
    spaces: BTreeMap<String, SpaceState>,
    streams: HashMap<String, Attached>,
    bus: Option<crate::events::SpaceBus>,
    /// Sidecar path when persistence is enabled (see
    /// [`SpaceStore::with_persist_path`]); `None` = in-memory only.
    persist_path: Option<PathBuf>,
}

/// In-memory MVS space store. One global lock, never held across
/// `.await`; sends on attached unbounded channels are non-blocking,
/// so delivery under the lock preserves catch-up/live ordering.
pub struct SpaceStore {
    inner: Mutex<Inner>,
}

impl Default for SpaceStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SpaceStore {
    pub fn new() -> Self {
        Self::with_persist_path(persist_path_from_env())
    }

    /// Store persisted to a JSON sidecar at `path` (`None` = purely
    /// in-memory, as before). Any previously persisted state at
    /// `path` (epoch, spaces, heads, live entries, tombstones) is
    /// loaded, so a restart keeps issuing revisions under the same
    /// epoch; a missing or malformed file starts fresh. Writes and
    /// resets rewrite the sidecar (tmp + rename, best-effort); stream
    /// subscriptions are never persisted.
    pub fn with_persist_path(path: Option<PathBuf>) -> Self {
        let (epoch, spaces) = path
            .as_deref()
            .and_then(load_persisted)
            .unwrap_or_else(|| (new_epoch(), BTreeMap::new()));
        let store = Self {
            inner: Mutex::new(Inner {
                epoch,
                spaces,
                streams: HashMap::new(),
                bus: None,
                persist_path: path,
            }),
        };
        // Persist the initial epoch even before the first write, so
        // a restart with no intervening write keeps the same epoch.
        store.persist();
        store
    }

    fn persist(&self) {
        persist_inner(&self.lock_inner());
    }

    fn lock_inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Attach the space broadcast bus: every revision-changing
    /// write (and every `reset`, as a per-space resync) is then
    /// published on it, in revision order, under the store lock.
    /// Publish is a non-blocking broadcast send, so this never
    /// blocks the writer. Replaces any previously set bus.
    pub fn set_bus(&self, bus: crate::events::SpaceBus) {
        self.lock_inner().bus = Some(bus);
    }

    /// Current epoch (`Space.Epoch`, a UUIDv4 string).
    #[must_use]
    pub fn epoch(&self) -> String {
        self.lock_inner().epoch.clone()
    }

    /// Last assigned revision of `space` (0 if never written).
    #[must_use]
    pub fn head(&self, space: &str) -> u64 {
        self.lock_inner().spaces.get(space).map_or(0, |s| s.head)
    }

    /// Delta cursor at `space`'s current head: `"{epoch}.{head}"`.
    #[must_use]
    pub fn cursor(&self, space: &str) -> String {
        let inner = self.lock_inner();
        let head = inner.spaces.get(space).map_or(0, |s| s.head);
        cursor_for(&inner.epoch, head)
    }

    /// Replace the epoch only (spaces, heads, tombstones, and stream
    /// subscriptions survive). Every previously issued cursor becomes
    /// unusable: the next sync snapshots, subscribe resyncs. Returns
    /// the new epoch. If a bus is set (see [`Self::set_bus`]), one
    /// resync frame per known space is published on it.
    pub fn reset(&self) -> String {
        let mut inner = self.lock_inner();
        inner.epoch = new_epoch();
        let epoch = inner.epoch.clone();
        persist_inner(&inner);
        // No entries change on reset (data survives), so there are
        // no per-change frames to publish; notify bus subscribers
        // per known space that their cursors are now unusable.
        if let Some(bus) = &inner.bus {
            for space in inner.spaces.keys() {
                bus.publish_space(space, frame("experimental.space.resync", json!({"space": space})));
            }
        }
        epoch
    }

    /// Alias for [`Self::reset`].
    pub fn reset_epoch(&self) -> String {
        self.reset()
    }

    /// Register a freshly generated stream id and return it with the
    /// receiver the `GET /api/event` stream should merge in. The
    /// caller seeds `server.connected` with this id and calls
    /// [`Self::detach`] on disconnect.
    pub fn attach(&self) -> (String, mpsc::UnboundedReceiver<Value>) {
        let id = crate::events::stream_id();
        let rx = self.register_stream(&id);
        (id, rx)
    }

    /// Register an explicit stream id (one the caller generated for
    /// its `server.connected` seed) and return its receiver.
    /// Re-registering replaces the previous sender.
    pub fn register_stream(&self, stream_id: &str) -> mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = self.lock_inner();
        inner.streams.insert(
            stream_id.to_string(),
            Attached {
                tx,
                covered: HashMap::new(),
                bus_forwarded: false,
            },
        );
        rx
    }

    /// Remove a stream registration (disconnect). Returns whether it
    /// existed. Later subscribes to it fail with
    /// [`STREAM_NOT_FOUND`].
    pub fn detach(&self, stream_id: &str) -> bool {
        self.lock_inner().streams.remove(stream_id).is_some()
    }

    /// Like [`Self::attach`], plus a spawned task forwarding every
    /// frame published on `bus` into this stream's channel, so a
    /// handler merging only the returned receiver sees bus-driven
    /// live frames alongside direct subscribe catch-up. Returns
    /// `(stream_id, receiver)`; mirror of `attach` — the receiver
    /// must be returned to the caller or forwarded frames have
    /// nowhere to go.
    ///
    /// Must be called from within a Tokio runtime (the async
    /// handlers): it `tokio::spawn`s the forwarding task, which
    /// panics outside a runtime, and ends when the receiver is
    /// dropped, the stream is detached and drained, or `bus`
    /// closes. Pass the same bus given to [`Self::set_bus`] (same
    /// channel): live delivery to bus-forwarded streams is via
    /// the bus alone, never also direct, so a different bus would
    /// silently lose their live frames. Forwarding is unfiltered
    /// (every space, verbatim) — the caller filters by subscribed
    /// space via the top-level `space` tag (see
    /// `crate::events::matches_space`). Lagged bus frames are
    /// skipped, not fatal.
    pub fn attach_bus_stream(&self, bus: &crate::events::SpaceBus) -> (String, mpsc::UnboundedReceiver<Value>) {
        let id = crate::events::stream_id();
        let rx = self.register_stream(&id);
        let tx = {
            let mut inner = self.lock_inner();
            let att = inner.streams.get_mut(&id).expect("stream just registered");
            att.bus_forwarded = true;
            att.tx.clone()
        };
        let mut bus_rx = bus.subscribe_space();
        let _ = tokio::spawn(async move {
            loop {
                match bus_rx.recv().await {
                    Ok(v) => {
                        if tx.send(v).is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        (id, rx)
    }

    /// Single-space write: apply `changes` in order (each entry is
    /// `(key, value)`, `None` = delete). Returns the spec body
    /// `{"spaces":[{"space","revision","cursor"}]}`.
    pub fn write(&self, space: &str, changes: Vec<(String, Option<String>)>) -> Result<Value, String> {
        let batch: Vec<WriteChange> = changes
            .into_iter()
            .map(|(key, value)| WriteChange {
                space: space.to_string(),
                key,
                value,
            })
            .collect();
        self.write_batch(&batch)
    }

    /// Multi-space write (spec request `{changes:[...]}`), committed
    /// atomically after validate-all. Returns
    /// `{"spaces":[...]}` in first-appearance space order; each
    /// entry is that space's head after the write. Sets always take
    /// a revision; deleting an unset/already-deleted key takes none
    /// and sends no event.
    pub fn write_batch(&self, changes: &[WriteChange]) -> Result<Value, String> {
        validate_write(changes)?;
        let mut inner = self.lock_inner();
        let epoch = inner.epoch.clone();

        struct Written {
            space: String,
            key: String,
            value: Option<String>,
            revision: u64,
        }

        let mut space_order: Vec<String> = Vec::new();
        let mut seen_spaces: HashSet<String> = HashSet::new();
        let mut written: Vec<Written> = Vec::new();
        for ch in changes {
            if seen_spaces.insert(ch.space.clone()) {
                space_order.push(ch.space.clone());
            }
            let st = inner.spaces.entry(ch.space.clone()).or_default();
            if !st.order.contains(&ch.key) {
                st.order.push(ch.key.clone());
            }
            match &ch.value {
                Some(v) => {
                    st.head += 1;
                    let rev = st.head;
                    st.live.insert(ch.key.clone(), (v.clone(), rev));
                    st.dead.remove(&ch.key);
                    written.push(Written {
                        space: ch.space.clone(),
                        key: ch.key.clone(),
                        value: Some(v.clone()),
                        revision: rev,
                    });
                }
                None => {
                    if st.live.remove(&ch.key).is_some() {
                        st.head += 1;
                        let rev = st.head;
                        st.dead.insert(ch.key.clone(), rev);
                        written.push(Written {
                            space: ch.space.clone(),
                            key: ch.key.clone(),
                            value: None,
                            revision: rev,
                        });
                    }
                }
            }
        }

        let spaces: Vec<Value> = space_order
            .iter()
            .map(|s| {
                let head = inner.spaces.get(s).map_or(0, |st| st.head);
                json!({"space": s, "revision": head, "cursor": cursor_for(&epoch, head)})
            })
            .collect();

        // Live delivery, still under the lock: per written change in
        // order, to every stream whose covered revision precedes it.
        // Bus-forwarded streams are skipped when a bus is set: they
        // receive the same change once via the publish below.
        let has_bus = inner.bus.is_some();
        for w in &written {
            for att in inner.streams.values_mut() {
                if has_bus && att.bus_forwarded {
                    continue;
                }
                if att.covered.get(&w.space).is_some_and(|&c| w.revision > c) {
                    let _ = att.tx.send(change_frame(&w.space, &w.key, w.value.as_deref(), w.revision));
                }
            }
        }

        // Bus subscribers see the same change, in the same order,
        // tagged with its space by `publish_space`.
        if let Some(bus) = &inner.bus {
            for w in &written {
                bus.publish_space(&w.space, bus_change_frame(&w.space, &w.key, w.value.as_deref(), w.revision));
            }
        }

        persist_inner(&inner);
        Ok(json!({"spaces": spaces}))
    }

    /// One space, one page: spec `Space.Page` as a `Value`.
    /// `limit` caps rows (entries + deletions) in the page; `0`
    /// yields an empty page whose `next` re-issues the same request.
    pub fn sync(&self, space: &str, cursor: Option<String>, limit: usize) -> Result<Value, String> {
        Ok(self.sync_page(space, cursor.as_deref(), limit)?.to_value())
    }

    /// Typed form of [`Self::sync`].
    pub fn sync_page(&self, space: &str, cursor: Option<&str>, limit: usize) -> Result<SpacePage, String> {
        if !valid_space_name(space) {
            return Err(format!("invalid space name: {space:?}"));
        }
        let inner = self.lock_inner();
        Ok(build_page(&inner.epoch, space, inner.spaces.get(space), cursor, limit))
    }

    /// Multi-space sync (spec request `{spaces:[...]}`): one page
    /// per requested space in request order under a shared
    /// 500-row budget; spaces once the budget is spent get no page.
    /// Returns `{"pages":[...]}`.
    pub fn sync_spaces(&self, requests: &[SyncRequest]) -> Result<Value, String> {
        let mut it = requests.iter().map(|r| r.space.as_str());
        validate_spaces(&mut it)?;
        let inner = self.lock_inner();
        let mut budget = SYNC_ROW_BUDGET;
        let mut pages: Vec<Value> = Vec::new();
        for req in requests {
            if budget == 0 {
                break;
            }
            let page = build_page(
                &inner.epoch,
                &req.space,
                inner.spaces.get(&req.space),
                req.cursor.as_deref(),
                budget,
            );
            budget = budget.saturating_sub(page.changes.len());
            pages.push(page.to_value());
        }
        Ok(json!({"pages": pages}))
    }

    /// Subscribe an attached stream to spaces (spec 204): enqueue
    /// each space's coalesced catch-up since its cursor as
    /// `experimental.space.updated`/`deleted` frames, or one
    /// `experimental.space.resync` frame when the cursor is unusable
    /// or the row does not fit the shared 500-row budget. Sets each
    /// space's covered revision so later writes stream live.
    /// Re-subscribing a space replaces its covered revision.
    pub fn subscribe(&self, stream: &str, spaces: &[SubscribeRequest]) -> Result<(), String> {
        let mut it = spaces.iter().map(|r| r.space.as_str());
        validate_spaces(&mut it)?;
        let mut inner = self.lock_inner();
        if !inner.streams.contains_key(stream) {
            return Err(STREAM_NOT_FOUND.to_string());
        }

        enum Plan {
            Rows {
                space: String,
                rows: Vec<PageChange>,
                covered_to: u64,
            },
            Resync {
                space: String,
                covered_to: u64,
            },
        }

        let epoch = inner.epoch.clone();
        let mut budget = SYNC_ROW_BUDGET;
        let mut plans: Vec<Plan> = Vec::new();
        for req in spaces {
            let state = inner.spaces.get(&req.space);
            let head_now = state.map_or(0, |s| s.head);
            let since = match parse_cursor(&req.cursor, &epoch) {
                Some(Parsed::Delta(since)) if since <= head_now => Some(since),
                _ => None,
            };
            match since {
                Some(since) if budget > 0 => {
                    let rows = state.map_or_else(Vec::new, |s| coalesced_rows(s, since));
                    if rows.len() > budget {
                        budget = 0;
                        plans.push(Plan::Resync {
                            space: req.space.clone(),
                            covered_to: head_now,
                        });
                    } else {
                        let covered_to = rows.last().map_or(since, |c| c.revision);
                        budget -= rows.len();
                        plans.push(Plan::Rows {
                            space: req.space.clone(),
                            rows,
                            covered_to,
                        });
                    }
                }
                _ => {
                    budget = 0;
                    plans.push(Plan::Resync {
                        space: req.space.clone(),
                        covered_to: head_now,
                    });
                }
            }
        }

        let att = inner.streams.get_mut(stream).expect("stream checked above");
        for plan in plans {
            match plan {
                Plan::Rows { space, rows, covered_to } => {
                    for row in &rows {
                        let _ = att.tx.send(change_frame(&space, &row.key, row.value.as_deref(), row.revision));
                    }
                    att.covered.insert(space, covered_to);
                }
                Plan::Resync { space, covered_to } => {
                    let _ = att.tx.send(frame("experimental.space.resync", json!({"space": space})));
                    att.covered.insert(space, covered_to);
                }
            }
        }
        Ok(())
    }

    /// Stop live delivery for `spaces` on a stream (spec 204).
    /// Spaces the stream does not follow are ignored; an unknown
    /// stream fails with [`STREAM_NOT_FOUND`].
    pub fn unsubscribe(&self, stream: &str, spaces: &[String]) -> Result<(), String> {
        let mut it = spaces.iter().map(String::as_str);
        validate_spaces(&mut it)?;
        let mut inner = self.lock_inner();
        let Some(att) = inner.streams.get_mut(stream) else {
            return Err(STREAM_NOT_FOUND.to_string());
        };
        for s in spaces {
            att.covered.remove(s);
        }
        Ok(())
    }
}

/// Sidecar path for [`SpaceStore::new`]: `<OPENCODE_RUST_DB>.space.json`
/// next to the server DB, so the epoch survives a restart against the
/// same DB file. No env (or unit tests) = in-memory only, so tests
/// never leak state into each other via a shared sidecar.
#[cfg(not(test))]
fn persist_path_from_env() -> Option<PathBuf> {
    let db = std::env::var_os("OPENCODE_RUST_DB")?;
    if db.is_empty() {
        return None;
    }
    let mut path = PathBuf::from(db);
    let file = format!("{}.space.json", path.file_name()?.to_string_lossy());
    path.set_file_name(file);
    Some(path)
}

#[cfg(test)]
fn persist_path_from_env() -> Option<PathBuf> {
    None
}

/// Rewrite the sidecar for `inner` (tmp + rename, best-effort: any
/// I/O error leaves the in-memory store authoritative). No-op when
/// persistence is disabled. Caller holds the store lock.
fn persist_inner(inner: &Inner) {
    let Some(path) = &inner.persist_path else {
        return;
    };
    let mut spaces = serde_json::Map::new();
    for (name, st) in &inner.spaces {
        let live = serde_json::Value::Object(
            st.live
                .iter()
                .map(|(k, (v, r))| (k.clone(), json!({"value": v, "revision": r})))
                .collect(),
        );
        let dead = serde_json::Value::Object(st.dead.iter().map(|(k, r)| (k.clone(), json!(r))).collect());
        spaces.insert(
            name.clone(),
            json!({"head": st.head, "live": live, "dead": dead, "order": st.order}),
        );
    }
    let doc = json!({"version": 1, "epoch": inner.epoch, "spaces": spaces});
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let tmp = path.with_extension("space-tmp");
    if std::fs::write(&tmp, doc.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Load a sidecar written by [`persist_inner`]; `None` (fresh start)
/// on any missing/malformed/incompatible content.
fn load_persisted(path: &Path) -> Option<(String, BTreeMap<String, SpaceState>)> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    if doc["version"].as_u64() != Some(1) {
        return None;
    }
    let epoch = doc["epoch"].as_str()?.to_string();
    if epoch.is_empty() {
        return None;
    }
    let mut spaces = BTreeMap::new();
    for (name, sv) in doc["spaces"].as_object()? {
        if !valid_space_name(name) {
            return None;
        }
        let mut st = SpaceState {
            head: sv["head"].as_u64()?,
            live: BTreeMap::new(),
            dead: BTreeMap::new(),
            order: Vec::new(),
        };
        for (key, ev) in sv["live"].as_object()? {
            st.live
                .insert(key.clone(), (ev["value"].as_str()?.to_string(), ev["revision"].as_u64()?));
        }
        for (key, rev) in sv["dead"].as_object()? {
            st.dead.insert(key.clone(), rev.as_u64()?);
        }
        if let Some(order) = sv["order"].as_array() {
            st.order = order.iter().filter_map(|o| o.as_str().map(str::to_string)).collect();
        }
        for key in st.live.keys().chain(st.dead.keys()) {
            if !st.order.contains(key) {
                st.order.push(key.clone());
            }
        }
        spaces.insert(name.clone(), st);
    }
    Some((epoch, spaces))
}

/// UUIDv4 epoch. `events::stream_id` is the crate's uuidv4 generator
/// (notes section 3); `types::gen_id` produces prefixed non-UUID ids,
/// which is why it is used here only for envelope `evt_` ids.
fn new_epoch() -> String {
    crate::events::stream_id()
}

/// SSE envelope mirroring `EventBus::envelope`'s common core
/// (`id`/`created`/`type`/`data`).
fn frame(ty: &str, data: Value) -> Value {
    json!({
        "id": crate::types::gen_id("evt"),
        "created": crate::types::now_ms(),
        "type": ty,
        "data": data,
    })
}

fn change_frame(space: &str, key: &str, value: Option<&str>, revision: u64) -> Value {
    match value {
        Some(v) => frame(
            "experimental.space.updated",
            json!({"space": space, "key": key, "value": v, "revision": revision}),
        ),
        None => frame(
            "experimental.space.deleted",
            json!({"space": space, "key": key, "revision": revision}),
        ),
    }
}

/// Frame published on the space bus for one written change: exactly
/// the [`change_frame`] envelope. The protocol event schemas are
/// `additionalProperties:false` with only `id`/`created`/`type`/`data`
/// at top level (`data` is `{space,key,value,revision}` for updated,
/// `{space,key,revision}` for deleted), so bus frames must not repeat
/// bare change fields at top level — a client decoding the forwarded
/// frame would reject them. `publish_space` adds only the `space`
/// routing tag on top of this envelope.
fn bus_change_frame(space: &str, key: &str, value: Option<&str>, revision: u64) -> Value {
    change_frame(space, key, value, revision)
}

fn valid_space_name(s: &str) -> bool {
    // Space.Name: ^[A-Za-z0-9._-]{1,128}$ (ASCII, so bytes == chars).
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_key(s: &str) -> bool {
    // Space.Key: length 1..=1024.
    let n = s.chars().count();
    (1..=1024).contains(&n)
}

fn validate_write(changes: &[WriteChange]) -> Result<(), String> {
    if changes.is_empty() {
        return Err("changes must contain at least 1 change".to_string());
    }
    if changes.len() > MAX_CHANGES_PER_WRITE {
        return Err(format!("changes must contain at most {MAX_CHANGES_PER_WRITE} changes"));
    }
    let mut total: usize = 0;
    for ch in changes {
        if !valid_space_name(&ch.space) {
            return Err(format!("invalid space name: {:?}", ch.space));
        }
        if !valid_key(&ch.key) {
            return Err("key length must be 1..=1024 characters".to_string());
        }
        if let Some(v) = &ch.value {
            total += v.len();
            if total > MAX_WRITE_BYTES {
                return Err("changes values exceed 1 MiB of UTF-8 in total".to_string());
            }
        }
    }
    Ok(())
}

fn validate_spaces<'a>(spaces: &mut impl Iterator<Item = &'a str>) -> Result<(), String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut n: usize = 0;
    for s in spaces {
        n += 1;
        if n > MAX_SPACES_PER_REQUEST {
            return Err(format!("spaces must contain at most {MAX_SPACES_PER_REQUEST} spaces"));
        }
        if !valid_space_name(s) {
            return Err(format!("invalid space name: {s:?}"));
        }
        if !seen.insert(s) {
            return Err("duplicate space in spaces".to_string());
        }
    }
    if n == 0 {
        return Err("spaces must contain at least 1 space".to_string());
    }
    Ok(())
}

fn cursor_for(epoch: &str, revision: u64) -> String {
    format!("{epoch}.{revision}")
}

fn continuation_for(epoch: &str, since: u64, head: u64) -> String {
    format!("{epoch}.{since}.{head}")
}

enum Parsed {
    Delta(u64),
    Continuation { since: u64, head: u64 },
}

fn parse_cursor(cursor: &str, epoch: &str) -> Option<Parsed> {
    let rest = cursor.strip_prefix(epoch)?.strip_prefix('.')?;
    let mut parts = rest.split('.');
    let since = parse_revision(parts.next()?)?;
    match parts.next() {
        None => Some(Parsed::Delta(since)),
        Some(second) => {
            if parts.next().is_some() {
                return None;
            }
            let head = parse_revision(second)?;
            Some(Parsed::Continuation { since, head })
        }
    }
}

fn parse_revision(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v: u64 = s.parse().ok()?;
    (v <= MAX_REVISION).then_some(v)
}

/// Live rows with `since < rev <= until`, revision-ascending.
fn snapshot_rows(state: &SpaceState, since: u64, until: u64) -> Vec<PageChange> {
    let mut rows: Vec<PageChange> = state
        .live
        .iter()
        .filter(|(_, (_, rev))| *rev > since && *rev <= until)
        .map(|(k, (v, rev))| PageChange {
            key: k.clone(),
            value: Some(v.clone()),
            revision: *rev,
            deleted: false,
        })
        .collect();
    rows.sort_by_key(|c| c.revision);
    rows
}

/// Per-key latest change with `rev > since` (live entries plus
/// tombstones), revision-ascending. Each key is in exactly one map.
fn coalesced_rows(state: &SpaceState, since: u64) -> Vec<PageChange> {
    let mut rows: Vec<PageChange> = state
        .live
        .iter()
        .filter(|(_, (_, rev))| *rev > since)
        .map(|(k, (v, rev))| PageChange {
            key: k.clone(),
            value: Some(v.clone()),
            revision: *rev,
            deleted: false,
        })
        .collect();
    rows.extend(state.dead.iter().filter(|(_, rev)| **rev > since).map(|(k, rev)| PageChange {
        key: k.clone(),
        value: None,
        revision: *rev,
        deleted: true,
    }));
    rows.sort_by_key(|c| c.revision);
    rows
}

fn snapshot_page(
    epoch: &str,
    space: &str,
    state: &SpaceState,
    since: u64,
    until: u64,
    head_now: u64,
    limit: usize,
    continuation: bool,
) -> SpacePage {
    let rows = snapshot_rows(state, since, until);
    let more = rows.len() > limit;
    let taken: Vec<PageChange> = rows.into_iter().take(limit).collect();
    let revision = if more { taken.last().map_or(since, |c| c.revision) } else { until };
    let next = if more {
        match taken.last() {
            Some(c) => Some(continuation_for(epoch, c.revision, until)),
            None => Some(continuation_for(epoch, since, until)),
        }
    } else if continuation && head_now > until {
        Some(cursor_for(epoch, until))
    } else {
        None
    };
    SpacePage {
        kind: PageKind::Snapshot,
        space: space.to_string(),
        epoch: epoch.to_string(),
        revision,
        cursor: cursor_for(epoch, revision),
        next,
        changes: taken,
    }
}

fn delta_page(epoch: &str, space: &str, state: &SpaceState, since: u64, limit: usize) -> SpacePage {
    let rows = coalesced_rows(state, since);
    let more = rows.len() > limit;
    let taken: Vec<PageChange> = rows.into_iter().take(limit).collect();
    let revision = taken.last().map_or(since, |c| c.revision);
    let next = more.then(|| cursor_for(epoch, revision));
    SpacePage {
        kind: PageKind::Delta,
        space: space.to_string(),
        epoch: epoch.to_string(),
        revision,
        cursor: cursor_for(epoch, revision),
        next,
        changes: taken,
    }
}

fn build_page(epoch: &str, space: &str, state: Option<&SpaceState>, cursor: Option<&str>, limit: usize) -> SpacePage {
    let empty = SpaceState::default();
    let state = state.unwrap_or(&empty);
    let head_now = state.head;
    match cursor.and_then(|c| parse_cursor(c, epoch)) {
        Some(Parsed::Continuation { since, head }) if since <= head && since <= head_now => {
            snapshot_page(epoch, space, state, since, head.min(head_now), head_now, limit, true)
        }
        Some(Parsed::Delta(since)) if since <= head_now => delta_page(epoch, space, state, since, limit),
        _ => snapshot_page(epoch, space, state, 0, head_now, head_now, limit, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(key: &str, value: &str) -> (String, Option<String>) {
        (key.to_string(), Some(value.to_string()))
    }

    fn del(key: &str) -> (String, Option<String>) {
        (key.to_string(), None)
    }

    fn entry_keys(page: &Value) -> Vec<&str> {
        page["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .map(|e| e["key"].as_str().expect("key"))
            .collect()
    }

    fn sorted_keys(v: &Value) -> Vec<&str> {
        let mut ks: Vec<&str> = v.as_object().expect("object").keys().map(String::as_str).collect();
        ks.sort_unstable();
        ks
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<Value>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(v) = rx.try_recv() {
            out.push(v);
        }
        out
    }

    #[test]
    fn write_response_is_spec_shape_in_first_appearance_order() {
        let store = SpaceStore::new();
        let resp = store
            .write_batch(&[
                WriteChange::new("s2", "a", Some("1".into())),
                WriteChange::new("s1", "b", Some("2".into())),
                WriteChange::new("s2", "c", Some("3".into())),
            ])
            .expect("write ok");
        assert_eq!(sorted_keys(&resp), ["spaces"]);
        let spaces = resp["spaces"].as_array().expect("spaces array");
        assert_eq!(spaces.len(), 2);
        assert_eq!(sorted_keys(&spaces[0]), ["cursor", "revision", "space"]);
        assert_eq!(spaces[0]["space"], "s2");
        assert_eq!(spaces[0]["revision"], 2);
        assert_eq!(spaces[0]["cursor"], format!("{}.2", store.epoch()));
        assert_eq!(spaces[1]["space"], "s1");
        assert_eq!(spaces[1]["revision"], 1);
    }

    #[test]
    fn write_then_sync_cursor_continuation_snapshot_and_delta() {
        let store = SpaceStore::new();
        let resp = store
            .write("s", vec![set("a", "1"), set("b", "2"), set("c", "3")])
            .expect("write ok");
        assert_eq!(resp["spaces"][0]["revision"], 3);
        let epoch = store.epoch();

        // Snapshot page 1 of 2 (limit 2): entries a,b, next continues.
        let p1 = store.sync("s", None, 2).expect("sync ok");
        assert_eq!(p1["type"], "snapshot");
        assert_eq!(
            sorted_keys(&p1),
            ["cursor", "entries", "epoch", "next", "revision", "space", "type"]
        );
        assert_eq!(entry_keys(&p1), ["a", "b"]);
        assert_eq!(p1["revision"], 2);
        assert_eq!(p1["epoch"], epoch);
        assert_eq!(p1["cursor"], format!("{epoch}.2"));
        let next = p1["next"].as_str().expect("next cursor").to_string();
        assert_eq!(next, format!("{epoch}.2.3"));

        // Snapshot page 2 via the continuation cursor.
        let p2 = store.sync("s", Some(next), 10).expect("sync ok");
        assert_eq!(p2["type"], "snapshot");
        assert_eq!(entry_keys(&p2), ["c"]);
        assert_eq!(p2["revision"], 3);
        assert_eq!(p2["cursor"], format!("{epoch}.3"));
        assert!(p2.get("next").is_none());

        // Delta paging: cursor .0 with limit 2, then follow `next`.
        store.write("s", vec![set("d", "4")]).expect("write ok");
        let d1 = store.sync("s", Some(format!("{epoch}.0")), 2).expect("sync ok");
        assert_eq!(d1["type"], "delta");
        assert_eq!(entry_keys(&d1), ["a", "b"]);
        assert_eq!(d1["deleted"], json!([]));
        let dnext = d1["next"].as_str().expect("delta next").to_string();
        assert_eq!(dnext, format!("{epoch}.2"));
        let d2 = store.sync("s", Some(dnext), 10).expect("sync ok");
        assert_eq!(d2["type"], "delta");
        assert_eq!(entry_keys(&d2), ["c", "d"]);
        assert_eq!(d2["revision"], 4);
        assert!(d2.get("next").is_none());
    }

    #[test]
    fn delete_tombstone_and_noop_delete_takes_no_revision() {
        let store = SpaceStore::new();
        store.write("s", vec![set("a", "1")]).expect("write ok");
        // Deleting an unset key: no revision, head stays 1.
        let resp = store.write("s", vec![del("never-set")]).expect("write ok");
        assert_eq!(resp["spaces"][0]["revision"], 1);
        // Deleting a live key takes revision 2 (tombstone).
        let resp = store.write("s", vec![del("a")]).expect("write ok");
        assert_eq!(resp["spaces"][0]["revision"], 2);
        // Deleting it again is a no-op.
        let resp = store.write("s", vec![del("a")]).expect("write ok");
        assert_eq!(resp["spaces"][0]["revision"], 2);
        assert_eq!(store.head("s"), 2);

        let epoch = store.epoch();
        let snap = store.sync("s", None, 10).expect("sync ok");
        assert_eq!(snap["type"], "snapshot");
        assert_eq!(entry_keys(&snap), Vec::<&str>::new());
        assert_eq!(snap["revision"], 2);

        let delta = store.sync("s", Some(format!("{epoch}.0")), 10).expect("sync ok");
        assert_eq!(delta["type"], "delta");
        assert_eq!(delta["deleted"], json!(["a"]));
        assert_eq!(entry_keys(&delta), Vec::<&str>::new());
    }

    #[test]
    fn reset_changes_epoch_and_invalidates_old_cursor() {
        let store = SpaceStore::new();
        store.write("s", vec![set("a", "1")]).expect("write ok");
        let old_epoch = store.epoch();
        let old_cursor = format!("{old_epoch}.1");
        assert_eq!(store.cursor("s"), old_cursor);

        let (stream_id, mut rx) = store.attach();
        assert_eq!(stream_id.len(), 36);

        let new_epoch = store.reset();
        assert_ne!(new_epoch, old_epoch);
        assert_eq!(store.epoch(), new_epoch);
        // Data and revisions survive the reset.
        assert_eq!(store.head("s"), 1);

        // Sync with the pre-reset cursor snapshots under the new epoch.
        let page = store.sync("s", Some(old_cursor.clone()), 10).expect("sync ok");
        assert_eq!(page["type"], "snapshot");
        assert_eq!(page["epoch"], new_epoch);
        assert_eq!(entry_keys(&page), ["a"]);
        assert_eq!(page["cursor"], format!("{new_epoch}.1"));

        // Subscribe with the pre-reset cursor resyncs instead of replaying.
        store
            .subscribe(
                &stream_id,
                &[SubscribeRequest {
                    space: "s".into(),
                    cursor: old_cursor,
                }],
            )
            .expect("subscribe ok");
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "experimental.space.resync");
        assert_eq!(frames[0]["data"], json!({"space": "s"}));
    }

    #[test]
    fn snapshot_entries_are_revision_ascending_not_key_order() {
        let store = SpaceStore::new();
        store
            .write("s", vec![set("y", "1"), set("z", "2"), set("b", "3"), set("c", "4")])
            .expect("write ok");
        let snap = store.sync("s", None, 10).expect("sync ok");
        // Key order would be b,c,y,z; revision order is y,z,b,c.
        assert_eq!(entry_keys(&snap), ["y", "z", "b", "c"]);
        // Re-setting y moves it to the end (its last-set revision).
        store.write("s", vec![set("y", "5")]).expect("write ok");
        let snap = store.sync("s", None, 10).expect("sync ok");
        assert_eq!(entry_keys(&snap), ["z", "b", "c", "y"]);
        assert_eq!(snap["entries"][3]["value"], "5");
    }

    #[test]
    fn oversize_write_is_rejected_atomically() {
        let store = SpaceStore::new();
        let big = "x".repeat(MAX_WRITE_BYTES + 1);
        let err = store
            .write_batch(&[
                WriteChange::new("s1", "ok", Some("v".into())),
                WriteChange::new("s2", "big", Some(big)),
            ])
            .expect_err("over 1 MiB must fail");
        assert!(err.contains("1 MiB"), "error names the limit: {err}");
        // Neither space committed anything.
        assert_eq!(store.head("s1"), 0);
        assert_eq!(store.head("s2"), 0);
        let snap = store.sync("s1", None, 10).expect("sync ok");
        assert_eq!(snap["revision"], 0);
        assert_eq!(entry_keys(&snap), Vec::<&str>::new());

        // Exactly 1 MiB of values is allowed.
        let exact = "y".repeat(MAX_WRITE_BYTES);
        let resp = store.write("s1", vec![("k".to_string(), Some(exact))]).expect("exactly 1 MiB ok");
        assert_eq!(resp["spaces"][0]["revision"], 1);
    }

    #[test]
    fn subscribe_catchup_coalesces_then_streams_live() {
        let store = SpaceStore::new();
        let (stream_id, mut rx) = store.attach();
        store.write("s", vec![set("a", "1"), set("a", "2")]).expect("write ok");

        // Unknown stream: rejected before any delivery state changes.
        let err = store
            .subscribe(
                "nope",
                &[SubscribeRequest {
                    space: "s".into(),
                    cursor: store.cursor("s"),
                }],
            )
            .expect_err("unknown stream must fail");
        assert_eq!(err, STREAM_NOT_FOUND);

        // Catch-up since .0 coalesces a=1,a=2 into one frame at rev 2.
        let epoch = store.epoch();
        store
            .subscribe(
                &stream_id,
                &[SubscribeRequest {
                    space: "s".into(),
                    cursor: format!("{epoch}.0"),
                }],
            )
            .expect("subscribe ok");
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "experimental.space.updated");
        assert_eq!(frames[0]["data"], json!({"space": "s", "key": "a", "value": "2", "revision": 2}));

        // Live changes stream per change, in revision order.
        store.write("s", vec![set("b", "3"), del("a")]).expect("write ok");
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["data"], json!({"space": "s", "key": "b", "value": "3", "revision": 3}));
        assert_eq!(frames[1]["type"], "experimental.space.deleted");
        assert_eq!(frames[1]["data"], json!({"space": "s", "key": "a", "revision": 4}));

        // After unsubscribe, further writes deliver nothing.
        store.unsubscribe(&stream_id, &["s".to_string()]).expect("unsubscribe ok");
        store.write("s", vec![set("c", "4")]).expect("write ok");
        assert!(drain(&mut rx).is_empty());

        // Detach removes the registration entirely.
        assert!(store.detach(&stream_id));
        assert!(!store.detach(&stream_id));
    }

    #[test]
    fn sync_spaces_validates_and_preserves_request_order() {
        let store = SpaceStore::new();
        store.write("b-space", vec![set("k", "v")]).expect("write ok");
        let resp = store
            .sync_spaces(&[
                SyncRequest {
                    space: "a-space".into(),
                    cursor: None,
                },
                SyncRequest {
                    space: "b-space".into(),
                    cursor: None,
                },
            ])
            .expect("sync ok");
        let pages = resp["pages"].as_array().expect("pages array");
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0]["space"], "a-space");
        assert_eq!(pages[0]["revision"], 0);
        assert_eq!(pages[1]["space"], "b-space");
        assert_eq!(entry_keys(&pages[1]), ["k"]);

        let dup = store.sync_spaces(&[
            SyncRequest {
                space: "x".into(),
                cursor: None,
            },
            SyncRequest {
                space: "x".into(),
                cursor: None,
            },
        ]);
        assert!(dup.is_err(), "duplicate spaces must fail");
        assert!(store.sync_spaces(&[]).is_err(), "empty spaces must fail");
    }

    #[test]
    fn write_publishes_change_frames_to_bus_subscriber() {
        let store = SpaceStore::new();
        let bus = crate::events::SpaceBus::new();
        let mut rx = bus.subscribe_space();
        store.set_bus(bus);

        store.write("s", vec![set("a", "1")]).expect("write ok");
        let ev = rx.try_recv().expect("bus received set frame");
        // Exact client envelope (protocol schemas: only
        // id/created/type/data, plus the `space` routing tag added by
        // publish_space) — no bare change fields at top level.
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "space", "type"]);
        assert_eq!(ev["space"], "s");
        assert!(ev["created"].is_number());
        assert_eq!(ev["type"], "experimental.space.updated");
        assert_eq!(ev["data"], json!({"space": "s", "key": "a", "value": "1", "revision": 1}));

        store.write("s", vec![del("a")]).expect("delete ok");
        let ev = rx.try_recv().expect("bus received delete frame");
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "space", "type"]);
        assert_eq!(ev["space"], "s");
        assert_eq!(ev["type"], "experimental.space.deleted");
        assert_eq!(ev["data"], json!({"space": "s", "key": "a", "revision": 2}));

        // A no-op delete takes no revision and publishes nothing.
        store.write("s", vec![del("a")]).expect("noop delete ok");
        assert!(rx.try_recv().is_err(), "no frame for a no-op delete");
    }

    #[test]
    fn reset_publishes_resync_per_known_space_to_bus_subscriber() {
        let store = SpaceStore::new();
        let bus = crate::events::SpaceBus::new();
        let mut rx = bus.subscribe_space();
        store.set_bus(bus);
        store.write("s", vec![set("a", "1")]).expect("write ok");
        rx.try_recv().expect("bus received set frame");

        store.reset();
        let ev = rx.try_recv().expect("bus received resync frame");
        assert_eq!(ev["space"], "s");
        assert_eq!(ev["type"], "experimental.space.resync");
        assert_eq!(ev["data"], json!({"space": "s"}));
        assert!(rx.try_recv().is_err(), "exactly one resync frame");
    }

    #[tokio::test]
    async fn attach_bus_stream_forwards_bus_frames_to_stream_receiver() {
        let store = SpaceStore::new();
        let bus = crate::events::SpaceBus::new();
        store.set_bus(bus.clone());
        let (stream_id, mut rx) = store.attach_bus_stream(&bus);

        store.write("s", vec![set("a", "1")]).expect("write ok");
        let ev = rx.recv().await.expect("forwarded bus frame");
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "space", "type"]);
        assert_eq!(ev["space"], "s");
        assert_eq!(ev["type"], "experimental.space.updated");
        assert_eq!(ev["data"], json!({"space": "s", "key": "a", "value": "1", "revision": 1}));

        assert!(store.detach(&stream_id));
        assert!(!store.detach(&stream_id));
    }

    #[test]
    fn sync_with_unknown_foreign_epoch_cursor_snapshots() {
        let store = SpaceStore::new();
        store.write("s", vec![set("a", "1"), set("b", "2")]).expect("write ok");
        let epoch = store.epoch();
        // Foreign epoch (another database's cursor), garbage, and a
        // current-epoch cursor past the head all snapshot — never an
        // error and never a delta against the wrong epoch.
        for cursor in [
            "00000000-0000-4000-8000-000000000000.1".to_string(),
            "00000000-0000-4000-8000-000000000000.1.2".to_string(),
            "not-a-cursor".to_string(),
            String::new(),
            format!("{epoch}.999"),
            format!("{epoch}.999.1000"),
        ] {
            let page = store.sync_spaces(&[SyncRequest {
                space: "s".into(),
                cursor: Some(cursor.clone()),
            }]);
            let page = page.expect("foreign cursor must sync, not error");
            let page = &page["pages"][0];
            assert_eq!(page["type"], "snapshot", "cursor {cursor:?}");
            assert_eq!(page["epoch"], epoch, "cursor {cursor:?}");
            assert_eq!(entry_keys(page), ["a", "b"], "cursor {cursor:?}");
            assert_eq!(page["cursor"], format!("{epoch}.2"), "cursor {cursor:?}");
        }
    }

    #[tokio::test]
    async fn subscribe_catchup_is_direct_and_bus_live_arrives_once() {
        // Direct-attached stream (the /api/event wiring): catch-up
        // since .0 lands on the stream's own channel synchronously
        // during subscribe — try_recv right after, with no await in
        // between, can only see it if it went via the direct tx.
        let store = SpaceStore::new();
        let bus = crate::events::SpaceBus::new();
        store.set_bus(bus);
        let (stream_id, mut rx) = store.attach();
        store.write("s", vec![set("a", "1")]).expect("write ok");
        let epoch = store.epoch();
        store
            .subscribe(
                &stream_id,
                &[SubscribeRequest {
                    space: "s".into(),
                    cursor: format!("{epoch}.0"),
                }],
            )
            .expect("subscribe ok");
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "experimental.space.updated");
        assert_eq!(frames[0]["data"], json!({"space": "s", "key": "a", "value": "1", "revision": 1}));

        // Bus-attached stream: subscribing first (no catch-up owed),
        // each live write must arrive exactly once via the bus, in
        // order — the frame after `a` must be `b`, not a duplicate.
        let store = SpaceStore::new();
        let bus = crate::events::SpaceBus::new();
        store.set_bus(bus.clone());
        let (stream_id, mut rx) = store.attach_bus_stream(&bus);
        let epoch = store.epoch();
        store
            .subscribe(
                &stream_id,
                &[SubscribeRequest {
                    space: "s".into(),
                    cursor: format!("{epoch}.0"),
                }],
            )
            .expect("subscribe ok");
        store.write("s", vec![set("a", "1")]).expect("write ok");
        let ev = rx.recv().await.expect("live bus frame");
        assert_eq!(ev["data"], json!({"space": "s", "key": "a", "value": "1", "revision": 1}));
        store.write("s", vec![set("b", "2")]).expect("write ok");
        let ev = rx.recv().await.expect("next live bus frame");
        assert_eq!(ev["data"], json!({"space": "s", "key": "b", "value": "2", "revision": 2}));
    }

    #[test]
    fn persist_path_roundtrip_preserves_epoch_heads_and_tombstones_across_restart() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("opencode-space-persist-{}-{nanos}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let epoch = {
            let store = SpaceStore::with_persist_path(Some(path.clone()));
            store.write("s", vec![set("a", "1"), set("b", "2")]).expect("write ok");
            store.write("s", vec![del("a")]).expect("delete ok");
            store.epoch()
        };
        // "Restart": same sidecar, same epoch/heads, tombstone intact.
        let store = SpaceStore::with_persist_path(Some(path.clone()));
        assert_eq!(store.epoch(), epoch);
        assert_eq!(store.head("s"), 3);
        let snap = store.sync("s", None, 10).expect("sync ok");
        assert_eq!(snap["type"], "snapshot");
        assert_eq!(entry_keys(&snap), ["b"]);
        let delta = store.sync("s", Some(format!("{epoch}.0")), 10).expect("sync ok");
        assert_eq!(delta["type"], "delta");
        assert_eq!(delta["deleted"], json!(["a"]));
        // Revisions continue where the previous incarnation stopped.
        let resp = store.write("s", vec![set("c", "3")]).expect("write after restart");
        assert_eq!(resp["spaces"][0]["revision"], 4);
        // A reset persists too: the next incarnation snapshots under
        // the new epoch for cursors from the old one.
        let new_epoch = store.reset();
        drop(store);
        let store = SpaceStore::with_persist_path(Some(path.clone()));
        assert_eq!(store.epoch(), new_epoch);
        let snap = store.sync("s", Some(format!("{epoch}.4")), 10).expect("sync ok");
        assert_eq!(snap["type"], "snapshot");
        assert_eq!(snap["epoch"], new_epoch);
        assert_eq!(entry_keys(&snap), ["b", "c"]);
        let _ = std::fs::remove_file(&path);
    }
}

impl SpaceStore {
    /// Single-space sync: delegate to [`Self::sync_spaces`] with one
    /// request and unwrap its sole `pages[0]` (a spec `Space.Page`).
    /// `limit` caps rows (entries + deletions) in the page: when the
    /// `sync_spaces` page fits, it is returned as-is; otherwise the
    /// request is re-paged via [`Self::sync`] so `revision`/`cursor`/
    /// `next` stay correct for the truncated page (a delta's entries
    /// and deletions interleave by revision, so they cannot simply be
    /// sliced apart). The page is also bounded by
    /// [`SYNC_ROW_BUDGET`], as in `sync_spaces`.
    pub fn sync_one(&self, space: &str, cursor: Option<String>, limit: usize) -> Result<Value, String> {
        let result = self.sync_spaces(&[SyncRequest {
            space: space.to_string(),
            cursor: cursor.clone(),
        }])?;
        let page = result["pages"][0].clone();
        let rows = page["entries"].as_array().map_or(0, Vec::len) + page["deleted"].as_array().map_or(0, Vec::len);
        if rows <= limit { Ok(page) } else { self.sync(space, cursor, limit) }
    }

    /// Single-change write: delegate to [`Self::write`] with one
    /// change (`value: None` deletes). Returns the same spec body
    /// `{"spaces":[{"space","revision","cursor"}]}` as `write`.
    pub fn write_one(&self, space: &str, key: &str, value: Option<String>) -> Result<Value, String> {
        self.write(space, vec![(key.to_string(), value)])
    }
}

#[cfg(test)]
mod sync_one_write_one_tests {
    use super::*;

    fn entry_keys(page: &Value) -> Vec<&str> {
        page["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .map(|e| e["key"].as_str().expect("key"))
            .collect()
    }

    #[test]
    fn write_one_set_returns_spec_shape_and_sync_one_reads_it_back() {
        let store = SpaceStore::new();
        let epoch = store.epoch();
        let resp = store.write_one("s", "a", Some("1".into())).expect("write_one ok");
        assert_eq!(
            resp["spaces"][0],
            json!({"space": "s", "revision": 1, "cursor": format!("{epoch}.1")})
        );
        store.write_one("s", "b", Some("2".into())).expect("write_one ok");
        store.write_one("s", "c", Some("3".into())).expect("write_one ok");

        let snap = store.sync_one("s", None, 10).expect("sync_one ok");
        assert_eq!(snap["type"], "snapshot");
        assert_eq!(snap["space"], "s");
        assert_eq!(snap["epoch"], epoch);
        assert_eq!(snap["revision"], 3);
        assert_eq!(snap["cursor"], format!("{epoch}.3"));
        assert_eq!(entry_keys(&snap), ["a", "b", "c"]);
        assert_eq!(snap["entries"][1]["value"], "2");
        assert!(snap.get("next").is_none());
        assert!(snap.get("deleted").is_none(), "snapshots carry no deleted");
    }

    #[test]
    fn sync_one_limit_paging_snapshot_continuation_and_delta() {
        let store = SpaceStore::new();
        for (key, value) in [("a", "1"), ("b", "2"), ("c", "3")] {
            store.write_one("s", key, Some(value.into())).expect("write_one ok");
        }
        let epoch = store.epoch();

        // limit caps the page; `next` continues the snapshot.
        let p1 = store.sync_one("s", None, 2).expect("sync_one ok");
        assert_eq!(p1["type"], "snapshot");
        assert_eq!(entry_keys(&p1), ["a", "b"]);
        assert_eq!(p1["revision"], 2);
        assert_eq!(p1["cursor"], format!("{epoch}.2"));
        assert_eq!(p1["next"], format!("{epoch}.2.3"));
        let p2 = store.sync_one("s", Some(format!("{epoch}.2.3")), 10).expect("sync_one ok");
        assert_eq!(p2["type"], "snapshot");
        assert_eq!(entry_keys(&p2), ["c"]);
        assert_eq!(p2["revision"], 3);
        assert!(p2.get("next").is_none());

        // limit 0: empty page whose `next` re-issues from the start.
        let p0 = store.sync_one("s", None, 0).expect("sync_one ok");
        assert_eq!(entry_keys(&p0), Vec::<&str>::new());
        assert_eq!(p0["next"], format!("{epoch}.0.3"));
        let rest = store
            .sync_one("s", p0["next"].as_str().map(str::to_string), 10)
            .expect("sync_one ok");
        assert_eq!(entry_keys(&rest), ["a", "b", "c"]);

        // Delta from a cursor at the head's predecessor.
        store.write_one("s", "d", Some("4".into())).expect("write_one ok");
        let delta = store.sync_one("s", Some(format!("{epoch}.3")), 10).expect("sync_one ok");
        assert_eq!(delta["type"], "delta");
        assert_eq!(entry_keys(&delta), ["d"]);
        assert_eq!(delta["deleted"], json!([]));
        assert_eq!(delta["revision"], 4);
    }

    #[test]
    fn write_one_delete_noop_and_errors_change_no_revisions() {
        let store = SpaceStore::new();
        let epoch = store.epoch();
        store.write_one("s", "a", Some("1".into())).expect("set ok");
        store.write_one("s", "a", Some("2".into())).expect("overwrite ok");
        let resp = store.write_one("s", "a", None).expect("delete ok");
        assert_eq!(resp["spaces"][0]["revision"], 3);
        // No-op delete of an already-deleted key takes no revision.
        let resp = store.write_one("s", "a", None).expect("noop delete ok");
        assert_eq!(resp["spaces"][0]["revision"], 3);
        assert_eq!(store.head("s"), 3);

        let delta = store.sync_one("s", Some(format!("{epoch}.0")), 10).expect("sync_one ok");
        assert_eq!(delta["type"], "delta");
        assert_eq!(delta["deleted"], json!(["a"]));
        assert_eq!(entry_keys(&delta), Vec::<&str>::new());

        // Invalid inputs fail via the underlying write validation and
        // commit nothing.
        assert!(store.write_one("s", "", Some("v".into())).is_err(), "empty key must fail");
        assert!(store.write_one("bad space!", "k", Some("v".into())).is_err(), "bad space must fail");
        let big = "x".repeat(MAX_WRITE_BYTES + 1);
        assert!(store.write_one("s", "big", Some(big)).is_err(), "over-size must fail");
        assert_eq!(store.head("s"), 3);
    }

    #[test]
    fn sync_one_empty_space_foreign_cursor_and_invalid_space() {
        let store = SpaceStore::new();
        let epoch = store.epoch();
        let snap = store.sync_one("never-written", None, 10).expect("sync_one ok");
        assert_eq!(snap["type"], "snapshot");
        assert_eq!(snap["space"], "never-written");
        assert_eq!(snap["revision"], 0);
        assert_eq!(snap["cursor"], format!("{epoch}.0"));
        assert_eq!(entry_keys(&snap), Vec::<&str>::new());

        store.write_one("s", "a", Some("1".into())).expect("write_one ok");
        let snap = store
            .sync_one("s", Some("00000000-0000-4000-8000-000000000000.1".into()), 10)
            .expect("foreign cursor must snapshot, not error");
        assert_eq!(snap["type"], "snapshot");
        assert_eq!(snap["epoch"], epoch);
        assert_eq!(entry_keys(&snap), ["a"]);

        assert!(store.sync_one("bad space!", None, 10).is_err(), "bad space must fail");
    }
}
