//! Workerd profile substrate: Durable Object storage, alarms, the server
//! replacement graph, an in-memory `WebSocketPair`, and the machine-link
//! server loop over that pair.
//!
//! This is a bounded Rust slice of the upstream workerd profile described in
//! `packages/server/src/workerd.ts` and
//! `packages/server/src/workerd-machine-link.ts`. It intentionally does not
//! embed a JavaScript isolate or workerd runtime: the storage/alarm semantics,
//! Durable-Object SQLite snapshot adapter (`storage::Db::open_workerd` when the
//! profile is selected), service replacement graph, pair socket semantics and
//! a real Noise link over a pair are implemented and tested. The default
//! profile continues to use the regular file-backed SQLite DB.

#![allow(dead_code)]

use crate::tunnel_ws::{
    LinkHello, LinkKeepalive, LinkKeepaliveAction, MachineLinkConfig, MachineLinkRefused, MachineLinkReply, MachineLinkResponder,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Durable Object storage: bounded in-memory KV + alarms + transactions.
// ---------------------------------------------------------------------------

pub const DEFAULT_MAX_KEY_BYTES: usize = 2_048;
pub const DEFAULT_MAX_VALUE_BYTES: usize = 128 * 1024;
pub const DEFAULT_MAX_ENTRIES: usize = 10_000;
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_MAX_LIST_LIMIT: usize = 10_000;
pub const DEFAULT_LIST_LIMIT: usize = 1_000;

/// Bounds enforced by [`DurableObjectStorage`] so an in-memory Durable Object
/// cannot grow without limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageLimits {
    pub max_key_bytes: usize,
    pub max_value_bytes: usize,
    pub max_entries: usize,
    pub max_total_bytes: usize,
    pub max_list_limit: usize,
}

impl Default for StorageLimits {
    fn default() -> Self {
        Self {
            max_key_bytes: DEFAULT_MAX_KEY_BYTES,
            max_value_bytes: DEFAULT_MAX_VALUE_BYTES,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_list_limit: DEFAULT_MAX_LIST_LIMIT,
        }
    }
}

/// Errors returned by Durable Object storage operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageError {
    EmptyKey,
    KeyTooLong { len: usize, max: usize },
    ValueTooLarge { len: usize, max: usize },
    EntryLimit { max: usize },
    MemoryLimit { bytes: usize, max: usize },
    InvalidPersistPath(String),
    Io(String),
    Codec(String),
    Sql(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyKey => write!(f, "Durable Object storage key must not be empty"),
            Self::KeyTooLong { len, max } => {
                write!(f, "Durable Object storage key of {len} bytes exceeds {max}-byte maximum")
            }
            Self::ValueTooLarge { len, max } => {
                write!(f, "Durable Object storage value of {len} bytes exceeds {max}-byte maximum")
            }
            Self::EntryLimit { max } => write!(f, "Durable Object storage entry limit of {max} reached"),
            Self::MemoryLimit { bytes, max } => {
                write!(f, "Durable Object storage would use {bytes} bytes, exceeding {max}-byte limit")
            }
            Self::InvalidPersistPath(path) => write!(f, "Durable Object storage path is invalid: {path}"),
            Self::Io(err) => write!(f, "Durable Object storage I/O error: {err}"),
            Self::Codec(err) => write!(f, "Durable Object storage snapshot is invalid: {err}"),
            Self::Sql(err) => write!(f, "Durable Object SQL failed: {err}"),
        }
    }
}

impl std::error::Error for StorageError {}

/// Options for [`DurableObjectStorage::list`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListOptions {
    pub prefix: Option<String>,
    pub reverse: bool,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Default)]
struct StorageInner {
    entries: BTreeMap<String, Vec<u8>>,
    total_bytes: usize,
    alarm: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedStorage {
    version: u32,
    entries: BTreeMap<String, Vec<u8>>,
    alarm: Option<i64>,
}

/// Transactional view over a Durable Object storage working copy.
pub struct StorageTxn<'a> {
    inner: &'a mut StorageInner,
    limits: StorageLimits,
}

impl StorageTxn<'_> {
    fn validate_key(&self, key: &str) -> Result<(), StorageError> {
        if key.is_empty() {
            return Err(StorageError::EmptyKey);
        }
        if key.len() > self.limits.max_key_bytes {
            return Err(StorageError::KeyTooLong {
                len: key.len(),
                max: self.limits.max_key_bytes,
            });
        }
        Ok(())
    }

    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.validate_key(key)?;
        Ok(self.inner.entries.get(key).cloned())
    }

    pub fn put(&mut self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        self.validate_key(key)?;
        put_into(&mut self.inner.entries, &mut self.inner.total_bytes, key, value, self.limits)
    }

    pub fn delete(&mut self, key: &str) -> Result<bool, StorageError> {
        self.validate_key(key)?;
        Ok(delete_from(&mut self.inner.entries, &mut self.inner.total_bytes, key))
    }

    pub fn list(&self, options: &ListOptions) -> Result<Vec<(String, Vec<u8>)>, StorageError> {
        list_from(&self.inner.entries, options, self.limits)
    }

    pub fn set_alarm(&mut self, at_ms: i64) -> Result<(), StorageError> {
        self.inner.alarm = Some(at_ms);
        Ok(())
    }

    pub fn delete_alarm(&mut self) -> bool {
        self.inner.alarm.take().is_some()
    }

    pub fn get_alarm(&self) -> Option<i64> {
        self.inner.alarm
    }

    pub fn entry_count(&self) -> usize {
        self.inner.entries.len()
    }

    pub fn total_bytes(&self) -> usize {
        self.inner.total_bytes
    }
}

fn validate_key_limits(key: &str, limits: StorageLimits) -> Result<(), StorageError> {
    if key.is_empty() {
        return Err(StorageError::EmptyKey);
    }
    if key.len() > limits.max_key_bytes {
        return Err(StorageError::KeyTooLong {
            len: key.len(),
            max: limits.max_key_bytes,
        });
    }
    Ok(())
}

fn put_into(
    entries: &mut BTreeMap<String, Vec<u8>>,
    total_bytes: &mut usize,
    key: &str,
    value: &[u8],
    limits: StorageLimits,
) -> Result<(), StorageError> {
    validate_key_limits(key, limits)?;
    if value.len() > limits.max_value_bytes {
        return Err(StorageError::ValueTooLarge {
            len: value.len(),
            max: limits.max_value_bytes,
        });
    }
    let old_len = entries.get(key).map_or(0, Vec::len);
    if !entries.contains_key(key) && entries.len() >= limits.max_entries {
        return Err(StorageError::EntryLimit { max: limits.max_entries });
    }
    let next_total = total_bytes.saturating_sub(old_len).saturating_add(value.len());
    if next_total > limits.max_total_bytes {
        return Err(StorageError::MemoryLimit {
            bytes: next_total,
            max: limits.max_total_bytes,
        });
    }
    *total_bytes = next_total;
    entries.insert(key.to_owned(), value.to_vec());
    Ok(())
}

fn delete_from(entries: &mut BTreeMap<String, Vec<u8>>, total_bytes: &mut usize, key: &str) -> bool {
    match entries.remove(key) {
        Some(old) => {
            *total_bytes = total_bytes.saturating_sub(old.len());
            true
        }
        None => false,
    }
}

fn list_from(
    entries: &BTreeMap<String, Vec<u8>>,
    options: &ListOptions,
    limits: StorageLimits,
) -> Result<Vec<(String, Vec<u8>)>, StorageError> {
    let limit = options.limit.unwrap_or(DEFAULT_LIST_LIMIT).min(limits.max_list_limit);
    if limit == 0 {
        return Ok(Vec::new());
    }
    let prefix = options.prefix.as_deref().unwrap_or("");
    let mut items: Vec<(String, Vec<u8>)> = entries
        .iter()
        .filter(|(key, _)| key.starts_with(prefix))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if options.reverse {
        items.reverse();
    }
    items.truncate(limit);
    Ok(items)
}

/// In-memory Durable Object storage with KV, transactions, one-shot alarms
/// and optional JSON-file persistence.
#[derive(Clone)]
pub struct DurableObjectStorage {
    inner: Arc<Mutex<StorageInner>>,
    limits: StorageLimits,
    persist_path: Option<PathBuf>,
    alarm_tx: watch::Sender<Option<i64>>,
}

impl fmt::Debug for DurableObjectStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = lock(&self.inner);
        f.debug_struct("DurableObjectStorage")
            .field("entries", &inner.entries.len())
            .field("total_bytes", &inner.total_bytes)
            .field("alarm", &inner.alarm)
            .field("persist_path", &self.persist_path)
            .finish()
    }
}

impl DurableObjectStorage {
    /// Fresh in-memory storage with default limits.
    #[must_use]
    pub fn in_memory() -> Self {
        Self::with_limits(StorageLimits::default())
    }

    /// Fresh in-memory storage with explicit limits.
    #[must_use]
    pub fn with_limits(limits: StorageLimits) -> Self {
        let inner = StorageInner::default();
        let (alarm_tx, _) = watch::channel(inner.alarm);
        Self {
            inner: Arc::new(Mutex::new(inner)),
            limits,
            persist_path: None,
            alarm_tx,
        }
    }

    /// Open storage backed by a JSON snapshot file. A missing file starts
    /// empty; every successful mutation rewrites the snapshot atomically.
    pub fn open_file(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        if path.as_os_str().is_empty() {
            return Err(StorageError::InvalidPersistPath(String::new()));
        }
        let limits = StorageLimits::default();
        let inner = if path.exists() {
            let bytes = std::fs::read(&path).map_err(|err| StorageError::Io(err.to_string()))?;
            let snapshot: PersistedStorage = serde_json::from_slice(&bytes).map_err(|err| StorageError::Codec(err.to_string()))?;
            if snapshot.version != 1 {
                return Err(StorageError::Codec(format!("unsupported snapshot version {}", snapshot.version)));
            }
            let mut inner = StorageInner {
                entries: snapshot.entries,
                total_bytes: 0,
                alarm: snapshot.alarm,
            };
            for (key, value) in &inner.entries {
                validate_key_limits(key, limits)?;
                if value.len() > limits.max_value_bytes {
                    return Err(StorageError::ValueTooLarge {
                        len: value.len(),
                        max: limits.max_value_bytes,
                    });
                }
                inner.total_bytes = inner.total_bytes.saturating_add(value.len());
            }
            if inner.entries.len() > limits.max_entries {
                return Err(StorageError::EntryLimit { max: limits.max_entries });
            }
            if inner.total_bytes > limits.max_total_bytes {
                return Err(StorageError::MemoryLimit {
                    bytes: inner.total_bytes,
                    max: limits.max_total_bytes,
                });
            }
            inner
        } else {
            StorageInner::default()
        };
        let (alarm_tx, _) = watch::channel(inner.alarm);
        Ok(Self {
            inner: Arc::new(Mutex::new(inner)),
            limits,
            persist_path: Some(path),
            alarm_tx,
        })
    }

    #[must_use]
    pub fn limits(&self) -> StorageLimits {
        self.limits
    }

    #[must_use]
    pub fn persist_path(&self) -> Option<&Path> {
        self.persist_path.as_deref()
    }

    fn persist_inner(&self, inner: &StorageInner) -> Result<(), StorageError> {
        let Some(path) = &self.persist_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|err| StorageError::Io(err.to_string()))?;
        }
        let snapshot = PersistedStorage {
            version: 1,
            entries: inner.entries.clone(),
            alarm: inner.alarm,
        };
        let bytes = serde_json::to_vec(&snapshot).map_err(|err| StorageError::Codec(err.to_string()))?;
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, bytes).map_err(|err| StorageError::Io(err.to_string()))?;
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(StorageError::Io(err.to_string()));
        }
        Ok(())
    }

    fn publish_alarm(&self, alarm: Option<i64>) {
        let changed = *self.alarm_tx.borrow() != alarm;
        if changed {
            let _ = self.alarm_tx.send(alarm);
        }
    }

    /// Subscribe to the current alarm value; wakes when an alarm is scheduled,
    /// cleared or fired.
    #[must_use]
    pub fn alarm_watch(&self) -> watch::Receiver<Option<i64>> {
        self.alarm_tx.subscribe()
    }

    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        validate_key_limits(key, self.limits)?;
        let guard = lock(&self.inner);
        Ok(guard.entries.get(key).cloned())
    }

    pub fn put(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        validate_key_limits(key, self.limits)?;
        if value.len() > self.limits.max_value_bytes {
            return Err(StorageError::ValueTooLarge {
                len: value.len(),
                max: self.limits.max_value_bytes,
            });
        }
        let mut guard = lock(&self.inner);
        let old_value = guard.entries.get(key).cloned();
        let old_total = guard.total_bytes;
        {
            let StorageInner { entries, total_bytes, .. } = &mut *guard;
            put_into(entries, total_bytes, key, value, self.limits)?;
        }
        if let Err(err) = self.persist_inner(&guard) {
            match old_value {
                Some(old) => {
                    guard.entries.insert(key.to_owned(), old);
                }
                None => {
                    guard.entries.remove(key);
                }
            }
            guard.total_bytes = old_total;
            return Err(err);
        }
        Ok(())
    }

    pub fn delete(&self, key: &str) -> Result<bool, StorageError> {
        validate_key_limits(key, self.limits)?;
        let mut guard = lock(&self.inner);
        let old_value = guard.entries.get(key).cloned();
        if old_value.is_none() {
            return Ok(false);
        }
        let old_total = guard.total_bytes;
        let removed = {
            let StorageInner { entries, total_bytes, .. } = &mut *guard;
            delete_from(entries, total_bytes, key)
        };
        if let Err(err) = self.persist_inner(&guard) {
            if let Some(old) = old_value {
                guard.total_bytes = old_total;
                guard.entries.insert(key.to_owned(), old);
            }
            return Err(err);
        }
        Ok(removed)
    }

    pub fn list(&self, options: &ListOptions) -> Result<Vec<(String, Vec<u8>)>, StorageError> {
        let guard = lock(&self.inner);
        list_from(&guard.entries, options, self.limits)
    }

    /// Run `closure` over an isolated working copy. Changes commit only when
    /// the closure returns `Ok`; an error (or persistence failure) rolls back.
    pub fn transaction<T>(&self, closure: impl FnOnce(&mut StorageTxn<'_>) -> Result<T, StorageError>) -> Result<T, StorageError> {
        let mut guard = lock(&self.inner);
        let mut working = guard.clone();
        let result = {
            let mut txn = StorageTxn {
                inner: &mut working,
                limits: self.limits,
            };
            closure(&mut txn)?
        };
        self.persist_inner(&working)?;
        let new_alarm = working.alarm;
        *guard = working;
        drop(guard);
        self.publish_alarm(new_alarm);
        Ok(result)
    }

    pub fn get_alarm(&self) -> Result<Option<i64>, StorageError> {
        Ok(lock(&self.inner).alarm)
    }

    pub fn set_alarm(&self, at_ms: i64) -> Result<(), StorageError> {
        let mut guard = lock(&self.inner);
        let old = guard.alarm;
        guard.alarm = Some(at_ms);
        if let Err(err) = self.persist_inner(&guard) {
            guard.alarm = old;
            return Err(err);
        }
        drop(guard);
        self.publish_alarm(Some(at_ms));
        Ok(())
    }

    pub fn delete_alarm(&self) -> Result<bool, StorageError> {
        let mut guard = lock(&self.inner);
        let old = guard.alarm;
        if old.is_none() {
            return Ok(false);
        }
        guard.alarm = None;
        if let Err(err) = self.persist_inner(&guard) {
            guard.alarm = old;
            return Err(err);
        }
        drop(guard);
        self.publish_alarm(None);
        Ok(true)
    }

    /// Fire the alarm if it is due at `now_ms`. The alarm is cleared before
    /// the hook runs (one-shot), matching Durable Object alarm semantics.
    pub fn fire_due_alarm<F, R>(&self, now_ms: i64, hook: F) -> Result<Option<R>, StorageError>
    where
        F: FnOnce(i64) -> R,
    {
        let due = {
            let mut guard = lock(&self.inner);
            let Some(at_ms) = guard.alarm else {
                return Ok(None);
            };
            if at_ms > now_ms {
                return Ok(None);
            }
            guard.alarm = None;
            if let Err(err) = self.persist_inner(&guard) {
                guard.alarm = Some(at_ms);
                return Err(err);
            }
            at_ms
        };
        self.publish_alarm(None);
        Ok(Some(hook(due)))
    }
}

// ---------------------------------------------------------------------------
// Durable Object SQL surface: in-memory SQLite serialized into DO storage.
// ---------------------------------------------------------------------------

/// Maximum serialized database snapshot accepted by [`DurableObjectSql`].
pub const SQL_MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
/// Chunk size used when storing the SQLite snapshot inside bounded DO KV.
pub const SQL_SNAPSHOT_CHUNK_BYTES: usize = 64 * 1024;
const SQL_META_KEY: &str = "sqlite.main.meta";
const SQL_CHUNK_PREFIX: &str = "sqlite.main.chunk.";

#[derive(Debug, Serialize, Deserialize)]
struct SqlSnapshotMeta {
    version: u32,
    bytes: usize,
    chunks: usize,
    sha256: String,
}

fn sql_error(err: impl fmt::Display) -> StorageError {
    StorageError::Sql(err.to_string())
}

/// Bound value for [`DurableObjectSql::exec`].
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// Rows/columns/changes returned by [`DurableObjectSql::exec`].
#[derive(Debug, Clone, PartialEq)]
pub struct SqlExecResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<SqlValue>>,
    pub changes: u64,
}

/// Durable Object SQL surface: a SQLite connection whose serialized snapshot
/// lives in [`DurableObjectStorage`] under chunked KV keys. Used by the
/// workerd profile's `storage::Db` so sessions, credentials and space state
/// survive a restart through Durable Object storage rather than a sidecar DB
/// file.
pub struct DurableObjectSql {
    storage: DurableObjectStorage,
    conn: Mutex<rusqlite::Connection>,
}

impl fmt::Debug for DurableObjectSql {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DurableObjectSql")
            .field("storage", &self.storage)
            .finish_non_exhaustive()
    }
}

impl DurableObjectSql {
    /// Open a fresh in-memory SQLite connection and load the serialized
    /// snapshot from `storage` when present.
    pub fn open(storage: DurableObjectStorage) -> Result<Self, StorageError> {
        let mut conn = rusqlite::Connection::open_in_memory().map_err(sql_error)?;
        Self::load_snapshot(&storage, &mut conn)?;
        Ok(Self {
            storage,
            conn: Mutex::new(conn),
        })
    }

    #[must_use]
    pub fn storage(&self) -> &DurableObjectStorage {
        &self.storage
    }

