//! Experimental space sync store (MVS), per
//! `docs/r5-space-notes.md` section 3. Hot state stays in memory, but
//! when a SQLite DB is attached (the server shares its main `Db` via
//! [`SpaceStore::with_db`], or tests stand alone via
//! [`SpaceStore::with_db_path`]) epoch/spaces/heads/floors/order/live
//! entries/tombstones are persisted transactionally in the `space*`
//! tables. A legacy JSON sidecar (`<db>.space.json`) is imported once
//! into SQLite on open. With no DB path (`with_db_path` open failure or
//! [`SpaceStore::with_persist_path`]`(None)`) the store is purely
//! in-memory. A DB write failure returns an error and leaves the prior
//! in-memory and durable state untouched.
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
use std::sync::{Arc, Mutex, MutexGuard};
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

#[derive(Clone, Default)]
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

/// Max queued space frames per attached stream. A client that stops reading
/// is disconnected once this fills instead of growing memory without bound.
const SPACE_STREAM_CAPACITY: usize = 4096;

struct Attached {
    tx: mpsc::Sender<Value>,
    covered: HashMap<String, u64>,
    /// Cancellation signal for an `attach_bus_stream` forwarding task.
    forward_stop: Option<Arc<tokio::sync::Notify>>,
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
}

/// Drop stream registrations whose receiver is gone (the client
/// disconnected but the SSE `StreamGuard` detach has not run yet, or
/// raced this call): such a sender reports closed, so the stream is
/// [`STREAM_NOT_FOUND`], not live, even though its entry lingers.
fn prune_closed_streams(streams: &mut HashMap<String, Attached>) {
    streams.retain(|_, att| !att.tx.is_closed());
}

/// MVS space store backed by hot in-memory state. One global lock,
/// never held across `.await`; sends on attached unbounded channels are
/// non-blocking, so delivery under the lock preserves catch-up/live
/// ordering. When a SQLite `Db` is attached, the store lock is held
/// across the short synchronous transaction that durably commits a
/// write/reset before memory is swapped or events are delivered; lock
/// order is always `SpaceStore.inner` -> `Db.conn`, never the reverse.
pub struct SpaceStore {
    inner: Arc<Mutex<Inner>>,
    /// Durable SQLite backend (`None` = purely in-memory).
    db: Option<Arc<crate::storage::Db>>,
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

    /// Store persisted in SQLite next to a resolved server DB path: opens
    /// that DB (creating the schema if needed), imports a legacy
    /// `<db>.space.json` sidecar once if present, and loads persistent state.
    /// If the DB cannot be opened, logs and falls back to in-memory only;
    /// a `db_path` with no file name also falls back to in-memory.
    pub fn with_db_path(db_path: &Path) -> Self {
        if db_path.file_name().is_none() {
            return Self::in_memory();
        }
        match crate::storage::Db::open(db_path) {
            Ok(db) => Self::with_db(Arc::new(db)),
            Err(e) => {
                tracing::warn!(
                    path = %db_path.display(),
                    error = %e,
                    "space store: failed to open SQLite DB; falling back to in-memory persistence"
                );
                Self::in_memory()
            }
        }
    }

    /// Share an already-open SQLite `Db` with this store (the server passes
    /// its main `Db`). Loads existing `space*` state, or imports a legacy
    /// `<db>.space.json` sidecar once when the DB has no space epoch/rows yet,
    /// then removes the sidecar after the import transaction commits. Initial
    /// epoch is persisted before returning. Stream subscriptions are never
    /// persisted.
    pub fn with_db(db: Arc<crate::storage::Db>) -> Self {
        let (epoch, spaces, db) = load_or_migrate_db(db);
        Self {
            inner: Arc::new(Mutex::new(Inner {
                epoch,
                spaces,
                streams: HashMap::new(),
                bus: None,
            })),
            db,
        }
    }

    /// Legacy API: `Some(path)` persists to SQLite at `path`, except a path
    /// named `*.space.json` is treated as the old sidecar for the DB at the
    /// stripped path (so existing callers keep upgrading in place); `None`
    /// is purely in-memory. Use [`Self::with_db_path`] or [`Self::with_db`]
    /// for the resolved DB path.
    pub fn with_persist_path(path: Option<PathBuf>) -> Self {
        let Some(path) = path else {
            return Self::in_memory();
        };
        if let Some(db_path) = db_path_from_sidecar(&path) {
            return Self::with_db_path(&db_path);
        }
        Self::with_db_path(&path)
    }

