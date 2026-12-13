//! Home-side machine driver: the per-machine RPC core the files leg
//! (round42 F1+F2, `docs/r42-worker-protocol.md` §1.4/§1.5/§4.4)
//! stands on, plus the spawn leg (round43 S1+S2+S3+S5, `driver.ts`
//! `:553-880`). One driver per machine for the life of the process
//! (`Machine.make`, `driver.ts:316`): the `req` counter and pending
//! map live here keyed by machine name, NOT per socket (the binding
//! leg's per-socket update counter moved here so reconnects keep
//! reqs unique and monotonic across sockets). Spawned processes also
//! live here for the machine's lifetime and survive reconnects; the
//! per-socket wiring only registers/detaches the current link and
//! feeds reassembled messages to [`MachineDriver::deliver_value`].
//!
//! Semantics mirrored from `sendRequest` (`driver.ts:371-393`):
//! registers `pending[req]`, sends on the current link, awaits a
//! one-shot; the entry is deleted on delivery and on waiter exit
//! (drop/cancel/timeout), so a late or duplicate reply matches
//! nothing and is silently dropped — the worker operation itself
//! continues (there is no cancel frame, §1.6). Link loss fails every
//! pending waiter for the machine (`Unknown`); no timeout applies to
//! fs calls, only to `update` (30 s, `LINK_UPDATE_DEADLINE_SECS`).
//!
//! Spawn semantics (deviations from upstream, all bounded):
//! plain link loss does not settle running processes (upstream
//! `lose`, `:352-362`) and their buffered output stays readable;
//! output reads fail only once a process is settled gone
//! (`ProcessLost`, mirror of `settleGone`, `:395-403`). A start whose
//! `started` never arrives settles `Unknown` only once the link it
//! was sent on is lost and then [`START_GRACE`] expires (upstream
//! race, `:698-707`): while that link lives there is no timeout, and
//! a same-instance hello listing the process settles `started`
//! first, pre-empting the grace.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use crate::machine_wire::{
    DirEntry, FailRequest, FileCall, FileInfo, FileType, FsError, ListedProcess, MAX_MESSAGE, OutStream, ProcessMsg, ReadResult, Signal,
    SpawnSpec, attach_request, kill_request, parse_fs_reply, parse_process_reply, release_request, start_request, stdin_request,
};

/// Lock a std mutex, recovering the inner value from poison (the
/// driver must not die because one waiter panicked).
fn mlock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// How long a start waits for `started` after the link it was sent
/// on is lost (`START_GRACE`, `driver.ts:27`, race at `:698-705`):
/// the 15 s clock starts at link loss, never at spawn — no timeout
/// fires while that link lives and `started` never comes.
pub const START_GRACE: Duration = Duration::from_secs(15);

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

/// Why a process can no longer be resumed (`LostReason`, `driver.ts:76-84`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessLostReason {
    /// A new worker instance answered: every process the old one held is gone.
    Restarted,
    /// The same worker reconnected without listing the process.
    Missing,
    /// The worker refused to resume the process's output.
    Refused(String),
}

/// Why spawning/starting a machine process failed. Mirrors upstream's
/// `NotSent` (`driver.ts:59`), `Unknown` (`:69`), a worker start
/// refusal, the `output-file` capability gate and `ProcessLost`
/// (`:86`). `NotSent` = never sent (offline; retry-safe).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnError {
    NotSent,
    Unknown,
    Unsupported(String),
    /// The worker refused the `start` (`failed{request:"start"}`).
    Failed(String),
    ProcessLost(ProcessLostReason),
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent => write!(f, "machine is offline, command not sent"),
            Self::Unknown => write!(f, "lost connection to machine; the command may or may not have started"),
            Self::Unsupported(message) => write!(f, "{message}"),
            Self::Failed(message) => write!(f, "{message}"),
            Self::ProcessLost(ProcessLostReason::Restarted) => write!(f, "worker's worker restarted, the process was lost"),
            Self::ProcessLost(ProcessLostReason::Missing) => write!(f, "worker's worker no longer has the process"),
            Self::ProcessLost(ProcessLostReason::Refused(detail)) => {
                write!(f, "worker's worker refused to resume the process: {detail}")
            }
        }
    }
}

impl std::error::Error for SpawnError {}

/// How a settled process ended: normally, or killed by a signal
/// (`exitCode` mapping, `driver.ts:831-837`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitOutcome {
    Exited(i64),
    Killed(String),
}

/// A settled process exit (`wire.ts:138-139`): `bytes` is the total
/// merged byte count; `lines`/`output_error` only ride `outputFile` runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitInfo {
    pub bytes: u64,
    pub outcome: ExitOutcome,
    pub lines: Option<u64>,
    pub output_error: Option<String>,
}

/// Which output view a read takes: the merged stream or one half.
/// The first choice locks the process's view (`driver.ts:809-828`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputView {
    All,
    Stdout,
    Stderr,
}

/// Why an output snapshot could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewError {
    /// Both views were read (`read either all, or stdout and stderr, not both`).
    ViewConflict(String),
    /// An `outputFile` run has no output queues (`spawnToFile`, `driver.ts:852-880`).
    Unsupported(String),
    /// The process was settled gone before its exit arrived.
    ProcessLost(SpawnError),
}

impl std::fmt::Display for ViewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ViewConflict(message) | Self::Unsupported(message) => write!(f, "{message}"),
            Self::ProcessLost(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for ViewError {}

/// Why a stdin write/eof could not be delivered. `Failed` carries the
/// worker's reply message verbatim (e.g. a broken pipe); `NotSent`/
/// `Unknown` additionally stop the process, mirroring upstream's
/// stdin-stream tap (`driver.ts:802-804`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdinError {
    NotSent,
    Unknown,
    Failed(String),
    Unsupported(String),
}

