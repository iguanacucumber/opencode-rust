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
/// Tombstones a space keeps once its purge check runs (upstream
/// `SpaceRows.TombstoneLimit`).
pub const TOMBSTONE_LIMIT: usize = 10_000;
/// Tombstone-creating deletes in a space between two purge checks
/// (upstream `SpaceStore.PurgeInterval`); a space with no check yet
/// this process is checked on its next tombstone-creating delete.
pub const PURGE_INTERVAL: usize = 64;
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
    /// Highest purged tombstone revision (upstream `SpaceRows.floor`):
    /// a delta needs a cursor at or above it. Persisted; 0 before any
    /// purge.
    floor: u64,
    /// Tombstone-creating deletes since this space's last purge
    /// check; `None` until the first check this process, so a
    /// restarted store checks on its next tombstone-creating delete
    /// (upstream's per-process deletes map). Never persisted.
    deletes_since_check: Option<usize>,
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

/// Drop stream registrations whose receiver is gone (the client
/// disconnected but the SSE `StreamGuard` detach has not run yet, or
/// raced this call): such a sender reports closed, so the stream is
/// [`STREAM_NOT_FOUND`], not live, even though its entry lingers.
fn prune_closed_streams(streams: &mut HashMap<String, Attached>) {
    streams.retain(|_, att| !att.tx.is_closed());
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

        // Purge checks (upstream `tombstoned`), after the commit and
        // before delivery: group this batch's tombstone-creating
        // writes per space, so a purge that raises a floor is in
        // effect before any reader observes this batch.
        let mut tombstone_counts: HashMap<String, usize> = HashMap::new();
        for w in &written {
            if w.value.is_none() {
                *tombstone_counts.entry(w.space.clone()).or_default() += 1;
            }
        }
        for space in &space_order {
            if let Some(count) = tombstone_counts.get(space) {
                if let Some(st) = inner.spaces.get_mut(space) {
                    tombstone_check(st, *count);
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
    /// or below the space's floor, or the row does not fit the
    /// shared 500-row budget. Sets each
    /// space's covered revision so later writes stream live.
    /// Re-subscribing a space replaces its covered revision. A
    /// stream whose receiver was dropped (client gone) fails with
    /// [`STREAM_NOT_FOUND`] even if its detach has not run yet;
    /// dead registrations are pruned here.
    pub fn subscribe(&self, stream: &str, spaces: &[SubscribeRequest]) -> Result<(), String> {
        let mut it = spaces.iter().map(|r| r.space.as_str());
        validate_spaces(&mut it)?;
        let mut inner = self.lock_inner();
        // A registered stream whose receiver was dropped (client
        // gone, detach lagging/raced) is closed, not subscribable.
        prune_closed_streams(&mut inner.streams);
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
            let floor_now = state.map_or(0, |s| s.floor);
            let since = match parse_cursor(&req.cursor, &epoch) {
                Some(Parsed::Delta(since)) if since <= head_now && since >= floor_now => Some(since),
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
        prune_closed_streams(&mut inner.streams);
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
            json!({"head": st.head, "live": live, "dead": dead, "order": st.order, "floor": st.floor}),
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
            // Sidecars written before floors existed load as 0.
            floor: sv["floor"].as_u64().unwrap_or(0),
            deletes_since_check: None,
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
/// (`id`/`created`/`type`/`data`). The id comes from the bus's
/// monotonic generator (not random `gen_id`) so the SSE merge can
/// order space frames against bus frames by generation sequence.
fn frame(ty: &str, data: Value) -> Value {
    json!({
        "id": crate::events::next_event_id(),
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
    // Space.Key: length 1..=1024. Upstream validates the JS string
    // length (UTF-16 code units), so count those, not Unicode
    // scalar values: an astral character counts 2.
    let n = s.encode_utf16().count();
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

/// Purge the space's oldest tombstones past [`TOMBSTONE_LIMIT`] and
/// raise its floor to the highest one purged (upstream
/// `SpaceRows.purge`). The newest tombstones stay, so the space's
/// highest revision does not move.
fn purge_tombstones(state: &mut SpaceState) {
    let stored = state.dead.len();
    if stored <= TOMBSTONE_LIMIT {
        return;
    }
    let mut revisions: Vec<u64> = state.dead.values().copied().collect();
    revisions.sort_unstable();
    let purged = revisions[stored - TOMBSTONE_LIMIT - 1];
    state.dead.retain(|_, rev| *rev > purged);
    state.floor = state.floor.max(purged);
}

/// One purge check for `count` tombstone-creating deletes in a
/// space (upstream `tombstoned`): the first check this process
/// runs on the next such delete, then one per [`PURGE_INTERVAL`].
fn tombstone_check(state: &mut SpaceState, count: usize) {
    if count == 0 {
        return;
    }
    let since = state.deletes_since_check.unwrap_or(PURGE_INTERVAL - 1) + count;
    if since < PURGE_INTERVAL {
        state.deletes_since_check = Some(since);
        return;
    }
    purge_tombstones(state);
    state.deletes_since_check = Some(0);
}

fn build_page(epoch: &str, space: &str, state: Option<&SpaceState>, cursor: Option<&str>, limit: usize) -> SpacePage {
    let empty = SpaceState::default();
    let state = state.unwrap_or(&empty);
    let head_now = state.head;
    match cursor.and_then(|c| parse_cursor(c, epoch)) {
        Some(Parsed::Continuation { since, head }) if since <= head && since <= head_now => {
            snapshot_page(epoch, space, state, since, head.min(head_now), head_now, limit, true)
        }
        // A delta cursor below the floor can no longer report every
        // deletion after it (the oldest were purged), so it falls
        // through to the snapshot arm like any unusable cursor.
        Some(Parsed::Delta(since)) if since <= head_now && since >= state.floor => delta_page(epoch, space, state, since, limit),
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
    fn subscribe_to_stream_with_dropped_receiver_is_stream_not_found() {
        let store = SpaceStore::new();
        let cursor = store.cursor("s");
        let (stream_id, rx) = store.attach();
        // Receiver gone (client disconnected) but detach never ran:
        // the lingering registration alone must not make the stream
        // subscribable — sender liveness decides.
        drop(rx);
        let err = store
            .subscribe(
                &stream_id,
                &[SubscribeRequest {
                    space: "s".into(),
                    cursor: cursor.clone(),
                }],
            )
            .expect_err("closed stream must fail subscribe");
        assert_eq!(err, STREAM_NOT_FOUND);
        // The dead entry was pruned, not merely rejected once.
        assert!(!store.detach(&stream_id));
        let err = store
            .unsubscribe(&stream_id, &["s".to_string()])
            .expect_err("pruned stream must fail unsubscribe");
        assert_eq!(err, STREAM_NOT_FOUND);

        // A live stream is unaffected by pruning dead ones.
        let (live_id, mut live_rx) = store.attach();
        store
            .subscribe(&live_id, &[SubscribeRequest { space: "s".into(), cursor }])
            .expect("live stream still subscribes");
        assert!(drain(&mut live_rx).is_empty());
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

// --- Pure HTTP handler helper (Round10 space 405 fix) ---
//
// Why 405: the generated client and the OpenAPI spec call every
// space op with POST (`POST /api/experimental/space/{write,sync,
// subscribe,unsubscribe,reset}`; upstream
// `packages/client/src/promise/generated/client.ts` space methods,
// `packages/protocol/src/groups/space.ts`). In the R5 baseline log
// (`space.log`) no such route was registered at all, so the first
// space call in each test (`write` in "syncs a space … across a
// restart", `sync` in "two clients follow …") fell through to the
// GET-only fallback in `main.rs` and Axum answered 405; the client
// declares only 400/401, so 405 surfaced as
// `ClientError UnexpectedStatus`. `routes_misc.rs` now registers the
// five POST routes, but they remain POST-only: any GET-sync /
// DELETE-unsubscribe / watch-style caller still gets that same 405.
// [`handle_space_request`] is the single any-method entry point the
// router should register instead (or in addition), so a method
// mismatch inside the space prefix can never 405 again for a
// covered op. Canonical spec methods keep their exact spec
// status/body; GET sync/subscribe, DELETE unsubscribe and the
// non-spec `watch` op are documented aliases resolved from the
// query string when no body carries the parameters.

/// One space operation named by the last path segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpaceOp {
    Write,
    Sync,
    Subscribe,
    Unsubscribe,
    Reset,
    Watch,
}

impl SpaceOp {
    fn name(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Sync => "sync",
            Self::Subscribe => "subscribe",
            Self::Unsubscribe => "unsubscribe",
            Self::Reset => "reset",
            Self::Watch => "watch",
        }
    }
}

/// Pure HTTP handler for every `experimental.space.*` op: maps
/// `(method, path, query, body)` onto [`SpaceStore`] and returns
/// the exact spec status and body (`InvalidRequestErrorEncoded`
/// `{_tag,message,kind?,field?}` on 400). No auth, routing, or
/// SSE-stream concerns live here — the caller keeps its auth
/// layer in front and frames any stream itself.
///
/// `path_segments` may be the full split path
/// (`["api","experimental","space","sync"]`), the tail after the
/// prefix (`["space","sync"]`), just the op (`["sync"]`, e.g. an
/// Axum `Path<String>` capture), or op-plus-space in either order
/// (`["sync","app"]`, `["app","watch"]`); the space hint is used
/// only when neither body nor query names a space. Returns `None`
/// when the segments name no space op (unknown op, bare prefix,
/// non-space path, empty), so the caller can fall through to its
/// normal 404 handling — never a 405.
///
/// Method mapping (spec = OpenAPI `experimental.space.*`):
///
/// | op | spec method | also accepted | success |
/// |---|---|---|---|
/// | `write` | POST body `{changes}` | — | 200 `{spaces:[…]}` |
/// | `sync` | POST body `{spaces}` | GET (query/body) | 200 `{pages:[…]}` |
/// | `subscribe` | POST body `{stream,spaces}` | GET (query/body) | 204 (empty, see below) |
/// | `unsubscribe` | POST body `{stream,spaces}` | DELETE (query/body) | 204 (empty) |
/// | `reset` | POST | — | 204 (empty) |
/// | `watch` (non-spec) | — | GET/POST | 200 `{pages:[…]}`, or 204 when `stream` is given (= subscribe) |
///
/// Any other method on a known op yields 405 with an
/// `InvalidRequestError` body. Query parameters recognised for the
/// aliases: `space` (repeatable; a `cursor` binds to the preceding
/// `space`, a lone `cursor` binds to every cursor-less space),
/// `spaces` (comma-separated shortcut), `cursor`, `stream`.
/// Body `spaces` entries may be `{space,cursor?}` objects (spec)
/// or bare name strings (lenient); `unsubscribe` body entries may
/// also be `{space}` objects (lenient, as the old route handler
/// allowed). Error details mirror upstream `handlers/space.ts`:
/// duplicate spaces → `{field:"spaces"}`,
/// `message:"Each space may appear only once"`; oversize write →
/// `{field:"changes"}`, `message:"Values exceed 1 MiB of UTF-8 in
/// total"`; unknown stream → `{kind:"stream_not_found",
/// field:"stream"}`, `message:"No open event stream has this ID"`.
/// Subscribe requires a cursor per space (400 `{field:"spaces"}`),
/// and a write change requires `value` present (string or null).
///
/// For 204 results the returned `Value` is a `json!({})`
/// placeholder: the caller MUST emit an empty body with status
/// 204 (the generated client declares `empty:true`).
///
/// Wiring sketch for the router owner (in `routes_misc.rs`, where
/// the POST-only handlers live; not done here — this module owns
/// only `src/space.rs`):
///
/// ```text
/// async fn space_any(State(s), Path(op), RawQuery(raw), method, body: Bytes)
///   -> Response {
///     let parsed = serde_json::from_slice::<Value>(&body).ok();
///     let query = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
///     let segs = ["api", "experimental", "space", op.as_str()];
///     match space::handle_space_request(&s.space_store, method.as_str(),
///                                        &segs, &query, parsed.as_ref()) {
///       Some((204, _)) => StatusCode::NO_CONTENT.into_response(),
///       Some((code, v)) => (StatusCode::from_u16(code).unwrap_or(400),
///                           Json(v)).into_response(),
///       None => /* existing 404 shape */.into_response(),
///     }
///   }
/// .route("/api/experimental/space/{op}", any(space_any))
/// ```
///
/// Registering this in front of (or replacing) the POST routes
/// also removes the old subscribe handler's bus-first check:
/// `subscribe` here consults only the store's stream registry
/// (the one `GET /api/event` registers into via
/// [`SpaceStore::register_stream`]), so a stream known to the
/// store can never be rejected by a divergent bus registry.
pub fn handle_space_request(
    store: &SpaceStore,
    method: &str,
    path_segments: &[&str],
    query: &[(String, String)],
    body: Option<&Value>,
) -> Option<(u16, Value)> {
    let (op, hint) = space_op_from_segments(path_segments)?;
    let method = method.trim();
    let body = body.filter(|v| !v.is_null());
    let is = |m: &str| method.eq_ignore_ascii_case(m);
    let result = match op {
        SpaceOp::Write => {
            if is("POST") {
                handle_write(store, body)
            } else {
                err_method(method, op)
            }
        }
        SpaceOp::Sync => {
            if is("POST") || is("GET") {
                handle_sync(store, body, query, hint.as_deref())
            } else {
                err_method(method, op)
            }
        }
        SpaceOp::Subscribe => {
            if is("POST") || is("GET") {
                handle_subscribe(store, body, query, hint.as_deref())
            } else {
                err_method(method, op)
            }
        }
        SpaceOp::Unsubscribe => {
            if is("POST") || is("DELETE") {
                handle_unsubscribe(store, body, query, hint.as_deref())
            } else {
                err_method(method, op)
            }
        }
        SpaceOp::Reset => {
            if is("POST") {
                store.reset();
                (204, json!({}))
            } else {
                err_method(method, op)
            }
        }
        SpaceOp::Watch => {
            if is("GET") || is("POST") {
                handle_watch(store, body, query, hint.as_deref())
            } else {
                err_method(method, op)
            }
        }
    };
    Some(result)
}

/// Cursor a client should pass to `experimental.space.subscribe`
/// (or [`SpaceStore::subscribe`]) to follow `space` from where it
/// left off: `Some("{epoch}.{since}")` (normalised) when `cursor`
/// is a usable delta cursor for this store — this epoch, revision
/// at or below the space head — and `None` otherwise (no cursor,
/// foreign epoch, snapshot-continuation cursor, or a revision
/// past the head), meaning the caller must sync first and
/// subscribe with the page's `cursor`. The store's `subscribe`
/// already resyncs on an unusable cursor, so passing the client's
/// raw cursor straight through is also safe; this helper is for
/// callers (e.g. an SSE `watch` endpoint) that must decide
/// sync-vs-subscribe up front.
pub fn watch_cursor(store: &SpaceStore, space: &str, cursor: Option<&str>) -> Option<String> {
    if !valid_space_name(space) {
        return None;
    }
    let cursor = cursor?;
    let epoch = store.epoch();
    let head = store.head(space);
    match parse_cursor(cursor, &epoch) {
        Some(Parsed::Delta(since)) if since <= head => Some(cursor_for(&epoch, since)),
        _ => None,
    }
}

impl SpaceStore {
    /// Method form of [`watch_cursor`].
    pub fn watch_cursor(&self, space: &str, cursor: Option<&str>) -> Option<String> {
        watch_cursor(self, space, cursor)
    }
}

fn parse_space_op(segment: &str) -> Option<SpaceOp> {
    match segment {
        "write" => Some(SpaceOp::Write),
        "sync" => Some(SpaceOp::Sync),
        "subscribe" => Some(SpaceOp::Subscribe),
        "unsubscribe" => Some(SpaceOp::Unsubscribe),
        "reset" => Some(SpaceOp::Reset),
        "watch" => Some(SpaceOp::Watch),
        _ => None,
    }
}

/// Normalise path segments to `(op, space hint)`: strip leading
/// `api`/`experimental`/`space` prefix segments while at least one
/// segment follows them, then accept `[op]`, `[op, space]`, or
/// `[space, op]`.
fn space_op_from_segments(segments: &[&str]) -> Option<(SpaceOp, Option<String>)> {
    let segs: Vec<&str> = segments.iter().copied().filter(|s| !s.is_empty()).collect();
    let mut start = 0;
    while segs.len() - start > 1 && matches!(segs[start], "api" | "experimental" | "space") {
        start += 1;
    }
    match &segs[start..] {
        [one] => parse_space_op(one).map(|op| (op, None)),
        [a, b] => {
            if let Some(op) = parse_space_op(a) {
                Some((op, Some((*b).to_string())))
            } else {
                parse_space_op(b).map(|op| (op, Some((*a).to_string())))
            }
        }
        _ => None,
    }
}

fn err_invalid(message: &str) -> (u16, Value) {
    (400, crate::types::invalid_request(message))
}

fn err_invalid_field(message: &str, field: &str) -> (u16, Value) {
    (
        400,
        crate::types::err_body("InvalidRequestError", message, vec![("field", json!(field))]),
    )
}

fn err_stream_not_found() -> (u16, Value) {
    (
        400,
        crate::types::err_body(
            "InvalidRequestError",
            "No open event stream has this ID",
            vec![("kind", json!("stream_not_found")), ("field", json!("stream"))],
        ),
    )
}

fn err_method(method: &str, op: SpaceOp) -> (u16, Value) {
    (
        405,
        crate::types::err_body(
            "InvalidRequestError",
            &format!("method {method} not allowed for experimental.space.{}", op.name()),
            Vec::new(),
        ),
    )
}

/// Map a [`SpaceStore`] plain-string error onto its spec body:
/// [`STREAM_NOT_FOUND`] and duplicate-space keep the exact
/// upstream `kind`/`field` details, everything else is a plain
/// 400 (the store validated atomically, so nothing committed).
fn store_err(err: &str) -> (u16, Value) {
    if err == STREAM_NOT_FOUND {
        err_stream_not_found()
    } else if err.starts_with("duplicate space") {
        err_invalid_field("Each space may appear only once", "spaces")
    } else if err.starts_with("spaces must contain") {
        err_invalid_field(err, "spaces")
    } else {
        err_invalid(err)
    }
}

fn query_one<'a>(query: &'a [(String, String)], key: &str) -> Option<&'a str> {
    query.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// `(space, cursor?)` pairs from the query string: each `space`
/// value starts an entry, a following `cursor` binds to it; a
/// `cursor` seen before any `space` (or with no entry left to
/// bind to) is held pending and applied to every entry still
/// cursor-less. `spaces=a,b` is a comma-separated shortcut.
fn query_space_cursors(query: &[(String, String)]) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    let mut pending: Option<String> = None;
    for (key, value) in query {
        match key.as_str() {
            "space" => out.push((value.clone(), None)),
            "spaces" => {
                for part in value.split(',').filter(|s| !s.is_empty()) {
                    out.push((part.to_string(), None));
                }
            }
            "cursor" => {
                if let Some(last) = out.last_mut().filter(|entry| entry.1.is_none()) {
                    last.1 = Some(value.clone());
                } else {
                    pending = Some(value.clone());
                }
            }
            _ => {}
        }
    }
    if let Some(cursor) = pending {
        for entry in &mut out {
            if entry.1.is_none() {
                entry.1 = Some(cursor.clone());
            }
        }
    }
    out
}

/// `(space, cursor?)` pairs from a JSON body `spaces` array:
/// `{space, cursor?}` objects (spec) or bare name strings.
fn body_spaces(body: &Value) -> Result<Vec<(String, Option<String>)>, (u16, Value)> {
    let Some(arr) = body.get("spaces").and_then(|v| v.as_array()) else {
        return Err(err_invalid_field("spaces (array) is required", "spaces"));
    };
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for entry in arr {
        if let Some(name) = entry.as_str() {
            out.push((name.to_string(), None));
            continue;
        }
        let Some(name) = entry.get("space").and_then(|v| v.as_str()) else {
            return Err(err_invalid_field("each space requires a name", "spaces"));
        };
        let cursor = match entry.get("cursor") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(err_invalid_field("space cursor must be a string", "spaces")),
        };
        out.push((name.to_string(), cursor));
    }
    Ok(out)
}

/// Body `spaces` win when present; otherwise the query pairs,
/// otherwise the single path-segment space hint.
fn resolve_space_cursors(
    body: Option<&Value>,
    query: &[(String, String)],
    hint: Option<&str>,
) -> Result<Vec<(String, Option<String>)>, (u16, Value)> {
    if let Some(body) = body.filter(|b| b.get("spaces").is_some()) {
        return body_spaces(body);
    }
    let mut entries = query_space_cursors(query);
    if entries.is_empty() {
        if let Some(hint) = hint {
            entries.push((hint.to_string(), query_one(query, "cursor").map(str::to_string)));
        }
    }
    Ok(entries)
}

fn resolve_stream(body: Option<&Value>, query: &[(String, String)]) -> Option<String> {
    body.and_then(|b| b.get("stream"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| query_one(query, "stream").map(str::to_string))
}

fn handle_write(store: &SpaceStore, body: Option<&Value>) -> (u16, Value) {
    let Some(body) = body else {
        return err_invalid_field("changes (array) is required", "changes");
    };
    let Some(changes) = body.get("changes").and_then(|v| v.as_array()) else {
        return err_invalid_field("changes (array) is required", "changes");
    };
    let mut batch: Vec<WriteChange> = Vec::new();
    let mut total_bytes: usize = 0;
    for change in changes {
        let (Some(space), Some(key)) = (
            change.get("space").and_then(|v| v.as_str()),
            change.get("key").and_then(|v| v.as_str()),
        ) else {
            return err_invalid_field("each change requires space and key", "changes");
        };
        let value = match change.get("value") {
            None => return err_invalid_field("each change requires a value (null deletes)", "changes"),
            Some(Value::Null) => None,
            Some(Value::String(s)) => {
                // `String::len` is the UTF-8 byte count the spec caps.
                total_bytes += s.len();
                Some(s.clone())
            }
            Some(_) => return err_invalid_field("change value must be a string or null", "changes"),
        };
        batch.push(WriteChange::new(space, key, value));
    }
    if total_bytes > MAX_WRITE_BYTES {
        return err_invalid_field("Values exceed 1 MiB of UTF-8 in total", "changes");
    }
    match store.write_batch(&batch) {
        Ok(v) => (200, v),
        Err(e) => store_err(&e),
    }
}

fn handle_sync(store: &SpaceStore, body: Option<&Value>, query: &[(String, String)], hint: Option<&str>) -> (u16, Value) {
    let entries = match resolve_space_cursors(body, query, hint) {
        Ok(entries) => entries,
        Err(e) => return e,
    };
    let reqs: Vec<SyncRequest> = entries.into_iter().map(|(space, cursor)| SyncRequest { space, cursor }).collect();
    match store.sync_spaces(&reqs) {
        Ok(v) => (200, v),
        Err(e) => store_err(&e),
    }
}

fn handle_subscribe(store: &SpaceStore, body: Option<&Value>, query: &[(String, String)], hint: Option<&str>) -> (u16, Value) {
    let Some(stream) = resolve_stream(body, query) else {
        return err_invalid_field("stream (string) is required", "stream");
    };
    let entries = match resolve_space_cursors(body, query, hint) {
        Ok(entries) => entries,
        Err(e) => return e,
    };
    let mut reqs: Vec<SubscribeRequest> = Vec::new();
    for (space, cursor) in entries {
        let Some(cursor) = cursor else {
            return err_invalid_field("each space requires a cursor", "spaces");
        };
        reqs.push(SubscribeRequest { space, cursor });
    }
    match store.subscribe(&stream, &reqs) {
        Ok(()) => (204, json!({})),
        Err(e) => store_err(&e),
    }
}

fn handle_unsubscribe(store: &SpaceStore, body: Option<&Value>, query: &[(String, String)], hint: Option<&str>) -> (u16, Value) {
    let Some(stream) = resolve_stream(body, query) else {
        return err_invalid_field("stream (string) is required", "stream");
    };
    let names: Result<Vec<String>, (u16, Value)> = match body.and_then(|b| b.get("spaces")) {
        Some(Value::Array(arr)) => {
            let mut names: Vec<String> = Vec::new();
            let mut error: Option<(u16, Value)> = None;
            for entry in arr {
                match entry
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| entry.get("space").and_then(|v| v.as_str()).map(str::to_string))
                {
                    Some(name) => names.push(name),
                    None => {
                        error = Some(err_invalid_field("each space must be a name string", "spaces"));
                        break;
                    }
                }
            }
            match error {
                Some(e) => Err(e),
                None => Ok(names),
            }
        }
        Some(_) => Err(err_invalid_field("spaces (array) is required", "spaces")),
        None => {
            let mut names: Vec<String> = query_space_cursors(query).into_iter().map(|(space, _)| space).collect();
            if names.is_empty() {
                if let Some(hint) = hint {
                    names.push(hint.to_string());
                }
            }
            Ok(names)
        }
    };
    let names = match names {
        Ok(names) => names,
        Err(e) => return e,
    };
    match store.unsubscribe(&stream, &names) {
        Ok(()) => (204, json!({})),
        Err(e) => store_err(&e),
    }
}

/// Non-spec `watch` alias: with a `stream` it subscribes that
/// stream (entries without a cursor start at the space head;
/// unusable cursors resync inside [`SpaceStore::subscribe`]),
/// without one it is a one-page sync (`{pages}`), for polling
/// callers. See [`watch_cursor`] for the sync-vs-subscribe choice.
fn handle_watch(store: &SpaceStore, body: Option<&Value>, query: &[(String, String)], hint: Option<&str>) -> (u16, Value) {
    let entries = match resolve_space_cursors(body, query, hint) {
        Ok(entries) => entries,
        Err(e) => return e,
    };
    if let Some(stream) = resolve_stream(body, query) {
        let reqs: Vec<SubscribeRequest> = entries
            .into_iter()
            .map(|(space, cursor)| SubscribeRequest {
                cursor: cursor.unwrap_or_else(|| store.cursor(&space)),
                space,
            })
            .collect();
        return match store.subscribe(&stream, &reqs) {
            Ok(()) => (204, json!({})),
            Err(e) => store_err(&e),
        };
    }
    let reqs: Vec<SyncRequest> = entries.into_iter().map(|(space, cursor)| SyncRequest { space, cursor }).collect();
    match store.sync_spaces(&reqs) {
        Ok(v) => (200, v),
        Err(e) => store_err(&e),
    }
}

#[cfg(test)]
mod handle_space_request_tests {
    use super::*;

    fn call(store: &SpaceStore, method: &str, segs: &[&str], query: &[(String, String)], body: Option<Value>) -> Option<(u16, Value)> {
        handle_space_request(store, method, segs, query, body.as_ref())
    }

    fn q(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect()
    }

    fn no_query() -> Vec<(String, String)> {
        Vec::new()
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<Value>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(v) = rx.try_recv() {
            out.push(v);
        }
        out
    }

    #[test]
    fn canonical_post_write_sync_subscribe_reset() {
        let store = SpaceStore::new();
        let epoch = store.epoch();
        let (stream, mut rx) = store.attach();

        let (code, v) = call(
            &store,
            "POST",
            &["api", "experimental", "space", "write"],
            &no_query(),
            Some(json!({"changes": [
                {"space": "app", "key": "draft/1", "value": "hi"},
                {"space": "other", "key": "draft/1", "value": "elsewhere"},
            ]})),
        )
        .expect("space path");
        assert_eq!(code, 200);
        assert_eq!(
            v,
            json!({"spaces": [
                {"space": "app", "revision": 1, "cursor": format!("{epoch}.1")},
                {"space": "other", "revision": 1, "cursor": format!("{epoch}.1")},
            ]})
        );

        let (code, v) = call(
            &store,
            "POST",
            &["space", "sync"],
            &no_query(),
            Some(json!({"spaces": [{"space": "app"}, {"space": "other"}]})),
        )
        .expect("space path");
        assert_eq!(code, 200);
        assert_eq!(v["pages"][0]["type"], "snapshot");
        assert_eq!(v["pages"][0]["entries"], json!([{"key": "draft/1", "value": "hi"}]));
        assert_eq!(v["pages"][1]["space"], "other");

        // Between sync and subscription (upstream test order).
        store
            .write("app", vec![("draft/2".to_string(), Some("2".to_string()))])
            .expect("write ok");
        let (code, v) = call(
            &store,
            "POST",
            &["subscribe"],
            &no_query(),
            Some(json!({"stream": stream, "spaces": [{"space": "app", "cursor": format!("{epoch}.1")}]})),
        )
        .expect("space path");
        assert_eq!((code, v), (204, json!({})));
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "experimental.space.updated");
        assert_eq!(
            frames[0]["data"],
            json!({"space": "app", "key": "draft/2", "value": "2", "revision": 2})
        );

        let (code, _) = call(&store, "POST", &["reset"], &no_query(), None).expect("space path");
        assert_eq!(code, 204);
        assert_ne!(store.epoch(), epoch);
        let (code, v) = call(
            &store,
            "POST",
            &["sync"],
            &no_query(),
            Some(json!({"spaces": [{"space": "app", "cursor": format!("{epoch}.2")}]})),
        )
        .expect("space path");
        assert_eq!(code, 200);
        assert_eq!(v["pages"][0]["type"], "snapshot", "pre-reset cursor must snapshot");
        assert_eq!(v["pages"][0]["epoch"], store.epoch());
    }

    #[test]
    fn get_sync_and_delete_unsubscribe_aliases() {
        let store = SpaceStore::new();
        let epoch = store.epoch();
        store
            .write("app", vec![("a".to_string(), Some("1".to_string()))])
            .expect("write ok");

        // GET sync with the space in the query (the would-be 405).
        let (code, v) = call(
            &store,
            "GET",
            &["api", "experimental", "space", "sync"],
            &q(&[("space", "app")]),
            None,
        )
        .expect("space path");
        assert_eq!(code, 200);
        assert_eq!(v["pages"][0]["type"], "snapshot");
        assert_eq!(v["pages"][0]["entries"], json!([{"key": "a", "value": "1"}]));

        // Op-only segments + paired space/cursor query => delta.
        let cursor0 = format!("{epoch}.0");
        let (code, v) = call(
            &store,
            "GET",
            &["sync"],
            &q(&[("space", "app"), ("cursor", cursor0.as_str())]),
            None,
        )
        .expect("space path");
        assert_eq!(code, 200);
        assert_eq!(v["pages"][0]["type"], "delta");
        assert_eq!(v["pages"][0]["deleted"], json!([]));

        // DELETE unsubscribe with stream/space in the query.
        let (stream, mut rx) = store.attach();
        store
            .subscribe(
                &stream,
                &[SubscribeRequest {
                    space: "app".into(),
                    cursor: format!("{epoch}.0"),
                }],
            )
            .expect("subscribe ok");
        assert_eq!(drain(&mut rx).len(), 1, "catch-up frame for a");
        let (code, _) = call(
            &store,
            "DELETE",
            &["api", "experimental", "space", "unsubscribe"],
            &q(&[("stream", stream.as_str()), ("space", "app")]),
            None,
        )
        .expect("space path");
        assert_eq!(code, 204);
        store
            .write("app", vec![("b".to_string(), Some("2".to_string()))])
            .expect("write ok");
        assert!(drain(&mut rx).is_empty(), "nothing after unsubscribe");

        // Unknown stream: exact upstream stream_not_found body.
        let (code, v) = call(
            &store,
            "DELETE",
            &["unsubscribe"],
            &q(&[("stream", "not-a-stream"), ("space", "app")]),
            None,
        )
        .expect("space path");
        assert_eq!(code, 400);
        assert_eq!(v["_tag"], "InvalidRequestError");
        assert_eq!(v["kind"], "stream_not_found");
        assert_eq!(v["field"], "stream");
    }

    #[test]
    fn watch_get_post_and_watch_cursor() {
        let store = SpaceStore::new();
        let epoch = store.epoch();
        store
            .write(
                "s",
                vec![("a".to_string(), Some("1".to_string())), ("b".to_string(), Some("2".to_string()))],
            )
            .expect("write ok");

        // Usable delta cursors normalise; everything else needs a sync.
        let c0 = format!("{epoch}.0");
        let c01 = format!("{epoch}.01");
        let c1 = format!("{epoch}.1");
        let c2 = format!("{epoch}.2");
        let c12 = format!("{epoch}.1.2");
        let c99 = format!("{epoch}.99");
        assert_eq!(watch_cursor(&store, "s", Some(c0.as_str())), Some(c0.clone()));
        assert_eq!(watch_cursor(&store, "s", Some(c01.as_str())), Some(c1.clone()));
        assert_eq!(store.watch_cursor("s", Some(c2.as_str())), Some(c2.clone()));
        assert_eq!(watch_cursor(&store, "s", None), None);
        assert_eq!(watch_cursor(&store, "s", Some("foreign.1")), None);
        assert_eq!(watch_cursor(&store, "s", Some(c12.as_str())), None, "continuation");
        assert_eq!(watch_cursor(&store, "s", Some(c99.as_str())), None, "past head");
        assert_eq!(watch_cursor(&store, "bad space!", Some(c0.as_str())), None);

        // GET watch without a stream: one sync page.
        let (code, v) = call(
            &store,
            "GET",
            &["api", "experimental", "space", "watch"],
            &q(&[("space", "s"), ("cursor", c1.as_str())]),
            None,
        )
        .expect("space path");
        assert_eq!(code, 200);
        assert_eq!(v["pages"][0]["type"], "delta");
        assert_eq!(v["pages"][0]["entries"], json!([{"key": "b", "value": "2"}]));

        // Space-hint segments ["s", "watch"] with no space query.
        let (code, v) = call(&store, "GET", &["s", "watch"], &q(&[("cursor", c2.as_str())]), None).expect("space path");
        assert_eq!(code, 200);
        assert_eq!(v["pages"][0]["entries"], json!([]));
        assert_eq!(v["pages"][0]["revision"], 2);

        // GET watch with a stream subscribes it and replays catch-up.
        let (stream, mut rx) = store.attach();
        let (code, _) = call(
            &store,
            "GET",
            &["watch"],
            &q(&[("stream", stream.as_str()), ("space", "s"), ("cursor", c0.as_str())]),
            None,
        )
        .expect("space path");
        assert_eq!(code, 204);
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1]["data"]["key"], "b");
    }

    #[test]
    fn wrong_method_is_405_and_unknown_op_is_none() {
        let store = SpaceStore::new();
        for (method, segs) in [
            ("PUT", &["sync"][..]),
            ("DELETE", &["write"][..]),
            ("GET", &["reset"][..]),
            ("PATCH", &["watch"][..]),
        ] {
            let (code, v) = call(&store, method, segs, &no_query(), None).expect("known op");
            assert_eq!(code, 405, "{method} {segs:?}");
            assert_eq!(v["_tag"], "InvalidRequestError");
        }
        // Not space ops at all: caller falls through (its own 404).
        assert!(call(&store, "POST", &["api", "experimental", "space", "bogus"], &no_query(), None).is_none());
        assert!(call(&store, "GET", &["api", "session"], &no_query(), None).is_none());
        assert!(call(&store, "GET", &["experimental", "space"], &no_query(), None).is_none());
        assert!(call(&store, "GET", &[], &no_query(), None).is_none());
    }

    #[test]
    fn validation_errors_are_400_with_spec_fields() {
        let store = SpaceStore::new();
        let epoch = store.epoch();
        let (stream, _rx) = store.attach();

        // Duplicate / empty / oversize space lists.
        for body in [
            json!({"spaces": [{"space": "app"}, {"space": "app"}]}),
            json!({"spaces": []}),
            json!({"spaces": (0..101).map(|i| json!({"space": format!("s{i}")})).collect::<Vec<_>>()}),
        ] {
            let (code, v) = call(&store, "POST", &["sync"], &no_query(), Some(body)).expect("space path");
            assert_eq!(code, 400);
            assert_eq!(v["field"], "spaces");
        }
        let (code, v) = call(
            &store,
            "POST",
            &["sync"],
            &no_query(),
            Some(json!({"spaces": [{"space": "app"}, {"space": "app"}]})),
        )
        .expect("space path");
        assert_eq!(code, 400);
        assert_eq!(v["field"], "spaces");
        assert_eq!(v["message"], "Each space may appear only once");

        // Subscribe: cursor required per space; unknown stream detail.
        let (code, v) = call(
            &store,
            "POST",
            &["subscribe"],
            &no_query(),
            Some(json!({"stream": stream.clone(), "spaces": [{"space": "app"}]})),
        )
        .expect("space path");
        assert_eq!(code, 400);
        assert_eq!(v["field"], "spaces");

        let (code, v) = call(
            &store,
            "POST",
            &["subscribe"],
            &no_query(),
            Some(json!({"stream": "not-a-stream", "spaces": [{"space": "app", "cursor": epoch.clone() + ".0"}]})),
        )
        .expect("space path");
        assert_eq!(code, 400);
        assert_eq!(v["kind"], "stream_not_found");
        assert_eq!(v["field"], "stream");
        assert_eq!(v["message"], "No open event stream has this ID");

        // Unsubscribe of a space the stream does not follow succeeds.
        let (code, _) = call(
            &store,
            "POST",
            &["unsubscribe"],
            &no_query(),
            Some(json!({"stream": stream, "spaces": ["never"]})),
        )
        .expect("space path");
        assert_eq!(code, 204);

        // Write: value required and string-or-null; oversize names its field.
        for body in [
            json!({"changes": [{"space": "app", "key": "c"}]}),
            json!({"changes": [{"space": "app", "key": "c", "value": 1}]}),
            json!({"changes": [{"key": "c", "value": "1"}]}),
            json!({"changes": []}),
        ] {
            let (code, _) = call(&store, "POST", &["write"], &no_query(), Some(body)).expect("space path");
            assert_eq!(code, 400);
        }
        let big = "x".repeat(MAX_WRITE_BYTES + 1);
        let (code, v) = call(
            &store,
            "POST",
            &["write"],
            &no_query(),
            Some(json!({"changes": [{"space": "app", "key": "c", "value": big}]})),
        )
        .expect("space path");
        assert_eq!(code, 400);
        assert_eq!(v["field"], "changes");
        assert_eq!(v["message"], "Values exceed 1 MiB of UTF-8 in total");
        assert_eq!(store.head("app"), 0, "rejected write commits nothing");
    }

    #[test]
    fn key_length_counts_utf16_units_like_js() {
        let store = SpaceStore::new();
        // 512 astral chars = 1024 UTF-16 units (allowed);
        // 513 = 1026 units (rejected), although scalar count is 513.
        store.write_one("s", &"😀".repeat(512), Some("v".into())).expect("1024 units ok");
        assert!(store.write_one("s", &"😀".repeat(513), Some("v".into())).is_err());
        assert_eq!(store.head("s"), 1);
    }
}