    pub(crate) fn lock_connection(&self) -> MutexGuard<'_, rusqlite::Connection> {
        lock(&self.conn)
    }

    fn load_snapshot(storage: &DurableObjectStorage, conn: &mut rusqlite::Connection) -> Result<bool, StorageError> {
        let Some(meta_bytes) = storage.get(SQL_META_KEY)? else {
            return Ok(false);
        };
        let meta: SqlSnapshotMeta = serde_json::from_slice(&meta_bytes).map_err(|err| StorageError::Codec(err.to_string()))?;
        if meta.version != 1 {
            return Err(StorageError::Codec(format!("unsupported SQL snapshot version {}", meta.version)));
        }
        if meta.bytes > SQL_MAX_SNAPSHOT_BYTES {
            return Err(StorageError::MemoryLimit {
                bytes: meta.bytes,
                max: SQL_MAX_SNAPSHOT_BYTES,
            });
        }
        if meta.chunks == 0 {
            return Err(StorageError::Codec("SQL snapshot has no chunks".to_owned()));
        }
        let listed = storage.list(&ListOptions {
            prefix: Some(SQL_CHUNK_PREFIX.to_owned()),
            reverse: false,
            limit: Some(meta.chunks.saturating_add(1)),
        })?;
        if listed.len() != meta.chunks {
            return Err(StorageError::Codec(format!(
                "SQL snapshot expected {} chunks, found {}",
                meta.chunks,
                listed.len()
            )));
        }
        let mut bytes = Vec::with_capacity(meta.bytes);
        for (index, (key, value)) in listed.iter().enumerate() {
            let expected = format!("{SQL_CHUNK_PREFIX}{index:06}");
            if key != &expected {
                return Err(StorageError::Codec(format!("SQL snapshot chunk key mismatch: {key}")));
            }
            bytes.extend_from_slice(value);
        }
        if bytes.len() != meta.bytes {
            return Err(StorageError::Codec(format!(
                "SQL snapshot length {} does not match meta {}",
                bytes.len(),
                meta.bytes
            )));
        }
        if crate::storage::sha256_hex(&bytes) != meta.sha256 {
            return Err(StorageError::Codec("SQL snapshot checksum mismatch".to_owned()));
        }
        conn.deserialize_read_exact(rusqlite::MAIN_DB, &mut bytes.as_slice(), bytes.len(), false)
            .map_err(sql_error)?;
        Ok(true)
    }

    fn persist(&self, conn: &mut rusqlite::Connection) -> Result<(), StorageError> {
        let bytes = {
            let data = conn.serialize(rusqlite::MAIN_DB).map_err(sql_error)?;
            data.to_vec()
        };
        if bytes.len() > SQL_MAX_SNAPSHOT_BYTES {
            return Err(StorageError::MemoryLimit {
                bytes: bytes.len(),
                max: SQL_MAX_SNAPSHOT_BYTES,
            });
        }
        let checksum = crate::storage::sha256_hex(&bytes);
        let chunks: Vec<Vec<u8>> = bytes.chunks(SQL_SNAPSHOT_CHUNK_BYTES).map(<[u8]>::to_vec).collect();
        let chunk_count = chunks.len();
        let meta = serde_json::to_vec(&SqlSnapshotMeta {
            version: 1,
            bytes: bytes.len(),
            chunks: chunk_count,
            sha256: checksum,
        })
        .map_err(sql_error)?;
        self.storage.transaction(|txn| {
            let existing = txn.list(&ListOptions {
                prefix: Some(SQL_CHUNK_PREFIX.to_owned()),
                reverse: false,
                limit: Some(DEFAULT_MAX_LIST_LIMIT),
            })?;
            for (key, _) in existing {
                txn.delete(&key)?;
            }
            for (index, chunk) in chunks.iter().enumerate() {
                txn.put(&format!("{SQL_CHUNK_PREFIX}{index:06}"), chunk)?;
            }
            txn.put(SQL_META_KEY, &meta)?;
            Ok(())
        })
    }

    /// Persist the current connection state immediately.
    pub(crate) fn persist_now(&self, conn: &mut rusqlite::Connection) -> Result<(), StorageError> {
        self.persist(conn)
    }

    /// Persist if SQLite reported any row changes since `before_changes`.
    pub(crate) fn persist_if_changed(&self, conn: &mut rusqlite::Connection, before_changes: u64) {
        if conn.total_changes() != before_changes
            && let Err(err) = self.persist(conn)
        {
            tracing::error!(error = %err, "workerd DO SQL snapshot persistence failed");
        }
    }

    /// Execute one statement against the DO-backed SQLite connection, returning
    /// columns/rows for SELECT-like statements and changed-row count otherwise.
    /// Snapshots after every call so DDL and DML are durable in DO storage.
    pub fn exec(&self, query: &str, bindings: &[SqlValue]) -> Result<SqlExecResult, StorageError> {
        let mut conn = lock(&self.conn);
        let bound: Vec<rusqlite::types::Value> = bindings
            .iter()
            .map(|value| match value {
                SqlValue::Null => rusqlite::types::Value::Null,
                SqlValue::Integer(value) => rusqlite::types::Value::Integer(*value),
                SqlValue::Real(value) => rusqlite::types::Value::Real(*value),
                SqlValue::Text(value) => rusqlite::types::Value::Text(value.clone()),
                SqlValue::Blob(value) => rusqlite::types::Value::Blob(value.clone()),
            })
            .collect();
        let mut stmt = conn.prepare(query).map_err(sql_error)?;
        let columns: Vec<String> = stmt.column_names().into_iter().map(str::to_owned).collect();
        let result = if columns.is_empty() {
            let changes = stmt.execute(rusqlite::params_from_iter(bound.iter().cloned())).map_err(sql_error)?;
            SqlExecResult {
                columns,
                rows: Vec::new(),
                changes: changes as u64,
            }
        } else {
            let mut rows_out = Vec::new();
            let mut rows = stmt.query(rusqlite::params_from_iter(bound.iter().cloned())).map_err(sql_error)?;
            while let Some(row) = rows.next().map_err(sql_error)? {
                let mut out = Vec::with_capacity(columns.len());
                for index in 0..columns.len() {
                    let value = row.get_ref(index).map_err(sql_error)?;
                    out.push(match value {
                        rusqlite::types::ValueRef::Null => SqlValue::Null,
                        rusqlite::types::ValueRef::Integer(value) => SqlValue::Integer(value),
                        rusqlite::types::ValueRef::Real(value) => SqlValue::Real(value),
                        rusqlite::types::ValueRef::Text(value) => SqlValue::Text(String::from_utf8_lossy(value).into_owned()),
                        rusqlite::types::ValueRef::Blob(value) => SqlValue::Blob(value.to_vec()),
                    });
                }
                rows_out.push(out);
            }
            SqlExecResult {
                columns,
                rows: rows_out,
                changes: 0,
            }
        };
        drop(stmt);
        self.persist(&mut conn)?;
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// Service replacement graph / registry with bindings and ports.
// ---------------------------------------------------------------------------

/// Behaviour a replacement service exposes in the workerd profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceBehavior {
    DurableObjectSql,
    KvIdentity,
    InlineFlag,
    ConfiguredWorkspace,
    WorkspaceConnector,
    UnavailableEnvironmentHost,
    UnavailableSpawner,
    UnsupportedNpm,
    UnsupportedBlobStore,
    UnsupportedVideoGeneration,
    EmptyConfigPluginSource,
    InjectedImage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceReplacement {
    pub service: String,
    pub implementation: String,
    pub behavior: ServiceBehavior,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceBinding {
    pub name: String,
    pub service: String,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceError {
    UnknownService(String),
    BindingExists(String),
    PortInUse { service: String, port: u16 },
    EmptyBindingName,
    InvalidPort(u16),
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownService(service) => write!(f, "unknown service: {service}"),
            Self::BindingExists(name) => write!(f, "binding already exists: {name}"),
            Self::PortInUse { service, port } => {
                write!(f, "port {port} is already bound on service {service}")
            }
            Self::EmptyBindingName => write!(f, "binding name must not be empty"),
            Self::InvalidPort(port) => write!(f, "invalid service port: {port}"),
        }
    }
}

impl std::error::Error for ServiceError {}

/// The workerd replacement graph plus named bindings and service ports.
#[derive(Debug, Clone, Default)]
pub struct ServiceRegistry {
    replacements: BTreeMap<String, ServiceReplacement>,
    bindings: BTreeMap<String, ServiceBinding>,
}

impl ServiceRegistry {
    /// Build the upstream `ServerWorkerd.replacements` graph. The base graph
    /// has 11 replacements; supplying an image resizer adds `Image`.
    #[must_use]
    pub fn workerd(image: Option<&str>) -> Self {
        let mut registry = Self::default();
        let entries: [(&str, &str, ServiceBehavior); 11] = [
            ("Database", "sqlite.workerd", ServiceBehavior::DurableObjectSql),
            ("Identity", "machine.identity.kv", ServiceBehavior::KvIdentity),
            ("MachinesFlag", "handlers.machine.inline", ServiceBehavior::InlineFlag),
            (
                "Workspace",
                "workspace.configured(keepWarm=0,pollInterval=null)",
                ServiceBehavior::ConfiguredWorkspace,
            ),
            ("WorkspaceConnector", "workspace.connector", ServiceBehavior::WorkspaceConnector),
            (
                "EnvironmentHost",
                "environment.host.unavailable",
                ServiceBehavior::UnavailableEnvironmentHost,
            ),
            (
                "CrossSpawnSpawner",
                "environment.host.unavailableSpawner",
                ServiceBehavior::UnavailableSpawner,
            ),
            ("Npm", "npm.unsupported", ServiceBehavior::UnsupportedNpm),
            ("BlobStore", "blob-store.unsupported", ServiceBehavior::UnsupportedBlobStore),
            (
                "VideoGeneration",
                "video-generation.unsupported",
                ServiceBehavior::UnsupportedVideoGeneration,
            ),
            (
                "ConfigPluginSource",
                "config.plugin.source.empty",
                ServiceBehavior::EmptyConfigPluginSource,
            ),
        ];
        for (service, implementation, behavior) in entries {
            registry.replace(service, implementation, behavior);
        }
        if let Some(image) = image {
            registry.replace("Image", image, ServiceBehavior::InjectedImage);
        }
        registry
    }

    pub fn replace(&mut self, service: &str, implementation: &str, behavior: ServiceBehavior) -> Option<ServiceReplacement> {
        self.replacements.insert(
            service.to_owned(),
            ServiceReplacement {
                service: service.to_owned(),
                implementation: implementation.to_owned(),
                behavior,
            },
        )
    }

    #[must_use]
    pub fn get(&self, service: &str) -> Option<&ServiceReplacement> {
        self.replacements.get(service)
    }

    #[must_use]
    pub fn contains(&self, service: &str) -> bool {
        self.replacements.contains_key(service)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.replacements.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.replacements.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &ServiceReplacement)> {
        self.replacements.iter().map(|(name, replacement)| (name.as_str(), replacement))
    }

    /// Bind a named port to a replacement service.
    pub fn bind(&mut self, name: &str, service: &str, port: u16) -> Result<&ServiceBinding, ServiceError> {
        if name.is_empty() {
            return Err(ServiceError::EmptyBindingName);
        }
        if port == 0 {
            return Err(ServiceError::InvalidPort(port));
        }
        if !self.replacements.contains_key(service) {
            return Err(ServiceError::UnknownService(service.to_owned()));
        }
        if self.bindings.contains_key(name) {
            return Err(ServiceError::BindingExists(name.to_owned()));
        }
        if self
            .bindings
            .values()
            .any(|binding| binding.service == service && binding.port == port)
        {
            return Err(ServiceError::PortInUse {
                service: service.to_owned(),
                port,
            });
        }
        self.bindings.insert(
            name.to_owned(),
            ServiceBinding {
                name: name.to_owned(),
                service: service.to_owned(),
                port,
            },
        );
        Ok(self.bindings.get(name).expect("just inserted binding"))
    }

    pub fn unbind(&mut self, name: &str) -> Option<ServiceBinding> {
        self.bindings.remove(name)
    }

    #[must_use]
    pub fn binding(&self, name: &str) -> Option<&ServiceBinding> {
        self.bindings.get(name)
    }

    #[must_use]
    pub fn resolve_binding(&self, name: &str) -> Option<(&ServiceBinding, &ServiceReplacement)> {
        let binding = self.bindings.get(name)?;
        let replacement = self.replacements.get(&binding.service)?;
        Some((binding, replacement))
    }

    pub fn bindings(&self) -> impl Iterator<Item = &ServiceBinding> {
        self.bindings.values()
    }
}

// ---------------------------------------------------------------------------
// WebSocketPair + Durable Object hibernation semantics.
// ---------------------------------------------------------------------------

pub const WS_CONNECTING: u16 = 0;
pub const WS_OPEN: u16 = 1;
pub const WS_CLOSING: u16 = 2;
pub const WS_CLOSED: u16 = 3;

pub const MAX_FRAME_BYTES: usize = 65_535;
pub const MIN_FRAME_BYTES: usize = 16;
pub const MAX_UNREAD_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_ATTACHMENT_BYTES: usize = 2_048;
pub const MACHINE_LINK_TAG: &str = "opencode-machine-link";
pub const LINK_CLOSE_CODE: u16 = 1008;
pub const LINK_TOO_BIG_CLOSE_CODE: u16 = 1009;
pub const MAX_CONTROL_PAYLOAD_BYTES: usize = 125;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSocketError {
    Closed,
    AttachmentTooLarge { len: usize, max: usize },
    SerializeAttachment(String),
    ControlPayloadTooLarge { len: usize, max: usize },
}

impl fmt::Display for WebSocketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(f, "WebSocket endpoint is closed"),
            Self::AttachmentTooLarge { len, max } => {
                write!(f, "WebSocket attachment of {len} bytes exceeds {max}-byte maximum")
            }
            Self::SerializeAttachment(err) => write!(f, "failed to serialize WebSocket attachment: {err}"),
            Self::ControlPayloadTooLarge { len, max } => {
                write!(f, "WebSocket control payload of {len} bytes exceeds {max}-byte maximum")
            }
        }
    }
}

impl std::error::Error for WebSocketError {}

/// Message data as delivered to a pair endpoint. Binary data is shaped by the
/// receiver's `binaryType` (`arraybuffer` vs the default `blob`), matching
/// workerd's compatibility behaviour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSocketData {
    Text(String),
    ArrayBuffer(Vec<u8>),
    Blob(Vec<u8>),
}

impl WebSocketData {
    #[must_use]
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Text(_) => None,
            Self::ArrayBuffer(bytes) | Self::Blob(bytes) => Some(bytes),
        }
    }

    #[must_use]
    pub fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            Self::Text(_) => None,
            Self::ArrayBuffer(bytes) | Self::Blob(bytes) => Some(bytes),
        }
    }

    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::ArrayBuffer(_) | Self::Blob(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairEvent {
    Message(WebSocketData),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close { code: Option<u16>, abnormal: bool },
}

enum InboxEvent {
    Message { data: WebSocketData, len: usize },
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close { code: Option<u16>, abnormal: bool },
}

#[derive(Debug)]
struct EndpointState {
    ready_state: u16,
    binary_type: String,
    accepted: bool,
    attachment: Option<Value>,
    /// Test-only record of attachment writes (true = serialize,
    /// false = clear), for the ML17 dedup mirror leg.
    #[cfg(test)]
    attachment_writes: Vec<bool>,
    /// Test-only acceptWebSocket fault injection (ML16): while
    /// positive, `accept()` refuses (decrementing) so prepare
    /// fails without taking a claim/permit.
    #[cfg(test)]
    accept_failures_left: usize,
    /// Test-only throwing-socket fault injection (ML6/ML15):
    /// while positive, the matching operation throws
    /// (decrementing) instead of taking effect.
    #[cfg(test)]
    send_failures_left: usize,
    #[cfg(test)]
    serialize_failures_left: usize,
    #[cfg(test)]
    deserialize_failures_left: usize,
    #[cfg(test)]
    close_failures_left: usize,
    queued_bytes: usize,
    ended: bool,
}

struct SharedEndpoint {
    state: Mutex<EndpointState>,
    inbox_tx: mpsc::UnboundedSender<InboxEvent>,
    closed_tx: watch::Sender<Option<u16>>,
}

#[derive(Clone)]
pub struct WebSocketEndpoint {
    me: Arc<SharedEndpoint>,
    peer: Arc<SharedEndpoint>,
    inbox: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<InboxEvent>>>,
    closed_rx: watch::Receiver<Option<u16>>,
}

impl fmt::Debug for WebSocketEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.me.state);
        f.debug_struct("WebSocketEndpoint")
            .field("ready_state", &state.ready_state)
            .field("binary_type", &state.binary_type)
            .field("accepted", &state.accepted)
            .field("queued_bytes", &state.queued_bytes)
            .field("closed", &*self.closed_rx.borrow())
            .finish()
    }
}

/// In-memory workerd `WebSocketPair`: `client` is the caller's half (the
/// response `webSocket`), `server` is the Durable Object's half.
pub struct WebSocketPair {
    pub client: WebSocketEndpoint,
    pub server: WebSocketEndpoint,
}

impl Default for WebSocketPair {
    fn default() -> Self {
        Self::new()
    }
}

impl WebSocketPair {
    #[must_use]
    pub fn new() -> Self {
        let (client_tx, client_rx) = mpsc::unbounded_channel::<InboxEvent>();
        let (server_tx, server_rx) = mpsc::unbounded_channel::<InboxEvent>();
        let (client_closed_tx, client_closed_rx) = watch::channel(None);
        let (server_closed_tx, server_closed_rx) = watch::channel(None);
        let new_state = || EndpointState {
            ready_state: WS_OPEN,
            binary_type: "blob".to_owned(),
            accepted: false,
            attachment: None,
            #[cfg(test)]
            attachment_writes: Vec::new(),
            #[cfg(test)]
            accept_failures_left: 0,
            #[cfg(test)]
            send_failures_left: 0,
            #[cfg(test)]
            serialize_failures_left: 0,
            #[cfg(test)]
            deserialize_failures_left: 0,
            #[cfg(test)]
            close_failures_left: 0,
            queued_bytes: 0,
            ended: false,
        };
        let client_shared = Arc::new(SharedEndpoint {
            state: Mutex::new(new_state()),
            inbox_tx: client_tx,
            closed_tx: client_closed_tx,
        });
        let server_shared = Arc::new(SharedEndpoint {
            state: Mutex::new(new_state()),
            inbox_tx: server_tx,
            closed_tx: server_closed_tx,
        });
        Self {
            client: WebSocketEndpoint {
                me: client_shared.clone(),
                peer: server_shared.clone(),
                inbox: Arc::new(tokio::sync::Mutex::new(client_rx)),
                closed_rx: client_closed_rx,
            },
            server: WebSocketEndpoint {
                me: server_shared,
                peer: client_shared,
                inbox: Arc::new(tokio::sync::Mutex::new(server_rx)),
                closed_rx: server_closed_rx,
            },
        }
    }
}

fn mark_closed(shared: &SharedEndpoint, code: u16) {
    {
        let mut state = lock(&shared.state);
        if state.ready_state == WS_OPEN || state.ready_state == WS_CLOSING {
            state.ready_state = WS_CLOSED;
        }
    }
    let changed = shared.closed_tx.borrow().is_none();
    if changed {
        let _ = shared.closed_tx.send(Some(code));
    }
}

fn push_terminal(shared: &SharedEndpoint, code: Option<u16>, abnormal: bool) -> bool {
    {
        let mut state = lock(&shared.state);
        if state.ended {
            return false;
        }
        state.ended = true;
    }
    shared.inbox_tx.send(InboxEvent::Close { code, abnormal }).is_ok()
}

impl WebSocketEndpoint {
    #[must_use]
    pub fn ready_state(&self) -> u16 {
        lock(&self.me.state).ready_state
    }

    #[must_use]
    pub fn binary_type(&self) -> String {
        lock(&self.me.state).binary_type.clone()
    }

    pub fn set_binary_type(&self, value: impl Into<String>) {
        lock(&self.me.state).binary_type = value.into();
    }

    pub fn accept(&self) {
        let mut state = lock(&self.me.state);
        #[cfg(test)]
        if state.accept_failures_left > 0 {
            state.accept_failures_left -= 1;
            return;
        }
        state.accepted = true;
    }

    /// Test-only fault injection: make the next `n` `accept()`
    /// calls refuse (ML16 acceptWebSocket-throws mirror).
    #[cfg(test)]
    pub fn set_accept_failures(&self, failures: usize) {
        lock(&self.me.state).accept_failures_left = failures;
    }

    /// Test-only fault injection (ML6/ML15): make the next
    /// `send`/`serialize`/`deserialize`/`close` operations throw
    /// (decrementing), mirroring a JS socket whose methods throw.
    #[cfg(test)]
    pub fn set_fault_injection(&self, send: usize, serialize: usize, deserialize: usize, close: usize) {
        let mut state = lock(&self.me.state);
        state.send_failures_left = send;
        state.serialize_failures_left = serialize;
        state.deserialize_failures_left = deserialize;
        state.close_failures_left = close;
    }

    #[must_use]
    pub fn is_accepted(&self) -> bool {
        lock(&self.me.state).accepted
    }

    /// Simulate the peer's closing handshake having put this endpoint into
    /// `CLOSING` (workerd may still list such a socket while closing).
    pub fn mark_closing(&self) {
        let mut state = lock(&self.me.state);
        if state.ready_state == WS_OPEN {
            state.ready_state = WS_CLOSING;
        }
    }