impl std::fmt::Display for StdinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent => write!(f, "machine is offline, stdin not sent"),
            Self::Unknown => write!(f, "lost connection to machine; the stdin operation's outcome is unknown"),
            Self::Failed(message) | Self::Unsupported(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for StdinError {}

/// Buffered output for one process: the merged stream plus each half,
/// appended in `offset` order after dedup (`driver.ts:589-600`).
#[derive(Debug, Default)]
struct OutputBuffers {
    merged: Vec<u8>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// One spawned process (`Process`, `driver.ts:279-286`), kept in the
/// driver's table from `start` until its exit settles (or it is
/// declared gone). Handles hold an `Arc` to the same state, so waiter
/// outcomes stay readable after the table entry is removed.
pub struct ProcessState {
    id: String,
    argv: Vec<String>,
    cwd: String,
    env: std::collections::BTreeMap<String, String>,
    stdin_enabled: bool,
    output_file: Option<String>,
    /// False for `outputFile` runs: no output queues exist there.
    has_queues: bool,
    delivered: AtomicU64,
    buffers: Mutex<OutputBuffers>,
    /// `Some(Ok(pid))` once `started` (or a hello listing) lands;
    /// `Some(Err(..))` when the start is settled gone. Settle-once.
    started: watch::Sender<Option<Result<u64, SpawnError>>>,
    /// Settle-once exit: `Ok(ExitInfo)` on `exit`, `Err(..)` when gone.
    exit: watch::Sender<Option<Result<ExitInfo, SpawnError>>>,
    /// Serializes stdin writes: upstream fails a second concurrent
    /// write (`driver.ts:750-755`); the one-pending rule here instead
    /// makes the second write wait for the first reply (see
    /// `ProcessHandle::write_stdin`).
    stdin_gate: tokio::sync::Mutex<()>,
    /// The single in-flight stdin waiter `(req, sender)`, if any.
    stdin_pending: Mutex<Option<(u64, oneshot::Sender<Result<(), StdinError>>)>>,
    /// Repeated on every new link until exit settles (`driver.ts:634-647`).
    kill_requested: Mutex<Option<Signal>>,
    /// `Some(true)` = merged view chosen, `Some(false)` = separate.
    view_chosen: Mutex<Option<bool>>,
    dead: AtomicBool,
    /// First loss of the link this process was started/last attached
    /// on; anchors the start grace and cleared by a hello listing.
    link_lost_since: Mutex<Option<Instant>>,
}

impl ProcessState {
    fn new(id: String, spec: &SpawnSpec) -> Self {
        let (started, _) = watch::channel(None);
        let (exit, _) = watch::channel(None);
        Self {
            id,
            argv: spec.argv.clone(),
            cwd: spec.cwd.clone(),
            env: spec.env.clone(),
            stdin_enabled: spec.stdin,
            output_file: spec.output_file.clone(),
            has_queues: spec.output_file.is_none(),
            delivered: AtomicU64::new(0),
            buffers: Mutex::new(OutputBuffers::default()),
            started,
            exit,
            stdin_gate: tokio::sync::Mutex::new(()),
            stdin_pending: Mutex::new(None),
            kill_requested: Mutex::new(None),
            view_chosen: Mutex::new(None),
            dead: AtomicBool::new(false),
            link_lost_since: Mutex::new(None),
        }
    }

    /// Settle `started` once; returns whether this call settled it.
    fn settle_started(&self, outcome: Result<u64, SpawnError>) -> bool {
        self.started.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(outcome);
                true
            } else {
                false
            }
        })
    }

    /// Settle the exit once; returns whether this call settled it.
    fn settle_exit(&self, outcome: Result<ExitInfo, SpawnError>) -> bool {
        self.exit.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(outcome);
                true
            } else {
                false
            }
        })
    }

    fn started_outcome(&self) -> Option<Result<u64, SpawnError>> {
        self.started.borrow().clone()
    }

    fn exit_outcome(&self) -> Option<Result<ExitInfo, SpawnError>> {
        self.exit.borrow().clone()
    }

    fn is_running(&self) -> bool {
        matches!(self.started_outcome(), Some(Ok(_))) && self.exit_outcome().is_none() && !self.dead.load(Ordering::SeqCst)
    }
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
    /// Spawned processes by home-minted id; survives link loss.
    processes: Mutex<HashMap<String, Arc<ProcessState>>>,
    /// Worker capabilities from the newest hello (`"output-file"` gates spawnToFile).
    capabilities: Mutex<Vec<String>>,
    /// Bumped on every attach/lose so `spawn_with_grace` waiters
    /// recompute their deadline without polling a settled `started`.
    conn_gen: watch::Sender<u64>,
}

impl std::fmt::Debug for MachineDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineDriver")
            .field("machine", &self.machine)
            .field("next_req", &self.next_req.load(Ordering::Relaxed))
            .field("pending", &self.pending.lock().map_or(0, |pending| pending.len()))
            .field("connected", &self.conn.lock().map_or(false, |conn| conn.is_some()))
            .field("processes", &self.processes.lock().map_or(0, |processes| processes.len()))
            .finish()
    }
}