    fn in_memory() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                epoch: new_epoch(),
                spaces: BTreeMap::new(),
                streams: HashMap::new(),
                bus: None,
            })),
            db: None,
        }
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
    /// the new epoch, durably committed in a single SQLite transaction;
    /// if the DB write fails, logs and returns the unchanged current
    /// epoch (in-memory state is not mutated). If a bus is set (see
    /// [`Self::set_bus`]), one resync frame per known space is published
    /// on it.
    pub fn reset(&self) -> String {
        let mut inner = self.lock_inner();
        let new_epoch = new_epoch();
        if let Some(db) = &self.db {
            if let Err(e) = db.space_set_epoch(&new_epoch) {
                tracing::warn!(error = %e, "space store: failed to persist epoch reset; keeping current epoch");
                return inner.epoch.clone();
            }
        }
        inner.epoch = new_epoch;
        let epoch = inner.epoch.clone();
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
    pub fn attach(&self) -> (String, mpsc::Receiver<Value>) {
        let id = crate::events::stream_id();
        let rx = self.register_stream(&id);
        (id, rx)
    }

    /// Register an explicit stream id (one the caller generated for
    /// its `server.connected` seed) and return its receiver.
    /// Re-registering replaces the previous sender.
    pub fn register_stream(&self, stream_id: &str) -> mpsc::Receiver<Value> {
        let (tx, rx) = mpsc::channel(SPACE_STREAM_CAPACITY);
        let mut inner = self.lock_inner();
        inner.streams.insert(
            stream_id.to_string(),
            Attached {
                tx,
                covered: HashMap::new(),
                forward_stop: None,
                bus_forwarded: false,
            },
        );
        rx
    }

    /// Remove a stream registration (disconnect). Returns whether it
    /// existed. Later subscribes to it fail with
    /// [`STREAM_NOT_FOUND`].
    pub fn detach(&self, stream_id: &str) -> bool {
        let removed = self.lock_inner().streams.remove(stream_id);
        if let Some(stop) = removed.as_ref().and_then(|att| att.forward_stop.clone()) {
            stop.notify_waiters();
        }
        removed.is_some()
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
    pub fn attach_bus_stream(&self, bus: &crate::events::SpaceBus) -> (String, mpsc::Receiver<Value>) {
        let id = crate::events::stream_id();
        let rx = self.register_stream(&id);
        let stop = Arc::new(tokio::sync::Notify::new());
        let tx = {
            let mut inner = self.lock_inner();
            let att = inner.streams.get_mut(&id).expect("stream just registered");
            att.bus_forwarded = true;
            att.forward_stop = Some(Arc::clone(&stop));
            att.tx.clone()
        };
        let inner = Arc::clone(&self.inner);
        let stream_id = id.clone();
        let mut bus_rx = bus.subscribe_space();
        let _ = tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    biased;
                    _ = stop.notified() => break,
                    msg = bus_rx.recv() => match msg {
                        Ok(v) => v,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                };
                match tx.try_send(frame) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) | Err(mpsc::error::TrySendError::Closed(_)) => {
                        // Bounded queue overflow (or receiver closed): disconnect
                        // by removing the stream so the sender is dropped and the
                        // client receiver observes EOF.
                        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                        guard.streams.remove(&stream_id);
                        break;
                    }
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
        // Stage mutations on clones of only the touched spaces; the live
        // state is swapped in (and frames published) only after the SQLite
        // transaction commits, so a DB failure leaves everything untouched.
        let mut staged: BTreeMap<String, SpaceState> = BTreeMap::new();
        for ch in changes {
            if seen_spaces.insert(ch.space.clone()) {
                space_order.push(ch.space.clone());
            }
            let st = staged
                .entry(ch.space.clone())
                .or_insert_with(|| inner.spaces.get(&ch.space).cloned().unwrap_or_default());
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
                if let Some(st) = staged.get_mut(space) {
                    tombstone_check(st, *count);
                }
            }
        }

        if let Some(db) = &self.db {
            let stored: Vec<crate::storage::SpaceStored> = staged.iter().map(|(name, st)| stored_from_state(name, st)).collect();
            if let Err(e) = db.space_save(&stored) {
                tracing::warn!(error = %e, "space store: failed to persist write; state unchanged");
                return Err(format!("space persistence failed: {e}"));
            }
        }
        for (name, st) in staged {
            inner.spaces.insert(name, st);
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
        let mut overflowed: HashSet<String> = HashSet::new();
        for w in &written {
            let mut frame: Option<Value> = None;
            for (stream_id, att) in &mut inner.streams {
                if overflowed.contains(stream_id) || (has_bus && att.bus_forwarded) {
                    continue;
                }
                if att.covered.get(&w.space).is_some_and(|&c| w.revision > c) {
                    let frame = frame.get_or_insert_with(|| change_frame(&w.space, &w.key, w.value.as_deref(), w.revision));
                    if att.tx.try_send(frame.clone()).is_err() {
                        overflowed.insert(stream_id.clone());
                    }
                }
            }
        }
        for stream_id in overflowed {
            if let Some(att) = inner.streams.remove(&stream_id)
                && let Some(stop) = att.forward_stop
            {
                stop.notify_waiters();
            }
        }

        // Bus subscribers see the same change, in the same order,
        // tagged with its space by `publish_space`.
        if let Some(bus) = &inner.bus {
            for w in &written {
                bus.publish_space(&w.space, bus_change_frame(&w.space, &w.key, w.value.as_deref(), w.revision));
            }
        }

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
        let mut overflowed = false;
        for plan in plans {
            match plan {
                Plan::Rows { space, rows, covered_to } => {
                    for row in &rows {
                        if att
                            .tx
                            .try_send(change_frame(&space, &row.key, row.value.as_deref(), row.revision))
                            .is_err()
                        {
                            overflowed = true;
                            break;
                        }
                    }
                    att.covered.insert(space, covered_to);
                }
                Plan::Resync { space, covered_to } => {
                    if att
                        .tx
                        .try_send(frame("experimental.space.resync", json!({"space": space})))
                        .is_err()
                    {
                        overflowed = true;
                    }
                    att.covered.insert(space, covered_to);
                }
            }
            if overflowed {
                break;
            }
        }
        if overflowed {
            if let Some(att) = inner.streams.remove(stream)
                && let Some(stop) = att.forward_stop
            {
                stop.notify_waiters();
            }
            return Err(STREAM_NOT_FOUND.to_string());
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

/// `<db_file_name>.space.json` next to `db_path` (same directory),
/// or `None` when `db_path` has no file name.
fn sidecar_path_for_db(db_path: &Path) -> Option<PathBuf> {
    let mut path = db_path.to_path_buf();
    let file = format!("{}.space.json", path.file_name()?.to_string_lossy());
    path.set_file_name(file);
    Some(path)
}

/// Recover the DB path from a legacy `<db>.space.json` sidecar path:
/// `foo.db.space.json` -> `foo.db`. Returns `None` for non-sidecar names.
fn db_path_from_sidecar(path: &Path) -> Option<PathBuf> {
    let file = path.file_name()?.to_string_lossy();
    let stripped = file.strip_suffix(".space.json")?;
    if stripped.is_empty() {
        return None;
    }
    let mut db_path = path.to_path_buf();
    db_path.set_file_name(stripped);
    Some(db_path)
}

/// Sidecar path for [`SpaceStore::new`]: `<OPENCODE_RUST_DB>.space.json`
/// next to the server DB, so a pre-SQLite sidecar can be migrated once into
/// the DB. No env (or unit tests) = in-memory only, so tests never leak state
/// into each other via a shared DB/sidecar.
#[cfg(not(test))]
fn persist_path_from_env() -> Option<PathBuf> {
    let db = crate::types::env_var_os_compat("OPENCODE_RUST_DB")?;
    if db.is_empty() {
        return None;
    }
    sidecar_path_for_db(&PathBuf::from(db))
}

#[cfg(test)]
fn persist_path_from_env() -> Option<PathBuf> {
    None
}

fn stored_from_state(name: &str, st: &SpaceState) -> crate::storage::SpaceStored {
    crate::storage::SpaceStored {
        name: name.to_string(),
        head: st.head,
        floor: st.floor,
        order: st.order.clone(),
        live: st.live.iter().map(|(k, (v, r))| (k.clone(), v.clone(), *r)).collect(),
        dead: st.dead.iter().map(|(k, r)| (k.clone(), *r)).collect(),
    }
}

fn states_from_stored(stored: Vec<crate::storage::SpaceStored>) -> BTreeMap<String, SpaceState> {
    let mut spaces = BTreeMap::new();
    for sp in stored {
        let mut st = SpaceState {
            head: sp.head,
            live: sp.live.into_iter().map(|(k, v, r)| (k, (v, r))).collect(),
            dead: sp.dead.into_iter().collect(),
            order: sp.order,
            floor: sp.floor,
            deletes_since_check: None,
        };
        for key in st.live.keys().chain(st.dead.keys()) {
            if !st.order.contains(key) {
                st.order.push(key.clone());
            }
        }
        spaces.insert(sp.name, st);
    }
    spaces
}

/// Load durable state from `db`, importing a legacy `<db>.space.json` sidecar
/// once when the SQLite space tables are still empty. Returns the DB handle
/// too unless loading itself failed (then falls back to in-memory state, so a
/// broken/corrupt load never overwrites durable data).
fn load_or_migrate_db(db: Arc<crate::storage::Db>) -> (String, BTreeMap<String, SpaceState>, Option<Arc<crate::storage::Db>>) {
    match db.space_load() {
        Ok((db_epoch, stored)) => {
            if db_epoch.is_none() && stored.is_empty() {
                if let Some(sidecar) = db.path().and_then(sidecar_path_for_db) {
                    if sidecar.is_file() {
                        match load_persisted(&sidecar) {
                            Some((epoch, states)) => {
                                let stored: Vec<crate::storage::SpaceStored> =
                                    states.iter().map(|(name, st)| stored_from_state(name, st)).collect();
                                match db.space_import(&epoch, &stored) {
                                    Ok(()) => {
                                        if let Err(e) = std::fs::remove_file(&sidecar) {
                                            tracing::warn!(
                                                path = %sidecar.display(),
                                                error = %e,
                                                "space store: imported legacy sidecar but failed to remove it"
                                            );
                                        }
                                        return (epoch, states, Some(db));
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            path = %sidecar.display(),
                                            error = %e,
                                            "space store: failed to import legacy sidecar; keeping sidecar and serving its state in-memory"
                                        );
                                        return (epoch, states, None);
                                    }
                                }
                            }
                            None => tracing::warn!(
                                path = %sidecar.display(),
                                "space store: ignoring malformed legacy sidecar"
                            ),
                        }
                    }
                }
            }
            let epoch = match db_epoch {
                Some(epoch) => epoch,
                None => {
                    let epoch = new_epoch();
                    if let Err(e) = db.space_set_epoch(&epoch) {
                        tracing::warn!(error = %e, "space store: failed to persist initial epoch");
                    }
                    epoch
                }
            };
            (epoch, states_from_stored(stored), Some(db))
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "space store: failed to load SQLite state; continuing in-memory only"
            );
            (new_epoch(), BTreeMap::new(), None)
        }
    }
}

/// Load a legacy sidecar written by the pre-SQLite implementation; `None`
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

    fn drain(rx: &mut mpsc::Receiver<Value>) -> Vec<Value> {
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

    fn cleanup_sqlite(path: &Path) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn with_db_path_persists_epoch_data_and_tombstones_across_restart_without_env() {
        // `persist_path_from_env` is stubbed to `None` under
        // `cfg(test)`, so `SpaceStore::new()` in tests is in-memory
        // only regardless of `OPENCODE_RUST_DB`; persistence here
        // must come solely from the explicit DB path.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let db_path = std::env::temp_dir().join(format!("opencode-space-dbpath-{}-{nanos}.db", std::process::id()));
        let sidecar = sidecar_path_for_db(&db_path).expect("db path has a file name");
        assert_eq!(
            sidecar.file_name().expect("sidecar file name").to_string_lossy(),
            format!("{}.space.json", db_path.file_name().expect("db file name").to_string_lossy())
        );
        assert_eq!(sidecar.parent(), db_path.parent());
        let _ = std::fs::remove_file(&sidecar);

        let epoch = {
            let store = SpaceStore::with_db_path(&db_path);
            // Initial persist writes the epoch into SQLite, not a sidecar.
            assert!(db_path.exists(), "initial persist opens/writes SQLite DB: {db_path:?}");
            assert!(!sidecar.exists(), "SQLite persistence must not create a JSON sidecar");
            store.write("s", vec![set("a", "1"), set("b", "2")]).expect("write ok");
            store.write("s", vec![del("a")]).expect("delete ok");
            let epoch = store.epoch();
            drop(store);
            let loaded = crate::storage::Db::open(&db_path)
                .expect("reopen db")
                .space_load()
                .expect("load space state");
            assert_eq!(loaded.0.as_deref(), Some(epoch.as_str()));
            let s = loaded.1.iter().find(|sp| sp.name == "s").expect("persisted space s");
            assert_eq!(s.head, 3);
            assert_eq!(s.order, vec!["a".to_string(), "b".to_string()]);
            assert_eq!(s.live, vec![("b".to_string(), "2".to_string(), 2)]);
            assert_eq!(s.dead, vec![("a".to_string(), 3)]);
            epoch
        };

        // "Restart" with the same resolved DB path: same epoch,
        // data, and tombstone, with no env involved.
        let store = SpaceStore::with_db_path(&db_path);
        assert_eq!(store.epoch(), epoch);
        assert_eq!(store.head("s"), 3);
        let snap = store.sync("s", None, 10).expect("sync ok");
        assert_eq!(snap["type"], "snapshot");
        assert_eq!(entry_keys(&snap), ["b"]);
        let delta = store.sync("s", Some(format!("{epoch}.0")), 10).expect("sync ok");
        assert_eq!(delta["type"], "delta");
        assert_eq!(delta["deleted"], json!(["a"]));
        let resp = store.write("s", vec![set("c", "3")]).expect("write after restart");
        assert_eq!(resp["spaces"][0]["revision"], 4);
        drop(store);
        cleanup_sqlite(&db_path);
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn with_db_path_malformed_sidecar_starts_fresh_and_persists_to_sqlite() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let db_path = std::env::temp_dir().join(format!("opencode-space-malformed-{}-{nanos}.db", std::process::id()));
        let sidecar = sidecar_path_for_db(&db_path).expect("db path has a file name");
        std::fs::write(&sidecar, "not json {{{").expect("seed malformed sidecar");

        let store = SpaceStore::with_db_path(&db_path);
        assert_eq!(store.head("s"), 0);
        let epoch = store.epoch();
        assert!(!epoch.is_empty());
        // The malformed sidecar is ignored and the fresh epoch lives in SQLite.
        let loaded = crate::storage::Db::open(&db_path)
            .expect("reopen db")
            .space_load()
            .expect("load space state");
        assert_eq!(loaded.0.as_deref(), Some(epoch.as_str()));
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), "not json {{{");
        store.write("s", vec![set("a", "1")]).expect("write ok");
        assert_eq!(store.head("s"), 1);
        drop(store);
        cleanup_sqlite(&db_path);
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn with_db_migrates_legacy_sidecar_once_and_preserves_order_floor_and_tombstones() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let db_path = std::env::temp_dir().join(format!("opencode-space-migrate-{}-{nanos}.db", std::process::id()));
        let sidecar = sidecar_path_for_db(&db_path).expect("db path has a file name");
        let legacy_epoch = "legacy-epoch-0000";
        let doc = json!({
            "version": 1,
            "epoch": legacy_epoch,
            "spaces": {
                "s": {
                    "head": 3,
                    "live": {"b": {"value": "2", "revision": 2}},
                    "dead": {"a": 3},
                    "order": ["b", "a"],
                    "floor": 1
                },
                "order-only": {
                    "head": 0,
                    "live": {},
                    "dead": {},
                    "order": ["missing"],
                    "floor": 0
                }
            }
        });
        std::fs::write(&sidecar, doc.to_string()).expect("seed legacy sidecar");

        let db = Arc::new(crate::storage::Db::open(&db_path).expect("open shared db"));
        let store = SpaceStore::with_db(db.clone());
        assert_eq!(store.epoch(), legacy_epoch);
        assert_eq!(store.head("s"), 3);
        assert_eq!(store.head("order-only"), 0);
        assert!(!sidecar.exists(), "sidecar removed after successful import");
        let snap = store.sync("s", None, 10).expect("snapshot ok");
        assert_eq!(entry_keys(&snap), ["b"]);
        let delta = store.sync("s", Some(format!("{legacy_epoch}.1")), 10).expect("delta ok");
        assert_eq!(delta["type"], "delta");
        assert_eq!(delta["deleted"], json!(["a"]));
        {
            let inner = store.lock_inner();
            let st = inner.spaces.get("s").expect("space s");
            assert_eq!(st.floor, 1);
            assert_eq!(st.order, ["b", "a"]);
            assert_eq!(inner.spaces.get("order-only").expect("order-only").order, ["missing"]);
        }
        let resp = store.write("s", vec![set("c", "4")]).expect("write after migration");
        assert_eq!(resp["spaces"][0]["revision"], 4);
        drop(store);

        // Reopen: SQLite is the source of truth; no sidecar is re-created.
        let db = Arc::new(crate::storage::Db::open(&db_path).expect("reopen db"));
        let store = SpaceStore::with_db(db);
        assert_eq!(store.epoch(), legacy_epoch);
        assert_eq!(store.head("s"), 4);
        let inner = store.lock_inner();
        let st = inner.spaces.get("s").expect("space s after restart");
        assert_eq!((st.head, st.floor), (4, 1));
        assert_eq!(st.order, ["b", "a", "c"]);
        assert_eq!(st.live.get("b"), Some(&("2".to_string(), 2)));
        assert_eq!(st.live.get("c"), Some(&("4".to_string(), 4)));
        assert_eq!(st.dead.get("a"), Some(&3));
        let order_only = inner.spaces.get("order-only").expect("order-only survives");
        assert_eq!(
            (order_only.head, order_only.order.as_slice()),
            (0, ["missing".to_string()].as_slice())
        );
        drop(inner);
        drop(store);
        assert!(!sidecar.exists());
        cleanup_sqlite(&db_path);
    }

    #[test]
    fn sqlite_transaction_rolls_back_failed_write_and_keeps_memory_and_events_intact() {
        let db = Arc::new(crate::storage::Db::in_memory().expect("in-memory db"));
        let store = SpaceStore::with_db(db.clone());
        let epoch = store.epoch();
        store.write("s", vec![set("a", "1"), set("b", "2")]).expect("seed write");
        let (stream_id, mut rx) = store.attach();
        store
            .subscribe(
                &stream_id,
                &[SubscribeRequest {
                    space: "s".into(),
                    cursor: format!("{epoch}.2"),
                }],
            )
            .expect("subscribe ok");
        assert!(drain(&mut rx).is_empty());

        // Abort mid-transaction after earlier inserts in the same rewrite.
        {
            let c = db.conn.lock().unwrap();
            c.execute_batch(
                "CREATE TRIGGER fail_space_write BEFORE INSERT ON space \
                 WHEN NEW.space = 's' AND NEW.key = 'zzz-boom' \
                 BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
            )
            .expect("seed abort trigger");
        }
        let err = store
            .write_batch(&[
                WriteChange::new("s", "c", Some("3".into())),
                WriteChange::new("s", "zzz-boom", Some("4".into())),
            ])
            .expect_err("trigger abort must fail the write");
        assert!(err.contains("simulated failure"), "persistence error surfaces: {err}");

        // Durable transaction rolled back and memory/streams are unchanged.
        let (stored_epoch, stored) = db.space_load().expect("load rolled-back state");
        assert_eq!(stored_epoch.as_deref(), Some(epoch.as_str()));
        let stored_s = stored.iter().find(|s| s.name == "s").expect("stored s");
        assert_eq!(stored_s.head, 2);
        assert_eq!(stored_s.live.len(), 2);
        assert_eq!(store.head("s"), 2);
        let snap = store.sync("s", None, 10).expect("sync ok");
        assert_eq!(entry_keys(&snap), ["a", "b"]);
        let delta = store.sync("s", Some(format!("{epoch}.2")), 10).expect("delta ok");
        assert!(delta["entries"].as_array().unwrap().is_empty());
        assert!(delta["deleted"].as_array().unwrap().is_empty());
        assert!(drain(&mut rx).is_empty(), "failed write delivers no live frames");

        // Removing the fault lets the next revision commit normally.
        {
            let c = db.conn.lock().unwrap();
            c.execute_batch("DROP TRIGGER fail_space_write;").unwrap();
        }
        let resp = store.write("s", vec![set("c", "3")]).expect("write after recovery");
        assert_eq!(resp["spaces"][0]["revision"], 3);
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["data"]["key"], "c");
        assert_eq!(frames[0]["data"]["revision"], 3);
    }

    #[test]
    fn sqlite_write_failure_returns_error_without_mutating_memory_or_epoch() {
        let db = Arc::new(crate::storage::Db::in_memory().expect("in-memory db"));
        let store = SpaceStore::with_db(db.clone());
        let bus = crate::events::SpaceBus::new();
        let mut bus_rx = bus.subscribe_space();
        store.set_bus(bus);
        store.write("s", vec![set("a", "1")]).expect("seed write");
        while bus_rx.try_recv().is_ok() {}
        let epoch = store.epoch();

        // Simulate a permanent SQLite write failure on the shared connection.
        {
            let c = db.conn.lock().unwrap();
            c.execute_batch("PRAGMA query_only = ON;").expect("set query_only");
        }
        let err = store.write("s", vec![set("b", "2")]).expect_err("read-only DB must reject write");
        assert!(err.contains("space persistence failed"), "error identifies persistence: {err}");
        assert_eq!(store.head("s"), 1, "failed write leaves head unchanged");
        let snap = store.sync("s", None, 10).expect("sync ok");
        assert_eq!(entry_keys(&snap), ["a"]);
        assert!(bus_rx.try_recv().is_err(), "failed write publishes no bus frame");

        let after_failed_reset = store.reset();
        assert_eq!(after_failed_reset, epoch, "failed reset keeps current epoch");
        assert_eq!(store.epoch(), epoch);
        assert!(bus_rx.try_recv().is_err(), "failed reset publishes no resync frame");

        // DB is writable again: memory was not corrupted and revisions continue.
        {
            let c = db.conn.lock().unwrap();
            c.execute_batch("PRAGMA query_only = OFF;").expect("clear query_only");
        }
        let resp = store.write("s", vec![set("b", "2")]).expect("write succeeds again");
        assert_eq!(resp["spaces"][0]["revision"], 2);
        let new_epoch = store.reset();
        assert_ne!(new_epoch, epoch);
        assert_eq!(store.epoch(), new_epoch);
    }

    #[test]
    fn sqlite_persists_floor_and_order_across_shared_db_restart() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let db_path = std::env::temp_dir().join(format!("opencode-space-floor-order-{}-{nanos}.db", std::process::id()));
        let epoch = {
            let db = Arc::new(crate::storage::Db::open(&db_path).expect("open db"));
            let store = SpaceStore::with_db(db);
            store
                .write("s", vec![set("b", "1"), set("a", "2"), set("c", "3")])
                .expect("seed write");
            // Stage a purge outcome inside the store, then persist it via a
            // public write (full touched-space rewrite persists floor/order/dead).
            {
                let mut inner = store.lock_inner();
                let st = inner.spaces.get_mut("s").expect("space s");
                st.dead.insert("old".to_string(), 4);
                st.head = 4;
                st.floor = 2;
                st.order.push("old".to_string());
            }
            let resp = store.write("s", vec![set("d", "4")]).expect("persist write");
            assert_eq!(resp["spaces"][0]["revision"], 5);
            let epoch = store.epoch();
            drop(store);
            epoch
        };
        let db = Arc::new(crate::storage::Db::open(&db_path).expect("reopen db"));
        let store = SpaceStore::with_db(db);
        assert_eq!(store.epoch(), epoch);
        let inner = store.lock_inner();
        let st = inner.spaces.get("s").expect("space s");
        assert_eq!((st.head, st.floor), (5, 2));
        assert_eq!(st.order, ["b", "a", "c", "old", "d"]);
        assert_eq!(st.live.get("b"), Some(&("1".to_string(), 1)));
        assert_eq!(st.dead.get("old"), Some(&4));
        drop(inner);
        drop(store);
        cleanup_sqlite(&db_path);
    }

    #[test]
    fn with_db_path_unwritable_sidecar_does_not_panic_and_stays_usable() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        // DB open failure: the DB path's parent is a regular file, so
        // `create_dir_all` and `Connection::open` fail (ENOTDIR,
        // regardless of privileges) and the store falls back in-memory.
        let blocker = std::env::temp_dir().join(format!("opencode-space-blocker-{}-{nanos}", std::process::id()));
        std::fs::write(&blocker, b"not a directory").expect("seed blocker file");
        let db_path = blocker.join("opencode-rust.db");
        let store = SpaceStore::with_db_path(&db_path);
        let epoch = store.epoch();
        assert!(!epoch.is_empty());
        let resp = store
            .write("s", vec![set("a", "1"), set("b", "2")])
            .expect("write ok despite persist failure");
        assert_eq!(resp["spaces"][0]["revision"], 2);
        let resp = store.write("s", vec![del("a")]).expect("delete ok despite persist failure");
        assert_eq!(resp["spaces"][0]["revision"], 3);
        let snap = store.sync("s", None, 10).expect("sync ok");
        assert_eq!(entry_keys(&snap), ["b"]);
        let delta = store.sync("s", Some(format!("{epoch}.0")), 10).expect("sync ok");
        assert_eq!(delta["deleted"], json!(["a"]));
        let new_epoch = store.reset();
        assert_ne!(new_epoch, epoch);
        assert_eq!(store.head("s"), 3);
        drop(store);
        let _ = std::fs::remove_file(&blocker);

        // A legacy sidecar path that happens to be a directory is
        // ignored (not a file), while SQLite at db_path stays usable.
        let db_path = std::env::temp_dir().join(format!("opencode-space-renamefail-{}-{nanos}.db", std::process::id()));
        let sidecar = sidecar_path_for_db(&db_path).expect("db path has a file name");
        std::fs::create_dir_all(&sidecar).expect("seed sidecar directory");
        let store = SpaceStore::with_db_path(&db_path);
        store.write("s", vec![set("a", "1")]).expect("write ok despite rename failure");
        assert_eq!(store.head("s"), 1);
        let snap = store.sync("s", None, 10).expect("sync ok");
        assert_eq!(entry_keys(&snap), ["a"]);
        drop(store);
        let _ = std::fs::remove_file(sidecar.with_extension("space-tmp"));
        let _ = std::fs::remove_dir_all(&sidecar);
    }

    // --- R42 direct-store mirrors of upstream `SpaceRows`
    // (`packages/core/src/space.ts`) semantics exercised raw in
    // `space-store.test.ts`. Rust has no public `remove`/`purge`/
    // `floor` surface: the write path is `remove`, `purge_tombstones`
    // (always at `TOMBSTONE_LIMIT`, no per-call limit argument) is
    // the purge, and `SpaceState.floor` is the floor. Tests below
    // therefore stage raw rows directly in the store (the analogue
    // of upstream's `db.insert(SpaceTable)` / `SpaceRows.remove`
    // staging) and then exercise the real purge, cadence, sync and
    // subscribe paths. The wire outcomes at the real limit are
    // also covered by `space_purge_floor_wire_leg` in
    // `tests/official_experimental.rs`.

    fn seeded_dead(count: u64, first_rev: u64, prefix: &str) -> Vec<(String, u64)> {
        (0..count).map(|i| (format!("{prefix}{i}"), first_rev + i)).collect()
    }

    fn seed_dead(store: &SpaceStore, space: &str, dead: &[(String, u64)], head: u64) {
        let mut inner = store.lock_inner();
        let st = inner.spaces.entry(space.to_string()).or_default();
        for (key, rev) in dead {
            st.dead.insert(key.clone(), *rev);
            if !st.order.contains(key) {
                st.order.push(key.clone());
            }
        }
        st.head = head;
    }

    fn dead_len(store: &SpaceStore, space: &str) -> usize {
        store.lock_inner().spaces.get(space).map_or(0, |s| s.dead.len())
    }

    fn floor_of(store: &SpaceStore, space: &str) -> u64 {
        store.lock_inner().spaces.get(space).map_or(0, |s| s.floor)
    }

    fn dead_rev(store: &SpaceStore, space: &str, key: &str) -> Option<u64> {
        store.lock_inner().spaces.get(space).and_then(|s| s.dead.get(key).copied())
    }

    fn page_entry_keys(page: &SpacePage) -> Vec<&str> {
        page.changes.iter().filter(|c| !c.deleted).map(|c| c.key.as_str()).collect()
    }

    fn page_deleted_keys(page: &SpacePage) -> Vec<&str> {
        page.changes.iter().filter(|c| c.deleted).map(|c| c.key.as_str()).collect()
    }

    fn sync_all_typed(store: &SpaceStore, space: &str, cursor: Option<String>, limit: usize) -> Vec<SpacePage> {
        let mut pages = Vec::new();
        let mut cursor = cursor;
        loop {
            let page = store.sync_page(space, cursor.as_deref(), limit).expect("sync ok");
            cursor = page.next.clone();
            pages.push(page);
            assert!(pages.len() <= 64, "sync_all runaway cursor chain");
            if cursor.is_none() {
                break;
            }
        }
        pages
    }

    /// Upstream test follower semantics applied to typed pages: a
    /// delta applies entries+deletions at once; after a snapshot's
    /// last page (or before a delta), held keys no page held drop.
    fn apply_typed_page(state: &mut BTreeMap<String, String>, snapshot: &mut Option<std::collections::BTreeSet<String>>, page: &SpacePage) {
        if page.kind == PageKind::Delta {
            if let Some(held) = snapshot.take() {
                state.retain(|k, _| held.contains(k));
            }
        }
        for c in &page.changes {
            if !c.deleted {
                state.insert(c.key.clone(), c.value.clone().expect("live row value"));
            }
        }
        if page.kind == PageKind::Delta {
            for c in &page.changes {
                if c.deleted {
                    state.remove(&c.key);
                }
            }
        }
        if page.kind == PageKind::Snapshot {
            let held = snapshot.get_or_insert_with(std::collections::BTreeSet::new);
            for c in &page.changes {
                if !c.deleted {
                    held.insert(c.key.clone());
                }
            }
        }
        if page.next.is_none() {
            if let Some(held) = snapshot.take() {
                state.retain(|k, _| held.contains(k));
            }
        }
    }

    fn current_state(store: &SpaceStore, space: &str, limit: usize) -> BTreeMap<String, String> {
        let mut state = BTreeMap::new();
        let mut snapshot = None;
        for page in sync_all_typed(store, space, None, limit) {
            apply_typed_page(&mut state, &mut snapshot, &page);
        }
        state
    }

    #[test]
    fn purge_tombstones_noop_at_or_below_limit_keeps_newest_and_raises_floor() {
        // Below the limit (here: a, b, c deleted, `d` live — the
        // shape upstream purges with an explicit limit of 2): the
        // real purge keeps everything and the floor stays 0.
        let mut st = SpaceState {
            head: 7,
            live: [("d".to_string(), ("d".to_string(), 4))].into_iter().collect(),
            dead: [("a".to_string(), 5), ("b".to_string(), 6), ("c".to_string(), 7)]
                .into_iter()
                .collect(),
            order: ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect(),
            floor: 0,
            deletes_since_check: None,
        };
        purge_tombstones(&mut st);
        assert_eq!(st.dead.len(), 3);
        assert_eq!(st.floor, 0);
        assert_eq!(st.head, 7);

        // Above the limit: the oldest excess tombstones (revs 1, 2)
        // are purged, the newest `TOMBSTONE_LIMIT` stay, the floor
        // is the highest purged revision, and neither the head nor
        // live rows move (upstream `SpaceRows.purge`).
        let mut st = SpaceState {
            head: 20_000,
            live: [("survivor".to_string(), ("v".to_string(), 20_000))].into_iter().collect(),
            dead: seeded_dead(TOMBSTONE_LIMIT as u64 + 2, 1, "t").into_iter().collect(),
            order: Vec::new(),
            floor: 0,
            deletes_since_check: None,
        };
        purge_tombstones(&mut st);
        assert_eq!(st.dead.len(), TOMBSTONE_LIMIT);
        assert_eq!(st.floor, 2, "floor is the highest purged revision");
        assert_eq!(st.head, 20_000, "purge does not move the head");
        assert_eq!(st.live.get("survivor"), Some(&("v".to_string(), 20_000)));
        assert!(!st.dead.contains_key("t0") && !st.dead.contains_key("t1"), "oldest purged");
        assert_eq!(st.dead.get("t2"), Some(&3), "newest tombstones retained");

        // No tombstones at all: a no-op, floor stays 0.
        let mut empty = SpaceState::default();
        purge_tombstones(&mut empty);
        assert!(empty.dead.is_empty());
        assert_eq!(empty.floor, 0);
    }

    #[test]
    fn purge_tombstones_idempotent_and_floor_monotonic() {
        let mut st = SpaceState {
            head: TOMBSTONE_LIMIT as u64 + 1,
            live: BTreeMap::new(),
            dead: seeded_dead(TOMBSTONE_LIMIT as u64 + 1, 1, "t").into_iter().collect(),
            order: Vec::new(),
            floor: 0,
            deletes_since_check: None,
        };
        purge_tombstones(&mut st);
        assert_eq!((st.dead.len(), st.floor), (TOMBSTONE_LIMIT, 1));
        let after_first = st.dead.clone();
        // Idempotence: further purges at the limit change nothing.
        purge_tombstones(&mut st);
        purge_tombstones(&mut st);
        assert_eq!(st.dead, after_first);
        assert_eq!(st.floor, 1);

        // The floor never moves backwards: one newer tombstone
        // pushes the next-oldest retained tombstone out and the
        // floor advances to its revision.
        st.dead.insert("new".to_string(), TOMBSTONE_LIMIT as u64 + 2);
        st.head = TOMBSTONE_LIMIT as u64 + 2;
        purge_tombstones(&mut st);
        assert_eq!(st.dead.len(), TOMBSTONE_LIMIT);
        assert_eq!(st.floor, 2, "floor advanced to the newly purged revision");
        assert!(!st.dead.contains_key("t1"), "rev 2 tombstone purged");

        // Defensive monotonicity: even an (in reachable states
        // impossible) state whose floor exceeds every tombstone
        // revision keeps its floor — Rust takes `max(old, purged)`;
        // in reachable states the purged revision always exceeds
        // the old floor, matching upstream's overwrite.
        let mut st = SpaceState {
            head: TOMBSTONE_LIMIT as u64 + 1,
            live: BTreeMap::new(),
            dead: seeded_dead(TOMBSTONE_LIMIT as u64 + 1, 1, "t").into_iter().collect(),
            order: Vec::new(),
            floor: 5_000,
            deletes_since_check: None,
        };
        purge_tombstones(&mut st);
        assert_eq!(st.floor, 5_000, "floor never regresses");
        assert_eq!(st.dead.len(), TOMBSTONE_LIMIT);
    }

    #[test]
    fn remove_missing_or_dead_creates_no_revision_tombstone_or_purge_check() {
        let store = SpaceStore::new();
        let epoch = store.epoch();
        store.write("s", vec![set("a", "1")]).expect("seed write ok");
        // As a previous process left them: 10005 tombstones past
        // the limit, floor 0 (upstream cadence-leg staging).
        seed_dead(&store, "s", &seeded_dead(10_005, 2, "seed"), 10_006);

        // A set takes a revision but runs no purge check.
        let resp = store.write("s", vec![set("x", "1")]).expect("set ok");
        assert_eq!(resp["spaces"][0]["revision"], 10_007);
        assert_eq!((dead_len(&store, "s"), floor_of(&store, "s")), (10_005, 0));

        // `SpaceRows.remove` of a missing key: no revision, no
        // tombstone, and (unlike a tombstone-creating delete) no
        // purge check — the pre-seeded excess survives untouched.
        let resp = store.write("s", vec![del("missing")]).expect("missing delete ok");
        assert_eq!(resp["spaces"][0]["revision"], 10_007);
        assert_eq!(store.head("s"), 10_007);
        assert_eq!((dead_len(&store, "s"), floor_of(&store, "s")), (10_005, 0));
        assert_eq!(dead_rev(&store, "s", "missing"), None);

        // Deleting an already-dead key is likewise not a remove:
        // no revision and no check.
        let resp = store.write("s", vec![del("seed0")]).expect("dup delete ok");
        assert_eq!(resp["spaces"][0]["revision"], 10_007);
        assert_eq!((dead_len(&store, "s"), floor_of(&store, "s")), (10_005, 0));

        // The first tombstone-creating delete does check (first
        // check of this process): 10006 tombstones purge the
        // oldest 6 (revs 2..=7), floor 7, head unmoved by the purge.
        let resp = store.write("s", vec![del("a")]).expect("real delete ok");
        assert_eq!(resp["spaces"][0]["revision"], 10_008);
        assert_eq!((dead_len(&store, "s"), floor_of(&store, "s")), (TOMBSTONE_LIMIT, 7));
        assert_eq!(dead_rev(&store, "s", "seed5"), None, "rev 7 purged");
        assert_eq!(dead_rev(&store, "s", "seed6"), Some(8), "rev 8 retained");

        // Missing remove on a never-written space: head/floor 0,
        // no tombstone, and a delta from 0 is empty (the key is
        // not reported deleted).
        let resp = store.write("fresh", vec![del("never")]).expect("fresh delete ok");
        assert_eq!(resp["spaces"][0]["revision"], 0);
        assert_eq!(store.head("fresh"), 0);
        assert_eq!((dead_len(&store, "fresh"), floor_of(&store, "fresh")), (0, 0));
        let page = store.sync_page("fresh", Some(&format!("{epoch}.0")), 10).expect("sync ok");
        assert_eq!(page.kind, PageKind::Delta);
        assert!(page.changes.is_empty(), "missing key never appears as deleted");
    }

    #[test]
    fn tombstone_check_first_delete_then_every_64th_tombstone_creating_delete() {
        // Mirrors upstream `space-store.test.ts` cadence leg at
        // store level: seeded raw tombstones past the limit, then
        // only public writes drive the checks.
        let store = SpaceStore::new();
        seed_dead(&store, "app", &seeded_dead(10_005, 1, "t"), 10_005);
        let counts = |store: &SpaceStore| (dead_len(store, "app"), floor_of(store, "app"));

        // Sets and a missing delete run no check.
        let sets: Vec<(String, Option<String>)> = (0..PURGE_INTERVAL + 2).map(|i| set(&format!("k{i}"), &i.to_string())).collect();
        store.write("app", sets).expect("seed sets ok");
        store.write("app", vec![del("missing")]).expect("missing delete ok");
        assert_eq!(counts(&store), (TOMBSTONE_LIMIT + 5, 0));

        // First tombstone-creating delete of this process checks:
        // 10006 tombstones purge to the limit, floor = 6th rev.
        store.write("app", vec![del("k0")]).expect("first delete ok");
        assert_eq!(counts(&store), (TOMBSTONE_LIMIT, 6));

        // 63 further tombstone-creating deletes do not check; the
        // duplicate delete, the missing delete and the set in each
        // batch create no tombstone and do not count.
        for i in 0..PURGE_INTERVAL - 1 {
            let key = format!("k{}", i + 1);
            store
                .write("app", vec![del(&key), del(&key), del("missing"), set("written", &i.to_string())])
                .expect("cadence batch ok");
        }
        assert_eq!(counts(&store), (TOMBSTONE_LIMIT + PURGE_INTERVAL - 1, 6));

        // The 64th since the check checks again.
        store
            .write("app", vec![del(&format!("k{PURGE_INTERVAL}"))])
            .expect("64th delete ok");
        assert_eq!(counts(&store), (TOMBSTONE_LIMIT, 6 + PURGE_INTERVAL as u64));

        // One write creating PURGE_INTERVAL tombstones counts each
        // of them and checks once after the batch commits.
        let mut batch: Vec<(String, Option<String>)> = (0..PURGE_INTERVAL).map(|i| set(&format!("n{i}"), "1")).collect();
        batch.extend((0..PURGE_INTERVAL).map(|i| del(&format!("n{i}"))));
        store.write("app", batch).expect("interval batch ok");
        assert_eq!(counts(&store), (TOMBSTONE_LIMIT, 6 + 2 * PURGE_INTERVAL as u64));
    }

    #[test]
    fn cursor_below_floor_snapshots_at_and_above_floor_deltas() {
        // Exact upstream staging outcome (`space-store.test.ts`
        // floor leg): a,b,c,d at revs 1..4, `SpaceRows.remove`
        // a,b,c (revs 5,6,7), `purge(db, space, 2)` keeps the
        // newest two tombstones and floors at 5. Rust's purge has
        // no limit argument, so the post-purge state is seeded
        // directly; `purge_tombstones` derivation itself is pinned
        // by the tests above.
        let store = SpaceStore::new();
        let epoch = store.epoch();
        {
            let mut inner = store.lock_inner();
            let st = inner.spaces.entry("app".to_string()).or_insert_with(|| SpaceState {
                head: 7,
                live: [("d".to_string(), ("d".to_string(), 4))].into_iter().collect(),
                dead: [("b".to_string(), 6), ("c".to_string(), 7)].into_iter().collect(),
                order: ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect(),
                floor: 5,
                deletes_since_check: None,
            });
            assert_eq!(st.floor, 5);
        }

        // Below the floor (4): a snapshot — a delta could no
        // longer report that `a` was deleted at 5.
        let below = store.sync("app", Some(format!("{epoch}.4")), 10).expect("sync ok");
        assert_eq!(below["type"], "snapshot");
        assert_eq!(below["revision"], 7);
        assert_eq!(below["cursor"], format!("{epoch}.7"));
        assert_eq!(below["entries"], json!([{"key": "d", "value": "d"}]));
        assert!(below.get("deleted").is_none(), "snapshots carry no deleted");

        // At the floor (5): a delta naming only retained tombstones.
        let at = store.sync_page("app", Some(&format!("{epoch}.5")), 10).expect("sync ok");
        assert_eq!(at.kind, PageKind::Delta);
        assert_eq!(at.revision, 7);
        assert_eq!(page_deleted_keys(&at), ["b", "c"]);
        assert!(page_entry_keys(&at).is_empty());

        // Above the floor (6) and at the head (7).
        let above = store.sync_page("app", Some(&format!("{epoch}.6")), 10).expect("sync ok");
        assert_eq!(above.kind, PageKind::Delta);
        assert_eq!(page_deleted_keys(&above), ["c"]);
        let head_page = store.sync_page("app", Some(&format!("{epoch}.7")), 10).expect("sync ok");
        assert_eq!(head_page.kind, PageKind::Delta);
        assert!(head_page.changes.is_empty());
        assert_eq!(head_page.revision, 7);

        // Paging a delta that starts at the floor crosses no
        // snapshot boundary: limit-1 pages stay deltas and name
        // exactly the retained tombstones in revision order.
        let pages = sync_all_typed(&store, "app", Some(format!("{epoch}.5")), 1);
        assert_eq!(pages.len(), 2);
        assert!(pages.iter().all(|p| p.kind == PageKind::Delta));
        assert_eq!(page_deleted_keys(&pages[0]), ["b"]);
        assert_eq!(pages[0].revision, 6);
        assert_eq!(pages[0].next.as_deref(), Some(format!("{epoch}.6").as_str()));
        assert_eq!(page_deleted_keys(&pages[1]), ["c"]);
        assert_eq!(pages[1].revision, 7);
        assert!(pages[1].next.is_none());
    }

    #[test]
    fn subscribe_below_floor_resyncs_at_floor_replays_retained() {
        let store = SpaceStore::new();
        let epoch = store.epoch();
        {
            let mut inner = store.lock_inner();
            inner.spaces.insert(
                "app".to_string(),
                SpaceState {
                    head: 7,
                    live: [("d".to_string(), ("d".to_string(), 4))].into_iter().collect(),
                    dead: [("b".to_string(), 6), ("c".to_string(), 7)].into_iter().collect(),
                    order: ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect(),
                    floor: 5,
                    deletes_since_check: None,
                },
            );
        }

        // Below the floor: one resync, then live changes still flow.
        let (stream_id, mut rx) = store.attach();
        store
            .subscribe(
                &stream_id,
                &[SubscribeRequest {
                    space: "app".into(),
                    cursor: format!("{epoch}.4"),
                }],
            )
            .expect("subscribe ok");
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "experimental.space.resync");
        assert_eq!(frames[0]["data"], json!({"space": "app"}));
        store.write("app", vec![set("e", "5")]).expect("live write ok");
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "experimental.space.updated");
        assert_eq!(frames[0]["data"], json!({"space": "app", "key": "e", "value": "5", "revision": 8}));

        // At the floor: catch-up replays the retained tombstones
        // (as deleted frames) plus the live row written since —
        // no resync.
        let (stream_id, mut rx) = store.attach();
        store
            .subscribe(
                &stream_id,
                &[SubscribeRequest {
                    space: "app".into(),
                    cursor: format!("{epoch}.5"),
                }],
            )
            .expect("subscribe ok");
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["type"], "experimental.space.deleted");
        assert_eq!(frames[0]["data"], json!({"space": "app", "key": "b", "revision": 6}));
        assert_eq!(frames[1]["data"], json!({"space": "app", "key": "c", "revision": 7}));
        assert_eq!(frames[2]["data"], json!({"space": "app", "key": "e", "value": "5", "revision": 8}));
    }

    #[test]
    fn delta_page_purged_meanwhile_following_next_snapshots() {
        // Mirrors upstream "a delta page whose deletions were
        // purged meanwhile comes back as a snapshot" at store
        // level. The trigger there is raw `SpaceRows.remove(k2)`
        // + `purge(db, app, 2)` between pages; Rust has no
        // parameterised purge, so that post-purge state (k0 gone,
        // floor 511) is seeded directly and the floor-crossing
        // fallthrough in `build_page` is what is pinned here.
        let store = SpaceStore::new();
        let epoch = store.epoch();
        let ks: Vec<(String, Option<String>)> = (0..10).map(|i| set(&format!("k{i}"), &i.to_string())).collect();
        store.write("app", ks).expect("seed k ok");
        let us: Vec<(String, Option<String>)> = (0..500).map(|i| set(&format!("u{i}"), &i.to_string())).collect();
        store.write("app", us).expect("seed u ok");
        store.write("app", vec![del("k0"), del("k1")]).expect("delete k0 k1 ok");
        assert_eq!(store.head("app"), 512);

        // First delta page from the client's cursor (rev 10).
        let first = store.sync_page("app", Some(&format!("{epoch}.10")), 500).expect("sync ok");
        assert_eq!(first.kind, PageKind::Delta);
        assert_eq!(first.revision, 510);
        assert_eq!(first.cursor, format!("{epoch}.510"));
        assert_eq!(first.next.as_deref(), Some(format!("{epoch}.510").as_str()));
        assert_eq!(first.changes.len(), 500);
        assert_eq!(page_entry_keys(&first).first(), Some(&"u0"));
        assert_eq!(page_entry_keys(&first).last(), Some(&"u499"));
        assert!(page_deleted_keys(&first).is_empty());

        // Between pages: k2 is removed (rev 513) and its purge
        // drops k0's tombstone, raising the floor past the
        // in-flight delta cursor.
        store.write("app", vec![del("k2")]).expect("delete k2 ok");
        {
            let mut inner = store.lock_inner();
            let st = inner.spaces.get_mut("app").expect("app space");
            assert_eq!(st.dead.remove("k0"), Some(511));
            st.floor = 511;
        }
        assert_eq!(floor_of(&store, "app"), 511);

        // Following `next` (510, now below the floor) snapshots
        // instead of continuing the delta: 500 then 7 entries,
        // exactly upstream's page shapes.
        let rest = sync_all_typed(&store, "app", first.next.clone(), 500);
        assert_eq!(rest.len(), 2);
        assert!(rest.iter().all(|p| p.kind == PageKind::Snapshot));
        assert_eq!(rest[0].revision, 503);
        assert_eq!(rest[0].changes.len(), 500);
        let expected_first: Vec<String> = (3..10).map(|i| format!("k{i}")).chain((0..493).map(|i| format!("u{i}"))).collect();
        assert_eq!(
            page_entry_keys(&rest[0]),
            expected_first.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(rest[1].revision, 513);
        let expected_second: Vec<String> = (493..500).map(|i| format!("u{i}")).collect();
        assert_eq!(
            page_entry_keys(&rest[1]),
            expected_second.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert!(rest[1].next.is_none());

        // A follower holding the pre-purge state converges to
        // current, dropping k0/k1/k2.
        let mut held: BTreeMap<String, String> = (0..10).map(|i| (format!("k{i}"), i.to_string())).collect();
        let mut snapshot = None;
        apply_typed_page(&mut held, &mut snapshot, &first);
        for page in &rest {
            apply_typed_page(&mut held, &mut snapshot, page);
        }
        assert_eq!(held, current_state(&store, "app", 500));
        assert!(!held.contains_key("k0") && !held.contains_key("k1") && !held.contains_key("k2"));
        assert_eq!(held.len(), 507);
    }

    #[test]
    fn rewrite_after_purge_continues_revisions_without_reuse() {
        let store = SpaceStore::new();
        let epoch = store.epoch();
        store.write("app", vec![set("a", "1"), set("b", "2")]).expect("seed ok");
        store.write("app", vec![del("a"), del("b")]).expect("delete ok");
        // 10000 filler tombstones (revs 5..=10004) push the space
        // past the limit; the real purge then drops a@3 and b@4.
        seed_dead(&store, "app", &seeded_dead(10_000, 5, "f"), 10_004);
        {
            let mut inner = store.lock_inner();
            let st = inner.spaces.get_mut("app").expect("app space");
            purge_tombstones(st);
            assert_eq!(st.floor, 4);
            assert_eq!(st.head, 10_004, "purge does not move the head");
            assert!(!st.dead.contains_key("a") && !st.dead.contains_key("b"));
        }
        assert_eq!(dead_len(&store, "app"), TOMBSTONE_LIMIT);

        // Rewriting a purged key continues at head+1 — purged
        // revisions 3/4 are never reissued.
        let resp = store.write("app", vec![set("a", "back")]).expect("rewrite ok");
        assert_eq!(resp["spaces"][0]["revision"], 10_005);
        let delta = store.sync_page("app", Some(&format!("{epoch}.10004")), 10).expect("sync ok");
        assert_eq!(delta.kind, PageKind::Delta);
        assert_eq!(
            delta.changes,
            vec![PageChange {
                key: "a".into(),
                value: Some("back".into()),
                revision: 10_005,
                deleted: false
            }]
        );
        let snap = store.sync_page("app", None, 10).expect("sync ok");
        assert_eq!(page_entry_keys(&snap), ["a"], "b stays purged-gone, a revived");

        // Deleting the rewritten key is a fresh tombstone at the
        // next revision, visible to a delta from before the rewrite.
        let resp = store.write("app", vec![del("a")]).expect("re-delete ok");
        assert_eq!(resp["spaces"][0]["revision"], 10_006);
        let delta = store.sync_page("app", Some(&format!("{epoch}.10004")), 10).expect("sync ok");
        assert_eq!(delta.kind, PageKind::Delta);
        assert_eq!(page_deleted_keys(&delta), ["a"]);
        assert_eq!(delta.revision, 10_006);

        // And a below-floor cursor still snapshots post-purge state.
        let below = store.sync_page("app", Some(&format!("{epoch}.3")), 10).expect("sync ok");
        assert_eq!(below.kind, PageKind::Snapshot);
        assert_eq!(below.revision, 10_006);
        assert!(below.changes.is_empty());
    }

    #[test]
    fn floor_survives_restart_and_first_delete_rechecks() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("opencode-space-floor-restart-{}-{nanos}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let epoch = {
            let store = SpaceStore::with_persist_path(Some(path.clone()));
            store
                .write("app", vec![set("a", "a"), set("b", "b"), set("c", "c"), set("d", "d")])
                .expect("seed ok");
            store.write("app", vec![del("a"), del("b"), del("c")]).expect("delete ok");
            seed_dead(&store, "app", &seeded_dead(9_999, 8, "f"), 10_006);
            {
                let mut inner = store.lock_inner();
                let st = inner.spaces.get_mut("app").expect("app space");
                purge_tombstones(st);
                assert_eq!(st.floor, 6, "only a@5,b@6 purged past the limit");
            }
            // A public write persists the floor (and head).
            store.write("app", vec![set("e", "e")]).expect("persist write ok");
            store.epoch()
        };

        // Restart: same epoch and floor — below snapshots, at
        // the floor deltas (upstream "after a restart too").
        let store = SpaceStore::with_persist_path(Some(path.clone()));
        assert_eq!(store.epoch(), epoch);
        assert_eq!(store.head("app"), 10_007);
        assert_eq!(floor_of(&store, "app"), 6);
        let below = store.sync_page("app", Some(&format!("{epoch}.5")), 10).expect("sync ok");
        assert_eq!(below.kind, PageKind::Snapshot);
        assert_eq!(page_entry_keys(&below), ["d", "e"]);
        let at = store.sync_page("app", Some(&format!("{epoch}.6")), 10).expect("sync ok");
        assert_eq!(at.kind, PageKind::Delta);

        // A restarted store checks on its first tombstone-creating
        // delete: deleting z makes 10001 tombstones, the oldest
        // retained (c@7) is purged and the floor advances to 7.
        store.write("app", vec![set("z", "z")]).expect("set z ok");
        assert_eq!(floor_of(&store, "app"), 6, "sets do not check");
        store.write("app", vec![del("z")]).expect("delete z ok");
        assert_eq!(floor_of(&store, "app"), 7);
        assert_eq!(dead_len(&store, "app"), TOMBSTONE_LIMIT);
        let below = store.sync_page("app", Some(&format!("{epoch}.6")), 10).expect("sync ok");
        assert_eq!(below.kind, PageKind::Snapshot, "old floor is now below the floor");
        assert_eq!(page_entry_keys(&below), ["d", "e"]);
        let at = store.sync_page("app", Some(&format!("{epoch}.7")), 10).expect("sync ok");
        assert_eq!(at.kind, PageKind::Delta);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn subscribe_write_serialisations_deliver_each_change_once_in_order() {
        // Upstream stages "committed before the subscribe read,
        // delivered after it" with `hold()`/`Deferred`, pausing a
        // listener between commit and delivery. Rust has no such
        // gate: `write_batch` commits and delivers under the one
        // store lock (never held across `.await`), and `subscribe`
        // plans and delivers under the same lock, synchronously.
        // The committed-but-undelivered state is therefore
        // unreachable — a concurrent sync/subscribe blocks until
        // commit+delivery are both done. What remains pinnable
        // is the observable outcome for each lock serialisation:
        // every change is delivered exactly once, in revision
        // order. (The paused-stream overlapping-subscribe and
        // mid-catch-up-unsubscribe legs have no Rust pause point
        // at all; the sequential resubscribe outcome is pinned
        // in the third block.)
        let frame_data = |frames: &[Value]| frames.iter().map(|f| f["data"].clone()).collect::<Vec<_>>();

        // Write-before-subscribe: the committed change arrives
        // once as catch-up, the next change once live.
        {
            let store = SpaceStore::new();
            let epoch = store.epoch();
            store.write("app", vec![set("k", "1")]).expect("seed ok");
            store.write("app", vec![set("k", "2")]).expect("write-before-subscribe ok");
            let (stream_id, mut rx) = store.attach();
            store
                .subscribe(
                    &stream_id,
                    &[SubscribeRequest {
                        space: "app".into(),
                        cursor: format!("{epoch}.1"),
                    }],
                )
                .expect("subscribe ok");
            store.write("app", vec![set("k", "3")]).expect("live write ok");
            assert_eq!(
                frame_data(&drain(&mut rx)),
                vec![
                    json!({"space": "app", "key": "k", "value": "2", "revision": 2}),
                    json!({"space": "app", "key": "k", "value": "3", "revision": 3}),
                ]
            );
        }

        // Subscribe-before-write: both changes arrive live, once
        // each, in revision order.
        {
            let store = SpaceStore::new();
            let epoch = store.epoch();
            store.write("app", vec![set("k", "1")]).expect("seed ok");
            let (stream_id, mut rx) = store.attach();
            store
                .subscribe(
                    &stream_id,
                    &[SubscribeRequest {
                        space: "app".into(),
                        cursor: format!("{epoch}.1"),
                    }],
                )
                .expect("subscribe ok");
            assert!(drain(&mut rx).is_empty());
            store.write("app", vec![set("k", "2"), set("k", "3")]).expect("live writes ok");
            assert_eq!(
                frame_data(&drain(&mut rx)),
                vec![
                    json!({"space": "app", "key": "k", "value": "2", "revision": 2}),
                    json!({"space": "app", "key": "k", "value": "3", "revision": 3}),
                ]
            );
        }

        // Resubscribing the same space replaces its covered
        // revision: catch-up replays from the cursor once, then
        // the next change arrives once — not once per subscription.
        {
            let store = SpaceStore::new();
            let epoch = store.epoch();
            let (stream_id, mut rx) = store.attach();
            store
                .subscribe(
                    &stream_id,
                    &[SubscribeRequest {
                        space: "app".into(),
                        cursor: format!("{epoch}.0"),
                    }],
                )
                .expect("first subscribe ok");
            store.write("app", vec![set("k", "1")]).expect("write ok");
            store
                .subscribe(
                    &stream_id,
                    &[SubscribeRequest {
                        space: "app".into(),
                        cursor: format!("{epoch}.0"),
                    }],
                )
                .expect("resubscribe ok");
            store.write("app", vec![set("k", "2")]).expect("next write ok");
            assert_eq!(
                frame_data(&drain(&mut rx)),
                vec![
                    json!({"space": "app", "key": "k", "value": "1", "revision": 1}),
                    json!({"space": "app", "key": "k", "value": "1", "revision": 1}),
                    json!({"space": "app", "key": "k", "value": "2", "revision": 2}),
                ]
            );
        }
    }

    #[test]
    fn concurrent_crossing_writes_deliver_once_in_revision_order() {
        // The concurrent legs upstream forces with `hold()` +
        // Fibers ("writes sharing spaces take their locks in one
        // order" and "concurrent writes reach a subscribed stream
        // in revision order"): Rust takes the single store lock
        // once per `write_batch`, so crossing space orders cannot
        // deadlock and delivery (under the same lock) is in
        // revision order. Exact per-write heads are scheduling-
        // dependent without a gate, so this pins the scheduling-
        // independent invariants: completion, dense per-space
        // revisions, and stream frames exactly once in order.
        let store = SpaceStore::new();
        let epoch = store.epoch();
        let (stream_id, mut rx) = store.attach();
        store
            .subscribe(
                &stream_id,
                &[
                    SubscribeRequest {
                        space: "app".into(),
                        cursor: format!("{epoch}.0"),
                    },
                    SubscribeRequest {
                        space: "other".into(),
                        cursor: format!("{epoch}.0"),
                    },
                ],
            )
            .expect("subscribe ok");
        assert!(drain(&mut rx).is_empty());

        const WRITES_PER_THREAD: u64 = 25;
        std::thread::scope(|scope| {
            for tid in 0..2u64 {
                let store = &store;
                scope.spawn(move || {
                    for i in 0..WRITES_PER_THREAD {
                        let key = format!("t{tid}k{i}");
                        let value = format!("v-{key}");
                        let changes = if tid == 0 {
                            vec![
                                WriteChange::new("app", key.clone(), Some(value.clone())),
                                WriteChange::new("other", key.clone(), Some(value)),
                            ]
                        } else {
                            vec![
                                WriteChange::new("other", key.clone(), Some(value.clone())),
                                WriteChange::new("app", key.clone(), Some(value)),
                            ]
                        };
                        store.write_batch(&changes).expect("crossing write ok");
                    }
                });
            }
        });

        assert_eq!(store.head("app"), 2 * WRITES_PER_THREAD);
        assert_eq!(store.head("other"), 2 * WRITES_PER_THREAD);

        let frames = drain(&mut rx);
        assert_eq!(frames.len() as u64, 4 * WRITES_PER_THREAD, "each change delivered once");
        for space in ["app", "other"] {
            let revisions: Vec<u64> = frames
                .iter()
                .filter(|f| f["data"]["space"] == space)
                .map(|f| f["data"]["revision"].as_u64().expect("revision"))
                .collect();
            assert_eq!(
                revisions,
                (1..=2 * WRITES_PER_THREAD).collect::<Vec<_>>(),
                "{space} frames in revision order"
            );
            let snap = store.sync_page(space, None, 500).expect("sync ok");
            assert_eq!(snap.kind, PageKind::Snapshot);
            assert_eq!(snap.changes.len() as u64, 2 * WRITES_PER_THREAD);
            let mut revs: Vec<u64> = snap.changes.iter().map(|c| c.revision).collect();
            revs.sort_unstable();
            assert_eq!(revs, (1..=2 * WRITES_PER_THREAD).collect::<Vec<_>>(), "{space} revisions dense");
            for c in &snap.changes {
                assert_eq!(c.value.as_deref(), Some(format!("v-{}", c.key).as_str()));
            }
        }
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

    fn drain(rx: &mut mpsc::Receiver<Value>) -> Vec<Value> {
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