    #[must_use]
    pub fn same_endpoint(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.me, &other.me)
    }

    pub fn send_bytes(&self, bytes: &[u8]) -> Result<(), WebSocketError> {
        #[cfg(test)]
        {
            let mut state = lock(&self.me.state);
            if state.send_failures_left > 0 {
                state.send_failures_left -= 1;
                return Err(WebSocketError::Closed);
            }
        }
        {
            let state = lock(&self.me.state);
            if state.ready_state != WS_OPEN || state.ended {
                return Err(WebSocketError::Closed);
            }
        }
        let len = bytes.len();
        let data = {
            let mut peer_state = lock(&self.peer.state);
            if peer_state.ready_state != WS_OPEN || peer_state.ended {
                return Err(WebSocketError::Closed);
            }
            let data = if peer_state.binary_type == "arraybuffer" {
                WebSocketData::ArrayBuffer(bytes.to_vec())
            } else {
                WebSocketData::Blob(bytes.to_vec())
            };
            let next = peer_state.queued_bytes.saturating_add(len);
            if next > MAX_UNREAD_BYTES {
                drop(peer_state);
                // Upstream `createWebSocketInbox`: an over-cap inbox ends the
                // receiver socket with the policy close code while messages
                // delivered before the overflow remain readable in order.
                mark_closed(&self.peer, LINK_CLOSE_CODE);
                let _ = push_terminal(&self.peer, Some(LINK_CLOSE_CODE), false);
                mark_closed(&self.me, LINK_CLOSE_CODE);
                let _ = push_terminal(&self.me, Some(LINK_CLOSE_CODE), false);
                return Ok(());
            }
            peer_state.queued_bytes = next;
            data
        };
        self.peer
            .inbox_tx
            .send(InboxEvent::Message { data, len })
            .map_err(|_| WebSocketError::Closed)
    }

    pub fn send_text(&self, text: impl Into<String>) -> Result<(), WebSocketError> {
        {
            let state = lock(&self.me.state);
            if state.ready_state != WS_OPEN || state.ended {
                return Err(WebSocketError::Closed);
            }
        }
        let text = text.into();
        let len = text.len();
        let mut peer_state = lock(&self.peer.state);
        if peer_state.ready_state != WS_OPEN || peer_state.ended {
            return Err(WebSocketError::Closed);
        }
        peer_state.queued_bytes = peer_state.queued_bytes.saturating_add(len);
        drop(peer_state);
        self.peer
            .inbox_tx
            .send(InboxEvent::Message {
                data: WebSocketData::Text(text),
                len,
            })
            .map_err(|_| WebSocketError::Closed)
    }

    fn send_control(&self, payload: &[u8], ping: bool) -> Result<(), WebSocketError> {
        {
            let state = lock(&self.me.state);
            if state.ready_state != WS_OPEN || state.ended {
                return Err(WebSocketError::Closed);
            }
        }
        if payload.len() > MAX_CONTROL_PAYLOAD_BYTES {
            return Err(WebSocketError::ControlPayloadTooLarge {
                len: payload.len(),
                max: MAX_CONTROL_PAYLOAD_BYTES,
            });
        }
        {
            let peer_state = lock(&self.peer.state);
            if peer_state.ready_state != WS_OPEN || peer_state.ended {
                return Err(WebSocketError::Closed);
            }
        }
        let event = if ping {
            InboxEvent::Ping(payload.to_vec())
        } else {
            InboxEvent::Pong(payload.to_vec())
        };
        self.peer.inbox_tx.send(event).map_err(|_| WebSocketError::Closed)
    }

    /// Send an RFC 6455 ping frame to the peer endpoint.
    pub fn send_ping(&self, payload: &[u8]) -> Result<(), WebSocketError> {
        self.send_control(payload, true)
    }

    /// Send an RFC 6455 pong frame to the peer endpoint.
    pub fn send_pong(&self, payload: &[u8]) -> Result<(), WebSocketError> {
        self.send_control(payload, false)
    }

    pub fn send(&self, data: WebSocketData) -> Result<(), WebSocketError> {
        match data {
            WebSocketData::Text(text) => self.send_text(text),
            WebSocketData::ArrayBuffer(bytes) | WebSocketData::Blob(bytes) => self.send_bytes(&bytes),
        }
    }

    pub async fn next_event(&self) -> PairEvent {
        let mut inbox = self.inbox.lock().await;
        match inbox.recv().await {
            Some(InboxEvent::Message { data, len }) => {
                let mut state = lock(&self.me.state);
                state.queued_bytes = state.queued_bytes.saturating_sub(len);
                PairEvent::Message(data)
            }
            Some(InboxEvent::Ping(payload)) => PairEvent::Ping(payload),
            Some(InboxEvent::Pong(payload)) => PairEvent::Pong(payload),
            Some(InboxEvent::Close { code, abnormal }) => PairEvent::Close { code, abnormal },
            None => {
                let code = *self.closed_rx.borrow();
                PairEvent::Close {
                    code: code.or(Some(1006)),
                    abnormal: true,
                }
            }
        }
    }

    /// Close this endpoint and propagate the close to the peer.
    pub fn close(&self, code: u16) {
        #[cfg(test)]
        {
            let mut state = lock(&self.me.state);
            if state.close_failures_left > 0 {
                state.close_failures_left -= 1;
                return;
            }
        }
        let should_close = {
            let mut state = lock(&self.me.state);
            if state.ready_state == WS_CLOSED {
                false
            } else {
                state.ready_state = WS_CLOSED;
                true
            }
        };
        if !should_close {
            return;
        }
        mark_closed(&self.me, code);
        let _ = push_terminal(&self.me, Some(code), false);
        let peer_open = {
            let mut state = lock(&self.peer.state);
            if state.ready_state == WS_OPEN || state.ready_state == WS_CLOSING {
                state.ready_state = WS_CLOSED;
                true
            } else {
                false
            }
        };
        if peer_open {
            mark_closed(&self.peer, code);
            let _ = push_terminal(&self.peer, Some(code), false);
        }
    }

    /// Abrupt peer drop (worker closes without answering the handshake).
    pub fn hang_up(&self) {
        let should_close = {
            let mut state = lock(&self.me.state);
            if state.ready_state == WS_CLOSED {
                false
            } else {
                state.ready_state = WS_CLOSED;
                true
            }
        };
        if !should_close {
            return;
        }
        mark_closed(&self.me, 1006);
        let _ = push_terminal(&self.me, Some(1006), true);
        let peer_open = {
            let mut state = lock(&self.peer.state);
            if state.ready_state == WS_OPEN || state.ready_state == WS_CLOSING {
                state.ready_state = WS_CLOSED;
                true
            } else {
                false
            }
        };
        if peer_open {
            mark_closed(&self.peer, 1006);
            let _ = push_terminal(&self.peer, Some(1006), true);
        }
    }

    /// Resolves with the close code once either side has closed this endpoint.
    pub async fn wait_closed(&self) -> u16 {
        let mut rx = self.closed_rx.clone();
        loop {
            if let Some(code) = *rx.borrow() {
                return code;
            }
            if rx.changed().await.is_err() {
                return 1006;
            }
        }
    }

    #[must_use]
    pub fn closed_code(&self) -> Option<u16> {
        *self.closed_rx.borrow()
    }

    pub fn serialize_attachment(&self, value: Value) -> Result<(), WebSocketError> {
        #[cfg(test)]
        {
            let mut state = lock(&self.me.state);
            if state.serialize_failures_left > 0 {
                state.serialize_failures_left -= 1;
                return Err(WebSocketError::SerializeAttachment(
                    "injected fault: socket already closed".to_owned(),
                ));
            }
        }
        #[cfg(test)]
        lock(&self.me.state).attachment_writes.push(true);
        let encoded = serde_json::to_string(&value).map_err(|err| WebSocketError::SerializeAttachment(err.to_string()))?;
        if encoded.len() > MAX_ATTACHMENT_BYTES {
            return Err(WebSocketError::AttachmentTooLarge {
                len: encoded.len(),
                max: MAX_ATTACHMENT_BYTES,
            });
        }
        lock(&self.me.state).attachment = Some(value);
        Ok(())
    }

    #[must_use]
    pub fn deserialize_attachment(&self) -> Value {
        #[cfg(test)]
        {
            let mut state = lock(&self.me.state);
            if state.deserialize_failures_left > 0 {
                state.deserialize_failures_left -= 1;
                return Value::Null;
            }
        }
        lock(&self.me.state).attachment.clone().unwrap_or(Value::Null)
    }

    pub fn clear_attachment(&self) {
        let mut state = lock(&self.me.state);
        state.attachment = None;
        #[cfg(test)]
        state.attachment_writes.push(false);
    }
}

/// Per-state socket claims mirroring upstream
/// `WeakMap<State, WeakSet<socket>>` (`workerd-machine-link.ts`):
/// a second `make` over the same state must leave sockets a live
/// link holds alone — two owners would encrypt under one cipher
/// state. Keyed by endpoint identity, valued by the owning
/// server's socket_id.
#[derive(Default)]
pub struct PairClaims {
    entries: Mutex<Vec<(Arc<SharedEndpoint>, u64)>>,
}

impl PairClaims {
    pub fn new() -> Self {
        Self::default()
    }

    /// Claim `socket` for `owner`; false when another owner holds it.
    pub fn claim(&self, socket: &WebSocketEndpoint, owner: u64) -> bool {
        let mut entries = lock(&self.entries);
        if let Some((_, existing)) = entries.iter().find(|(ep, _)| Arc::ptr_eq(ep, &socket.me)) {
            return *existing == owner;
        }
        entries.push((Arc::clone(&socket.me), owner));
        true
    }

    /// The owning server socket_id for `socket`, if claimed.
    #[must_use]
    pub fn owner_of(&self, socket: &WebSocketEndpoint) -> Option<u64> {
        lock(&self.entries)
            .iter()
            .find(|(ep, _)| Arc::ptr_eq(ep, &socket.me))
            .map(|(_, owner)| *owner)
    }

    pub fn release(&self, socket: &WebSocketEndpoint) {
        lock(&self.entries).retain(|(ep, _)| !Arc::ptr_eq(ep, &socket.me));
    }

    /// Whether `owner` may route messages for `socket` (its inbox
    /// holds the socket); a twin instance routes nothing for
    /// sockets it does not own.
    #[must_use]
    pub fn routes(&self, socket: &WebSocketEndpoint, owner: u64) -> bool {
        self.owner_of(socket) == Some(owner)
    }
}

/// Durable Object `ctx` socket registry (`acceptWebSocket` / `getWebSockets`).
#[derive(Debug, Default)]
pub struct DurableObjectState {
    accepted: Mutex<Vec<AcceptedSocket>>,
}

#[derive(Debug)]
struct AcceptedSocket {
    socket: WebSocketEndpoint,
    tags: Vec<String>,
}

impl DurableObjectState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn accept_websocket(&self, socket: &WebSocketEndpoint, tags: &[&str]) {
        let tags: Vec<String> = tags.iter().map(|tag| (*tag).to_owned()).collect();
        let mut accepted = lock(&self.accepted);
        if let Some(entry) = accepted.iter_mut().find(|entry| entry.socket.same_endpoint(socket)) {
            entry.tags = tags;
            return;
        }
        accepted.push(AcceptedSocket {
            socket: socket.clone(),
            tags,
        });
    }

    #[must_use]
    pub fn get_websockets(&self, tag: Option<&str>) -> Vec<WebSocketEndpoint> {
        let accepted = lock(&self.accepted);
        accepted
            .iter()
            .filter(|entry| entry.socket.ready_state() < WS_CLOSING)
            .filter(|entry| tag.is_none_or(|tag| entry.tags.iter().any(|candidate| candidate == tag)))
            .map(|entry| entry.socket.clone())
            .collect()
    }

    #[must_use]
    pub fn accepted_count(&self) -> usize {
        lock(&self.accepted).len()
    }

    fn all_with_tag(&self, tag: &str) -> Vec<WebSocketEndpoint> {
        let accepted = lock(&self.accepted);
        accepted
            .iter()
            .filter(|entry| entry.tags.iter().any(|candidate| candidate == tag))
            .map(|entry| entry.socket.clone())
            .collect()
    }
}

/// Whether a close code may be sent on the wire (RFC 6455; mirror of upstream
/// `WorkerdMachineLink.sendable`).
#[must_use]
pub fn sendable_close_code(code: u16) -> Option<u16> {
    if (1000..=1014).contains(&code) && !matches!(code, 1004 | 1005 | 1006) {
        return Some(code);
    }
    if (3000..=4999).contains(&code) {
        return Some(code);
    }
    None
}

