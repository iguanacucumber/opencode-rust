//! Home-side machine driver: the per-machine RPC core the files leg
//! (round42 F1+F2, `docs/r42-worker-protocol.md` §1.4/§1.5/§4.4)
//! stands on. One driver per machine for the life of the process
//! (`Machine.make`, `driver.ts:316`): the `req` counter and pending
//! map live here keyed by machine name, NOT per socket (the binding
//! leg's per-socket update counter moved here so reconnects keep
//! reqs unique and monotonic across sockets).
//!
//! Semantics mirrored from `sendRequest` (`driver.ts:371-393`):
//! registers `pending[req]`, sends on the current link, awaits a
//! one-shot; the entry is deleted on delivery and on waiter exit
//! (drop/cancel/timeout), so a late or duplicate reply matches
//! nothing and is silently dropped — the worker operation itself
//! continues (there is no cancel frame, §1.6). Link loss fails every
//! pending waiter for the machine (`Unknown`); no timeout applies to
//! fs calls, only to `update` (30 s, `LINK_UPDATE_DEADLINE_SECS`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::machine_wire::{DirEntry, FileCall, FileInfo, FileType, FsError, MAX_MESSAGE, ReadResult, parse_fs_reply};

/// Why a driver RPC call could not settle: never sent (offline),
/// the link died mid-call (`Unknown` upstream), or the deadline
/// passed (only `update` carries one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverCallError {
    Offline,
    Lost,
    Timeout,
}

/// The files contract's error union (Rust mirror of
/// `schema/environment.ts` `NotFound | WrongKind | Failed` as mapped
/// by `driver.ts:924-940` and §1.5): `cause` is the failure string
/// (`"NotSent"`/`"Unknown"` for link-level failures), `transient`
/// marks failures a retry after reconnect may fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileError {
    NotFound { path: String },
    WrongKind { path: String, actual: FileType },
    Failed { path: String, cause: String, transient: bool },
}

impl FileError {
    fn failed(path: &str, cause: impl Into<String>) -> Self {
        Self::Failed {
            path: path.to_owned(),
            cause: cause.into(),
            transient: false,
        }
    }

    fn failed_transient(path: &str, cause: &str) -> Self {
        Self::Failed {
            path: path.to_owned(),
            cause: cause.to_owned(),
            transient: true,
        }
    }
}

/// A settled fs call's typed answer (`matchesReply`, `driver.ts:292-307`).
#[derive(Debug, Clone, PartialEq)]
pub enum FsOutcome {
    Stat(FileInfo),
    List(Vec<DirEntry>),
    Read {
        info: FileInfo,
        bytes: Vec<u8>,
    },
    /// write/append/remove/mkdir/move success (`result: null`).
    Unit,
}

/// The live link a driver calls over: the socket's outbound app
/// channel (registered at hello-accept) plus the socket id so a
/// superseded socket's exit cannot fail calls sent on its successor.
struct DriverConn {
    socket_id: u64,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
}

/// Per-machine driver state. `next_req` starts at 0 so the first
/// `req` is 1 (`driver.ts:336`), shared by fs and update (and, later,
/// stdin/peer/replays).
pub struct MachineDriver {
    machine: String,
    next_req: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    conn: Mutex<Option<DriverConn>>,
}

impl std::fmt::Debug for MachineDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineDriver")
            .field("machine", &self.machine)
            .field("next_req", &self.next_req.load(Ordering::Relaxed))
            .field("pending", &self.pending.lock().map_or(0, |pending| pending.len()))
            .field("connected", &self.conn.lock().map_or(false, |conn| conn.is_some()))
            .finish()
    }
}

impl MachineDriver {
    fn new(machine: &str) -> Self {
        Self {
            machine: machine.to_owned(),
            next_req: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
            conn: Mutex::new(None),
        }
    }

    /// The machine this driver serves.
    #[must_use]
    pub fn machine(&self) -> &str {
        &self.machine
    }

