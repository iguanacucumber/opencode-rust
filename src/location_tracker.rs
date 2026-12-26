//! Loaded-location tracking for `GET /api/debug/location`.
//!
//! Upstream wire shape (verified against the TS sources): a bare JSON
//! array whose elements are `Location.PublicRef` objects carrying only
//! `directory` — `Schema.Array(Location.PublicRef)` in
//! `packages/protocol/src/groups/debug.ts`, where `PublicRef` is
//! `Location.Ref` without `workspaceID` (`packages/schema/src/location.ts`).
//! So the body is `[{"directory":"/abs/path"}, ...]`, and `[]` when no
//! location is loaded (upstream `fetch.test.ts` asserts both forms).
//! No `{location, data}` envelope and no `workspaceID`, unlike the
//! located-response helpers used elsewhere in this server.
//!
//! Locations are registered from `request_dir` in `main.rs`. Order is
//! first-registration order (oldest first); re-registering a known
//! directory is a no-op (dedupe, position unchanged). The tracker keeps
//! at most [`MAX_TRACKED`] directories, evicting the oldest (FIFO) when
//! a new one arrives at capacity.

use serde_json::{Value, json};
use std::cell::RefCell;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

/// Maximum number of directories retained; oldest evicted first.
pub const MAX_TRACKED: usize = 64;

static GLOBAL: LocationTracker = LocationTracker::new();

/// Process-wide tracker of loaded location directories.
pub struct LocationTracker {
    inner: Mutex<Vec<String>>,
    /// Bumped whenever membership changes; invalidates the thread-local
    /// last-registered cache so repeated requests for the same directory
    /// avoid taking the mutex and scanning the tracked list.
    generation: AtomicU64,
}

thread_local! {
    static LAST_REGISTERED: RefCell<Option<(usize, u64, String)>> = const { RefCell::new(None) };
}

impl LocationTracker {
    /// Create an empty tracker. Const so it can back a `static`.
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(Vec::new()),
            generation: AtomicU64::new(0),
        }
    }

    fn lock_inner(&self) -> MutexGuard<'_, Vec<String>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record `dir` as a loaded location.
    ///
    /// No-op for an empty string or an already-registered directory
    /// (registration order is preserved). At [`MAX_TRACKED`] entries a
    /// new directory evicts the oldest one.
    pub fn register(&self, dir: &str) {
        if dir.is_empty() {
            return;
        }
        let ptr = self as *const Self as usize;
        let generation = self.generation.load(Ordering::Acquire);
        if LAST_REGISTERED.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_some_and(|(p, g, d)| *p == ptr && *g == generation && d == dir)
        }) {
            return;
        }
        let mut dirs = self.lock_inner();
        let mut current_generation = generation;
        if !dirs.iter().any(|d| d == dir) {
            if dirs.len() >= MAX_TRACKED {
                dirs.remove(0);
            }
            dirs.push(dir.to_string());
            current_generation = self.generation.fetch_add(1, Ordering::Release).wrapping_add(1);
        }
        LAST_REGISTERED.with(|cell| *cell.borrow_mut() = Some((ptr, current_generation, dir.to_string())));
    }

    /// Drop `dir` from the tracker (upstream `debug.location.evict`).
    /// Returns `true` iff `dir` was registered. Empty `dir` is a no-op.
    pub fn evict(&self, dir: &str) -> bool {
        if dir.is_empty() {
            return false;
        }
        let mut dirs = self.lock_inner();
        let before = dirs.len();
        dirs.retain(|d| d != dir);
        if dirs.len() != before {
            self.generation.fetch_add(1, Ordering::Release);
            return true;
        }
        false
    }

    /// Snapshot for `GET /api/debug/location`: bare array of
    /// `{"directory": ...}` objects, oldest registration first.
    pub fn list(&self) -> Vec<Value> {
        self.lock_inner().iter().map(|d| json!({ "directory": d })).collect()
    }

    /// Drop registered directories that no longer exist on disk as
    /// directories (deleted, replaced by a file, or never created),
    /// returning the removed entries in registration order.
    ///
    /// Takes `&self` (interior `Mutex`, like [`Self::register`]) rather
    /// than `&mut self` so the process-wide `static` tracker in
    /// [`global`] can be pruned without exclusive access.
    pub fn prune_missing(&self) -> Vec<String> {
        let snapshot = self.lock_inner().clone();
        let missing: Vec<String> = snapshot
            .into_iter()
            .filter(|dir| !location_exists_on_disk(Path::new(dir)))
            .collect();
        if missing.is_empty() {
            return Vec::new();
        }
        let mut dirs = self.lock_inner();
        let mut removed = Vec::new();
        dirs.retain(|dir| {
            if missing.iter().any(|gone| gone == dir) {
                removed.push(dir.clone());
                false
            } else {
                true
            }
        });
        if !removed.is_empty() {
            self.generation.fetch_add(1, Ordering::Release);
        }
        removed
    }
}