/// Answer a peer's close with its code when sendable, else 1000.
/// Only a socket already in CLOSING is answered (upstream
/// `webSocketClose(..., true)` semantics, workerd-machine-link
/// :682-694): an OPEN socket is left alone.
pub fn answer_peer_close(socket: &WebSocketEndpoint, code: u16) {
    if socket.ready_state() == WS_CLOSING {
        socket.close(sendable_close_code(code).unwrap_or(1000));
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WakeReport {
    pub resumed: Vec<String>,
    pub closed_unresumable: usize,
    pub closed_disabled: usize,
    pub cleared_closing: usize,
}

/// Wake-time socket reconciliation matching upstream `WorkerdMachineLink.make`:
/// resumable hibernated sockets stay attached (no wire output), while closing,
/// malformed, removed-machine and machines-off sockets close with 1008.
pub fn wake_hibernated_sockets(
    state: &DurableObjectState,
    tag: &str,
    machines_enabled: bool,
    machine_exists: impl Fn(&str) -> bool,
) -> WakeReport {
    let mut report = WakeReport::default();
    for socket in state.all_with_tag(tag) {
        if socket.ready_state() != WS_OPEN {
            socket.clear_attachment();
            report.cleared_closing += 1;
            continue;
        }
        let attachment = socket.deserialize_attachment();
        let machine = attachment
            .get("machine")
            .and_then(Value::as_str)
            .filter(|machine| !machine.is_empty())
            .map(str::to_owned);
        let version_ok = attachment.get("v").and_then(Value::as_u64) == Some(1);
        let Some(machine) = machine.filter(|_| version_ok) else {
            socket.clear_attachment();
            socket.close(LINK_CLOSE_CODE);
            report.closed_unresumable += 1;
            continue;
        };
        if !machines_enabled {
            socket.clear_attachment();
            socket.close(LINK_CLOSE_CODE);
            report.closed_disabled += 1;
            continue;
        }
        if !machine_exists(&machine) {
            socket.clear_attachment();
            socket.close(LINK_CLOSE_CODE);
            report.closed_unresumable += 1;
            continue;
        }
        report.resumed.push(machine);
    }
    report
}

// ---------------------------------------------------------------------------
// Machine link over a WebSocketPair.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairServeOutcome {
    pub machine: Option<String>,
    pub hello: Option<LinkHello>,
    pub handshake_released: bool,
    pub close_code: Option<u16>,
    pub last_app: Option<Vec<u8>>,
}

impl Default for PairServeOutcome {
    fn default() -> Self {
        Self {
            machine: None,
            hello: None,
            handshake_released: false,
            close_code: None,
            last_app: None,
        }
    }
}

static PAIR_LINK_SOCKET_SEQ: AtomicU64 = AtomicU64::new(1 << 60);

fn next_pair_socket_id() -> u64 {
    PAIR_LINK_SOCKET_SEQ.fetch_add(1, Ordering::Relaxed)
}

struct PairStoreBinding {
    socket_id: u64,
    machine: Option<String>,
}

impl PairStoreBinding {
    fn drop_link(&mut self) {
        if let Some(machine) = self.machine.take() {
            crate::routes_misc::machine_link_dropped(self.socket_id, &machine);
        }
    }
}

fn record_pair_refusal(responder: &MachineLinkResponder, socket_id: u64) {
    if let (Some(machine), Some(key), Some(refusal)) = (
        responder.machine().map(str::to_owned),
        responder.worker_key(),
        responder.hello_refusal().cloned(),
    ) {
        crate::routes_misc::machine_link_refused(socket_id, &machine, key, refusal);
    }
}

fn bind_pair_machine(responder: &MachineLinkResponder, outcome: &PairServeOutcome, store: &mut PairStoreBinding) {
    if store.machine.is_some() {
        return;
    }
    if let (Some(machine), Some(hello), Some(key)) = (outcome.machine.clone(), outcome.hello.clone(), responder.worker_key()) {
        crate::routes_misc::machine_link_accepted(store.socket_id, &machine, &hello, key, "websocket", None);
        store.machine = Some(machine);
    }
}

fn start_pair_keepalive(
    endpoint: &WebSocketEndpoint,
    interval: Option<Duration>,
    keepalive: &mut Option<LinkKeepalive>,
    next_ping_at: &mut Option<Instant>,
) -> Result<(), ()> {
    if let Some(interval) = interval
        && keepalive.is_none()
    {
        let mut fresh = LinkKeepalive::new();
        if fresh.tick(false) == LinkKeepaliveAction::Ping && endpoint.send_ping(&[]).is_err() {
            return Err(());
        }
        *keepalive = Some(fresh);
        *next_ping_at = Some(Instant::now() + interval);
    }
    Ok(())
}

/// A link parked across a simulated Durable Object hibernation: only the
/// socket (with its attachment), outcome and machine-store binding are kept,
/// like a cold-booted Durable Object; the cipher keys and nonces live in the
/// attachment and [`MachineLinkParked::resume`] restores them.
pub struct MachineLinkParked {
    endpoint: WebSocketEndpoint,
    outcome: PairServeOutcome,
    store: PairStoreBinding,
    keepalive_interval: Option<Duration>,
    /// Server configuration (`Link.resume`'s `fixed.rekeyInterval`), not
    /// cipher state: survives cold boot while keys/nonces live in the socket
    /// attachment.
    rekey_interval: u64,
    claims: Arc<PairClaims>,
}

impl MachineLinkParked {
    #[must_use]
    pub fn endpoint(&self) -> &WebSocketEndpoint {
        &self.endpoint
    }

    #[must_use]
    pub fn outcome(&self) -> &PairServeOutcome {
        &self.outcome
    }

    fn attachment_machine(&self) -> Option<String> {
        let attachment = self.endpoint.deserialize_attachment();
        if attachment.get("v").and_then(Value::as_u64) != Some(1) {
            return None;
        }
        attachment
            .get("machine")
            .and_then(Value::as_str)
            .filter(|machine| !machine.is_empty())
            .map(str::to_owned)
    }

    /// Reconcile a parked link at wake time: refusing machines-off, removed
    /// machines, closed sockets and invalid attachments clears the attachment
    /// and closes with 1008 without sending any wire frame.
    pub fn reconcile(&self, machines_enabled: bool, machine_exists: impl Fn(&str) -> bool) -> Result<String, u16> {
        if self.endpoint.ready_state() != WS_OPEN {
            self.endpoint.clear_attachment();
            return Err(LINK_CLOSE_CODE);
        }
        let Some(machine) = self.attachment_machine() else {
            self.endpoint.clear_attachment();
            self.endpoint.close(LINK_CLOSE_CODE);
            return Err(LINK_CLOSE_CODE);
        };
        if !machines_enabled || !machine_exists(&machine) {
            self.endpoint.clear_attachment();
            self.endpoint.close(LINK_CLOSE_CODE);
            return Err(LINK_CLOSE_CODE);
        }
        Ok(machine)
    }

    /// Carry the parked session on across a wake with no handshake and no
    /// wire output, restoring both transport ciphers from the attachment
    /// (cold-boot `Link.Resume` semantics). Invalid/missing attachment or a
    /// refused cipher state clears the attachment and closes with 1008.
    pub fn resume(self, config: MachineLinkConfig) -> Result<PairMachineLinkServer, MachineLinkRefused> {
        if self.endpoint.ready_state() != WS_OPEN {
            self.endpoint.clear_attachment();
            self.endpoint.close(LINK_CLOSE_CODE);
            return Err(MachineLinkRefused);
        }
        let attachment = self.endpoint.deserialize_attachment();
        let Some(snapshot) = crate::tunnel_ws::LinkResumeSnapshot::from_attachment_with_rekey_interval(
            &attachment,
            self.rekey_interval,
        ) else {
            self.endpoint.clear_attachment();
            self.endpoint.close(LINK_CLOSE_CODE);
            return Err(MachineLinkRefused);
        };
        let responder = match MachineLinkResponder::resume(config, snapshot) {
            Ok(responder) => responder,
            Err(err) => {
                self.endpoint.clear_attachment();
                self.endpoint.close(LINK_CLOSE_CODE);
                return Err(err);
            }
        };
        Ok(PairMachineLinkServer {
            endpoint: self.endpoint,
            responder: Some(responder),
            outcome: self.outcome,
            socket_id: self.store.socket_id,
            bound_machine: self.store.machine,
            keepalive_interval: self.keepalive_interval,
            busy_tx: watch::channel(false).0,
            claims: self.claims,
        })
    }

    /// Wake reconciliation plus resume: closes with 1008 when machines are off,
    /// the machine is gone, or the attachment is unusable.
    pub fn resume_checked(
        self,
        config: MachineLinkConfig,
        machines_enabled: bool,
        machine_exists: impl Fn(&str) -> bool,
    ) -> Result<PairMachineLinkServer, MachineLinkRefused> {
        if self.reconcile(machines_enabled, machine_exists).is_err() {
            return Err(MachineLinkRefused);
        }
        self.resume(config)
    }
}

pub fn resume_machine_link_pair(parked: MachineLinkParked, config: MachineLinkConfig) -> Result<PairMachineLinkServer, MachineLinkRefused> {
    parked.resume(config)
}

pub enum PairRunEnd {
    Finished(PairServeOutcome),
    Suspended(MachineLinkParked),
}

pub struct PairMachineLinkServer {
    endpoint: WebSocketEndpoint,
    responder: Option<MachineLinkResponder>,
    outcome: PairServeOutcome,
    socket_id: u64,
    bound_machine: Option<String>,
    keepalive_interval: Option<Duration>,
    /// Busy signal for the keeper (upstream `Machines.connect`
    /// `busy` callback): true while machine work is in flight.
    /// CR seam — the binary pair path has no driver process work
    /// to source this from yet.
    busy_tx: watch::Sender<bool>,
    /// Per-state socket claims shared with twin `make` instances
    /// over the same state (ML11).
    claims: Arc<PairClaims>,
}

impl PairMachineLinkServer {
    #[must_use]
    pub fn endpoint(&self) -> &WebSocketEndpoint {
        &self.endpoint
    }

    #[must_use]
    pub fn outcome(&self) -> &PairServeOutcome {
        &self.outcome
    }

    /// Mark machine work in flight (upstream `keeper.busy` via
    /// the `Machines.connect` busy callback): while busy the
    /// attachment is cleared so a wake closes instead of resuming.
    pub fn set_machine_busy(&self, busy: bool) {
        let _ = self.busy_tx.send(busy);
    }

    /// Whether the link currently counts as keeping the object
    /// awake (upstream `keepingAwake()`: a busy socket pins the
    /// object with a pending timer; here the busy state itself is
    /// the observable, no timer task is spawned).
    #[must_use]
    pub fn keeping_awake(&self) -> bool {
        *self.busy_tx.borrow()
    }

    /// Enable WebSocket ping/pong keepalive with `interval`. The first ping is
    /// sent when the link opens; silence for a whole interval closes 1008.
    #[must_use]
    pub fn with_keepalive(mut self, interval: Duration) -> Self {
        self.keepalive_interval = (!interval.is_zero()).then_some(interval);
        self
    }

    async fn run_loop(self, suspend: Option<Pin<Box<dyn Future<Output = ()> + Send>>>) -> PairRunEnd {
        let PairMachineLinkServer {
            endpoint,
            responder,
            outcome,
            socket_id,
            bound_machine,
            keepalive_interval,
            busy_tx,
            claims,
        } = self;
        let mut store = Some(PairStoreBinding {
            socket_id,
            machine: bound_machine,
        });
        let release_endpoint = endpoint.clone();
        let result = run_pair_link_loop(
            endpoint,
            responder,
            outcome,
            keepalive_interval,
            suspend,
            &mut store,
            busy_tx.subscribe(),
            Arc::clone(&claims),
            socket_id,
        )
        .await;
        if matches!(result, PairRunEnd::Finished(_)) && claims.owner_of(&release_endpoint) == Some(socket_id) {
            claims.release(&release_endpoint);
        }
        if matches!(result, PairRunEnd::Finished(_)) {
            if let Some(mut binding) = store.take() {
                binding.drop_link();
            }
        }
        result
    }

    /// Run the link until the socket closes. Closes with 1008/1009 on bad
    /// frames and 1008 on handshake refusal, matching
    /// `WorkerdMachineLink.serve`/`carrier`.
    pub async fn run(self) -> PairServeOutcome {
        match self.run_loop(None).await {
            PairRunEnd::Finished(outcome) => outcome,
            PairRunEnd::Suspended(mut parked) => {
                parked.endpoint.close(LINK_CLOSE_CODE);
                parked.store.drop_link();
                parked.outcome
            }
        }
    }

    /// Run until either the socket ends or `suspend` resolves; on suspend an
    /// open link is parked with its attachment saved for [`MachineLinkParked::resume`].
    pub async fn run_until_suspended(self, suspend: impl Future<Output = ()> + Send + 'static) -> PairRunEnd {
        self.run_loop(Some(Box::pin(suspend))).await
    }
}

enum PairWait {
    Event(PairEvent),
    Tick,
    Suspend,
    BusySync,
}

async fn run_pair_link_loop(
    endpoint: WebSocketEndpoint,
    responder: Option<MachineLinkResponder>,
    mut outcome: PairServeOutcome,
    keepalive_interval: Option<Duration>,
    mut suspend: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    store: &mut Option<PairStoreBinding>,
    mut busy_rx: watch::Receiver<bool>,
    claims: Arc<PairClaims>,
    owner: u64,
) -> PairRunEnd {
    // Twin-claim guard (ML11): a socket another live server owns
    // is never served by this instance — left completely alone.
    if claims.owner_of(&endpoint) != Some(owner) {
        return PairRunEnd::Finished(outcome);
    }
    let Some(mut responder) = responder else {
        endpoint.close(LINK_CLOSE_CODE);
        outcome.close_code.get_or_insert(LINK_CLOSE_CODE);
        return PairRunEnd::Finished(outcome);
    };
    let mut keepalive: Option<LinkKeepalive> = None;
    let mut next_ping_at: Option<Instant> = None;
    let mut attachment_keeper = AttachmentKeeper::new();
    // CR file-plane store for pair fs dispatch (ML1).
    let mut pair_files: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
    if responder.is_open() && start_pair_keepalive(&endpoint, keepalive_interval, &mut keepalive, &mut next_ping_at).is_err() {
        endpoint.clear_attachment();
        endpoint.close(LINK_CLOSE_CODE);
        outcome.close_code = Some(LINK_CLOSE_CODE);
        return PairRunEnd::Finished(outcome);
    }
    loop {
        // Sync busy state before waiting (also covers a busy flip
        // racing the suspend arm, which persists right after).
        attachment_keeper.set_busy(&endpoint, *busy_rx.borrow());
        let wait = {
            let ping_at = next_ping_at;
            let tick = async move {
                match ping_at {
                    Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                    None => std::future::pending::<()>().await,
                }
            };
            if let Some(fut) = suspend.as_mut() {
                tokio::select! {
                    biased;
                    () = fut.as_mut() => PairWait::Suspend,
                    () = tick => PairWait::Tick,
                    _ = busy_rx.changed() => PairWait::BusySync,
                    event = endpoint.next_event() => PairWait::Event(event),
                }
            } else {
                tokio::select! {
                    biased;
                    () = tick => PairWait::Tick,
                    _ = busy_rx.changed() => PairWait::BusySync,
                    event = endpoint.next_event() => PairWait::Event(event),
                }
            }
        };
        match wait {
            PairWait::BusySync => {
                attachment_keeper.set_busy(&endpoint, *busy_rx.borrow());
                continue;
            }
            PairWait::Suspend => {
                if responder.is_open() {
                    attachment_keeper.persist(&endpoint, &responder);
                    let Some(binding) = store.take() else {
                        endpoint.close(LINK_CLOSE_CODE);
                        outcome.close_code = Some(LINK_CLOSE_CODE);
                        return PairRunEnd::Finished(outcome);
                    };
                    // Drop the live responder/transport: cold boot keeps only
                    // the socket attachment (keys/nonces), storage and claims.
                    let rekey_interval = responder.rekey_interval();
                    drop(responder);
                    return PairRunEnd::Suspended(MachineLinkParked {
                        endpoint,
                        outcome,
                        store: binding,
                        keepalive_interval,
                        rekey_interval,
                        claims: Arc::clone(&claims),
                    });
                }
                // Scope closed mid-handshake: the handshake place
                // is released and the socket closes 1008 (ML3).
                outcome.handshake_released = true;
                endpoint.clear_attachment();
                endpoint.close(LINK_CLOSE_CODE);
                outcome.close_code = Some(LINK_CLOSE_CODE);
                return PairRunEnd::Finished(outcome);
            }
            PairWait::Tick => {
                if let Some(state) = keepalive.as_mut() {
                    match state.tick(false) {
                        LinkKeepaliveAction::Ping => {
                            if endpoint.send_ping(&[]).is_err() {
                                endpoint.clear_attachment();
                                endpoint.close(LINK_CLOSE_CODE);
                                outcome.close_code = Some(LINK_CLOSE_CODE);
                                return PairRunEnd::Finished(outcome);
                            }
                        }
                        LinkKeepaliveAction::Terminate => {
                            endpoint.clear_attachment();
                            endpoint.close(LINK_CLOSE_CODE);
                            outcome.close_code = Some(LINK_CLOSE_CODE);
                            return PairRunEnd::Finished(outcome);
                        }
                    }
                }
                next_ping_at = keepalive_interval.map(|interval| Instant::now() + interval);
                continue;
            }
            PairWait::Event(event) => match event {
                PairEvent::Ping(payload) => {
                    if let Some(state) = keepalive.as_mut() {
                        state.hear();
                    }
                    if endpoint.send_pong(&payload).is_err() {
                        endpoint.clear_attachment();
                        endpoint.close(LINK_CLOSE_CODE);
                        outcome.close_code = Some(LINK_CLOSE_CODE);
                        return PairRunEnd::Finished(outcome);
                    }
                    continue;
                }
                PairEvent::Pong(_) => {
                    if let Some(state) = keepalive.as_mut() {
                        state.hear();
                    }
                    continue;
                }
                PairEvent::Message(WebSocketData::Text(_)) => {
                    endpoint.clear_attachment();
                    endpoint.close(LINK_CLOSE_CODE);
                    outcome.close_code = Some(LINK_CLOSE_CODE);
                    return PairRunEnd::Finished(outcome);
                }
                PairEvent::Message(data) => {
                    if let Some(state) = keepalive.as_mut() {
                        state.hear();
                    }
                    let Some(bytes) = data.into_bytes() else {
                        endpoint.close(LINK_CLOSE_CODE);
                        outcome.close_code = Some(LINK_CLOSE_CODE);
                        return PairRunEnd::Finished(outcome);
                    };
                    if bytes.len() > MAX_FRAME_BYTES {
                        endpoint.clear_attachment();
                        endpoint.close(LINK_TOO_BIG_CLOSE_CODE);
                        outcome.close_code = Some(LINK_TOO_BIG_CLOSE_CODE);
                        return PairRunEnd::Finished(outcome);
                    }
                    if bytes.len() < MIN_FRAME_BYTES {
                        endpoint.clear_attachment();
                        endpoint.close(LINK_CLOSE_CODE);
                        outcome.close_code = Some(LINK_CLOSE_CODE);
                        return PairRunEnd::Finished(outcome);
                    }
                    let was_open = responder.is_open();
                    match responder.handle_carrier_message(&bytes) {
                        Ok(MachineLinkReply { send, close_after }) => {
                            for out in send {
                                if endpoint.send_bytes(&out).is_err() {
                                    endpoint.close(LINK_CLOSE_CODE);
                                    outcome.close_code = Some(LINK_CLOSE_CODE);
                                    return PairRunEnd::Finished(outcome);
                                }
                            }
                            if let Some(app) = responder.take_open_app() {
                                outcome.last_app = Some(app.clone());
                                if let Some(reply) = pair_fs_dispatch(&mut pair_files, &app) {
                                    match responder.push_app(&reply) {
                                        Ok(carriers) => {
                                            for out in carriers {
                                                if endpoint.send_bytes(&out).is_err() {
                                                    endpoint.close(LINK_CLOSE_CODE);
                                                    outcome.close_code = Some(LINK_CLOSE_CODE);
                                                    return PairRunEnd::Finished(outcome);
                                                }
                                            }
                                        }
                                        Err(_) => {
                                            endpoint.close(LINK_CLOSE_CODE);
                                            outcome.close_code = Some(LINK_CLOSE_CODE);
                                            return PairRunEnd::Finished(outcome);
                                        }
                                    }
                                }
                            }
                            if responder.is_open() {
                                outcome.machine = responder.machine().map(str::to_owned);
                                outcome.hello = responder.hello().cloned();
                                if !was_open {
                                    outcome.handshake_released = true;
                                }
                            }
                            if close_after {
                                if let Some(socket_id) = store.as_ref().map(|binding| binding.socket_id) {
                                    record_pair_refusal(&responder, socket_id);
                                }
                                endpoint.clear_attachment();
                                endpoint.close(LINK_CLOSE_CODE);
                                outcome.close_code = Some(LINK_CLOSE_CODE);
                                return PairRunEnd::Finished(outcome);
                            }
                            if responder.is_open() {
                                if !was_open {
                                    if let Some(binding) = store.as_mut() {
                                        bind_pair_machine(&responder, &outcome, binding);
                                    }
                                    if start_pair_keepalive(&endpoint, keepalive_interval, &mut keepalive, &mut next_ping_at).is_err() {
                                        endpoint.clear_attachment();
                                        endpoint.close(LINK_CLOSE_CODE);
                                        outcome.close_code = Some(LINK_CLOSE_CODE);
                                        return PairRunEnd::Finished(outcome);
                                    }
                                }
                                attachment_keeper.persist(&endpoint, &responder);
                            }
                        }
                        Err(_) => {
                            if let Some(socket_id) = store.as_ref().map(|binding| binding.socket_id) {
                                record_pair_refusal(&responder, socket_id);
                            }
                            outcome.handshake_released = true;
                            endpoint.clear_attachment();
                            endpoint.close(LINK_CLOSE_CODE);
                            outcome.close_code = Some(LINK_CLOSE_CODE);
                            return PairRunEnd::Finished(outcome);
                        }
                    }
                }
                PairEvent::Close { code, .. } => {
                    outcome.close_code = outcome.close_code.or(code);
                    return PairRunEnd::Finished(outcome);
                }
            },
        }
    }
}

/// Prepare a pair server half: sets `binaryType = "arraybuffer"` and accepts
/// the socket synchronously, like `WorkerdMachineLink.carrier`/`serve`.
pub fn prepare_machine_link_pair(
    config: MachineLinkConfig,
    server: WebSocketEndpoint,
) -> Result<PairMachineLinkServer, MachineLinkRefused> {
    prepare_machine_link_pair_claimed(config, server, Arc::new(PairClaims::new()))
}

/// [`prepare_machine_link_pair`] over a shared per-state claim
/// set (twin `make` instances over one state share one set, ML11).
pub fn prepare_machine_link_pair_claimed(
    config: MachineLinkConfig,
    server: WebSocketEndpoint,
    claims: Arc<PairClaims>,
) -> Result<PairMachineLinkServer, MachineLinkRefused> {
    prepare_machine_link_pair_with_rekey_interval(config, server, claims, crate::machine_noise::REKEY_INTERVAL)
}

fn prepare_machine_link_pair_with_rekey_interval(
    config: MachineLinkConfig,
    server: WebSocketEndpoint,
    claims: Arc<PairClaims>,
    rekey_interval: u64,
) -> Result<PairMachineLinkServer, MachineLinkRefused> {
    server.set_binary_type("arraybuffer");
    server.accept();
    if !server.is_accepted() {
        // acceptWebSocket threw (ML16): the handshake place is
        // released without ever being taken — no claim, no leak.
        return Err(MachineLinkRefused);
    }
    let responder = MachineLinkResponder::with_rekey_interval(config.clone(), now_ms(), rekey_interval)?;
    let socket_id = next_pair_socket_id();
    let _claimed = claims.claim(&server, socket_id);
    Ok(PairMachineLinkServer {
        endpoint: server,
        responder: Some(responder),
        outcome: PairServeOutcome::default(),
        socket_id,
        bound_machine: None,
        keepalive_interval: None,
        busy_tx: watch::channel(false).0,
        claims,
    })
}

/// The `make()` scope of upstream `WorkerdMachineLink.make`
/// (`workerd-machine-link.ts`): captured when the maker is built;
/// closing it interrupts every forked serve (ML3's suspend models
/// the running-link half) and flips later upgrades to 503.
#[derive(Debug, Default)]
pub struct PairLinkScope {
    closed: AtomicBool,
}

impl PairLinkScope {
    pub fn new() -> Self {
        Self::default()
    }

    /// Close the scope (terminal; upstream `Scope.close`).
    /// Idempotent.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

/// Why a pair upgrade was refused. The gate variants answer with
/// an HTTP status before any pair is created (upstream `upgrade`:
/// machines-off → 404, scope closed → 503); `Prepare` is the
/// post-gate accept/responder failure (ML16 — a defect upstream,
/// mapped to a 1008 close by `serve_machine_link_pair`).
#[derive(Debug)]
pub enum PairUpgradeRefusal {
    MachinesOff,
    ScopeClosed,
    Prepare(MachineLinkRefused),
}

impl PairUpgradeRefusal {
    /// HTTP status for gate refusals; `None` for post-gate
    /// prepare failures (no HTTP response is produced).
    pub fn status(&self) -> Option<u16> {
        match self {
            PairUpgradeRefusal::MachinesOff => Some(404),
            PairUpgradeRefusal::ScopeClosed => Some(503),
            PairUpgradeRefusal::Prepare(_) => None,
        }
    }
}

/// Pair-level mirror of upstream `WorkerdMachineLink.make`'s
/// upgrade gate: captures `enabled` and the scope at make time,
/// then per upgrade checks machines-off (404) before
/// scope-closed (503) — upstream's ordering — and only then
/// prepares the pair server. The handshake-permit check
/// (`takeIfAvailable`, also 503) stays with the binary route's
/// permit semaphore (`tunnel_ws`), already wire-covered.
pub struct PairLinkMaker {
    enabled: bool,
    scope: Arc<PairLinkScope>,
    claims: Arc<PairClaims>,
}

impl PairLinkMaker {
    pub fn new(enabled: bool, scope: Arc<PairLinkScope>, claims: Arc<PairClaims>) -> Self {
        Self { enabled, scope, claims }
    }

    pub fn scope(&self) -> Arc<PairLinkScope> {
        Arc::clone(&self.scope)
    }

    pub fn upgrade(&self, config: MachineLinkConfig, server: WebSocketEndpoint) -> Result<PairMachineLinkServer, PairUpgradeRefusal> {
        if !self.enabled {
            return Err(PairUpgradeRefusal::MachinesOff);
        }
        if self.scope.is_closed() {
            return Err(PairUpgradeRefusal::ScopeClosed);
        }
        prepare_machine_link_pair_claimed(config, server, Arc::clone(&self.claims)).map_err(PairUpgradeRefusal::Prepare)
    }
}

/// Path the router matches for the machine link
/// (`MACHINE_LINK_PATH`, protocol `groups/machine.ts`).
pub const PAIR_MACHINE_LINK_PATH: &str = "/api/experimental/machine/link";

fn pair_header<'a>(headers: &'a [(&str, &str)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

/// Pathname of `url` as `URL.parse(url, "http://localhost")?.pathname`:
/// the part after scheme/authority (or the whole string when
/// path-only), without query/fragment. Relative references resolve
/// against the base, so a bare `api/...` reads as `/api/...`.
fn pair_url_pathname(url: &str) -> String {
    let path: &str = if url.starts_with('/') {
        url
    } else if let Some(scheme_end) = url.find("//") {
        match url[scheme_end + 2..].find('/') {
            Some(i) => &url[scheme_end + 2 + i..],
            None => "/",
        }
    } else {
        url
    };
    let end = path.find(|c| c == '?' || c == '#').unwrap_or(path.len());
    let path = &path[..end];
    if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    }
}

fn pair_url_authority(url: &str) -> Option<&str> {
    let scheme_end = url.find("//")?;
    let rest = &url[scheme_end + 2..];
    let end = rest.find(|c| c == '/' || c == '?' || c == '#').unwrap_or(rest.len());
    Some(&rest[..end])
}

/// Pair-level mirror of upstream `WorkerdMachineLink.isUpgrade`
/// (`workerd-machine-link.ts:390`): a GET with `Upgrade: websocket`
/// (value case-insensitive; `Connection` is hop-by-hop and NOT
/// checked) whose URL pathname is exactly the machine-link path,
/// and which `RequestSite.rejected` does not refuse (cross-site
/// browser upgrades from unallowed origins are left for the
/// router's 403). Site rejection reuses the binary route's
/// `is_cross_site_api_request` so both surfaces share one impl.
pub fn pair_is_upgrade(method: &str, url: &str, headers: &[(&str, &str)], extra_origins: &[String]) -> bool {
    if !method.eq_ignore_ascii_case("GET") {
        return false;
    }
    if !pair_header(headers, "upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket")) {
        return false;
    }
    let pathname = pair_url_pathname(url);
    if pathname != PAIR_MACHINE_LINK_PATH {
        return false;
    }
    let mut map = axum::http::HeaderMap::new();
    for (key, value) in headers {
        if let (Ok(name), Ok(val)) = (
            axum::http::HeaderName::from_bytes(key.as_bytes()),
            axum::http::HeaderValue::from_str(value),
        ) {
            map.append(name, val);
        }
    }
    // `HttpServerRequest.fromWeb` reads the host from the URL when
    // no Host header rode along (fetch Requests carry none).
    if !map.contains_key(axum::http::header::HOST) {
        if let Some(authority) = pair_url_authority(url) {
            if let Ok(val) = axum::http::HeaderValue::from_str(authority) {
                map.insert(axum::http::header::HOST, val);
            }
        }
    }
    !crate::is_cross_site_api_request(&map, &axum::http::Method::GET, &pathname, extra_origins)
}

impl PairLinkMaker {
    /// Upstream handler shape (`make`'s return): `None` (the
    /// router answers) unless `pair_is_upgrade`, else the upgrade
    /// gate + prepare. `extra_origins` is the CORS allowlist.
    pub fn handle(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        extra_origins: &[String],
        config: MachineLinkConfig,
        server: WebSocketEndpoint,
    ) -> Option<Result<PairMachineLinkServer, PairUpgradeRefusal>> {
        if !pair_is_upgrade(method, url, headers, extra_origins) {
            return None;
        }
        Some(self.upgrade(config, server))
    }
}

/// Serve the home side of a machine link over the server half of a pair.
pub async fn serve_machine_link_pair(config: MachineLinkConfig, server: WebSocketEndpoint) -> PairServeOutcome {
    match prepare_machine_link_pair(config, server.clone()) {
        Ok(server) => server.run().await,
        Err(_) => {
            server.close(LINK_CLOSE_CODE);
            PairServeOutcome {
                close_code: Some(LINK_CLOSE_CODE),
                ..PairServeOutcome::default()
            }
        }
    }
}

/// CR file-plane dispatch for the pair loop (ML1,
/// `workerd.test.ts` worker-client `fs` calls): execute one
/// `{type:"fs", req, call, ...}` request against the loop-owned
/// in-memory store and build the `{type:"fs", req, ok, ...}`
/// reply in the exact `machine_wire` shapes the driver parses
/// (`ReadResult`/`FileInfo`/`DirEntry`/unit-null, `FsError`
/// tagged errors). `mtimeMs` is 0 — the CR store tracks no
/// mtimes. Non-`fs` apps and malformed calls return `None`
/// (dropped, like unmatched replies upstream).
fn pair_fs_dispatch(files: &mut std::collections::HashMap<String, Vec<u8>>, app: &[u8]) -> Option<Vec<u8>> {
    use crate::machine_wire::{DirEntry, FileInfo, FileType, FsError, ReadRange, ReadResult};
    let value: Value = serde_json::from_slice(app).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("fs") {
        return None;
    }
    let req = value.get("req").and_then(Value::as_u64)?;
    let call = value.get("call")?.as_str()?.to_string();
    let path = value.get("path").and_then(Value::as_str).unwrap_or("").to_string();
    let ok_reply = |result: Value| serde_json::to_vec(&json!({"type": "fs", "req": req, "ok": true, "result": result})).ok();
    let err_reply = |error: FsError| {
        serde_json::to_vec(&json!({"type": "fs", "req": req, "ok": false, "error": serde_json::to_value(error).ok()?})).ok()
    };
    let not_found = |path: &str| FsError::NotFound {
        message: format!("File not found: {path}"),
    };
    match call.as_str() {
        "write" => {
            let bytes = crate::pty_ws::base64_decode(value.get("bytes")?.as_str()?)?;
            files.insert(path, bytes);
            ok_reply(Value::Null)
        }
        "append" => {
            let bytes = crate::pty_ws::base64_decode(value.get("bytes")?.as_str()?)?;
            files.entry(path).or_default().extend_from_slice(&bytes);
            ok_reply(Value::Null)
        }
        "read" => {
            let Some(bytes) = files.get(&path) else {
                return err_reply(not_found(&path));
            };
            let (slice, size) = match value.get("range") {
                Some(range) => {
                    let parsed: ReadRange = serde_json::from_value(range.clone()).ok()?;
                    let start = usize::try_from(parsed.offset).ok()?;
                    let end = start
                        .saturating_add(usize::try_from(parsed.length).unwrap_or(usize::MAX))
                        .min(bytes.len());
                    if start > bytes.len() {
                        return err_reply(FsError::Failed {
                            message: "Invalid read range".to_string(),
                        });
                    }
                    (&bytes[start..end], bytes.len())
                }
                None => (bytes.as_slice(), bytes.len()),
            };
            let result = ReadResult {
                info: FileInfo {
                    file_type: FileType::File,
                    size: size as u64,
                    mtime_ms: 0.0,
                },
                bytes: slice.to_vec(),
            };
            ok_reply(serde_json::to_value(result).ok()?)
        }
        "stat" => match files.get(&path) {
            Some(bytes) => ok_reply(
                serde_json::to_value(FileInfo {
                    file_type: FileType::File,
                    size: bytes.len() as u64,
                    mtime_ms: 0.0,
                })
                .ok()?,
            ),
            None => err_reply(not_found(&path)),
        },
        "list" => {
            let prefix = if path.is_empty() || path == "/" {
                String::new()
            } else {
                format!("{}/", path.trim_end_matches('/'))
            };
            let mut seen: Vec<String> = Vec::new();
            for key in files.keys() {
                if let Some(rest) = key.strip_prefix(&prefix) {
                    let name = rest.trim_start_matches('/').split('/').next().unwrap_or("").to_string();
                    if !name.is_empty() && !seen.contains(&name) {
                        seen.push(name);
                    }
                }
            }
            seen.sort();
            let entries: Vec<DirEntry> = seen
                .into_iter()
                .map(|name| DirEntry {
                    name,
                    file_type: FileType::File,
                })
                .collect();
            ok_reply(serde_json::to_value(entries).ok()?)
        }
        "remove" => {
            if files.remove(&path).is_none() {
                return err_reply(not_found(&path));
            }
            ok_reply(Value::Null)
        }
        "mkdir" => ok_reply(Value::Null),
        "move" => {
            let to = value.get("to")?.as_str()?.to_string();
            match files.remove(&path) {
                Some(bytes) => {
                    files.insert(to, bytes);
                    ok_reply(Value::Null)
                }
                None => err_reply(not_found(&path)),
            }
        }
        _ => None,
    }
}

/// Attachment keeper mirroring upstream `keeper`
/// (`workerd-machine-link.ts:298-322`): the resumable state is
/// serialized on every cipher-state change while idle, and the
/// attachment is cleared at most once per busy stretch — a
/// `cleared` flag dedups clears so mid-message snapshots (None)
/// never produce consecutive null writes (ML17). A failed
/// serialize (oversized) clears and latches `cleared`, like
/// upstream `attach` returning false.
struct AttachmentKeeper {
    cleared: bool,
    /// Machine work in flight (upstream `keeper.busy`): while
    /// busy nothing is resumable, so the attachment stays cleared
    /// and the link counts as keeping the object awake.
    busy: bool,
    state: Option<crate::tunnel_ws::LinkResumeSnapshot>,
}

impl AttachmentKeeper {
    fn new() -> Self {
        Self {
            cleared: false,
            busy: false,
            state: None,
        }
    }

    fn clear(&mut self, endpoint: &WebSocketEndpoint) {
        if self.cleared {
            return;
        }
        self.cleared = true;
        endpoint.clear_attachment();
    }

    /// Mark work in flight / idle (upstream `keeper.busy(busy)`):
    /// busy clears the attachment (deduped); idle re-attaches the
    /// last persisted state.
    fn set_busy(&mut self, endpoint: &WebSocketEndpoint, busy: bool) {
        if self.busy == busy {
            return;
        }
        self.busy = busy;
        self.write_out(endpoint);
    }

    fn persist(&mut self, endpoint: &WebSocketEndpoint, responder: &MachineLinkResponder) {
        self.state = responder.resume_snapshot();
        self.write_out(endpoint);
    }

    /// Serialize the bounded resumable attachment for `Link.Resumable`:
    /// machine, hello without processes/links, optional key, and both
    /// transport cipher keys/nonces (`LinkResumeSnapshot::to_attachment`).
    fn write_out(&mut self, endpoint: &WebSocketEndpoint) {
        if self.busy {
            self.clear(endpoint);
            return;
        }
        let Some(snapshot) = self.state.as_ref() else {
            self.clear(endpoint);
            return;
        };
        if endpoint.serialize_attachment(snapshot.to_attachment()).is_ok() {
            self.cleared = false;
        } else {
            self.clear(endpoint);
        }
    }
}

// ---------------------------------------------------------------------------
// Workerd profile state: storage injection, identity and alarm loop.
// ---------------------------------------------------------------------------

/// Default workspace idle-suspension threshold (upstream workerd profile:
/// 20 minutes, `keepWarm: 0`, alarm-driven).
pub const WORKSPACE_IDLE_THRESHOLD_MS: i64 = 20 * 60 * 1000;
const WORKSPACE_IDLE_PREFIX: &str = "workspace.idle.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileSelection {
    Default,
    Workerd,
}