impl MachineDriver {
    fn new(machine: &str) -> Self {
        let (conn_gen, _) = watch::channel(0u64);
        Self {
            machine: machine.to_owned(),
            next_req: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
            conn: Mutex::new(None),
            processes: Mutex::new(HashMap::new()),
            capabilities: Mutex::new(Vec::new()),
            conn_gen,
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
    /// may still answer an in-flight req on the new socket. The
    /// wiring layer follows with [`Self::on_connected`] to reconcile
    /// processes against the new hello's listing.
    fn attach(&self, socket_id: u64, out_tx: mpsc::UnboundedSender<Vec<u8>>) {
        *self.conn.lock().unwrap_or_else(|e| e.into_inner()) = Some(DriverConn { socket_id, out_tx });
        self.conn_gen.send_modify(|g| *g += 1);
    }

    /// The link serving `socket_id` ended: when it is still the
    ///current link, detach and fail every pending waiter `Lost`
    /// (their senders drop; `driver.ts` `lose`, §1.6.4). A
    /// superseded socket's exit must not touch its successor's
    /// calls, so a stale `socket_id` is a no-op.
    ///
    /// Spawn extension (S4): pending stdin waiters fail `Unknown`
    /// (unacknowledged input is never replayed) and every tracked
    /// process records the loss instant (anchoring the start grace),
    /// but processes themselves survive: `started`/`exit` settle only
    /// via the grace deadline in `spawn_with_grace` or via
    /// [`Self::on_connected`] reconcile on the next link.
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
            let now = Instant::now();
            for state in self.process_snapshot() {
                if state.link_lost_since.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
                    *state.link_lost_since.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
                }
                if let Some((_, sender)) = state.stdin_pending.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = sender.send(Err(StdinError::Unknown));
                }
            }
            self.conn_gen.send_modify(|g| *g += 1);
        }
    }

    /// Snapshot of every tracked process (table order unspecified).
    fn process_snapshot(&self) -> Vec<Arc<ProcessState>> {
        self.processes.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }

    fn process_lookup(&self, id: &str) -> Option<Arc<ProcessState>> {
        self.processes.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned()
    }

    /// Send one already-built frame on the current link; `false` when
    /// offline or the channel is gone (best-effort sends for
    /// attach/release/kill repeats ignore this).
    fn send_value(&self, value: &Value) -> bool {
        let out_tx = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.as_ref().map(|c| c.out_tx.clone())
        };
        match out_tx {
            Some(out_tx) => out_tx.send(serde_json::to_vec(value).unwrap_or_default()).is_ok(),
            None => false,
        }
    }

    /// Declare a process gone (`gone`/`settleGone`, `driver.ts:395-409`):
    /// settle both deferreds with `error` (settle-once each, so an
    /// already-started pid stays settled), mark it dead, and drop it
    /// from the table. Handles keep working off the shared state.
    fn gone(&self, state: &Arc<ProcessState>, error: SpawnError) {
        state.dead.store(true, Ordering::SeqCst);
        state.settle_started(Err(error.clone()));
        state.settle_exit(Err(error));
        self.processes.lock().unwrap_or_else(|e| e.into_inner()).remove(&state.id);
    }

    /// Deliver one reassembled worker→home message (`receive` +
    /// `deliverPending`, `driver.ts:530-558`): process messages to
    /// [`Self::deliver_process`], RPC replies to their pending waiter
    /// by embedded `req`; unmatched ids/reqs are silently dropped.
    pub fn deliver_app(&self, app: &[u8]) -> bool {
        let Ok(value) = serde_json::from_slice::<Value>(app) else {
            return false;
        };
        self.deliver_value(&value)
    }

    /// [`Self::deliver_app`] over an already-parsed message. Process
    /// types (`started`/`failed`/`output`/`stdin`/`exit`) route to
    /// [`Self::deliver_process`]; everything else keeps the RPC-core
    /// rule: an unmatched or duplicate `req` matches nothing and is
    /// silently dropped.
    pub fn deliver_value(&self, value: &Value) -> bool {
        let msg_type = crate::machine_wire::message_type(value);
        if matches!(msg_type, Some("started" | "failed" | "output" | "stdin" | "exit")) {
            return parse_process_reply(value).is_some_and(|msg| self.deliver_process(msg));
        }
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

    /// Replace the worker capabilities from the newest hello; an
    /// `output-file` spawn is refused before sending without it
    /// (`driver.ts:676-681`).
    pub fn set_capabilities(&self, caps: Vec<String>) {
        *mlock(&self.capabilities) = caps;
    }

    /// The capabilities from the newest hello (tests/wiring).
    #[must_use]
    pub fn capabilities(&self) -> Vec<String> {
        mlock(&self.capabilities).clone()
    }

    /// Spawn a process on the current link and await `started` with
    /// [`START_GRACE`] (`startProcess`, `driver.ts:613-709`). Offline
    /// → [`SpawnError::NotSent`] before anything is registered or
    /// sent; an `output_file` spec without the worker capability →
    /// [`SpawnError::Unsupported`] likewise before sending.
    pub async fn spawn(self: &Arc<Self>, spec: SpawnSpec) -> Result<ProcessHandle, SpawnError> {
        self.spawn_with_grace(spec, START_GRACE).await
    }

    /// [`Self::spawn`] with an explicit start grace (tests shorten it).
    /// The process is registered and `start` sent in one step on the
    /// current link; the wait races `started` against link loss
    /// (`driver.ts:698-705`): the `grace` clock starts only when the
    /// link the start was sent on is lost — while that link lives
    /// there is no timeout at all — and expiry after loss settles
    /// [`SpawnError::Unknown`] and drops the process. A reconnect
    /// listing the process (same instance) settles its pid first
    /// ([`Self::on_connected`]), pre-empting the grace, and a started
    /// refusal settles [`SpawnError::Failed`] with the worker's
    /// message.
    pub async fn spawn_with_grace(self: &Arc<Self>, spec: SpawnSpec, grace: Duration) -> Result<ProcessHandle, SpawnError> {
        let out_tx = {
            let conn = mlock(&self.conn);
            conn.as_ref().map(|c| c.out_tx.clone())
        };
        let Some(out_tx) = out_tx else {
            return Err(SpawnError::NotSent);
        };
        if spec.output_file.is_some() && !mlock(&self.capabilities).iter().any(|cap| cap == "output-file") {
            return Err(SpawnError::Unsupported(format!(
                "{}'s worker does not support output-file; update opencode-worker on that machine",
                self.machine
            )));
        }
        let id = crate::events::stream_id();
        let state = Arc::new(ProcessState::new(id.clone(), &spec));
        mlock(&self.processes).insert(id.clone(), Arc::clone(&state));
        let frame = serde_json::to_vec(&start_request(&id, &spec)).unwrap_or_default();
        if out_tx.send(frame).is_err() {
            self.gone(&state, SpawnError::Unknown);
            return Err(SpawnError::Unknown);
        }
        match self.await_started(&state, grace).await {
            Ok(pid) => {
                let _ = pid;
                Ok(ProcessHandle {
                    driver: Arc::clone(self),
                    state,
                })
            }
            Err(error) => {
                // Grace expiry settles here; worker refusals already
                // settled+removed the process via `gone` (settle-once
                // makes this a no-op in that case, upstream `:705`).
                if !state.dead.load(Ordering::SeqCst) {
                    self.gone(&state, error.clone());
                }
                Err(error)
            }
        }
    }

    /// `spawnToFile` (`driver.ts:852-880`): spawn writing merged
    /// output to `output_file` on the worker. The returned handle has
    /// no output queues and no stdin: `output_so_far` and stdin writes
    /// fail [`ViewError::Unsupported`]/[`StdinError::Unsupported`].
    /// The capability gate still applies before anything is sent.
    pub async fn spawn_to_file(self: &Arc<Self>, mut spec: SpawnSpec, output_file: impl Into<String>) -> Result<ProcessHandle, SpawnError> {
        spec.output_file = Some(output_file.into());
        spec.stdin = false;
        self.spawn(spec).await
    }

    /// Wait for `started` to settle, or for `grace` to expire after
    /// the start's link was lost (`driver.ts:698-705`): with no loss
    /// recorded there is no deadline — the wait ends only on
    /// `started` (including a hello listing settling it) or on a
    /// loss recorded by [`Self::lose`]. Link changes (gen bumps)
    /// recompute whether a deadline now exists.
    async fn await_started(&self, state: &Arc<ProcessState>, grace: Duration) -> Result<u64, SpawnError> {
        let mut started_rx = state.started.subscribe();
        let mut gen_rx = self.conn_gen.subscribe();
        let _ = started_rx.borrow_and_update();
        let _ = gen_rx.borrow_and_update();
        loop {
            if let Some(outcome) = state.started_outcome() {
                return outcome;
            }
            let deadline = mlock(&state.link_lost_since).map(|lost| lost + grace);
            let remaining = match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(SpawnError::Unknown);
                    }
                    Some(deadline - now)
                }
                None => None,
            };
            tokio::select! {
                changed = started_rx.changed() => {
                    if changed.is_err() && state.started_outcome().is_none() {
                        return Err(SpawnError::Unknown);
                    }
                }
                changed = gen_rx.changed() => {
                    if changed.is_err() && state.started_outcome().is_none() {
                        return Err(SpawnError::Unknown);
                    }
                }
                () = async {
                    match remaining {
                        Some(remaining) => tokio::time::sleep(remaining).await,
                        // No loss yet: no deadline branch at all.
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
    }

    /// Deliver one worker→home process message (`receive`,
    /// `driver.ts:553-611`). Returns `false` only when the message
    /// names no tracked process (dropped, as upstream); a known
    /// process returns `true` even when the chunk is a deduped no-op
    /// or a gap the exit re-attach will repair. Never settles a
    /// deferred twice.
    pub fn deliver_process(&self, msg: ProcessMsg) -> bool {
        let id = msg.id().to_owned();
        let Some(state) = self.process_lookup(&id) else {
            return false;
        };
        match msg {
            ProcessMsg::Started { pid, .. } => {
                state.settle_started(Ok(pid));
            }
            ProcessMsg::Failed { request, message, .. } => match request {
                FailRequest::Start => self.gone(&state, SpawnError::Failed(message)),
                FailRequest::Kill => {
                    // The worker has no running process by this id; its
                    // exit may never have arrived — re-attach brings it.
                    let delivered = state.delivered.load(Ordering::SeqCst);
                    self.send_value(&attach_request(&id, delivered));
                }
                FailRequest::Attach => {
                    self.send_value(&kill_request(&id, Signal::Sigkill));
                    self.send_value(&release_request(&id));
                    self.gone(&state, SpawnError::ProcessLost(ProcessLostReason::Refused(message)));
                }
            },
            ProcessMsg::Output { offset, stream, data, .. } => {
                if state.has_queues {
                    let mut buffers = mlock(&state.buffers);
                    let delivered = state.delivered.load(Ordering::SeqCst);
                    if offset <= delivered {
                        let skip = (delivered - offset) as usize;
                        if skip < data.len() {
                            let fresh = &data[skip..];
                            buffers.merged.extend_from_slice(fresh);
                            match stream {
                                OutStream::Stdout => buffers.stdout.extend_from_slice(fresh),
                                OutStream::Stderr => buffers.stderr.extend_from_slice(fresh),
                            }
                            state.delivered.store(delivered + fresh.len() as u64, Ordering::SeqCst);
                        }
                    }
                    // offset > delivered: a gap (a lost chunk); ignored
                    // here, repaired by the exit-triggered re-attach.
                }
                // outputFile runs have no queues: output is ignored.
            }
            ProcessMsg::StdinReply { req, ok, message, .. } => {
                let mut slot = mlock(&state.stdin_pending);
                if matches!(slot.as_ref(), Some((pending_req, _)) if *pending_req == req) {
                    let (_, sender) = slot.take().expect("checked present");
                    drop(slot);
                    let result = if ok {
                        Ok(())
                    } else {
                        Err(StdinError::Failed(message.unwrap_or_default()))
                    };
                    let _ = sender.send(result);
                }
                // Stale/duplicate req: matches no waiter, dropped.
            }
            ProcessMsg::ExitCode {
                bytes,
                code,
                lines,
                output_error,
                ..
            } => {
                return self.settle_exit(&state, &id, bytes, ExitOutcome::Exited(code), lines, output_error);
            }
            ProcessMsg::ExitSignal {
                bytes,
                signal,
                lines,
                output_error,
                ..
            } => {
                return self.settle_exit(&state, &id, bytes, ExitOutcome::Killed(signal), lines, output_error);
            }
        }
        true
    }

    /// Settle one process exit (`driver.ts:601-610`): the exit-gap
    /// re-attach fires only for queued (non-`outputFile`) processes
    /// whose `bytes` run past `delivered` — an `outputFile` process
    /// settles on its exit regardless of any byte gap, its bytes
    /// living in the worker's file. `bytes <= delivered` settles
    /// either way. On settle the release frame is queued and the
    /// process removed from the table before the exit waiter
    /// settles (upstream `:606-609`).
    fn settle_exit(
        &self,
        state: &Arc<ProcessState>,
        id: &str,
        bytes: u64,
        outcome: ExitOutcome,
        lines: Option<u64>,
        output_error: Option<String>,
    ) -> bool {
        let delivered = state.delivered.load(Ordering::SeqCst);
        if state.has_queues && bytes > delivered {
            // Bytes past a gap are still coming: attach from
            // `delivered` instead of resolving (`:601-605`).
            self.send_value(&attach_request(id, delivered));
            return true;
        }
        if bytes < delivered && state.has_queues {
            // The worker's total is authoritative; retract the
            // merged excess (per-stream excess is unsplittable).
            state.delivered.store(bytes, Ordering::SeqCst);
            mlock(&state.buffers).merged.truncate(bytes as usize);
        }
        let info = ExitInfo {
            bytes,
            outcome,
            lines,
            output_error,
        };
        state.dead.store(true, Ordering::SeqCst);
        self.send_value(&release_request(id));
        self.processes.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        state.settle_exit(Ok(info));
        true
    }

    /// Reconcile tracked processes with a new link's hello listing
    /// (same worker instance, `driver.ts:459-485`): listed-but-unknown
    /// processes are killed (when running) and released; known listed
    /// processes settle `started` from the listing, re-attach from
    /// `delivered`, and re-send any requested kill. Known processes
    /// the listing omits settle gone: pending-start →
    /// [`SpawnError::NotSent`] (retry-safe), settled-started →
    /// [`ProcessLostReason::Missing`]. Call after registering the new
    /// link (`register_conn`).
    pub fn on_connected(&self, listed: &[ListedProcess]) {
        self.reconcile(listed, false);
    }

    /// [`Self::on_connected`] for a restarted worker instance: every
    /// known process is gone ([`ProcessLostReason::Restarted`] when
    /// `started` had settled, [`SpawnError::Unknown`] while still
    /// pending). Instance tracking is wiring-side; this exists so the
    /// wiring can make that call explicitly.
    pub fn on_connected_restarted(&self, listed: &[ListedProcess]) {
        self.reconcile(listed, true);
    }

    fn reconcile(&self, listed: &[ListedProcess], restarted: bool) {
        let known: HashMap<String, Arc<ProcessState>> = mlock(&self.processes)
            .iter()
            .map(|(id, state)| (id.clone(), Arc::clone(state)))
            .collect();
        let listed_ids: HashMap<&str, &ListedProcess> = listed.iter().map(|entry| (entry.id(), entry)).collect();
        // Listed but unknown at home: stopped and forgotten (`:462-466`).
        for entry in listed {
            if known.contains_key(entry.id()) {
                continue;
            }
            if entry.is_running() {
                self.send_value(&kill_request(entry.id(), Signal::Sigkill));
            }
            self.send_value(&release_request(entry.id()));
        }
        for (id, state) in &known {
            let entry = listed_ids.get(id.as_str()).copied();
            if let Some(entry) = entry
                && !restarted
            {
                state.settle_started(Ok(entry.pid()));
                *mlock(&state.link_lost_since) = None;
                let delivered = state.delivered.load(Ordering::SeqCst);
                self.send_value(&attach_request(id, delivered));
                if let Some(signal) = *mlock(&state.kill_requested) {
                    self.send_value(&kill_request(id, signal));
                }
                continue;
            }
            // Same instance omitting a process: it never reached the
            // worker (pending start -> NotSent, retry-safe) or was
            // forgotten after starting (settled -> Missing). A new
            // instance lost everything (Restarted / Unknown).
            let error = match state.started_outcome() {
                Some(Ok(_)) => SpawnError::ProcessLost(if restarted {
                    ProcessLostReason::Restarted
                } else {
                    ProcessLostReason::Missing
                }),
                Some(Err(error)) => error,
                None if restarted => SpawnError::Unknown,
                None => SpawnError::NotSent,
            };
            self.gone(state, error);
        }
    }
}

/// A handle to one spawned process (`ChildProcessSpawner` handle,
/// `driver.ts:829-848`). Cloneable: clones share the same process.
#[derive(Clone)]
pub struct ProcessHandle {
    driver: Arc<MachineDriver>,
    state: Arc<ProcessState>,
}

impl std::fmt::Debug for ProcessHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessHandle").field("id", &self.state.id).finish()
    }
}