impl Default for LocationTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// The process-wide tracker wired into `request_dir`.
pub fn global() -> &'static LocationTracker {
    &GLOBAL
}

/// Register `dir` on the process-wide tracker (see [`LocationTracker::register`]).
pub fn register(dir: &str) {
    global().register(dir);
}

/// Snapshot of the process-wide tracker (see [`LocationTracker::list`]).
pub fn list() -> Vec<Value> {
    global().list()
}

/// Drop `dir` from the process-wide tracker (see [`LocationTracker::evict`]).
pub fn evict(dir: &str) -> bool {
    global().evict(dir)
}

/// True iff `path` currently exists on disk and is a directory.
/// Re-stats on every call (no caching), following symlinks; any
/// metadata error (missing, dangling symlink, inaccessible) is false.
pub fn location_exists_on_disk(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// True iff `path` is not an existing directory on disk — the inverse
/// of [`location_exists_on_disk`]. A path that exists but is not a
/// directory (e.g. a regular file) therefore counts as missing, since
/// it cannot serve as a loaded location.
#[allow(dead_code)]
pub fn is_missing(path: &Path) -> bool {
    !location_exists_on_disk(path)
}

/// Prune the process-wide tracker (see [`LocationTracker::prune_missing`]).
pub fn prune_missing() -> Vec<String> {
    global().prune_missing()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn empty_tracker_lists_bare_empty_array() {
        let tracker = LocationTracker::new();
        assert_eq!(tracker.list(), Vec::<Value>::new());
        assert_eq!(serde_json::to_string(&tracker.list()).unwrap(), "[]");
    }

    #[test]
    fn list_shape_is_directory_objects_only() {
        let tracker = LocationTracker::new();
        tracker.register("/tmp/a");
        tracker.register("/tmp/b");
        assert_eq!(
            Value::Array(tracker.list()),
            json!([{ "directory": "/tmp/a" }, { "directory": "/tmp/b" }])
        );
        assert_eq!(
            serde_json::to_string(&tracker.list()).unwrap(),
            r#"[{"directory":"/tmp/a"},{"directory":"/tmp/b"}]"#
        );
    }

    #[test]
    fn register_dedupes_and_keeps_order() {
        let tracker = LocationTracker::new();
        tracker.register("/tmp/a");
        tracker.register("/tmp/b");
        tracker.register("/tmp/a");
        assert_eq!(
            Value::Array(tracker.list()),
            json!([{ "directory": "/tmp/a" }, { "directory": "/tmp/b" }])
        );
    }

    #[test]
    fn register_ignores_empty_dir() {
        let tracker = LocationTracker::new();
        tracker.register("");
        assert_eq!(tracker.list(), Vec::<Value>::new());
    }

    #[test]
    fn register_evicts_oldest_beyond_cap() {
        let tracker = LocationTracker::new();
        for i in 0..(MAX_TRACKED + 1) {
            tracker.register(&format!("/tmp/dir-{i}"));
        }
        let list = tracker.list();
        assert_eq!(list.len(), MAX_TRACKED);
        assert_eq!(list[0], json!({ "directory": "/tmp/dir-1" }));
        assert_eq!(list[MAX_TRACKED - 1], json!({ "directory": "/tmp/dir-64" }));
        assert!(!list.contains(&json!({ "directory": "/tmp/dir-0" })));
    }

    #[test]
    fn duplicate_at_cap_does_not_evict() {
        let tracker = LocationTracker::new();
        for i in 0..MAX_TRACKED {
            tracker.register(&format!("/tmp/dir-{i}"));
        }
        tracker.register("/tmp/dir-0");
        let list = tracker.list();
        assert_eq!(list.len(), MAX_TRACKED);
        assert_eq!(list[0], json!({ "directory": "/tmp/dir-0" }));
    }

    #[test]
    fn evict_removes_only_the_named_directory() {
        let tracker = LocationTracker::new();
        tracker.register("/tmp/a");
        tracker.register("/tmp/b");
        assert!(tracker.evict("/tmp/a"));
        assert_eq!(Value::Array(tracker.list()), json!([{ "directory": "/tmp/b" }]));
        assert!(!tracker.evict("/tmp/a"));
        assert!(!tracker.evict(""));
        assert_eq!(Value::Array(tracker.list()), json!([{ "directory": "/tmp/b" }]));
    }

    #[test]
    fn global_is_a_single_static_instance() {
        assert!(std::ptr::eq(global(), global()));
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("opencode-location-tracker-{tag}-{}-{nanos}-{seq}", std::process::id()))
    }

    #[test]
    fn exists_and_is_missing_track_create_then_remove() {
        let dir = unique_temp_dir("lifecycle");
        assert!(!location_exists_on_disk(&dir));
        assert!(is_missing(&dir));

        std::fs::create_dir_all(&dir).unwrap();
        let (exists, missing) = (location_exists_on_disk(&dir), is_missing(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        let (exists_after, missing_after) = (location_exists_on_disk(&dir), is_missing(&dir));

        assert!(exists);
        assert!(!missing);
        assert!(!exists_after);
        assert!(missing_after);
    }

    #[test]
    fn regular_file_is_not_an_existing_location() {
        let file = unique_temp_dir("a-file").with_extension("txt");
        std::fs::write(&file, "not a dir").unwrap();
        let (exists, missing) = (location_exists_on_disk(&file), is_missing(&file));
        let _ = std::fs::remove_file(&file);

        assert!(!exists);
        assert!(missing);
    }

    #[test]
    fn prune_missing_removes_deleted_and_keeps_existing_in_order() {
        let keep_a = unique_temp_dir("keep-a");
        let gone_b = unique_temp_dir("gone-b");
        let keep_c = unique_temp_dir("keep-c");
        let gone_d = unique_temp_dir("gone-d");
        let never_made = unique_temp_dir("never-made");
        for dir in [&keep_a, &gone_b, &keep_c, &gone_d] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let to_str = |p: &PathBuf| p.to_str().unwrap().to_string();
        let tracker = LocationTracker::new();
        for dir in [&keep_a, &gone_b, &keep_c, &gone_d, &never_made] {
            tracker.register(&to_str(dir));
        }

        std::fs::remove_dir_all(&gone_b).unwrap();
        std::fs::remove_dir_all(&gone_d).unwrap();
        let removed = tracker.prune_missing();
        let remaining = tracker.list();
        let removed_again = tracker.prune_missing();
        let _ = std::fs::remove_dir_all(&keep_a);
        let _ = std::fs::remove_dir_all(&keep_c);

        assert_eq!(removed, vec![to_str(&gone_b), to_str(&gone_d), to_str(&never_made)]);
        assert_eq!(
            Value::Array(remaining),
            json!([{ "directory": to_str(&keep_a) }, { "directory": to_str(&keep_c) }])
        );
        assert_eq!(removed_again, Vec::<String>::new());
    }

    #[test]
    fn prune_missing_is_noop_for_empty_and_all_existing() {
        let dir = unique_temp_dir("all-existing");
        std::fs::create_dir_all(&dir).unwrap();
        let tracker = LocationTracker::new();
        let empty_removed = tracker.prune_missing();
        tracker.register(dir.to_str().unwrap());
        let removed = tracker.prune_missing();
        let remaining = tracker.list();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(empty_removed, Vec::<String>::new());
        assert_eq!(removed, Vec::<String>::new());
        assert_eq!(Value::Array(remaining), json!([{ "directory": dir.to_str().unwrap() }]));
    }
}