    /// Whether a live link is registered (hello accepted, not lost).
    #[must_use]
    pub fn is_live(&self) -> bool {
        self.conn.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// In-flight RPC waiters currently registered (tests).
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// The next `req` to assign (peeked without consuming; tests and
    /// the pre-send size check). The counter persists across
    /// reconnects, so assignments never repeat for a machine.
    #[must_use]
    pub fn next_req_peek(&self) -> u64 {
        self.next_req.load(Ordering::Relaxed) + 1
    }

    fn alloc_req(&self) -> u64 {
        self.next_req.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Bind the live link at hello-accept, replacing any previous
    /// one (a newer connection supersedes the old, `driver.ts:427`;
    /// the first leg has no same-instance drain — S4 adds it).
    /// Pending waiters and the req counter carry over: the worker
    /// may still answer an in-flight req on the new socket.
    fn attach(&self, socket_id: u64, out_tx: mpsc::UnboundedSender<Vec<u8>>) {
        *self.conn.lock().unwrap_or_else(|e| e.into_inner()) = Some(DriverConn { socket_id, out_tx });
    }

    /// The link serving `socket_id` ended: when it is still the
    ///current link, detach and fail every pending waiter `Lost`
    /// (their senders drop; `driver.ts` `lose`, §1.6.4). A
    /// superseded socket's exit must not touch its successor's
    /// calls, so a stale `socket_id` is a no-op.
    fn lose(&self, socket_id: u64) {
        let is_current = {
            let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let current = matches!(conn.as_ref(), Some(c) if c.socket_id == socket_id);
            if current {
                *conn = None;
            }
            current
        };
        if is_current {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }

    /// Deliver one reassembled worker→home message to its pending
    /// waiter by embedded `req` (`deliverPending`, `driver.ts:530-537`):
    /// only `fs`/`update` replies are delivered; an unmatched or
    /// duplicate `req` matches nothing and is silently dropped.
    /// Returns whether a waiter settled.
    pub fn deliver_app(&self, app: &[u8]) -> bool {
        let Ok(value) = serde_json::from_slice::<Value>(app) else {
            return false;
        };
        self.deliver_value(&value)
    }

    /// [`Self::deliver_app`] over an already-parsed message.
    pub fn deliver_value(&self, value: &Value) -> bool {
        let msg_type = crate::machine_wire::message_type(value);
        if !matches!(msg_type, Some("fs" | "update")) {
            return false;
        }
        let Some(req) = value.get("req").and_then(Value::as_u64) else {
            return false;
        };
        let sender = self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&req);
        match sender {
            Some(sender) => {
                let _ = sender.send(value.clone());
                true
            }
            None => false,
        }
    }

    /// The RPC core (`sendRequest`): assign `req`, register the
    /// waiter, send `build(req)` over the current link, await the
    /// one-shot. Dropping the returned future (waiter exit) removes
    /// the pending entry so a late reply is ignored; the worker
    /// operation continues (no cancel frame exists).
    pub async fn call_raw(
        self: &Arc<Self>,
        build: impl FnOnce(u64) -> Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<Value, DriverCallError> {
        let out_tx = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.as_ref().map(|c| c.out_tx.clone())
        };
        let Some(out_tx) = out_tx else {
            return Err(DriverCallError::Offline);
        };
        let req = self.alloc_req();
        let (tx, rx) = oneshot::channel::<Value>();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(req, tx);
        // Waiter-exit cleanup: any exit path that did not consume the
        // reply (send failure, timeout, future dropped) removes the
        // pending entry; after delivery the remove is a no-op.
        struct PendingGuard {
            driver: Arc<MachineDriver>,
            req: u64,
        }
        impl Drop for PendingGuard {
            fn drop(&mut self) {
                self.driver.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.req);
            }
        }
        let _guard = PendingGuard {
            driver: Arc::clone(self),
            req,
        };
        if out_tx.send(build(req)).is_err() {
            return Err(DriverCallError::Lost);
        }
        let awaited = match timeout {
            Some(dur) => match tokio::time::timeout(dur, rx).await {
                Ok(rx) => rx,
                Err(_) => return Err(DriverCallError::Timeout),
            },
            None => rx.await,
        };
        match awaited {
            Ok(value) => Ok(value),
            // Sender dropped: the link was lost (`lose` cleared the
            // pending map) before the worker answered.
            Err(_) => Err(DriverCallError::Lost),
        }
    }

    /// One files call (`driver.ts` `call`, `:895-940`): pre-send
    /// checks (offline → `NotSent` transient; invalid read range;
    /// encoded size over `MAX_MESSAGE`), then the §1.5 reply mapping.
    pub async fn fs_call(self: &Arc<Self>, call: FileCall) -> Result<FsOutcome, FileError> {
        let path = call.path().to_owned();
        if let FileCall::Read { range: Some(range), .. } = &call
            && !range.is_valid()
        {
            return Err(FileError::failed(&path, "Invalid read range"));
        }
        // Size precheck with the req about to be assigned (upstream
        // sizes `req + 1` exactly, `driver.ts:911`); the peeked req
        // only feeds the digit count, so a concurrent call cannot
        // skew the bound meaningfully.
        let peeked = call.to_wire(self.next_req_peek());
        if serde_json::to_vec(&peeked).map_or(usize::MAX, |b| b.len()) > MAX_MESSAGE {
            return Err(FileError::failed(
                &path,
                format!("File {} exceeds maximum message size ({MAX_MESSAGE} bytes)", call.call_name()),
            ));
        }
        let reply = match self
            .call_raw(|req| serde_json::to_vec(&call.to_wire(req)).unwrap_or_default(), None)
            .await
        {
            Ok(reply) => reply,
            Err(DriverCallError::Offline) => return Err(FileError::failed_transient(&path, "NotSent")),
            // Lost mid-call: sent, maybe applied — `Unknown` upstream,
            // surfaced transient (`driver.ts:923`).
            Err(DriverCallError::Lost | DriverCallError::Timeout) => {
                return Err(FileError::failed_transient(&path, "Unknown"));
            }
        };
        let Some(reply) = parse_fs_reply(&reply) else {
            return Err(unexpected_result(&call, &path));
        };
        if !reply.ok {
            let Some(error) = &reply.error else {
                return Err(unexpected_result(&call, &path));
            };
            return Err(match error {
                FsError::NotFound { .. } if call.allows_refusal(error.kind()) => FileError::NotFound { path },
                FsError::WrongKind { actual, .. } if call.allows_refusal(error.kind()) => FileError::WrongKind { path, actual: *actual },
                error => FileError::failed(&path, error.message().to_owned()),
            });
        }
        let Some(result) = &reply.result else {
            return Err(unexpected_result(&call, &path));
        };
        match &call {
            FileCall::Stat { .. } => match serde_json::from_value::<FileInfo>(result.clone()) {
                Ok(info) => Ok(FsOutcome::Stat(info)),
                Err(_) => Err(unexpected_result(&call, &path)),
            },
            FileCall::List { .. } => match serde_json::from_value::<Vec<DirEntry>>(result.clone()) {
                Ok(entries) => Ok(FsOutcome::List(entries)),
                Err(_) => Err(unexpected_result(&call, &path)),
            },
            FileCall::Read { .. } => match serde_json::from_value::<ReadResult>(result.clone()) {
                Ok(read) => Ok(FsOutcome::Read {
                    info: read.info,
                    bytes: read.bytes,
                }),
                Err(_) => Err(unexpected_result(&call, &path)),
            },
            FileCall::Write { .. } | FileCall::Append { .. } | FileCall::Remove { .. } | FileCall::Mkdir { .. } | FileCall::Move { .. } => {
                if result.is_null() {
                    Ok(FsOutcome::Unit)
                } else {
                    Err(unexpected_result(&call, &path))
                }
            }
        }
    }

    /// The `update` RPC over the shared pending core, with upstream's
    /// 30 s first-answer deadline (`driver.ts:980-988`). The reply
    /// JSON (`{ok, state?, ...}`) is returned raw for the route's
    /// pinned success/refusal mapping.
    pub async fn call_update(self: &Arc<Self>, version: &str, mode: &str, deadline: Duration) -> Result<Value, DriverCallError> {
        self.call_raw(
            |req| serde_json::to_vec(&crate::machine_wire::update_request(req, version, Some(mode))).unwrap_or_default(),
            Some(deadline),
        )
        .await
    }
}

fn unexpected_result(call: &FileCall, path: &str) -> FileError {
    FileError::failed(path, format!("Worker answered {} with an unexpected result", call.call_name()))
}

static DRIVERS: LazyLock<Mutex<HashMap<String, Arc<MachineDriver>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The driver for `machine`, created on first use and kept for the
/// process lifetime (counter monotonic across reconnects).
#[must_use]
pub fn driver_for(machine: &str) -> Arc<MachineDriver> {
    let mut guard = DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(machine.to_owned())
        .or_insert_with(|| Arc::new(MachineDriver::new(machine)))
        .clone()
}

/// The driver for `machine` iff a link is live (hello accepted and
/// not yet lost) — the F3 reroute gate in `routes_misc`.
#[must_use]
pub fn live_driver(machine: &str) -> Option<Arc<MachineDriver>> {
    let driver = {
        let guard = DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(machine).cloned()?
    };
    driver.is_live().then_some(driver)
}

/// Register the link serving `machine` at hello-accept (`tunnel_ws`
/// claim point). Replaces any previous link for the machine.
pub fn register_conn(machine: &str, socket_id: u64, out_tx: mpsc::UnboundedSender<Vec<u8>>) {
    driver_for(machine).attach(socket_id, out_tx);
}

/// The link `socket_id` serving `machine` ended: fail its pending
/// waiters (no-op when a successor socket already replaced it).
pub fn conn_lost(machine: &str, socket_id: u64) {
    let driver = {
        let guard = DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(machine).cloned()
    };
    if let Some(driver) = driver {
        driver.lose(socket_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine_wire::{FileType, FsError};

    /// A driver wired to an in-process channel standing in for the
    /// link: the test reads outbound frames from `rx` and feeds
    /// replies through `deliver_app`, exactly as the run loop does.
    fn fake_driver(machine: &str) -> (Arc<MachineDriver>, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (out_tx, out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let driver = driver_for(machine);
        driver.attach(1, out_tx);
        (driver, out_rx)
    }

    fn fs_ok(req: u64, result: Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"type": "fs", "req": req, "ok": true, "result": result})).expect("reply encodes")
    }

    fn fs_err(req: u64, error: Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"type": "fs", "req": req, "ok": false, "error": error})).expect("reply encodes")
    }

    fn req_of(frame: &[u8]) -> u64 {
        let value: Value = serde_json::from_slice(frame).expect("frame parses");
        value.get("req").and_then(Value::as_u64).expect("frame carries req")
    }

    #[tokio::test]
    async fn fs_call_success_shapes_and_req_sequence() {
        let (driver, mut rx) = fake_driver("drv-ok");
        // stat: counter starts at 0, first req is 1.
        let pending = Arc::clone(&driver);
        let call = tokio::spawn(async move { pending.fs_call(FileCall::Stat { path: "/a".into() }).await });
        let frame = rx.recv().await.expect("stat frame sent");
        assert_eq!(req_of(&frame), 1);
        let value: Value = serde_json::from_slice(&frame).expect("frame parses");
        assert_eq!(value, serde_json::json!({"type": "fs", "req": 1, "call": "stat", "path": "/a"}));
        assert!(driver.deliver_app(&fs_ok(1, serde_json::json!({"type": "file", "size": 3, "mtimeMs": 9}))));
        let outcome = call.await.expect("task").expect("stat settles");
        assert_eq!(
            outcome,
            FsOutcome::Stat(FileInfo {
                file_type: FileType::File,
                size: 3,
                mtime_ms: 9.0
            })
        );
        // write: null result -> Unit, req advances per machine.
        let pending = Arc::clone(&driver);
        let call = tokio::spawn(async move {
            pending
                .fs_call(FileCall::Write {
                    path: "/a".into(),
                    bytes: b"hi".to_vec(),
                })
                .await
        });
        let frame = rx.recv().await.expect("write frame sent");
        assert_eq!(req_of(&frame), 2);
        let value: Value = serde_json::from_slice(&frame).expect("frame parses");
        assert_eq!(value.get("bytes").and_then(Value::as_str), Some("aGk="));
        assert!(driver.deliver_app(&fs_ok(2, Value::Null)));
        assert_eq!(call.await.expect("task").expect("write settles"), FsOutcome::Unit);
        assert_eq!(driver.pending_count(), 0);
    }

    #[tokio::test]
    async fn fs_error_mapping_matrix() {
        let (driver, mut rx) = fake_driver("drv-err");
        // Run one call against a canned worker error and return its FileError.
        async fn roundtrip(
            driver: &Arc<MachineDriver>,
            rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
            call: FileCall,
            error: Value,
        ) -> FileError {
            let pending = Arc::clone(driver);
            let task = tokio::spawn(async move { pending.fs_call(call).await });
            let frame = rx.recv().await.expect("frame sent");
            let req = req_of(&frame);
            assert!(driver.deliver_app(&fs_err(req, error)));
            task.await.expect("task").expect_err("error reply must fail")
        }

        let not_found = serde_json::json!({"kind": "not_found", "message": "no such file"});
        let wrong_kind = serde_json::json!({"kind": "wrong_kind", "message": "is a directory", "actual": "directory"});
        let failed = serde_json::json!({"kind": "failed", "message": "EACCES: permission denied"});

        // stat/move allow not_found as NotFound; wrong_kind -> Failed.
        assert_eq!(
            roundtrip(&driver, &mut rx, FileCall::Stat { path: "/a".into() }, not_found.clone()).await,
            FileError::NotFound { path: "/a".into() }
        );
        assert_eq!(
            roundtrip(&driver, &mut rx, FileCall::Stat { path: "/a".into() }, wrong_kind.clone()).await,
            FileError::failed("/a", "is a directory")
        );
        assert_eq!(
            roundtrip(
                &driver,
                &mut rx,
                FileCall::Move {
                    from: "/a".into(),
                    to: "/b".into()
                },
                not_found.clone()
            )
            .await,
            FileError::NotFound { path: "/a".into() }
        );
        // list/read allow both refusals as themselves.
        assert_eq!(
            roundtrip(&driver, &mut rx, FileCall::List { path: "/d".into() }, not_found.clone()).await,
            FileError::NotFound { path: "/d".into() }
        );
        assert_eq!(
            roundtrip(&driver, &mut rx, FileCall::List { path: "/d".into() }, wrong_kind.clone()).await,
            FileError::WrongKind {
                path: "/d".into(),
                actual: FileType::Directory
            }
        );
        assert_eq!(
            roundtrip(
                &driver,
                &mut rx,
                FileCall::Read {
                    path: "/f".into(),
                    range: None
                },
                wrong_kind.clone()
            )
            .await,
            FileError::WrongKind {
                path: "/f".into(),
                actual: FileType::Directory
            }
        );
        // write-class: every refusal collapses to Failed{message}.
        for error in [not_found.clone(), wrong_kind.clone(), failed.clone()] {
            assert_eq!(
                roundtrip(
                    &driver,
                    &mut rx,
                    FileCall::Write {
                        path: "/a".into(),
                        bytes: Vec::new()
                    },
                    error.clone()
                )
                .await,
                FileError::failed("/a", error.get("message").and_then(Value::as_str).unwrap_or_default())
            );
        }
        // `failed` on an allowing call is still Failed.
        assert_eq!(
            roundtrip(&driver, &mut rx, FileCall::List { path: "/d".into() }, failed).await,
            FileError::failed("/d", "EACCES: permission denied")
        );
        // FsError typed sanity alongside the mapping.
        assert_eq!(FsError::Failed { message: "x".into() }.kind(), "failed");
    }

    #[tokio::test]
    async fn fs_unexpected_result_shapes_fail() {
        let (driver, mut rx) = fake_driver("drv-shape");
        // stat answered with a list result (valid union, wrong call).
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.fs_call(FileCall::Stat { path: "/a".into() }).await });
        let req = req_of(&rx.recv().await.expect("frame"));
        assert!(driver.deliver_app(&fs_ok(req, serde_json::json!([{"name": "x", "type": "file"}]))));
        assert_eq!(
            task.await.expect("task").expect_err("mismatch fails"),
            FileError::failed("/a", "Worker answered stat with an unexpected result")
        );
        // write answered with a non-null result.
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move {
            pending
                .fs_call(FileCall::Append {
                    path: "/a".into(),
                    bytes: Vec::new(),
                })
                .await
        });
        let req = req_of(&rx.recv().await.expect("frame"));
        assert!(driver.deliver_app(&fs_ok(req, serde_json::json!({"type": "file", "size": 1, "mtimeMs": 0}))));
        assert_eq!(
            task.await.expect("task").expect_err("non-null write result fails"),
            FileError::failed("/a", "Worker answered append with an unexpected result")
        );
        // read answered with ok:true but malformed bytes field.
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move {
            pending
                .fs_call(FileCall::Read {
                    path: "/a".into(),
                    range: None,
                })
                .await
        });
        let req = req_of(&rx.recv().await.expect("frame"));
        assert!(driver.deliver_app(&fs_ok(
            req,
            serde_json::json!({"info": {"type": "file", "size": 1, "mtimeMs": 0}, "bytes": "!!!"})
        )));
        assert_eq!(
            task.await.expect("task").expect_err("bad base64 fails"),
            FileError::failed("/a", "Worker answered read with an unexpected result")
        );
    }

    #[tokio::test]
    async fn fs_offline_and_invalid_range_presend() {
        let driver = driver_for("drv-offline");
        // No attach yet (fresh machine name): NotSent transient.
        assert_eq!(
            driver.fs_call(FileCall::List { path: "/d".into() }).await,
            Err(FileError::failed_transient("/d", "NotSent"))
        );
        // Invalid range fails before anything is sent (no frame, no req consumed is fine either way upstream checks before sendRequest).
        let (driver, mut rx) = fake_driver("drv-range");
        assert_eq!(
            driver
                .fs_call(FileCall::Read {
                    path: "/a".into(),
                    range: Some(crate::machine_wire::ReadRange {
                        offset: 1u64 << 53,
                        length: 1
                    })
                })
                .await,
            Err(FileError::failed("/a", "Invalid read range"))
        );
        assert!(rx.try_recv().is_err(), "invalid range sends nothing");
    }

    #[tokio::test]
    async fn pending_cancel_late_reply_ignored_and_link_stays_usable() {
        let (driver, mut rx) = fake_driver("drv-cancel");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move {
            let _ = pending.fs_call(FileCall::Stat { path: "/a".into() }).await;
        });
        let frame = rx.recv().await.expect("frame sent");
        let req = req_of(&frame);
        // Waiter exits (abort) — pending entry removed by the guard.
        task.abort();
        let _ = task.await;
        tokio::task::yield_now().await;
        assert_eq!(driver.pending_count(), 0, "cancelled waiter leaves no pending entry");
        // Late reply matches nothing: dropped, not an error, driver usable.
        assert!(!driver.deliver_app(&fs_ok(req, serde_json::json!({"type": "file", "size": 1, "mtimeMs": 0}))));
        assert!(
            !driver.deliver_app(&fs_ok(req, serde_json::json!({"type": "file", "size": 1, "mtimeMs": 0}))),
            "duplicate also dropped"
        );
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.fs_call(FileCall::Stat { path: "/a".into() }).await });
        let frame = rx.recv().await.expect("second frame sent");
        assert!(driver.deliver_app(&fs_ok(req_of(&frame), serde_json::json!({"type": "file", "size": 2, "mtimeMs": 0}))));
        assert!(task.await.expect("task").is_ok(), "driver still settles after cancel+late reply");
    }

    #[tokio::test]
    async fn link_loss_fails_pending_and_stale_socket_lose_is_noop() {
        let (driver, mut rx) = fake_driver("drv-loss");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.fs_call(FileCall::List { path: "/d".into() }).await });
        let _frame = rx.recv().await.expect("frame sent");
        assert_eq!(driver.pending_count(), 1);
        driver.lose(1);
        assert_eq!(
            task.await.expect("task"),
            Err(FileError::failed_transient("/d", "Unknown")),
            "link loss mid-call fails Unknown transient"
        );
        assert!(!driver.is_live());
        assert!(live_driver("drv-loss").is_none());

        // Reconnect with a new socket; the stale socket's late lose
        // must not fail calls on the successor.
        let (out_tx2, mut rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        driver.attach(2, out_tx2);
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.fs_call(FileCall::Stat { path: "/a".into() }).await });
        let frame = rx2.recv().await.expect("frame on new socket");
        driver.lose(1); // stale
        assert!(driver.is_live(), "stale lose keeps successor live");
        assert!(driver.deliver_app(&fs_ok(req_of(&frame), serde_json::json!({"type": "file", "size": 1, "mtimeMs": 0}))));
        assert!(task.await.expect("task").is_ok());
        // Counter kept advancing across the reconnect (no reuse).
        assert!(driver.next_req_peek() > req_of(&frame));
    }

    #[tokio::test]
    async fn update_call_shares_counter_and_times_out() {
        let (driver, mut rx) = fake_driver("drv-update");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.call_update("0.3.0", "drain", Duration::from_secs(30)).await });
        let frame = rx.recv().await.expect("update frame");
        let value: Value = serde_json::from_slice(&frame).expect("parses");
        assert_eq!(
            value,
            serde_json::json!({"type": "update", "req": 1, "version": "0.3.0", "mode": "drain"})
        );
        assert!(driver.deliver_app(br#"{"type":"update","req":1,"ok":true,"state":"downloading"}"#));
        let answer = task.await.expect("task").expect("update settles");
        assert_eq!(answer.get("state").and_then(Value::as_str), Some("downloading"));

        // Timeout: waiter removed, late reply ignored.
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.call_update("0.4.0", "force", Duration::from_millis(30)).await });
        let frame = rx.recv().await.expect("update frame 2");
        let req = req_of(&frame);
        assert_eq!(req, 2, "update shares the per-machine counter");
        assert_eq!(task.await.expect("task"), Err(DriverCallError::Timeout));
        assert_eq!(driver.pending_count(), 0);
        assert!(
            !driver.deliver_app(&fs_ok(req, Value::Null)),
            "late update-req reply matches nothing"
        );
    }

    #[test]
    fn deliver_ignores_non_rpc_types() {
        let (driver, _rx) = fake_driver("drv-deliver-types");
        assert!(!driver.deliver_app(br#"{"type":"ping"}"#));
        assert!(!driver.deliver_app(br#"{"type":"started","id":"p1","pid":1}"#));
        assert!(!driver.deliver_app(b"not json"));
        assert!(
            !driver.deliver_app(br#"{"type":"fs","req":99,"ok":true,"result":null}"#),
            "unmatched req dropped"
        );
        assert!(
            !driver.deliver_app(br#"{"type":"update","ok":true}"#),
            "req-less progress matches nothing"
        );
    }

    #[test]
    fn registry_keyed_by_machine_independent_counters() {
        let a = driver_for("drv-reg-a");
        let b = driver_for("drv-reg-b");
        assert!(Arc::ptr_eq(&a, &driver_for("drv-reg-a")), "one driver per machine");
        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(a.machine(), "drv-reg-a");
        assert_eq!(a.alloc_req(), 1);
        assert_eq!(b.alloc_req(), 1, "counters are per machine");
        assert_eq!(a.alloc_req(), 2);
    }
}