impl ProcessHandle {
    /// The home-minted process id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.state.id
    }

    /// Wait for `started` and return the worker pid.
    pub async fn pid(&self) -> Result<u64, SpawnError> {
        let mut rx = self.state.started.subscribe();
        let _ = rx.borrow_and_update();
        loop {
            if let Some(outcome) = self.state.started_outcome() {
                return outcome;
            }
            if rx.changed().await.is_err() {
                return self.state.started_outcome().unwrap_or(Err(SpawnError::Unknown));
            }
        }
    }

    /// Started and not exited/gone. Survives link loss (the process
    /// is reconciled on the next link or by the start grace).
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.state.is_running()
    }

    /// Wait for the process to settle: `Ok(ExitInfo)` on a worker
    /// `exit`, `Err` when declared gone (`ProcessLost`/`Unknown`/
    /// `NotSent`/start refusal) — upstream's `exitCode` fails the
    /// same way (`:831-838`), so this returns a `Result` rather than
    /// a bare `ExitInfo`.
    pub async fn wait_exit(&self) -> Result<ExitInfo, SpawnError> {
        let mut rx = self.state.exit.subscribe();
        let _ = rx.borrow_and_update();
        loop {
            if let Some(outcome) = self.state.exit_outcome() {
                return outcome;
            }
            if rx.changed().await.is_err() {
                return self.state.exit_outcome().unwrap_or(Err(SpawnError::Unknown));
            }
        }
    }

    /// Snapshot of buffered output for `view`. The first choice locks
    /// the view: after `All`, either half fails (and vice versa) with
    /// [`ViewError::ViewConflict`]. Buffered bytes stay readable
    /// after exit and across link loss; they fail only once the
    /// process is settled gone, or at once for `outputFile` runs.
    pub fn output_so_far(&self, view: OutputView) -> Result<Vec<u8>, ViewError> {
        let state = &self.state;
        if !state.has_queues {
            return Err(ViewError::Unsupported("output-file run has no output queues".to_owned()));
        }
        if let Some(Err(error)) = state.exit_outcome() {
            return Err(ViewError::ProcessLost(error));
        }
        let merged = view == OutputView::All;
        let mut chosen = mlock(&state.view_chosen);
        match *chosen {
            None => *chosen = Some(merged),
            Some(chosen) if chosen != merged => {
                return Err(ViewError::ViewConflict(
                    "read either all, or stdout and stderr, not both".to_owned(),
                ));
            }
            Some(_) => {}
        }
        drop(chosen);
        let buffers = mlock(&state.buffers);
        Ok(match view {
            OutputView::All => buffers.merged.clone(),
            OutputView::Stdout => buffers.stdout.clone(),
            OutputView::Stderr => buffers.stderr.clone(),
        })
    }

    /// Bytes of merged output passed on so far (the attach resume point).
    #[must_use]
    pub fn delivered(&self) -> u64 {
        self.state.delivered.load(Ordering::SeqCst)
    }

    /// Kill the process once: records the request (re-sent by
    /// [`MachineDriver::on_connected`] on each new link until the
    /// exit settles, `driver.ts:634-647`) and sends one `kill` now
    /// when a link is live — no periodic resend on a live link and
    /// no `forceKillAfter` escalation: an explicit kill never
    /// escalates by default (upstream applies a `forceKillAfter`
    /// default only at scope release, `:687`, and this API takes no
    /// such parameter). No-op once settled gone (the requested
    /// signal is still recorded for a racing reconnect).
    pub fn kill(&self, signal: Signal) {
        *mlock(&self.state.kill_requested) = Some(signal);
        if !self.state.dead.load(Ordering::SeqCst) {
            self.driver.send_value(&kill_request(&self.state.id, signal));
        }
    }

    /// Write stdin, chunked at [`crate::machine_wire::STDIN_CHUNK`]
    /// (64 KiB) with a `stdin` RPC per chunk, strictly one pending per
    /// process: a concurrent second write waits for the first reply
    /// (upstream fails it instead, `driver.ts:750-755` — same
    /// wire-visible order, different local error surface). An empty
    /// `data` chunked per call yields zero chunks, hence zero RPCs
    /// (`driver.ts:783-789`). There is no `endOnDone` parameter on
    /// this API, so EOF suppression for stream-sourced inputs
    /// (`driver.ts:790,798-799`) cannot be expressed here; callers
    /// that hold a sourced stream simply skip [`Self::write_eof`].
    /// A worker refusal surfaces as [`StdinError::Failed`] carrying
    /// the worker's message verbatim (never string-matched here);
    /// `NotSent`/`Unknown` also stop the process
    /// (`driver.ts:802-804`).
    pub async fn write_stdin(&self, data: &[u8]) -> Result<(), StdinError> {
        if !self.state.has_queues {
            return Err(StdinError::Unsupported("output-file run has no stdin".to_owned()));
        }
        if !self.state.stdin_enabled {
            return Err(StdinError::Unsupported("stdin was not enabled for this process".to_owned()));
        }
        let _gate = self.state.stdin_gate.lock().await;
        for chunk in data.chunks(crate::machine_wire::STDIN_CHUNK) {
            self.write_stdin_chunk(Some(chunk)).await?;
        }
        Ok(())
    }

    /// Close stdin with a single `data: null` frame (EOF, never replayed).
    pub async fn write_eof(&self) -> Result<(), StdinError> {
        if !self.state.has_queues {
            return Err(StdinError::Unsupported("output-file run has no stdin".to_owned()));
        }
        if !self.state.stdin_enabled {
            return Err(StdinError::Unsupported("stdin was not enabled for this process".to_owned()));
        }
        let _gate = self.state.stdin_gate.lock().await;
        self.write_stdin_chunk(None).await
    }

    /// One stdin RPC: register the waiter, send, await the reply.
    /// Caller holds the gate, so no second write is ever pending.
    async fn write_stdin_chunk(&self, data: Option<&[u8]>) -> Result<(), StdinError> {
        if self.state.dead.load(Ordering::SeqCst) || self.state.exit_outcome().is_some() {
            return Err(StdinError::Failed("process has exited".to_owned()));
        }
        let req = self.driver.alloc_req();
        let (tx, rx) = oneshot::channel::<Result<(), StdinError>>();
        // Overwrites any stale waiter left by a dropped write future.
        *mlock(&self.state.stdin_pending) = Some((req, tx));
        if !self.driver.send_value(&stdin_request(&self.state.id, req, data)) {
            self.clear_stdin_pending(req);
            self.stop_after_stdin_loss();
            return Err(StdinError::NotSent);
        }
        let outcome = match rx.await {
            Ok(result) => result,
            // Sender dropped without settling (slot overwritten): the
            // delivery outcome is unknown, treat as link loss.
            Err(_) => Err(StdinError::Unknown),
        };
        self.clear_stdin_pending(req);
        if matches!(outcome, Err(StdinError::NotSent | StdinError::Unknown)) {
            self.stop_after_stdin_loss();
        }
        outcome
    }

    fn clear_stdin_pending(&self, req: u64) {
        let mut slot = mlock(&self.state.stdin_pending);
        if matches!(slot.as_ref(), Some((pending_req, _)) if *pending_req == req) {
            *slot = None;
        }
    }

    /// Mirror upstream's stdin tap: unacknowledged input stops the
    /// process (recorded SIGTERM, re-sent on the next link).
    fn stop_after_stdin_loss(&self) {
        if self.state.dead.load(Ordering::SeqCst) {
            return;
        }
        let mut requested = mlock(&self.state.kill_requested);
        if requested.is_none() {
            *requested = Some(Signal::Sigterm);
        }
        let signal = (*requested).unwrap_or(Signal::Sigterm);
        drop(requested);
        self.driver.send_value(&kill_request(&self.state.id, signal));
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

    // ---- spawn leg (S1+S2+S3+S5) ----

    fn spawn_spec(stdin: bool) -> SpawnSpec {
        SpawnSpec {
            argv: vec!["/bin/echo".into()],
            cwd: "/work".into(),
            env: std::collections::BTreeMap::new(),
            stdin,
            output_file: None,
        }
    }

    fn frame_value(frame: &[u8]) -> Value {
        serde_json::from_slice(frame).expect("frame parses")
    }

    /// Drive one spawn to a started handle, answering on the channel
    /// the driver was attached to.
    async fn spawn_started(
        driver: &Arc<MachineDriver>,
        rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
        spec: SpawnSpec,
        pid: u64,
    ) -> ProcessHandle {
        let pending = Arc::clone(driver);
        let task = tokio::spawn(async move { pending.spawn(spec).await });
        let frame = rx.recv().await.expect("start frame sent");
        let value = frame_value(&frame);
        assert_eq!(value.get("type").and_then(Value::as_str), Some("start"));
        let id = value.get("id").and_then(Value::as_str).expect("start carries id").to_owned();
        assert!(driver.deliver_value(&serde_json::json!({"type": "started", "id": id, "pid": pid})));
        let handle = task.await.expect("task").expect("spawn settles");
        assert_eq!(handle.id(), id);
        assert_eq!(handle.pid().await, Ok(pid));
        handle
    }

    fn deliver_exit(driver: &Arc<MachineDriver>, id: &str, value: Value) {
        let mut value = value;
        value["id"] = Value::from(id.to_owned());
        assert!(driver.deliver_value(&value), "exit for known process: {value}");
    }

    #[tokio::test]
    async fn spawn_success_output_dedup_gap_and_exit() {
        let (driver, mut rx) = fake_driver("drv-spawn-ok");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(false), 4242).await;
        assert!(handle.is_running());
        let id = handle.id().to_owned();
        let output = |offset: u64, stream: OutStream, data: &[u8]| ProcessMsg::Output {
            id: id.clone(),
            offset,
            stream,
            data: data.to_vec(),
        };
        assert!(driver.deliver_process(output(0, OutStream::Stdout, b"hello")));
        assert_eq!(handle.delivered(), 5);
        assert_eq!(handle.output_so_far(OutputView::Stdout), Ok(b"hello".to_vec()));
        // Overlap: bytes at/before `delivered` are trimmed, only the fresh tail lands.
        assert!(driver.deliver_process(output(3, OutStream::Stderr, b"loXYZ")));
        assert_eq!(handle.delivered(), 8);
        assert_eq!(handle.output_so_far(OutputView::Stderr), Ok(b"XYZ".to_vec()));
        // Fully-duplicate chunk is a no-op.
        assert!(driver.deliver_process(output(0, OutStream::Stdout, b"hello")));
        assert_eq!(handle.delivered(), 8);
        // Gap chunk (starts past delivered) is ignored.
        assert!(driver.deliver_process(output(100, OutStream::Stdout, b"gap")));
        assert_eq!(handle.delivered(), 8);
        deliver_exit(&driver, &id, serde_json::json!({"type": "exit", "bytes": 8, "code": 0}));
        assert_eq!(
            handle.wait_exit().await,
            Ok(ExitInfo {
                bytes: 8,
                outcome: ExitOutcome::Exited(0),
                lines: None,
                output_error: None
            })
        );
        assert!(!handle.is_running());
        // Release went out and the process left the table.
        let release = frame_value(&rx.recv().await.expect("release frame"));
        assert_eq!(release, serde_json::json!({"type": "release", "id": id}));
        assert!(
            !driver.deliver_process(output(8, OutStream::Stdout, b"late")),
            "settled process is gone"
        );
        assert_eq!(
            handle.output_so_far(OutputView::Stdout),
            Ok(b"hello".to_vec()),
            "buffered snapshot survives exit"
        );
    }

    #[tokio::test]
    async fn spawn_failed_start_refusal() {
        let (driver, mut rx) = fake_driver("drv-spawn-failstart");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.spawn(spawn_spec(false)).await });
        let value = frame_value(&rx.recv().await.expect("start frame"));
        let id = value.get("id").and_then(Value::as_str).expect("id").to_owned();
        assert!(driver.deliver_value(&serde_json::json!({"type": "failed", "id": id, "request": "start", "message": "no such binary"})));
        assert_eq!(task.await.expect("task").unwrap_err(), SpawnError::Failed("no such binary".into()));
        assert!(
            !driver.deliver_value(&serde_json::json!({"type": "started", "id": id, "pid": 1})),
            "refused process was removed"
        );
        assert!(rx.try_recv().is_err(), "no release for a start that never ran");
    }

    #[tokio::test]
    async fn spawn_grace_starts_at_link_loss_not_spawn() {
        let (driver, mut rx) = fake_driver("drv-spawn-grace");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.spawn_with_grace(spawn_spec(false), Duration::from_millis(60)).await });
        let value = frame_value(&rx.recv().await.expect("start frame"));
        let id = value.get("id").and_then(Value::as_str).expect("id").to_owned();
        // Silent worker on a live link: no timeout at spawn+grace
        // (`driver.ts:698-705` anchors the clock at loss).
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!task.is_finished(), "no grace timeout while the start's link lives");
        // Loss starts the clock; expiry after loss -> Unknown.
        driver.lose(1);
        let settled = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("settles in grace after loss");
        assert_eq!(settled.expect("task").unwrap_err(), SpawnError::Unknown);
        assert!(
            !driver.deliver_value(&serde_json::json!({"type": "started", "id": id, "pid": 1})),
            "grace-expired start was removed"
        );
    }

    #[tokio::test]
    async fn started_after_spawn_side_grace_window_still_settles() {
        let (driver, mut rx) = fake_driver("drv-spawn-grace-late-started");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.spawn_with_grace(spawn_spec(false), Duration::from_millis(50)).await });
        let value = frame_value(&rx.recv().await.expect("start frame"));
        let id = value.get("id").and_then(Value::as_str).expect("id").to_owned();
        // Past spawn+grace with the link still live: `started` wins.
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!task.is_finished());
        assert!(driver.deliver_value(&serde_json::json!({"type": "started", "id": id, "pid": 314})));
        let handle = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("spawn settles promptly")
            .expect("task")
            .expect("spawn ok");
        assert_eq!(handle.pid().await, Ok(314));
    }

    #[tokio::test]
    async fn hello_listing_preempts_loss_grace() {
        let (driver, mut rx) = fake_driver("drv-spawn-grace-listed");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.spawn_with_grace(spawn_spec(false), Duration::from_millis(500)).await });
        let value = frame_value(&rx.recv().await.expect("start frame"));
        let id = value.get("id").and_then(Value::as_str).expect("id").to_owned();
        driver.lose(1);
        let (out_tx2, mut rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        driver.attach(2, out_tx2);
        driver.on_connected(&[ListedProcess::Running {
            id: id.clone(),
            pid: 2718,
            bytes: 0,
        }]);
        let handle = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("spawn settles from the listing")
            .expect("task")
            .expect("spawn ok");
        assert_eq!(handle.pid().await, Ok(2718), "hello pid settles started before grace expiry");
        assert_eq!(
            frame_value(&rx2.recv().await.expect("attach frame")),
            serde_json::json!({"type": "attach", "id": id, "from": 0})
        );
    }

    #[tokio::test]
    async fn conn_lost_during_start_unknown_after_grace() {
        let (driver, mut rx) = fake_driver("drv-spawn-loststart");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.spawn_with_grace(spawn_spec(false), Duration::from_millis(80)).await });
        let _frame = rx.recv().await.expect("start frame");
        driver.lose(1);
        let settled = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("settles after loss+grace");
        assert_eq!(settled.expect("task").unwrap_err(), SpawnError::Unknown);
    }

    #[tokio::test]
    async fn kill_then_exit_signal_maps_to_killed() {
        let (driver, mut rx) = fake_driver("drv-spawn-kill");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(false), 77).await;
        let id = handle.id().to_owned();
        handle.kill(Signal::Sigint);
        let frame = frame_value(&rx.recv().await.expect("kill frame"));
        assert_eq!(frame, serde_json::json!({"type": "kill", "id": id, "signal": "SIGINT"}));
        assert!(
            rx.try_recv().is_err(),
            "explicit kill sends once (no resend/escalation on a live link)"
        );
        deliver_exit(
            &driver,
            &id,
            serde_json::json!({"type": "exit", "bytes": 0, "code": null, "signal": "SIGINT"}),
        );
        assert_eq!(
            handle.wait_exit().await,
            Ok(ExitInfo {
                bytes: 0,
                outcome: ExitOutcome::Killed("SIGINT".into()),
                lines: None,
                output_error: None
            })
        );
        assert_eq!(
            frame_value(&rx.recv().await.expect("release")),
            serde_json::json!({"type": "release", "id": id})
        );
    }

    #[tokio::test]
    async fn failed_kill_reattaches() {
        let (driver, mut rx) = fake_driver("drv-spawn-failkill");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(false), 78).await;
        let id = handle.id().to_owned();
        assert!(driver.deliver_process(ProcessMsg::Output {
            id: id.clone(),
            offset: 0,
            stream: OutStream::Stdout,
            data: b"abc".to_vec(),
        }));
        handle.kill(Signal::Sigterm);
        let _kill = rx.recv().await.expect("kill frame");
        assert!(driver.deliver_value(&serde_json::json!({"type": "failed", "id": id, "request": "kill", "message": "no running process"})));
        let attach = frame_value(&rx.recv().await.expect("re-attach frame"));
        assert_eq!(attach, serde_json::json!({"type": "attach", "id": id, "from": 3}));
        assert!(handle.is_running(), "failed kill does not settle the process");
        deliver_exit(&driver, &id, serde_json::json!({"type": "exit", "bytes": 3, "code": 143}));
        assert_eq!(handle.wait_exit().await.expect("exit").outcome, ExitOutcome::Exited(143));
    }

    #[tokio::test]
    async fn failed_attach_kills_releases_and_loses_process() {
        let (driver, mut rx) = fake_driver("drv-spawn-failattach");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(false), 79).await;
        let id = handle.id().to_owned();
        assert!(driver.deliver_value(&serde_json::json!({"type": "failed", "id": id, "request": "attach", "message": "buffer overrun"})));
        assert_eq!(
            frame_value(&rx.recv().await.expect("kill frame")),
            serde_json::json!({"type": "kill", "id": id, "signal": "SIGKILL"})
        );
        assert_eq!(
            frame_value(&rx.recv().await.expect("release frame")),
            serde_json::json!({"type": "release", "id": id})
        );
        assert_eq!(
            handle.wait_exit().await,
            Err(SpawnError::ProcessLost(ProcessLostReason::Refused("buffer overrun".into())))
        );
        assert!(!handle.is_running());
        assert_eq!(handle.pid().await, Ok(79), "started had settled before the loss");
        assert!(matches!(
            handle.output_so_far(OutputView::All),
            Err(ViewError::ProcessLost(SpawnError::ProcessLost(ProcessLostReason::Refused(_))))
        ));
        assert!(
            !driver.deliver_value(&serde_json::json!({"type": "started", "id": id, "pid": 79})),
            "lost process was removed"
        );
    }

    #[tokio::test]
    async fn exit_gap_triggers_attach_then_settles() {
        let (driver, mut rx) = fake_driver("drv-spawn-gap");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(false), 80).await;
        let id = handle.id().to_owned();
        assert!(driver.deliver_process(ProcessMsg::Output {
            id: id.clone(),
            offset: 0,
            stream: OutStream::Stdout,
            data: b"ab".to_vec(),
        }));
        // Exit claims 5 bytes but only 2 delivered: attach, keep waiting.
        deliver_exit(&driver, &id, serde_json::json!({"type": "exit", "bytes": 5, "code": 0}));
        assert_eq!(
            frame_value(&rx.recv().await.expect("attach frame")),
            serde_json::json!({"type": "attach", "id": id, "from": 2})
        );
        assert!(handle.is_running(), "gap exit does not resolve early");
        assert!(
            tokio::time::timeout(Duration::from_millis(30), handle.wait_exit()).await.is_err(),
            "still waiting for the missing bytes"
        );
        assert!(driver.deliver_process(ProcessMsg::Output {
            id: id.clone(),
            offset: 2,
            stream: OutStream::Stderr,
            data: b"cde".to_vec(),
        }));
        deliver_exit(&driver, &id, serde_json::json!({"type": "exit", "bytes": 5, "code": 0}));
        assert_eq!(handle.wait_exit().await.expect("exit").bytes, 5);
        assert_eq!(handle.delivered(), 5);
    }

    #[tokio::test]
    async fn output_view_choice_locks() {
        let (driver, mut rx) = fake_driver("drv-spawn-view");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(false), 81).await;
        let id = handle.id().to_owned();
        assert!(driver.deliver_process(ProcessMsg::Output {
            id: id.clone(),
            offset: 0,
            stream: OutStream::Stdout,
            data: b"out".to_vec(),
        }));
        assert!(driver.deliver_process(ProcessMsg::Output {
            id: id.clone(),
            offset: 3,
            stream: OutStream::Stderr,
            data: b"err".to_vec(),
        }));
        // Separate first: both halves readable, merged refused.
        assert_eq!(handle.output_so_far(OutputView::Stdout), Ok(b"out".to_vec()));
        assert_eq!(handle.output_so_far(OutputView::Stderr), Ok(b"err".to_vec()));
        assert_eq!(
            handle.output_so_far(OutputView::All),
            Err(ViewError::ViewConflict("read either all, or stdout and stderr, not both".into()))
        );
        // Merged first on a second process: halves refused.
        let other = spawn_started(&driver, &mut rx, spawn_spec(false), 82).await;
        assert!(driver.deliver_process(ProcessMsg::Output {
            id: other.id().to_owned(),
            offset: 0,
            stream: OutStream::Stderr,
            data: b"zz".to_vec(),
        }));
        assert_eq!(other.output_so_far(OutputView::All), Ok(b"zz".to_vec()));
        assert!(matches!(other.output_so_far(OutputView::Stdout), Err(ViewError::ViewConflict(_))));
    }

    #[tokio::test]
    async fn stdin_chunking_eof_and_replies() {
        let (driver, mut rx) = fake_driver("drv-spawn-stdin");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(true), 83).await;
        let id = handle.id().to_owned();
        // Empty chunk: zero RPCs, resolves Ok (`driver.ts:783-789`).
        assert_eq!(handle.write_stdin(&[]).await, Ok(()));
        assert!(rx.try_recv().is_err(), "empty stdin chunk sends zero RPCs");
        let data = vec![7u8; 70_000];
        let writing = handle.clone();
        let task = tokio::spawn(async move { writing.write_stdin(&data).await });
        // Chunk 1: exactly 64 KiB.
        let first = frame_value(&rx.recv().await.expect("stdin chunk 1"));
        assert_eq!(first.get("type").and_then(Value::as_str), Some("stdin"));
        assert_eq!(first.get("id").and_then(Value::as_str), Some(id.as_str()));
        let req1 = first.get("req").and_then(Value::as_u64).expect("req");
        let decoded1 = crate::pty_ws::base64_decode(first.get("data").and_then(Value::as_str).expect("data")).expect("b64");
        assert_eq!(decoded1.len(), 64 * 1024);
        assert!(driver.deliver_value(&serde_json::json!({"type": "stdin", "id": id, "req": req1, "ok": true})));
        // Chunk 2: the 4464-byte tail; worker refuses with its message.
        let second = frame_value(&rx.recv().await.expect("stdin chunk 2"));
        let req2 = second.get("req").and_then(Value::as_u64).expect("req");
        let decoded2 = crate::pty_ws::base64_decode(second.get("data").and_then(Value::as_str).expect("data")).expect("b64");
        assert_eq!(decoded2.len(), 70_000 - 64 * 1024);
        assert!(driver.deliver_value(&serde_json::json!({"type": "stdin", "id": id, "req": req2, "ok": false, "message": "Broken pipe"})));
        assert_eq!(task.await.expect("task"), Err(StdinError::Failed("Broken pipe".into())));
        assert!(handle.is_running(), "a worker stdin refusal does not stop the process");
        // EOF: data null, ok reply settles Ok.
        let eofing = handle.clone();
        let task = tokio::spawn(async move { eofing.write_eof().await });
        let eof = frame_value(&rx.recv().await.expect("stdin eof frame"));
        assert_eq!(eof.get("data"), Some(&Value::Null));
        let req3 = eof.get("req").and_then(Value::as_u64).expect("req");
        assert!(driver.deliver_value(&serde_json::json!({"type": "stdin", "id": id, "req": req3, "ok": true})));
        assert_eq!(task.await.expect("task"), Ok(()));
    }

    #[tokio::test]
    async fn stdin_one_pending_concurrent_write_waits() {
        let (driver, mut rx) = fake_driver("drv-spawn-stdin-one");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(true), 84).await;
        let id = handle.id().to_owned();
        let first_handle = handle.clone();
        let first = tokio::spawn(async move { first_handle.write_stdin(b"aaaaaaaaaa").await });
        let second_handle = handle.clone();
        let second = tokio::spawn(async move { second_handle.write_stdin(b"bbbbbbbbbb").await });
        // Exactly one stdin frame is in flight until its reply lands.
        let frame = frame_value(&rx.recv().await.expect("first stdin frame"));
        let req = frame.get("req").and_then(Value::as_u64).expect("req");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(rx.try_recv().is_err(), "second write must wait for the first reply");
        assert!(driver.deliver_value(&serde_json::json!({"type": "stdin", "id": id, "req": req, "ok": true})));
        let frame = frame_value(&rx.recv().await.expect("second stdin frame"));
        let req = frame.get("req").and_then(Value::as_u64).expect("req");
        assert!(driver.deliver_value(&serde_json::json!({"type": "stdin", "id": id, "req": req, "ok": true})));
        assert_eq!(first.await.expect("task"), Ok(()));
        assert_eq!(second.await.expect("task"), Ok(()));
        // A stale duplicate reply matches no waiter and is dropped.
        // Known process: the duplicate is consumed (dropped by req), returns true.
        assert!(driver.deliver_process(ProcessMsg::StdinReply {
            id: id.clone(),
            req,
            ok: true,
            message: None
        }));
        assert!(!driver.deliver_process(ProcessMsg::StdinReply {
            id: "nope".into(),
            req: 999,
            ok: true,
            message: None
        }));
    }

    #[tokio::test]
    async fn output_file_capability_gate_and_spawn_to_file() {
        let (driver, mut rx) = fake_driver("drv-spawn-outfile");
        // No capability: refused before anything is sent.
        let mut spec = spawn_spec(false);
        spec.output_file = Some("/tmp/x".into());
        assert_eq!(
            driver.spawn(spec).await.unwrap_err(),
            SpawnError::Unsupported(
                "drv-spawn-outfile's worker does not support output-file; update opencode-worker on that machine".into()
            )
        );
        assert!(rx.try_recv().is_err(), "capability gate sends nothing");
        // Gate is an exact, case-sensitive `contains("output-file")`.
        driver.set_capabilities(vec!["OUTPUT-FILE".into(), "output-file ".into(), "future-cap".into()]);
        let mut spec = spawn_spec(false);
        spec.output_file = Some("/tmp/x".into());
        assert_eq!(
            driver.spawn(spec).await.unwrap_err(),
            SpawnError::Unsupported(
                "drv-spawn-outfile's worker does not support output-file; update opencode-worker on that machine".into()
            ),
            "near-miss capability strings must not satisfy the gate"
        );
        assert!(rx.try_recv().is_err(), "near-miss capability gate sends nothing");
        driver.set_capabilities(vec!["output-file".into()]);
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.spawn_to_file(spawn_spec(false), "/tmp/x.log").await });
        let frame = frame_value(&rx.recv().await.expect("start frame"));
        assert_eq!(frame.get("outputFile").and_then(Value::as_str), Some("/tmp/x.log"));
        assert_eq!(frame.get("stdin"), Some(&Value::Bool(false)));
        let id = frame.get("id").and_then(Value::as_str).expect("id").to_owned();
        assert!(driver.deliver_value(&serde_json::json!({"type": "started", "id": id, "pid": 90})));
        let handle = task.await.expect("task").expect("spawn_to_file settles");
        assert_eq!(handle.pid().await, Ok(90));
        assert_eq!(
            handle.output_so_far(OutputView::All),
            Err(ViewError::Unsupported("output-file run has no output queues".into()))
        );
        assert_eq!(
            handle.write_stdin(b"x").await,
            Err(StdinError::Unsupported("output-file run has no stdin".into()))
        );
        // Output chunks for a file run are ignored upstream (no queues).
        assert!(driver.deliver_process(ProcessMsg::Output {
            id: id.clone(),
            offset: 0,
            stream: OutStream::Stdout,
            data: b"ignored".to_vec(),
        }));
        deliver_exit(
            &driver,
            &id,
            serde_json::json!({"type": "exit", "bytes": 123, "code": 0, "lines": 4}),
        );
        assert_eq!(
            handle.wait_exit().await,
            Ok(ExitInfo {
                bytes: 123,
                outcome: ExitOutcome::Exited(0),
                lines: Some(4),
                output_error: None
            })
        );
        assert_eq!(
            frame_value(&rx.recv().await.expect("release")),
            serde_json::json!({"type": "release", "id": id})
        );
    }

    #[tokio::test]
    async fn on_connected_unknown_killed_known_attached() {
        let (driver, mut rx) = fake_driver("drv-spawn-reconcile");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(false), 91).await;
        let id = handle.id().to_owned();
        assert!(driver.deliver_process(ProcessMsg::Output {
            id: id.clone(),
            offset: 0,
            stream: OutStream::Stdout,
            data: b"abc".to_vec(),
        }));
        let (out_tx2, mut rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        driver.attach(2, out_tx2);
        let listed = vec![
            ListedProcess::Running {
                id: "unknown-running".into(),
                pid: 1,
                bytes: 0,
            },
            ListedProcess::ExitedCode {
                id: "unknown-exited".into(),
                pid: 2,
                bytes: 5,
                code: 0,
            },
            ListedProcess::Running {
                id: id.clone(),
                pid: 91,
                bytes: 3,
            },
        ];
        driver.on_connected(&listed);
        assert_eq!(
            frame_value(&rx2.recv().await.expect("kill unknown")),
            serde_json::json!({"type": "kill", "id": "unknown-running", "signal": "SIGKILL"})
        );
        assert_eq!(
            frame_value(&rx2.recv().await.expect("release unknown")),
            serde_json::json!({"type": "release", "id": "unknown-running"})
        );
        assert_eq!(
            frame_value(&rx2.recv().await.expect("release exited unknown")),
            serde_json::json!({"type": "release", "id": "unknown-exited"})
        );
        assert_eq!(
            frame_value(&rx2.recv().await.expect("attach known")),
            serde_json::json!({"type": "attach", "id": id, "from": 3})
        );
        assert!(rx2.try_recv().is_err());
        assert!(handle.is_running());
        assert!(rx.try_recv().is_err(), "nothing goes to the replaced link");
    }

    #[tokio::test]
    async fn on_connected_unlisted_settled_missing_and_pending_not_sent() {
        // Settled-started but unlisted -> ProcessLost::Missing.
        let (driver, mut rx) = fake_driver("drv-spawn-reconcile-missing");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(false), 92).await;
        let _id = handle.id().to_owned();
        let (out_tx2, mut rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        driver.attach(2, out_tx2);
        driver.on_connected(&[]);
        assert_eq!(handle.wait_exit().await, Err(SpawnError::ProcessLost(ProcessLostReason::Missing)));
        assert!(!handle.is_running());
        assert!(rx2.try_recv().is_err(), "a forgotten process gets no release");
        drop(rx2);

        // Pending-start but unlisted -> NotSent (same instance, retry-safe).
        let (driver, mut rx) = fake_driver("drv-spawn-reconcile-notsent");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.spawn_with_grace(spawn_spec(false), Duration::from_secs(30)).await });
        let _frame = rx.recv().await.expect("start frame");
        driver.lose(1);
        let (out_tx2, _rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        driver.attach(2, out_tx2);
        driver.on_connected(&[]);
        let settled = tokio::time::timeout(Duration::from_secs(5), task).await.expect("spawn settles");
        assert_eq!(settled.expect("task").unwrap_err(), SpawnError::NotSent);
    }

    #[tokio::test]
    async fn on_connected_restarted_loses_everything() {
        let (driver, mut rx) = fake_driver("drv-spawn-restarted");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(false), 93).await;
        let id = handle.id().to_owned();
        let (out_tx2, mut rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        driver.attach(2, out_tx2);
        driver.on_connected_restarted(&[
            ListedProcess::Running {
                id: "stranger".into(),
                pid: 3,
                bytes: 0,
            },
            ListedProcess::Running {
                id: id.clone(),
                pid: 93,
                bytes: 0,
            },
        ]);
        // Unknown listed process still killed+released; known one is lost.
        assert_eq!(
            frame_value(&rx2.recv().await.expect("kill stranger")),
            serde_json::json!({"type": "kill", "id": "stranger", "signal": "SIGKILL"})
        );
        assert_eq!(
            frame_value(&rx2.recv().await.expect("release stranger")),
            serde_json::json!({"type": "release", "id": "stranger"})
        );
        assert_eq!(handle.wait_exit().await, Err(SpawnError::ProcessLost(ProcessLostReason::Restarted)));
    }

    #[tokio::test]
    async fn late_and_duplicate_messages_dropped() {
        let (driver, mut rx) = fake_driver("drv-spawn-late");
        let handle = spawn_started(&driver, &mut rx, spawn_spec(false), 111).await;
        let id = handle.id().to_owned();
        // Duplicate started: settle-once, pid unchanged.
        assert!(driver.deliver_value(&serde_json::json!({"type": "started", "id": id, "pid": 222})));
        assert_eq!(handle.pid().await, Ok(111));
        // Unknown ids of every type drop.
        for msg in [
            ProcessMsg::Started {
                id: "ghost".into(),
                pid: 1,
            },
            ProcessMsg::Failed {
                id: "ghost".into(),
                request: FailRequest::Start,
                message: "x".into(),
            },
            ProcessMsg::Output {
                id: "ghost".into(),
                offset: 0,
                stream: OutStream::Stdout,
                data: Vec::new(),
            },
            ProcessMsg::ExitCode {
                id: "ghost".into(),
                bytes: 0,
                code: 0,
                lines: None,
                output_error: None,
            },
        ] {
            assert!(!driver.deliver_process(msg), "unknown id dropped");
        }
        deliver_exit(&driver, &id, serde_json::json!({"type": "exit", "bytes": 0, "code": 1}));
        assert_eq!(handle.wait_exit().await.expect("exit").outcome, ExitOutcome::Exited(1));
        let _release = rx.recv().await.expect("release");
        // Late duplicates after settle: process already removed.
        assert!(!driver.deliver_value(&serde_json::json!({"type": "exit", "id": id, "bytes": 0, "code": 1})));
        assert!(!driver.deliver_value(&serde_json::json!({"type": "started", "id": id, "pid": 111})));
        assert_eq!(
            handle.wait_exit().await.expect("exit stays settled").outcome,
            ExitOutcome::Exited(1)
        );
    }

    #[tokio::test]
    async fn spawn_lands_on_current_conn_after_replacement() {
        let (driver, mut rx1) = fake_driver("drv-spawn-secondlink");
        let (out_tx2, mut rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        register_conn("drv-spawn-secondlink", 2, out_tx2);
        assert!(Arc::ptr_eq(&driver, &driver_for("drv-spawn-secondlink")));
        let handle = spawn_started(&driver, &mut rx2, spawn_spec(false), 95).await;
        assert!(rx1.try_recv().is_err(), "first conn gets nothing (second-link spawn)");
        assert!(handle.is_running());
    }
}
