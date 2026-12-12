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
use std::sync::{Mutex, MutexGuard};

/// Maximum number of directories retained; oldest evicted first.
pub const MAX_TRACKED: usize = 64;

static GLOBAL: LocationTracker = LocationTracker::new();

/// Process-wide tracker of loaded location directories.
pub struct LocationTracker {
    inner: Mutex<Vec<String>>,
}

impl LocationTracker {
    /// Create an empty tracker. Const so it can back a `static`.
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(Vec::new()),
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
        let mut dirs = self.lock_inner();
        if dirs.iter().any(|d| d == dir) {
            return;
        }
        if dirs.len() >= MAX_TRACKED {
            dirs.remove(0);
        }
        dirs.push(dir.to_string());
    }

    /// Snapshot for `GET /api/debug/location`: bare array of
    /// `{"directory": ...}` objects, oldest registration first.
    pub fn list(&self) -> Vec<Value> {
        self.lock_inner().iter().map(|d| json!({ "directory": d })).collect()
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(Value::Array(tracker.list()), json!([{ "directory": "/tmp/a" }, { "directory": "/tmp/b" }]));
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
        assert_eq!(Value::Array(tracker.list()), json!([{ "directory": "/tmp/a" }, { "directory": "/tmp/b" }]));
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
    fn global_is_a_single_static_instance() {
        assert!(std::ptr::eq(global(), global()));
    }
}