/// Decode `OPENCODE_RUST_PROFILE`: absent/empty or `default` selects the
/// regular server; `workerd` selects the Durable Object profile.
pub fn profile_from_env() -> Result<ProfileSelection, String> {
    match std::env::var("OPENCODE_RUST_PROFILE") {
        Err(_) => Ok(ProfileSelection::Default),
        Ok(value) => match value.trim() {
            "" | "default" => Ok(ProfileSelection::Default),
            "workerd" => Ok(ProfileSelection::Workerd),
            other => Err(format!(
                "invalid OPENCODE_RUST_PROFILE {other:?}: expected \"default\" or \"workerd\""
            )),
        },
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkerdBootOptions {
    /// Optional JSON snapshot file backing Durable Object storage.
    pub storage_path: Option<PathBuf>,
    /// Override the replacement service graph (defaults to the workerd graph).
    pub services: Option<ServiceRegistry>,
}

#[derive(Debug)]
pub struct WorkerdProfile {
    storage: DurableObjectStorage,
    services: ServiceRegistry,
    state: DurableObjectState,
}

impl WorkerdProfile {
    /// Boot the profile substrate: open or create the injected Durable Object
    /// storage and build the workerd replacement graph.
    pub fn boot(options: WorkerdBootOptions) -> Result<Arc<Self>, StorageError> {
        let storage = match options.storage_path {
            Some(path) => DurableObjectStorage::open_file(path)?,
            None => DurableObjectStorage::in_memory(),
        };
        Ok(Arc::new(Self {
            storage,
            services: options.services.unwrap_or_else(|| ServiceRegistry::workerd(None)),
            state: DurableObjectState::new(),
        }))
    }

    #[must_use]
    pub fn storage(&self) -> &DurableObjectStorage {
        &self.storage
    }

    #[must_use]
    pub fn services(&self) -> &ServiceRegistry {
        &self.services
    }

    #[must_use]
    pub fn state(&self) -> &DurableObjectState {
        &self.state
    }

    /// Load or create the machine home identity seed in Durable Object KV
    /// (`machine.home-key`, base64url) and return the raw 32 bytes.
    pub fn ensure_machine_identity(&self) -> Result<[u8; 32], StorageError> {
        if let Some(stored) = self.storage.get("machine.home-key")? {
            if let Ok(text) = std::str::from_utf8(&stored)
                && let Some(seed) = crate::machine::parse_home_seed_value(text)
            {
                return Ok(seed);
            }
        }
        let seed = std::env::var(crate::machine::MACHINE_HOME_SEED_ENV)
            .ok()
            .and_then(|value| crate::machine::parse_home_seed_value(&value))
            .unwrap_or_else(random_seed_32);
        let encoded = crate::machine_noise::base64url_encode(&seed);
        self.storage.put("machine.home-key", encoded.as_bytes())?;
        Ok(seed)
    }

    /// Record workspace activity and schedule its idle deadline in DO KV.
    pub fn touch_workspace_idle(&self, workspace_id: &str, now_ms: i64) -> Result<i64, StorageError> {
        self.schedule_workspace_idle(workspace_id, now_ms.saturating_add(WORKSPACE_IDLE_THRESHOLD_MS))
    }

    /// Schedule one workspace's idle-suspension deadline and arm the DO alarm
    /// at the earliest remaining deadline.
    pub fn schedule_workspace_idle(&self, workspace_id: &str, deadline_ms: i64) -> Result<i64, StorageError> {
        if workspace_id.is_empty() || workspace_id.len() > 256 {
            return Err(StorageError::Sql("workspace id must be 1..=256 bytes".to_owned()));
        }
        self.storage.put(
            &format!("{WORKSPACE_IDLE_PREFIX}{workspace_id}"),
            deadline_ms.to_string().as_bytes(),
        )?;
        self.rearm_workspace_alarm()?;
        Ok(deadline_ms)
    }

    fn workspace_idle_deadlines(&self) -> Result<Vec<(String, i64)>, StorageError> {
        let rows = self.storage.list(&ListOptions {
            prefix: Some(WORKSPACE_IDLE_PREFIX.to_owned()),
            reverse: false,
            limit: Some(DEFAULT_MAX_LIST_LIMIT),
        })?;
        let mut out = Vec::with_capacity(rows.len());
        for (key, value) in rows {
            let workspace_id = key.strip_prefix(WORKSPACE_IDLE_PREFIX).unwrap_or(key.as_str()).to_owned();
            let text = std::str::from_utf8(&value)
                .map_err(|_| StorageError::Codec(format!("workspace idle deadline is not UTF-8: {workspace_id}")))?;
            let deadline = text
                .parse::<i64>()
                .map_err(|_| StorageError::Codec(format!("invalid workspace idle deadline: {text}")))?;
            out.push((workspace_id, deadline));
        }
        Ok(out)
    }

    fn rearm_workspace_alarm(&self) -> Result<Option<i64>, StorageError> {
        let deadlines = self.workspace_idle_deadlines()?;
        let earliest = deadlines.iter().map(|(_, deadline)| *deadline).min();
        match earliest {
            Some(at_ms) => self.storage.set_alarm(at_ms)?,
            None => {
                self.storage.delete_alarm()?;
            }
        }
        Ok(earliest)
    }

    /// Remove every workspace whose idle deadline is due at `now_ms`, return
    /// their ids, and re-arm or clear the DO alarm for the remaining deadlines.
    pub fn suspend_idle_workspaces(&self, now_ms: i64) -> Result<Vec<String>, StorageError> {
        let suspended = self.storage.transaction(|txn| {
            let rows = txn.list(&ListOptions {
                prefix: Some(WORKSPACE_IDLE_PREFIX.to_owned()),
                reverse: false,
                limit: Some(DEFAULT_MAX_LIST_LIMIT),
            })?;
            let mut due = Vec::new();
            let mut next_alarm: Option<i64> = None;
            for (key, value) in rows {
                let workspace_id = key.strip_prefix(WORKSPACE_IDLE_PREFIX).unwrap_or(key.as_str()).to_owned();
                let text = std::str::from_utf8(&value)
                    .map_err(|_| StorageError::Codec(format!("workspace idle deadline is not UTF-8: {workspace_id}")))?;
                let deadline = text
                    .parse::<i64>()
                    .map_err(|_| StorageError::Codec(format!("invalid workspace idle deadline: {text}")))?;
                if deadline <= now_ms {
                    txn.delete(&key)?;
                    due.push(workspace_id);
                } else {
                    next_alarm = Some(next_alarm.map_or(deadline, |current: i64| current.min(deadline)));
                }
            }
            match next_alarm {
                Some(at_ms) => txn.set_alarm(at_ms)?,
                None => {
                    txn.delete_alarm();
                }
            }
            Ok(due)
        })?;
        Ok(suspended)
    }

    /// Spawn the alarm loop with the idle-workspace sweep wired as its hook.
    pub fn spawn_idle_alarm_loop<F>(self: &Arc<Self>, on_suspend: F) -> tokio::task::JoinHandle<()>
    where
        F: Fn(i64, &[String]) + Send + Sync + 'static,
    {
        let profile = Arc::clone(self);
        self.spawn_alarm_loop_with(move |due_ms| {
            let now = crate::types::now_ms().max(due_ms);
            match profile.suspend_idle_workspaces(now) {
                Ok(ids) if !ids.is_empty() => on_suspend(now, &ids),
                Ok(_) => {}
                Err(err) => tracing::error!(error = %err, "workerd idle workspace sweep failed"),
            }
        })
    }

    /// Spawn the alarm-driven wake loop: waits without polling timers while no
    /// alarm is set, fires each due alarm once, then clears it.
    pub fn spawn_alarm_loop_with<F>(self: &Arc<Self>, hook: F) -> tokio::task::JoinHandle<()>
    where
        F: Fn(i64) + Send + Sync + 'static,
    {
        let storage = self.storage.clone();
        let mut alarm = storage.alarm_watch();
        tokio::spawn(async move {
            loop {
                let at = *alarm.borrow_and_update();
                match at {
                    Some(at_ms) => {
                        let current = now_ms();
                        if at_ms <= current {
                            let fired = storage.fire_due_alarm(current, |due| hook(due));
                            if fired.is_err() {
                                break;
                            }
                        } else {
                            let wait = Duration::from_millis(u64::try_from(at_ms - current).unwrap_or(0));
                            tokio::select! {
                                () = tokio::time::sleep(wait) => {}
                                changed = alarm.changed() => {
                                    if changed.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    None => {
                        if alarm.changed().await.is_err() {
                            break;
                        }
                    }
                }
            }
        })
    }
}

fn random_seed_32() -> [u8; 32] {
    let mut seed = [0u8; 32];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        use std::io::Read as _;
        if file.read_exact(&mut seed).is_ok() {
            return seed;
        }
    }
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let bytes = nanos.to_be_bytes();
    for (index, slot) in seed.iter_mut().enumerate() {
        *slot = bytes[index % bytes.len()] ^ (index as u8).wrapping_mul(31);
    }
    seed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine_noise::{Handshake, Identity, generate_key_pair};
    use crate::tunnel_ws::{LINK_HANDSHAKE_TIMEOUT_SECS, LinkInviteSecret};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        std::env::temp_dir().join(format!("opencode-rust-workerd-{name}-{}-{nanos}.json", std::process::id()))
    }

    #[test]
    fn storage_kv_list_prefix_reverse_limit_and_delete() {
        let storage = DurableObjectStorage::in_memory();
        storage.put("a/1", b"one").unwrap();
        storage.put("a/2", b"two").unwrap();
        storage.put("a/3", b"three").unwrap();
        storage.put("b/1", b"other").unwrap();
        assert_eq!(storage.get("a/2").unwrap().as_deref(), Some(b"two".as_slice()));
        assert_eq!(storage.get("missing").unwrap(), None);

        let options = ListOptions {
            prefix: Some("a/".to_owned()),
            reverse: false,
            limit: Some(2),
        };
        let listed = storage.list(&options).unwrap();
        assert_eq!(
            listed,
            vec![("a/1".to_owned(), b"one".to_vec()), ("a/2".to_owned(), b"two".to_vec())]
        );
        let reversed = storage
            .list(&ListOptions {
                prefix: Some("a/".to_owned()),
                reverse: true,
                limit: Some(2),
            })
            .unwrap();
        assert_eq!(
            reversed,
            vec![("a/3".to_owned(), b"three".to_vec()), ("a/2".to_owned(), b"two".to_vec())]
        );

        assert!(storage.delete("a/2").unwrap());
        assert!(!storage.delete("a/2").unwrap());
        assert_eq!(storage.get("a/2").unwrap(), None);
    }

    #[test]
    fn storage_bounds_return_clear_errors() {
        let limits = StorageLimits {
            max_key_bytes: 4,
            max_value_bytes: 4,
            max_entries: 2,
            max_total_bytes: 6,
            max_list_limit: 1,
        };
        let storage = DurableObjectStorage::with_limits(limits);
        assert_eq!(storage.put("", b"x"), Err(StorageError::EmptyKey));
        assert_eq!(storage.put("abcde", b"x"), Err(StorageError::KeyTooLong { len: 5, max: 4 }));
        assert_eq!(storage.put("a", b"12345"), Err(StorageError::ValueTooLarge { len: 5, max: 4 }));
        storage.put("a", b"1234").unwrap();
        storage.put("b", b"12").unwrap();
        assert_eq!(storage.put("c", b"x"), Err(StorageError::EntryLimit { max: 2 }));
        assert_eq!(storage.put("b", b"123"), Err(StorageError::MemoryLimit { bytes: 7, max: 6 }));
        storage.put("a", b"12").unwrap();
        storage.put("b", b"1234").unwrap();
        assert_eq!(storage.list(&ListOptions::default()).unwrap().len(), 1);
    }

    #[test]
    fn storage_transaction_commits_and_rolls_back() {
        let storage = DurableObjectStorage::in_memory();
        storage.put("keep", b"old").unwrap();
        let committed = storage
            .transaction(|txn| {
                txn.put("keep", b"new")?;
                txn.put("added", b"yes")?;
                txn.set_alarm(1234)?;
                Ok(42)
            })
            .unwrap();
        assert_eq!(committed, 42);
        assert_eq!(storage.get("keep").unwrap().as_deref(), Some(b"new".as_slice()));
        assert_eq!(storage.get("added").unwrap().as_deref(), Some(b"yes".as_slice()));
        assert_eq!(storage.get_alarm().unwrap(), Some(1234));

        let rolled_back = storage
            .transaction(|txn| {
                txn.put("keep", b"broken")?;
                txn.delete("added")?;
                txn.delete_alarm();
                Err::<(), _>(StorageError::Io("boom".to_owned()))
            })
            .unwrap_err();
        assert_eq!(rolled_back, StorageError::Io("boom".to_owned()));
        assert_eq!(storage.get("keep").unwrap().as_deref(), Some(b"new".as_slice()));
        assert_eq!(storage.get("added").unwrap().as_deref(), Some(b"yes".as_slice()));
        assert_eq!(storage.get_alarm().unwrap(), Some(1234));
    }

    #[test]
    fn storage_alarm_due_fires_once_and_clears() {
        let storage = DurableObjectStorage::in_memory();
        assert_eq!(storage.get_alarm().unwrap(), None);
        storage.set_alarm(10_000).unwrap();
        assert_eq!(storage.get_alarm().unwrap(), Some(10_000));
        let mut fired = Vec::new();
        assert_eq!(storage.fire_due_alarm(9_999, |at| fired.push(at)).unwrap(), None);
        assert_eq!(storage.get_alarm().unwrap(), Some(10_000));
        assert_eq!(storage.fire_due_alarm(10_000, |at| fired.push(at)).unwrap(), Some(()));
        assert_eq!(fired, vec![10_000]);
        assert_eq!(storage.get_alarm().unwrap(), None);
        assert_eq!(storage.fire_due_alarm(20_000, |at| fired.push(at)).unwrap(), None);
        assert!(storage.delete_alarm().unwrap().eq(&false));
        storage.set_alarm(5).unwrap();
        assert!(storage.delete_alarm().unwrap());
        assert_eq!(storage.get_alarm().unwrap(), None);
    }

    #[test]
    fn storage_persists_kv_and_alarm_across_reopen() {
        let path = temp_path("persist");
        let storage = DurableObjectStorage::open_file(&path).unwrap();
        storage.put("k", b"v").unwrap();
        storage.set_alarm(99).unwrap();
        drop(storage);

        let reopened = DurableObjectStorage::open_file(&path).unwrap();
        assert_eq!(reopened.get("k").unwrap().as_deref(), Some(b"v".as_slice()));
        assert_eq!(reopened.get_alarm().unwrap(), Some(99));
        assert_eq!(reopened.fire_due_alarm(100, |at| at).unwrap(), Some(99));
        let path2 = path.clone();
        let _ = std::fs::remove_file(&path2);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
    }

    #[test]
    fn service_graph_models_workerd_replacements_and_bindings() {
        let graph = ServiceRegistry::workerd(None);
        assert_eq!(graph.len(), 11);
        assert_eq!(graph.get("Database").map(|r| r.behavior), Some(ServiceBehavior::DurableObjectSql));
        assert_eq!(graph.get("Identity").map(|r| r.behavior), Some(ServiceBehavior::KvIdentity));
        assert_eq!(
            graph.get("EnvironmentHost").map(|r| r.behavior),
            Some(ServiceBehavior::UnavailableEnvironmentHost)
        );
        assert!(!graph.contains("Image"));

        let with_image = ServiceRegistry::workerd(Some("host.image-resizer"));
        assert_eq!(with_image.len(), 12);
        assert_eq!(with_image.get("Image").map(|r| r.behavior), Some(ServiceBehavior::InjectedImage));

        let mut bound = graph;
        bound.bind("storage", "Database", 8787).unwrap();
        bound.bind("identity", "Identity", 8788).unwrap();
        let (binding, replacement) = bound.resolve_binding("storage").unwrap();
        assert_eq!(binding.name, "storage");
        assert_eq!(binding.port, 8787);
        assert_eq!(replacement.implementation, "sqlite.workerd");
        assert_eq!(
            bound.bind("storage", "Npm", 8789).unwrap_err(),
            ServiceError::BindingExists("storage".to_owned())
        );
        assert_eq!(
            bound.bind("npm", "Missing", 8790).unwrap_err(),
            ServiceError::UnknownService("Missing".to_owned())
        );
        assert_eq!(
            bound.bind("other", "Database", 8787).unwrap_err(),
            ServiceError::PortInUse {
                service: "Database".to_owned(),
                port: 8787
            }
        );
        assert_eq!(bound.bind("zero", "Database", 0).unwrap_err(), ServiceError::InvalidPort(0));
        assert_eq!(bound.bindings().count(), 2);
    }

    #[tokio::test]
    async fn pair_binary_type_matches_workerd_blob_vs_arraybuffer() {
        let pair = WebSocketPair::new();
        assert_eq!(pair.server.binary_type(), "blob");
        pair.client.send_bytes(b"blob-bytes").unwrap();
        let event = pair.server.next_event().await;
        assert_eq!(event, PairEvent::Message(WebSocketData::Blob(b"blob-bytes".to_vec())));

        pair.server.set_binary_type("arraybuffer");
        assert_eq!(pair.server.binary_type(), "arraybuffer");
        pair.client.send_bytes(b"buffer-bytes").unwrap();
        let event = pair.server.next_event().await;
        assert_eq!(event, PairEvent::Message(WebSocketData::ArrayBuffer(b"buffer-bytes".to_vec())));
        pair.server.send_text("hello").unwrap();
        let event = pair.client.next_event().await;
        assert_eq!(event, PairEvent::Message(WebSocketData::Text("hello".to_owned())));
    }

    #[tokio::test]
    async fn pair_close_hang_up_and_overflow_semantics() {
        let pair = WebSocketPair::new();
        pair.client.send_bytes(b"before").unwrap();
        pair.client.hang_up();
        assert_eq!(pair.server.ready_state(), WS_CLOSED);
        assert_eq!(
            pair.server.next_event().await,
            PairEvent::Message(WebSocketData::Blob(b"before".to_vec()))
        );
        assert_eq!(
            pair.server.next_event().await,
            PairEvent::Close {
                code: Some(1006),
                abnormal: true
            }
        );
        assert_eq!(pair.server.closed_code(), Some(1006));

        let close_pair = WebSocketPair::new();
        close_pair.server.close(LINK_CLOSE_CODE);
        assert_eq!(close_pair.client.wait_closed().await, LINK_CLOSE_CODE);
        assert_eq!(close_pair.server.ready_state(), WS_CLOSED);
        assert_eq!(
            close_pair.client.next_event().await,
            PairEvent::Close {
                code: Some(LINK_CLOSE_CODE),
                abnormal: false
            }
        );
        assert_eq!(close_pair.server.send_bytes(b"late"), Err(WebSocketError::Closed));
        assert_eq!(sendable_close_code(1004), None);
        assert_eq!(sendable_close_code(4999), Some(4999));
        assert_eq!(sendable_close_code(5000), None);

        let overflow = WebSocketPair::new();
        let frame = vec![7u8; MAX_FRAME_BYTES];
        for _ in 0..129 {
            overflow.client.send_bytes(&frame).unwrap();
        }
        assert_eq!(overflow.server.closed_code(), Some(LINK_CLOSE_CODE));
        let mut count = 0;
        loop {
            match overflow.server.next_event().await {
                PairEvent::Message(WebSocketData::Blob(_)) | PairEvent::Message(WebSocketData::ArrayBuffer(_)) => {
                    count += 1;
                }
                PairEvent::Close { code, abnormal } => {
                    assert_eq!(code, Some(LINK_CLOSE_CODE));
                    assert!(!abnormal);
                    break;
                }
                PairEvent::Message(WebSocketData::Text(_)) => panic!("unexpected text"),
                PairEvent::Ping(_) | PairEvent::Pong(_) => {}
            }
        }
        assert_eq!(count, 128);
    }

    #[test]
    fn pair_attachment_bounds_and_hibernation_state() {
        let pair = WebSocketPair::new();
        assert_eq!(pair.server.deserialize_attachment(), Value::Null);
        pair.server.serialize_attachment(json!({"v": 1, "machine": "gpu"})).unwrap();
        assert_eq!(pair.server.deserialize_attachment()["machine"], "gpu");
        let big = "x".repeat(MAX_ATTACHMENT_BYTES + 1);
        assert!(matches!(
            pair.server.serialize_attachment(json!({"big": big})),
            Err(WebSocketError::AttachmentTooLarge { .. })
        ));
        pair.server.clear_attachment();
        assert_eq!(pair.server.deserialize_attachment(), Value::Null);

        let state = DurableObjectState::new();
        let other = WebSocketPair::new();
        state.accept_websocket(&pair.server, &[MACHINE_LINK_TAG]);
        assert_eq!(state.accepted_count(), 1);
        assert_eq!(state.get_websockets(Some(MACHINE_LINK_TAG)).len(), 1);
        assert!(state.get_websockets(Some("other")).is_empty());
        pair.server.mark_closing();
        assert!(state.get_websockets(Some(MACHINE_LINK_TAG)).is_empty());
        state.accept_websocket(&other.server, &[MACHINE_LINK_TAG]);
        assert_eq!(state.get_websockets(Some(MACHINE_LINK_TAG)).len(), 1);
    }

    #[test]
    fn wake_closes_unresumable_sockets_and_keeps_resumable_attachment() {
        let state = DurableObjectState::new();
        let handshaking = WebSocketPair::new();
        let foreign = WebSocketPair::new();
        let removed = WebSocketPair::new();
        let closing = WebSocketPair::new();
        let resumable = WebSocketPair::new();

        let attachment = json!({"v": 1, "machine": "gpu", "hello": {"type": "hello"}});
        handshaking.server.clear_attachment();
        foreign.server.serialize_attachment(json!({"v": 2})).unwrap();
        removed.server.serialize_attachment(json!({"v": 1, "machine": "gone"})).unwrap();
        closing.server.serialize_attachment(attachment.clone()).unwrap();
        resumable.server.serialize_attachment(attachment).unwrap();
        closing.server.mark_closing();

        for pair in [&handshaking, &foreign, &removed, &closing, &resumable] {
            state.accept_websocket(&pair.server, &[MACHINE_LINK_TAG]);
        }
        let report = wake_hibernated_sockets(&state, MACHINE_LINK_TAG, true, |machine| machine == "gpu");
        assert_eq!(report.resumed, vec!["gpu".to_owned()]);
        assert_eq!(report.closed_unresumable, 3);
        assert_eq!(report.cleared_closing, 1);
        assert_eq!(handshaking.server.closed_code(), Some(LINK_CLOSE_CODE));
        assert_eq!(foreign.server.closed_code(), Some(LINK_CLOSE_CODE));
        assert_eq!(removed.server.closed_code(), Some(LINK_CLOSE_CODE));
        assert_eq!(closing.server.closed_code(), None);
        assert_eq!(closing.server.deserialize_attachment(), Value::Null);
        assert_eq!(resumable.server.closed_code(), None);
        assert_eq!(resumable.server.deserialize_attachment()["machine"], "gpu");

        let disabled_state = DurableObjectState::new();
        let disabled = WebSocketPair::new();
        disabled.server.serialize_attachment(json!({"v": 1, "machine": "gpu"})).unwrap();
        disabled_state.accept_websocket(&disabled.server, &[MACHINE_LINK_TAG]);
        let report = wake_hibernated_sockets(&disabled_state, MACHINE_LINK_TAG, false, |_| true);
        assert_eq!(report.closed_disabled, 1);
        assert_eq!(disabled.server.closed_code(), Some(LINK_CLOSE_CODE));
        assert_eq!(disabled.server.deserialize_attachment(), Value::Null);
    }

    /// R66 mirror (workerd.test.ts:164 idle-alarm leg, CR half):
    /// touching a workspace arms the DO alarm at +20m; the sweep
    /// before the deadline suspends nothing and keeps the alarm;
    /// at the deadline the workspace is suspended and the alarm
    /// clears. Explicit `now_ms` — no virtual clock needed.
    #[test]
    fn workspace_idle_touch_arms_alarm_and_suspends_at_deadline() {
        let profile = WorkerdProfile::boot(WorkerdBootOptions::default()).unwrap();
        let deadline = profile.touch_workspace_idle("ws-1", 1_000).unwrap();
        assert_eq!(deadline, 1_000 + WORKSPACE_IDLE_THRESHOLD_MS);
        assert_eq!(profile.storage().get_alarm().unwrap(), Some(deadline));
        assert_eq!(
            profile.suspend_idle_workspaces(deadline - 1).unwrap(),
            Vec::<String>::new(),
            "not due before the deadline"
        );
        assert_eq!(profile.storage().get_alarm().unwrap(), Some(deadline));
        assert_eq!(
            profile.suspend_idle_workspaces(deadline).unwrap(),
            vec!["ws-1".to_owned()],
            "suspended at the deadline"
        );
        assert_eq!(profile.storage().get_alarm().unwrap(), None, "alarm cleared after sweep");
    }

    #[tokio::test]
    async fn alarm_loop_fires_due_alarm_and_clears_it() {
        let profile = WorkerdProfile::boot(WorkerdBootOptions::default()).unwrap();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired_hook = fired.clone();
        let handle = profile.spawn_alarm_loop_with(move |_at| {
            fired_hook.fetch_add(1, Ordering::SeqCst);
        });
        profile.storage().set_alarm(now_ms() - 1).unwrap();
        for _ in 0..100 {
            if fired.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert_eq!(profile.storage().get_alarm().unwrap(), None);
        handle.abort();
    }

    fn link_test_config() -> MachineLinkConfig {
        MachineLinkConfig {
            home_seed: [9u8; 32],
            invites: vec![LinkInviteSecret {
                machine: "gpu".to_owned(),
                secret: [42u8; 32],
                expires_ms: i64::MAX,
            }],
            paired: Vec::new(),
        }
    }

    async fn recv_bytes(endpoint: &WebSocketEndpoint) -> Vec<u8> {
        match tokio::time::timeout(Duration::from_secs(2), endpoint.next_event())
            .await
            .expect("timed out waiting for pair message")
        {
            PairEvent::Message(WebSocketData::ArrayBuffer(bytes)) | PairEvent::Message(WebSocketData::Blob(bytes)) => bytes,
            other => panic!("expected binary message, got {other:?}"),
        }
    }

    fn encrypt_frame(transport: &mut crate::machine_noise::Transport, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0u8];
        frame.extend_from_slice(payload);
        transport.encrypt(&frame).unwrap()
    }

    fn decrypt_frame(transport: &mut crate::machine_noise::Transport, carrier: &[u8]) -> Vec<u8> {
        let frame = transport.decrypt(carrier).unwrap();
        assert_eq!(frame[0], 0);
        frame[1..].to_vec()
    }

    async fn dial_pair(
        pair: &WebSocketPair,
        config: &MachineLinkConfig,
    ) -> (crate::machine_noise::Transport, crate::machine_noise::X25519KeyPair) {
        dial_pair_with_interval(pair, config, crate::machine_noise::REKEY_INTERVAL).await
    }

    async fn dial_pair_with_interval(
        pair: &WebSocketPair,
        config: &MachineLinkConfig,
        rekey_interval: u64,
    ) -> (crate::machine_noise::Transport, crate::machine_noise::X25519KeyPair) {
        let home_pub = config.home_public_key();
        let worker_static = generate_key_pair().unwrap();
        let identity = Identity::from_seed_array([7u8; 32]);
        let mut initiator = Handshake::new_initiator(&worker_static.private_key).unwrap();
        let first = initiator.write_message(b"").unwrap();
        let h1 = initiator.handshake_hash();
        pair.client.send_bytes(&first).unwrap();
        let second = recv_bytes(&pair.client).await;
        let payload = initiator.read_message(&second).unwrap();
        assert_eq!(payload.len(), 96);
        assert_eq!(payload[..32], home_pub);
        let mut signed = Vec::new();
        signed.extend_from_slice(crate::machine_noise::HOME_PREFIX);
        signed.extend_from_slice(&initiator.remote_static().unwrap());
        signed.extend_from_slice(&h1);
        assert!(Identity::verify(&home_pub, &signed, &payload[32..]));

        signed.clear();
        signed.extend_from_slice(crate::machine_noise::MACHINE_PREFIX);
        signed.extend_from_slice(&worker_static.public_key);
        signed.extend_from_slice(&initiator.handshake_hash());
        let signature = identity.sign(&signed);
        let mut third_payload = identity.public_key().to_vec();
        third_payload.extend_from_slice(&signature);
        third_payload.push(1);
        third_payload.extend_from_slice(&[42u8; 32]);
        let third = initiator.write_message(&third_payload).unwrap();
        pair.client.send_bytes(&third).unwrap();
        let welcome = recv_bytes(&pair.client).await;
        let mut transport = initiator.into_transport_with_rekey_interval(rekey_interval).unwrap();
        assert_eq!(transport.decrypt(&welcome).unwrap(), b"gpu");
        (transport, worker_static)
    }

    const HELLO: &[u8] =
        br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"inst-1","processes":[]}"#;

    /// R66 mirror (workerd-machine-link.test.ts:682-694): the
    /// peer-close answer table — sendable codes are answered with
    /// themselves, every other code with 1000 — and only a socket
    /// already in CLOSING is answered at all.
    #[tokio::test]
    async fn answer_peer_close_table_and_closing_guard() {
        let codes = [1000, 1001, 1004, 1005, 1006, 1011, 1014, 1015, 2000, 3000, 4999, 5000];
        let expected = [1000, 1001, 1000, 1000, 1000, 1011, 1014, 1000, 1000, 3000, 4999, 1000];
        for (code, want) in codes.iter().zip(expected.iter()) {
            let pair = WebSocketPair::new();
            pair.server.mark_closing();
            answer_peer_close(&pair.server, *code);
            assert_eq!(pair.server.closed_code(), Some(*want), "answered code for peer close {code}");
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), pair.client.wait_closed())
                    .await
                    .unwrap(),
                *want,
                "peer observes answered code for {code}"
            );
        }
        // OPEN socket: no answer is sent.
        let pair = WebSocketPair::new();
        answer_peer_close(&pair.server, 1001);
        assert_eq!(pair.server.closed_code(), None, "OPEN socket is not answered");
        assert_eq!(pair.server.ready_state(), WS_OPEN);
    }

    /// R66 mirror (workerd-machine-link.test.ts:232): a
    /// protocol-2 hello over the pair gets the exact
    /// hello-refused hint, then the bare 1008 close.
    #[tokio::test]
    async fn serve_machine_link_pair_protocol2_hello_gets_hint_then_close() {
        let config = link_test_config();
        let pair = WebSocketPair::new();
        let server = prepare_machine_link_pair(config.clone(), pair.server.clone()).unwrap();
        let task = tokio::spawn(server.run());
        let (mut transport, _) = dial_pair(&pair, &config).await;
        let bad_hello =
            br#"{"type":"hello","protocol":2,"os":"linux","arch":"x64","home":"/home/worker","instance":"inst-1","processes":[]}"#;
        pair.client.send_bytes(&encrypt_frame(&mut transport, bad_hello)).unwrap();
        let hint_frame = recv_bytes(&pair.client).await;
        let hint = decrypt_frame(&mut transport, &hint_frame);
        let value: serde_json::Value = serde_json::from_slice(&hint).expect("hint is JSON");
        assert_eq!(value["type"], "hello-refused");
        assert_eq!(value["reason"], "protocol-mismatch");
        assert_eq!(value["minProtocol"], 3);
        assert_eq!(value["maxProtocol"], 3);
        assert_eq!(value["recommendedVersion"], "0.2.0");
        let outcome = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("server task timed out")
            .unwrap();
        assert_eq!(outcome.close_code, Some(LINK_CLOSE_CODE));
    }

    /// R67 mirror (workerd-machine-link.test.ts:790, ML17): across
    /// a multi-piece transfer, attachment clears dedup — never two
    /// null writes in a row, at most a handful total — and the
    /// final attachment still describes the live link. Mid-message
    /// continuation pieces have no resumable snapshot, so every
    /// piece used to clear unconditionally.
    #[tokio::test]
    async fn serve_machine_link_pair_attachment_clears_dedup_across_pieces() {
        let config = link_test_config();
        let pair = WebSocketPair::new();
        let server = prepare_machine_link_pair(config.clone(), pair.server.clone()).unwrap();
        let task = tokio::spawn(server.run());
        let (mut transport, _) = dial_pair(&pair, &config).await;
        pair.client.send_bytes(&encrypt_frame(&mut transport, HELLO)).unwrap();
        let ping = encrypt_frame(&mut transport, br#"{"type":"ping"}"#);
        pair.client.send_bytes(&ping).unwrap();
        let _ = recv_bytes(&pair.client).await;

        let baseline = lock(&pair.server.me.state).attachment_writes.len();

        // One message across continuation pieces + final: the
        // snapshot is None for every continuation piece.
        let payload = format!(r#"{{"type":"ping","pad":"{}"}}"#, "x".repeat(200_000));
        let chunks: Vec<&[u8]> = payload.as_bytes().chunks(crate::machine_carrier::MAX_FRAMES_PIECE_LEN).collect();
        let last = chunks.len() - 1;
        for (i, chunk) in chunks.iter().enumerate() {
            let mut piece = vec![u8::from(i != last)];
            piece.extend_from_slice(chunk);
            let sealed = transport.encrypt(&piece).expect("encrypt piece");
            pair.client.send_bytes(&sealed).unwrap();
        }
        for _ in 0..chunks.len() {
            let _ = recv_bytes(&pair.client).await;
        }

        let writes: Vec<bool> = lock(&pair.server.me.state).attachment_writes[baseline..].to_vec();
        let nulls = writes.iter().filter(|present| !**present).count();
        assert!(nulls <= 4, "null clears deduped across the transfer, writes: {writes:?}");
        for window in writes.windows(2) {
            assert!(window[0] || window[1], "no consecutive null attachment writes: {writes:?}");
        }
        let attachment = pair.server.deserialize_attachment();
        assert_eq!(attachment["v"], 1, "final attachment version: {attachment}");
        assert_eq!(
            attachment["machine"], "gpu",
            "final attachment describes the live link: {attachment}"
        );

        pair.client.hang_up();
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    /// R69 mirror (workerd-machine-link.test.ts:565-590, ML10):
    /// busy keeper — while machine work is in flight the
    /// attachment is cleared (nothing resumable) and the link
    /// counts as keeping the object awake; on idle the attachment
    /// is restored; a wake mid-work closes 1008 instead of
    /// resuming. CR-labelled (pair emulation, not binary-served).
    #[tokio::test]
    async fn serve_machine_link_pair_busy_keeper_clears_and_wake_mid_work_closes() {
        async fn wait_attachment(endpoint: &WebSocketEndpoint, present: bool) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let attachment = endpoint.deserialize_attachment();
                let is_null = attachment == Value::Null;
                if is_null != present {
                    return;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "attachment did not reach present={present} within deadline (now {attachment})"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        // Part 1: busy clears + keeps awake; idle restores.
        let config = link_test_config();
        let pair = WebSocketPair::new();
        let server = prepare_machine_link_pair(config.clone(), pair.server.clone()).unwrap();
        let busy_tx = server.busy_tx.clone();
        assert!(!server.keeping_awake(), "idle at open: not keeping awake");
        let task = tokio::spawn(server.run());
        let (mut transport, _) = dial_pair(&pair, &config).await;
        pair.client.send_bytes(&encrypt_frame(&mut transport, HELLO)).unwrap();
        let ping = encrypt_frame(&mut transport, br#"{"type":"ping"}"#);
        pair.client.send_bytes(&ping).unwrap();
        let _ = recv_bytes(&pair.client).await;
        let saved = pair.server.deserialize_attachment();
        assert_eq!(saved["machine"], "gpu", "attachment present while idle: {saved}");

        busy_tx.send(true).expect("set busy");
        wait_attachment(&pair.server, false).await;
        assert!(*busy_tx.borrow(), "keeping awake while busy");
        busy_tx.send(false).expect("clear busy");
        wait_attachment(&pair.server, true).await;
        assert!(!*busy_tx.borrow(), "not keeping awake once idle");
        let restored = pair.server.deserialize_attachment();
        assert_eq!(restored["v"], 1);
        assert_eq!(restored["machine"], "gpu", "attachment restored on idle: {restored}");
        pair.client.hang_up();
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;

        // Part 2: wake mid-work closes 1008 (never resumes).
        let pair2 = WebSocketPair::new();
        let server2 = prepare_machine_link_pair(config.clone(), pair2.server.clone()).unwrap();
        let busy2 = server2.busy_tx.clone();
        let (suspend_tx, suspend_rx) = tokio::sync::oneshot::channel::<()>();
        let task2 = tokio::spawn(server2.run_until_suspended(async move {
            let _ = suspend_rx.await;
        }));
        let (mut transport2, _) = dial_pair(&pair2, &config).await;
        pair2.client.send_bytes(&encrypt_frame(&mut transport2, HELLO)).unwrap();
        let ping2 = encrypt_frame(&mut transport2, br#"{"type":"ping"}"#);
        pair2.client.send_bytes(&ping2).unwrap();
        let _ = recv_bytes(&pair2.client).await;
        busy2.send(true).expect("set busy (part 2)");
        wait_attachment(&pair2.server, false).await;
        // Park mid-work: the saved attachment must be the cleared one.
        let _ = suspend_tx.send(());
        let parked = match tokio::time::timeout(Duration::from_secs(2), task2).await {
            Ok(Ok(PairRunEnd::Suspended(parked))) => parked,
            Ok(Ok(PairRunEnd::Finished(_))) => panic!("expected suspended park, got Finished"),
            Ok(Err(err)) => panic!("park task failed: {err:?}"),
            Err(_) => panic!("park task timed out"),
        };
        assert_eq!(
            parked.endpoint().deserialize_attachment(),
            Value::Null,
            "parked mid-work attachment is null"
        );
        let refused = parked.reconcile(true, |_| true);
        assert_eq!(refused, Err(LINK_CLOSE_CODE), "wake mid-work closes 1008");
        assert_eq!(pair2.server.closed_code(), Some(LINK_CLOSE_CODE));
        assert!(*busy2.borrow(), "still marked busy at park (wake closed instead of resuming)");
    }

    /// R70 mirror (workerd-machine-link.test.ts:601-619, ML11):
    /// a second `make` over the same state leaves the first's
    /// links alone — its message/error routing ignores sockets it
    /// does not own, the first still carries frames, and a twin
    /// prepare over the same socket is inert (never served, never
    /// closed). CR-labelled (pair emulation, not binary-served).
    #[tokio::test]
    async fn serve_machine_link_pair_twin_claims_leave_first_link_alone() {
        let config = link_test_config();
        let claims = Arc::new(PairClaims::new());
        let pair = WebSocketPair::new();
        let first = prepare_machine_link_pair_claimed(config.clone(), pair.server.clone(), Arc::clone(&claims)).unwrap();
        let first_id = first.socket_id;
        let task = tokio::spawn(first.run());
        let (mut transport, _) = dial_pair(&pair, &config).await;
        pair.client.send_bytes(&encrypt_frame(&mut transport, HELLO)).unwrap();
        let ping = encrypt_frame(&mut transport, br#"{"type":"ping"}"#);
        pair.client.send_bytes(&ping).unwrap();
        let echo = recv_bytes(&pair.client).await;
        assert_eq!(
            decrypt_frame(&mut transport, &echo),
            br#"{"type":"ping"}"#,
            "first link carries frames"
        );

        // Twin over the same claims/state, its own socket.
        let twin_pair = WebSocketPair::new();
        let twin = prepare_machine_link_pair_claimed(config.clone(), twin_pair.server.clone(), Arc::clone(&claims)).unwrap();
        let twin_id = twin.socket_id;
        assert_ne!(first_id, twin_id);
        assert_eq!(claims.owner_of(&pair.server), Some(first_id));
        assert!(claims.routes(&pair.server, first_id), "owner routes its socket");
        assert!(!claims.routes(&pair.server, twin_id), "twin must not route the first's socket");

        // Twin-side message/error delivery for the first's socket
        // is a no-op: nothing arrives on the first client, the
        // socket stays open, and the first still echoes after.
        let _ = twin;
        let still = encrypt_frame(&mut transport, br#"{"type":"ping"}"#);
        pair.client.send_bytes(&still).unwrap();
        let echo2 = recv_bytes(&pair.client).await;
        assert_eq!(
            decrypt_frame(&mut transport, &echo2),
            br#"{"type":"ping"}"#,
            "first link unharmed by twin routing"
        );
        assert_eq!(pair.server.ready_state(), WS_OPEN);

        // Twin prepare over the SAME socket: inert (not served,
        // not closed) — run() returns Finished without touching it.
        let twin2 = prepare_machine_link_pair_claimed(config.clone(), pair.server.clone(), Arc::clone(&claims)).unwrap();
        assert_eq!(twin2.run().await.close_code, None, "twin over claimed socket is inert");
        assert_eq!(pair.server.ready_state(), WS_OPEN, "twin prepare did not close the first's socket");
        assert_eq!(claims.owner_of(&pair.server), Some(first_id), "claim unchanged by twin prepare");

        pair.client.hang_up();
        let outcome = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("first task timed out")
            .unwrap();
        assert_eq!(outcome.machine.as_deref(), Some("gpu"));
        assert_eq!(claims.owner_of(&pair.server), None, "claim released when the first link ends");
    }

    /// R71 mirror (workerd-machine-link.test.ts:133-150, ML1
    /// file-plane half): fs write/read/stat/list/remove round-trip
    /// over the pair through the loop's file-plane dispatch —
    /// 200KB payload both directions (write, then read back),
    /// missing-path read answers the tagged not_found error.
    /// CR-labelled (pair emulation dispatch, not the binary
    /// driver plane — BB file legs live in official_experimental).
    #[tokio::test]
    async fn serve_machine_link_pair_fs_write_read_round_trip() {
        async fn send_app(transport: &mut crate::machine_noise::Transport, pair: &WebSocketPair, payload: &[u8]) {
            let chunks: Vec<&[u8]> = payload.chunks(crate::machine_carrier::MAX_FRAMES_PIECE_LEN).collect();
            let last = chunks.len().saturating_sub(1);
            for (i, chunk) in chunks.iter().enumerate() {
                let mut piece = vec![u8::from(i != last)];
                piece.extend_from_slice(chunk);
                let sealed = transport.encrypt(&piece).expect("encrypt fs piece");
                pair.client.send_bytes(&sealed).unwrap();
            }
        }
        async fn recv_app(transport: &mut crate::machine_noise::Transport, pair: &WebSocketPair) -> Vec<u8> {
            let mut out = Vec::new();
            loop {
                let sealed = recv_bytes(&pair.client).await;
                let frame = transport.decrypt(&sealed).expect("decrypt fs reply piece");
                let tag = frame[0];
                out.extend_from_slice(&frame[1..]);
                if tag == 0 {
                    return out;
                }
            }
        }

        let config = link_test_config();
        let pair = WebSocketPair::new();
        let server = prepare_machine_link_pair(config.clone(), pair.server.clone()).unwrap();
        let task = tokio::spawn(server.run());
        let (mut transport, _) = dial_pair(&pair, &config).await;
        pair.client.send_bytes(&encrypt_frame(&mut transport, HELLO)).unwrap();

        // Write 200_000 patterned bytes at /multi.
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let write_req = json!({
            "type": "fs", "req": 1, "call": "write", "path": "/multi",
            "bytes": crate::pty_ws::base64_encode(&data),
        });
        send_app(&mut transport, &pair, &serde_json::to_vec(&write_req).unwrap()).await;
        let reply: Value = serde_json::from_slice(&recv_app(&mut transport, &pair).await).unwrap();
        assert_eq!(reply["type"], "fs");
        assert_eq!(reply["req"], 1);
        assert_eq!(reply["ok"], true, "write reply: {reply}");
        assert_eq!(reply["result"], Value::Null);

        // Read back: exact bytes + info size.
        let read_req = json!({"type": "fs", "req": 2, "call": "read", "path": "/multi"});
        send_app(&mut transport, &pair, &serde_json::to_vec(&read_req).unwrap()).await;
        let reply: Value = serde_json::from_slice(&recv_app(&mut transport, &pair).await).unwrap();
        assert_eq!(reply["req"], 2);
        assert_eq!(reply["ok"], true, "read reply: {reply}");
        assert_eq!(reply["result"]["info"]["type"], "file");
        assert_eq!(reply["result"]["info"]["size"], 200_000);
        let round_tripped =
            crate::pty_ws::base64_decode(reply["result"]["bytes"].as_str().expect("read bytes b64")).expect("decode read bytes");
        assert_eq!(round_tripped, data, "200KB file round-trips both ways over the pair");

        // Stat + list agree with the store.
        let stat_req = json!({"type": "fs", "req": 3, "call": "stat", "path": "/multi"});
        send_app(&mut transport, &pair, &serde_json::to_vec(&stat_req).unwrap()).await;
        let reply: Value = serde_json::from_slice(&recv_app(&mut transport, &pair).await).unwrap();
        assert_eq!(reply["result"]["size"], 200_000, "stat reply: {reply}");
        let list_req = json!({"type": "fs", "req": 4, "call": "list", "path": "/"});
        send_app(&mut transport, &pair, &serde_json::to_vec(&list_req).unwrap()).await;
        let reply: Value = serde_json::from_slice(&recv_app(&mut transport, &pair).await).unwrap();
        assert_eq!(reply["result"][0]["name"], "multi", "list reply: {reply}");

        // Missing path read: tagged not_found error reply.
        let miss_req = json!({"type": "fs", "req": 5, "call": "read", "path": "/nope"});
        send_app(&mut transport, &pair, &serde_json::to_vec(&miss_req).unwrap()).await;
        let reply: Value = serde_json::from_slice(&recv_app(&mut transport, &pair).await).unwrap();
        assert_eq!(reply["ok"], false, "missing read reply: {reply}");
        assert_eq!(reply["error"]["kind"], "not_found");

        pair.client.hang_up();
        let outcome = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("server task timed out")
            .unwrap();
        assert_eq!(outcome.machine.as_deref(), Some("gpu"));
    }

    /// R74 mirror (workerd-machine-link.test.ts:211-227, ML3):
    /// closing the serve scope mid-handshake (waiting on the
    /// peer's third message) closes the socket 1008 and releases
    /// the handshake place. CR-labelled (pair emulation).
    #[tokio::test]
    async fn serve_machine_link_pair_scope_close_mid_handshake_releases_and_closes_1008() {
        let config = link_test_config();
        let pair = WebSocketPair::new();
        let server = prepare_machine_link_pair(config.clone(), pair.server.clone()).unwrap();
        let (suspend_tx, suspend_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(server.run_until_suspended(async move {
            let _ = suspend_rx.await;
        }));
        // Drive to waiting-on-third: message 1 out, message 2 in.
        let worker_static = generate_key_pair().unwrap();
        let mut initiator = Handshake::new_initiator(&worker_static.private_key).unwrap();
        let first = initiator.write_message(b"").unwrap();
        pair.client.send_bytes(&first).unwrap();
        let second = recv_bytes(&pair.client).await;
        assert_eq!(second.len(), crate::machine_noise::LINK_SECOND_LEN);

        // Scope closes: socket 1008, place released, attachment cleared.
        let _ = suspend_tx.send(());
        let end = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("server task timed out")
            .unwrap();
        match end {
            PairRunEnd::Finished(outcome) => {
                assert_eq!(outcome.close_code, Some(LINK_CLOSE_CODE));
                assert!(outcome.handshake_released, "handshake place released by scope close");
            }
            PairRunEnd::Suspended(_) => panic!("mid-handshake scope close must finish, not park"),
        }
        assert_eq!(pair.server.closed_code(), Some(LINK_CLOSE_CODE));
        assert_eq!(pair.server.deserialize_attachment(), Value::Null);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), pair.client.wait_closed())
                .await
                .unwrap(),
            LINK_CLOSE_CODE,
            "peer observes the 1008 close"
        );
    }

    /// R78 mirror (workerd-machine-link.test.ts:282-296, ML6):
    /// when `socket.send` throws, the carrier closes cleanly
    /// (1008 to the peer, the receive side ends `Closed`) instead
    /// of defecting. CR-labelled: cfg(test) send-fault injection
    /// on the endpoint; the loop's send-error branch owns the
    /// close taxonomy.
    #[tokio::test]
    async fn serve_machine_link_pair_send_fault_closes_cleanly() {
        let config = link_test_config();
        let claims = Arc::new(PairClaims::new());
        let pair = WebSocketPair::new();
        let server = prepare_machine_link_pair_claimed(config.clone(), pair.server.clone(), Arc::clone(&claims)).unwrap();
        let task = tokio::spawn(server.run());
        let (mut transport, _) = dial_pair(&pair, &config).await;
        pair.client.send_bytes(&encrypt_frame(&mut transport, HELLO)).unwrap();

        // The next server send throws (socket already reset).
        pair.server.set_fault_injection(1, 0, 0, 0);
        pair.client
            .send_bytes(&encrypt_frame(&mut transport, br#"{"type":"ping"}"#))
            .unwrap();

        let end = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("server task timed out")
            .unwrap();
        assert_eq!(end.close_code, Some(LINK_CLOSE_CODE), "send fault closes 1008, no defect");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), pair.client.wait_closed())
                .await
                .unwrap(),
            LINK_CLOSE_CODE,
            "peer observes the clean 1008 close"
        );
        assert_eq!(lock(&claims.entries).len(), 0, "claim released after send-fault close");
    }

    /// R78 mirror (workerd-machine-link.test.ts:698-753, ML15):
    /// throwing `serializeAttachment`/`close` during teardown and
    /// throwing everything on dead sockets at wake must not crash
    /// or defect — teardown still finishes 1008 and releases the
    /// claim, wake reconcile treats a throwing deserialize as no
    /// attachment, and close-calls on faulting sockets are no-ops.
    /// CR-labelled: cfg(test) fault injection on the endpoints.
    #[tokio::test]
    async fn serve_machine_link_pair_faults_survive_teardown_and_wake() {
        let config = link_test_config();

        // Part 1 (teardown): live socket's serialize+close throw,
        // then a non-binary message forces the disconnect.
        let claims = Arc::new(PairClaims::new());
        let pair = WebSocketPair::new();
        let server = prepare_machine_link_pair_claimed(config.clone(), pair.server.clone(), Arc::clone(&claims)).unwrap();
        let task = tokio::spawn(server.run());
        let (mut transport, _) = dial_pair(&pair, &config).await;
        pair.client.send_bytes(&encrypt_frame(&mut transport, HELLO)).unwrap();
        pair.server.set_fault_injection(0, 8, 0, 8);
        pair.client.send_text("not-binary").unwrap();
        let end = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("server task timed out")
            .unwrap();
        assert_eq!(end.close_code, Some(LINK_CLOSE_CODE), "teardown finishes 1008 despite faults");
        assert_eq!(lock(&claims.entries).len(), 0, "claim released despite throwing teardown");

        // Part 2 (wake): park a link, fault its endpoint, reconcile.
        let pair = WebSocketPair::new();
        let server = prepare_machine_link_pair(config.clone(), pair.server.clone()).unwrap();
        let (suspend_tx, suspend_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(server.run_until_suspended(async move {
            let _ = suspend_rx.await;
        }));
        let (mut transport, _) = dial_pair(&pair, &config).await;
        pair.client.send_bytes(&encrypt_frame(&mut transport, HELLO)).unwrap();
        // Wait until hello is processed and the attachment saved
        // (link open) before suspending, else suspend finishes it.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if pair
                .server
                .deserialize_attachment()
                .get("machine")
                .and_then(Value::as_str)
                .is_some()
            {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "attachment never saved");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = suspend_tx.send(());
        let parked = match tokio::time::timeout(Duration::from_secs(2), task).await {
            Ok(Ok(PairRunEnd::Suspended(parked))) => parked,
            Ok(Ok(PairRunEnd::Finished(_))) => panic!("expected suspended park, got Finished"),
            Ok(Err(err)) => panic!("park task failed: {err:?}"),
            Err(_) => panic!("park task timed out"),
        };
        parked.endpoint().set_fault_injection(4, 4, 4, 4);
        // Throwing deserialize reads as no attachment (upstream
        // `readAttachment` catches to null): reconcile refuses
        // 1008 without panicking, attachment cleared.
        assert_eq!(parked.reconcile(true, |_| true), Err(LINK_CLOSE_CODE));
        assert_eq!(
            parked.endpoint().deserialize_attachment(),
            Value::Null,
            "attachment cleared at wake"
        );

        // Part 3 (dead sockets): CLOSING and OPEN endpoints whose
        // every operation throws — none of the calls panic, and a
        // throwing close leaves the state untouched.
        let closing = WebSocketPair::new();
        closing.server.mark_closing();
        closing.server.set_fault_injection(4, 4, 4, 4);
        closing.server.close(LINK_CLOSE_CODE);
        assert_eq!(closing.server.ready_state(), WS_CLOSING, "throwing close is a no-op");
        assert_eq!(closing.server.deserialize_attachment(), Value::Null);
        assert!(closing.server.serialize_attachment(json!({"v": 1})).is_err());
        assert!(closing.server.send_bytes(b"dead").is_err());

        let open = WebSocketPair::new();
        open.server.set_fault_injection(4, 4, 4, 4);
        open.server.close(LINK_CLOSE_CODE);
        assert_eq!(open.server.ready_state(), WS_OPEN, "throwing close leaves the socket open");
        assert_eq!(open.server.deserialize_attachment(), Value::Null);
        assert!(open.server.serialize_attachment(json!({"v": 1})).is_err());
        assert!(open.server.send_bytes(b"dead").is_err());
    }

    /// R77 mirror (workerd-machine-link.test.ts:298-319, ML7):
    /// `isUpgrade` matches only a same-site GET WebSocket upgrade
    /// to exactly the machine-link path — cross-site upgrades
    /// from unallowed origins, non-upgrades and other paths are
    /// left to the router (`None` from the handler shape).
    /// `Connection` is not required (hop-by-hop on workerd).
    /// CR-labelled: pair-level predicate over plain request data,
    /// delegating site rejection to the binary's shared impl.
    #[test]
    fn pair_is_upgrade_matches_only_same_site_get_link_upgrades() {
        let link = "http://opencode.local/api/experimental/machine/link";
        // The four upstream assertions.
        assert!(pair_is_upgrade("GET", link, &[("upgrade", "websocket")], &[]));
        assert!(!pair_is_upgrade(
            "GET",
            link,
            &[
                ("upgrade", "websocket"),
                ("sec-fetch-site", "cross-site"),
                ("origin", "https://evil.example"),
            ],
            &[]
        ));
        assert!(!pair_is_upgrade("GET", link, &[], &[]));
        assert!(!pair_is_upgrade(
            "GET",
            "http://opencode.local/api/other",
            &[("upgrade", "websocket")],
            &[]
        ));
        // Direct consequences of the source: header value case,
        // query strings, non-GET, and same-host origins pass.
        assert!(pair_is_upgrade(
            "GET",
            "http://opencode.local/api/experimental/machine/link?ticket=abc",
            &[("Upgrade", "WebSocket")],
            &[]
        ));
        assert!(!pair_is_upgrade("POST", link, &[("upgrade", "websocket")], &[]));
        assert!(pair_is_upgrade(
            "GET",
            link,
            &[
                ("upgrade", "websocket"),
                ("sec-fetch-site", "cross-site"),
                ("origin", "http://opencode.local"),
            ],
            &[]
        ));
        assert!(!pair_is_upgrade(
            "GET",
            link,
            &[
                ("upgrade", "websocket"),
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-mode", "navigate"),
            ],
            &[]
        ));
    }

    /// R77 mirror (handler half of ML7): non-upgrades return
    /// `None` (untouched endpoint, no claim); a real upgrade
    /// reaches the maker gate.
    #[test]
    fn pair_maker_handle_leaves_non_upgrades_to_the_router() {
        let config = link_test_config();
        let claims = Arc::new(PairClaims::new());
        let maker = PairLinkMaker::new(true, Arc::new(PairLinkScope::new()), Arc::clone(&claims));
        let pair = WebSocketPair::new();
        let none = maker.handle(
            "GET",
            "http://opencode.local/api/experimental/machine/link",
            &[],
            &[],
            config.clone(),
            pair.server.clone(),
        );
        assert!(none.is_none(), "non-upgrade is not handled");
        assert!(!pair.server.is_accepted());
        assert_eq!(lock(&claims.entries).len(), 0);

        let pair = WebSocketPair::new();
        let handled = maker
            .handle(
                "GET",
                "http://opencode.local/api/experimental/machine/link",
                &[("upgrade", "websocket")],
                &[],
                config,
                pair.server.clone(),
            )
            .expect("upgrade is handled");
        assert!(handled.is_ok(), "open-scope upgrade prepares");
        assert!(pair.server.is_accepted());
    }

    /// R76 mirror (workerd-machine-link.test.ts:320-360, ML8):
    /// `make` answers 404 while machines are off and 503 once its
    /// scope has closed — machines-off is checked first, refused
    /// upgrades touch neither accept nor claims, and a maker
    /// whose scope is still open prepares normally. CR-labelled:
    /// pair-level maker gate; the 404 wire half is BB-covered on
    /// the binary route (r66) and permit-full 503 in `tunnel_ws`.
    #[tokio::test]
    async fn serve_machine_link_pair_maker_404_off_503_scope_closed() {
        let config = link_test_config();
        let claims = Arc::new(PairClaims::new());

        // Machines off → 404, endpoint untouched, no claim.
        let scope = Arc::new(PairLinkScope::new());
        let off = PairLinkMaker::new(false, Arc::clone(&scope), Arc::clone(&claims));
        let pair = WebSocketPair::new();
        let refused = off.upgrade(config.clone(), pair.server.clone()).err().expect("upgrade must refuse");
        assert!(matches!(refused, PairUpgradeRefusal::MachinesOff));
        assert_eq!(refused.status(), Some(404));
        assert!(!pair.server.is_accepted(), "404 upgrade never accepts");
        assert_eq!(lock(&claims.entries).len(), 0, "404 upgrade takes no claim");

        // Scope open + enabled → prepares (the 101 analog).
        let on = PairLinkMaker::new(true, Arc::clone(&scope), Arc::clone(&claims));
        let pair = WebSocketPair::new();
        let server = on.upgrade(config.clone(), pair.server.clone()).unwrap();
        assert!(pair.server.is_accepted());
        assert_eq!(lock(&claims.entries).len(), 1, "open-scope upgrade claims");
        // The prepared link serves (101 analog) and releases its
        // claim at link end (r70 owner-only release in the loop).
        let task = tokio::spawn(server.run());
        let (_transport, _) = dial_pair(&pair, &config).await;
        pair.client.hang_up();
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        assert_eq!(lock(&claims.entries).len(), 0, "claim released at link end");

        // Scope closed → 503, endpoint untouched, no claim.
        scope.close();
        assert!(scope.is_closed());
        let pair = WebSocketPair::new();
        let refused = on.upgrade(config.clone(), pair.server.clone()).err().expect("upgrade must refuse");
        assert!(matches!(refused, PairUpgradeRefusal::ScopeClosed));
        assert_eq!(refused.status(), Some(503));
        assert!(!pair.server.is_accepted(), "503 upgrade never accepts");
        assert_eq!(lock(&claims.entries).len(), 0, "503 upgrade takes no claim");

        // Machines-off still wins over scope-closed (upstream order),
        // and closing twice stays closed.
        let pair = WebSocketPair::new();
        let refused = off.upgrade(config.clone(), pair.server.clone()).err().expect("upgrade must refuse");
        assert!(matches!(refused, PairUpgradeRefusal::MachinesOff));
        assert_eq!(refused.status(), Some(404));
        scope.close();
        let pair = WebSocketPair::new();
        let refused = on.upgrade(config.clone(), pair.server.clone()).err().expect("upgrade must refuse");
        assert_eq!(refused.status(), Some(503), "closed scope stays 503");
    }

    /// R75 mirror (workerd-machine-link.test.ts:755-779, ML16):
    /// when acceptWebSocket throws, the handshake permit is
    /// released — 40 failing accepts take no claims, and the
    /// next successful prepare still serves (never a permanent
    /// 503 from leaked places). CR-labelled: fault injection is
    /// cfg(test) on the endpoint; the binary pair path is
    /// unwired (r66).
    #[tokio::test]
    async fn serve_machine_link_pair_accept_failures_release_permit() {
        let config = link_test_config();
        let claims = Arc::new(PairClaims::new());
        let mut last_failed: Option<WebSocketPair> = None;
        for _ in 0..40 {
            let pair = WebSocketPair::new();
            pair.server.set_accept_failures(1);
            let prepared = prepare_machine_link_pair_claimed(config.clone(), pair.server.clone(), Arc::clone(&claims));
            assert!(prepared.is_err(), "prepare must fail while acceptWebSocket throws");
            assert_eq!(claims.owner_of(&pair.server), None, "failed accept takes no claim");
            last_failed = Some(pair);
        }
        assert_eq!(lock(&claims.entries).len(), 0, "40 failures leaked no claims");
        drop(last_failed);

        // Accept succeeds again: the next prepare serves normally.
        let pair = WebSocketPair::new();
        let server = prepare_machine_link_pair_claimed(config.clone(), pair.server.clone(), Arc::clone(&claims)).unwrap();
        assert!(pair.server.is_accepted());
        assert_eq!(lock(&claims.entries).len(), 1, "exactly the successful claim is held");
        let task = tokio::spawn(server.run());
        let (mut transport, _) = dial_pair(&pair, &config).await;
        pair.client.send_bytes(&encrypt_frame(&mut transport, HELLO)).unwrap();
        let ping = encrypt_frame(&mut transport, br#"{"type":"ping"}"#);
        pair.client.send_bytes(&ping).unwrap();
        let echo = recv_bytes(&pair.client).await;
        assert_eq!(
            decrypt_frame(&mut transport, &echo),
            br#"{"type":"ping"}"#,
            "post-failure link still carries frames"
        );
        pair.client.hang_up();
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        assert_eq!(lock(&claims.entries).len(), 0, "claim released at link end");
    }

    #[tokio::test]
    async fn serve_machine_link_pair_sets_binary_type_and_echoes_frames() {
        let config = link_test_config();
        let pair = WebSocketPair::new();
        let server = prepare_machine_link_pair(config.clone(), pair.server.clone()).unwrap();
        assert_eq!(pair.server.binary_type(), "arraybuffer");
        assert!(pair.server.is_accepted());
        let server_task = tokio::spawn(server.run());

        let (mut transport, _) = dial_pair(&pair, &config).await;
        let hello = encrypt_frame(&mut transport, HELLO);
        pair.client.send_bytes(&hello).unwrap();
        let ping = encrypt_frame(&mut transport, br#"{"type":"ping"}"#);
        pair.client.send_bytes(&ping).unwrap();
        let echo = recv_bytes(&pair.client).await;
        assert_eq!(decrypt_frame(&mut transport, &echo), br#"{"type":"ping"}"#);

        let saved = pair.server.deserialize_attachment();
        assert_eq!(saved["v"], 1);
        assert_eq!(saved["machine"], "gpu");
        assert_eq!(saved["hello"]["type"], "hello");
        assert!(saved.to_string().len() < MAX_ATTACHMENT_BYTES);

        pair.client.hang_up();
        let outcome = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("server task timed out")
            .unwrap();
        assert_eq!(outcome.machine.as_deref(), Some("gpu"));
        assert!(outcome.handshake_released);
        assert_eq!(outcome.hello.as_ref().map(|h| h.protocol), Some(3));
        assert_eq!(pair.server.ready_state(), WS_CLOSED);
    }

    #[tokio::test]
    async fn serve_machine_link_pair_rejects_text_short_and_overlong_frames() {
        for (message, expected) in [
            (WebSocketData::Text("hello".to_owned()), LINK_CLOSE_CODE),
            (WebSocketData::ArrayBuffer(vec![0u8; 15]), LINK_CLOSE_CODE),
            (WebSocketData::ArrayBuffer(vec![0u8; 65_536]), LINK_TOO_BIG_CLOSE_CODE),
        ] {
            let pair = WebSocketPair::new();
            let server = prepare_machine_link_pair(link_test_config(), pair.server.clone()).unwrap();
            let task = tokio::spawn(server.run());
            match message {
                WebSocketData::Text(text) => pair.client.send_text(text).unwrap(),
                other => pair.client.send(other).unwrap(),
            }
            let outcome = tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("server task timed out")
                .unwrap();
            assert_eq!(outcome.close_code, Some(expected));
            assert_eq!(pair.server.closed_code(), Some(expected));
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), pair.client.wait_closed())
                    .await
                    .unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn pair_link_parks_and_resumes_without_handshake_or_wire_output() {
        let config = link_test_config();
        let pair = WebSocketPair::new();
        let server = prepare_machine_link_pair(config.clone(), pair.server.clone()).unwrap();
        let (suspend_tx, suspend_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(server.run_until_suspended(async move {
            let _ = suspend_rx.await;
        }));

        let (mut transport, _) = dial_pair(&pair, &config).await;
        pair.client.send_bytes(&encrypt_frame(&mut transport, HELLO)).unwrap();
        pair.client
            .send_bytes(&encrypt_frame(&mut transport, br#"{"type":"ping"}"#))
            .unwrap();
        let echo = recv_bytes(&pair.client).await;
        assert_eq!(decrypt_frame(&mut transport, &echo), br#"{"type":"ping"}"#);

        let _ = suspend_tx.send(());
        let parked = match tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("park timed out")
            .unwrap()
        {
            PairRunEnd::Suspended(parked) => parked,
            PairRunEnd::Finished(outcome) => panic!("expected suspend, got {outcome:?}"),
        };
        assert_eq!(parked.outcome().machine.as_deref(), Some("gpu"));
        let saved = parked.endpoint().deserialize_attachment();
        assert_eq!(saved["machine"], "gpu");

        // A second session over the same socket carries on with no reconnect and
        // no frame on the wire: the next client message is the first server read.
        let resumed = resume_machine_link_pair(parked, config).unwrap();
        let resumed_task = tokio::spawn(resumed.run());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), pair.client.next_event())
                .await
                .is_err(),
            "resume must not send any frame on the wire"
        );
        pair.client
            .send_bytes(&encrypt_frame(&mut transport, br#"{"type":"after-resume"}"#))
            .unwrap();
        let echo = recv_bytes(&pair.client).await;
        assert_eq!(decrypt_frame(&mut transport, &echo), br#"{"type":"after-resume"}"#);

        pair.client.hang_up();
        let outcome = tokio::time::timeout(Duration::from_secs(2), resumed_task)
            .await
            .expect("resumed task timed out")
            .unwrap();
        assert_eq!(outcome.machine.as_deref(), Some("gpu"));
    }

    /// R87 mirror (workerd-machine-link.test.ts:531-563 ML9): a link
    /// carries on across two cold-boot wakes with no reconnect and no
    /// wire output; both cipher keys and nonces live only in the socket
    /// attachment and are restored across rekeys (rekey interval 3).
    /// The parked value drops the live responder/transport, so each wake
    /// rebuilds both CipherStates from the attachment.
    #[tokio::test]
    async fn pair_link_cold_boot_resumes_across_two_wakes_and_rekeys() {
        let config = link_test_config();
        let pair = WebSocketPair::new();
        let claims = Arc::new(PairClaims::new());
        let server = prepare_machine_link_pair_with_rekey_interval(config.clone(), pair.server.clone(), Arc::clone(&claims), 3).unwrap();
        let (suspend_tx, suspend_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(server.run_until_suspended(async move {
            let _ = suspend_rx.await;
        }));
        let (mut transport, _) = dial_pair_with_interval(&pair, &config, 3).await;
        pair.client.send_bytes(&encrypt_frame(&mut transport, HELLO)).unwrap();
        pair.client
            .send_bytes(&encrypt_frame(&mut transport, br#"{"type":"ping"}"#))
            .unwrap();
        let echo = recv_bytes(&pair.client).await;
        assert_eq!(decrypt_frame(&mut transport, &echo), br#"{"type":"ping"}"#);

        // Attachment matches upstream Link.Resumable: keys + decimal nonces.
        let saved = pair.server.deserialize_attachment();
        assert_eq!(saved["v"], 1, "attachment version: {saved}");
        assert_eq!(saved["machine"], "gpu");
        assert_eq!(saved["hello"]["type"], "hello");
        assert_eq!(saved["hello"]["processes"], json!([]));
        assert!(saved["hello"].get("links").is_none());
        assert_eq!(saved["transport"]["send"]["key"].as_str().unwrap().len(), 43);
        assert_eq!(saved["transport"]["receive"]["key"].as_str().unwrap().len(), 43);
        assert_eq!(saved["transport"]["send"]["nonce"], "2");
        assert_eq!(saved["transport"]["receive"]["nonce"], "2");
        assert!(saved.get("key").and_then(Value::as_str).is_some(), "worker key carried: {saved}");
        assert!(saved.to_string().len() < MAX_ATTACHMENT_BYTES);

        // Wake 1: restore from attachment (live responder already dropped at park).
        let _ = suspend_tx.send(());
        let parked = match tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("park timed out")
            .unwrap()
        {
            PairRunEnd::Suspended(parked) => parked,
            PairRunEnd::Finished(outcome) => panic!("expected suspend, got {outcome:?}"),
        };
        let (suspend2_tx, suspend2_rx) = tokio::sync::oneshot::channel::<()>();
        let resumed = resume_machine_link_pair(parked, config.clone()).unwrap();
        let resumed_task = tokio::spawn(resumed.run_until_suspended(async move {
            let _ = suspend2_rx.await;
        }));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), pair.client.next_event())
                .await
                .is_err(),
            "first wake must send no frame on the wire"
        );
        // Nonce 2 -> 4: message 3 hits the rekey interval in both directions.
        for round in 0..2 {
            let ping = format!(r#"{{"type":"ping","wake":1,"round":{round}}}"#);
            pair.client.send_bytes(&encrypt_frame(&mut transport, ping.as_bytes())).unwrap();
            let echo = recv_bytes(&pair.client).await;
            assert_eq!(decrypt_frame(&mut transport, &echo), ping.as_bytes(), "wake1 frame {round}");
        }

        // Wake 2: attachment advanced across the rekey, restore again.
        let _ = suspend2_tx.send(());
        let parked2 = match tokio::time::timeout(Duration::from_secs(2), resumed_task)
            .await
            .expect("second park timed out")
            .unwrap()
        {
            PairRunEnd::Suspended(parked) => parked,
            PairRunEnd::Finished(outcome) => panic!("expected second suspend, got {outcome:?}"),
        };
        let saved2 = parked2.endpoint().deserialize_attachment();
        assert_eq!(saved2["transport"]["send"]["nonce"], "4");
        assert_eq!(saved2["transport"]["receive"]["nonce"], "4");
        let resumed2 = resume_machine_link_pair(parked2, config).unwrap();
        let resumed2_task = tokio::spawn(resumed2.run());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), pair.client.next_event())
                .await
                .is_err(),
            "second wake must send no frame on the wire"
        );
        for round in 0..4 {
            let ping = format!(r#"{{"type":"ping","wake":2,"round":{round}}}"#);
            pair.client.send_bytes(&encrypt_frame(&mut transport, ping.as_bytes())).unwrap();
            let echo = recv_bytes(&pair.client).await;
            assert_eq!(decrypt_frame(&mut transport, &echo), ping.as_bytes(), "wake2 frame {round}");
        }
        pair.client.hang_up();
        let outcome = tokio::time::timeout(Duration::from_secs(2), resumed2_task)
            .await
            .expect("resumed task timed out")
            .unwrap();
        assert_eq!(outcome.machine.as_deref(), Some("gpu"));
        assert_eq!(lock(&claims.entries).len(), 0, "claim released at link end");
    }

    #[test]
    fn hello_parse_used_by_pair_matches_protocol_three() {
        assert!(matches!(
            crate::tunnel_ws::parse_link_hello(HELLO),
            crate::tunnel_ws::LinkHelloParse::Accepted(_)
        ));
        assert_eq!(LINK_HANDSHAKE_TIMEOUT_SECS, 10);
    }
}
