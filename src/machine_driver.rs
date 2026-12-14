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
//!
//! Drain (round44 S4, `driver.ts:427-526`, audit §G3/G4): pending
//! RPCs are per-link. A same-instance replacement moves a
//! pending-bearing previous link into the draining set for
//! [`DRAIN_GRACE`] (5 s): its waiters keep waiting, RPC replies
//! arriving on the draining socket *or* on the new current socket
//! still settle them (`deliverPending`, `:530-537`), and process
//! replies require the active socket even during drain (`:554-560`).
//! A zero-pending previous link is lost at once (`:436`); a
//! new-instance replacement loses the previous link and every
//! draining link immediately (`:432-435`), failing their pending
//! `Unknown`. Expiry fails the draining link's pending `Unknown`
//! (`lose`, `:352-362` via the `:507-518` stop race). The transport
//! half (holding the superseded WebSocket open during drain instead
//! of the bare-1008-immediately close) lives in `tunnel_ws`'s claim
//! path; early close the moment draining pending empties stays
//! deferred there (the socket closes at grace expiry instead).
//!
//! Peer (round44 P1, `docs/r44-peer.md` §6, `driver.ts:942-961`):
//! [`MachineDriver::peer_call`] rides the same shared-`req` pending
//! core with no timeout (link loss ⇒ [`PeerError::Unknown`]),
//! `peer` replies settle by `req` like other RPCs, and unsolicited
//! `peer-closed{link}` deletes from the links set. On `ok`,
//! `peer-accept`/`peer-connect` add their link and `peer-close`
//! deletes it; the set is seeded from `hello.links` at registration
//! ([`MachineDriver::seed_links`]) and cleared when the current
//! link is lost (`lose`, `driver.ts:360`).
//! Deviation (doc §6): a reply of the wrong `type` for a peer waiter
//! fails [`PeerError::PeerFailed`] `"unexpected reply"` instead of
//! upstream's keep-waiting matcher — the raw-`Value` core cannot
//! keep waiting (same class as the malformed-spawn rx deviation).
//!
//! Machines peer orchestration + replay (round45 P2, doc §P2,
//! `machines.ts:340-475,655-710`): the registry free functions
//! [`peer_link`]/[`peer_copy`]/[`peer_forward`]/[`peer_unforward`]/
//! [`peer_revoke`] hold the pair map (sorted-pair key), per-pair
//! lock, forwards map and ended-links queues. Ended links are
//! recorded by the routes layer on machine removal / key
//! replacement ([`take_peer_links_for_machine`] +
//! [`record_ended_link`]) and closed best-effort bounded by
//! [`PEER_CLOSE_WAIT`] ([`end_peer_links`]); on reconnect the claim
//! path spawns [`spawn_peer_close_replays`] (synthetic `peer-close`
//! on the shared `req` counter, `driver.ts:491-503`). Unsolicited
//! `peer-closed` also forgets an ended link via the per-driver
//! closed hook set by the registry (`driver.ts:170,445,497,563`).
//! `busy`/hibernation reporting (`driver.ts:325-332`) is NOT
//! implemented: no Rust consumer exists (doc §P2 non-goal).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use crate::machine_wire::{
    DirEntry, FailRequest, FileCall, FileInfo, FileType, FsError, ListedProcess, MAX_MESSAGE, OutStream, PeerCall, PeerReply, ProcessMsg,
    ReadResult, Signal, SpawnSpec, attach_request, kill_request, parse_fs_reply, parse_peer_closed, parse_peer_reply, parse_process_reply,
    peer_request, release_request, start_request, stdin_request,
};
pub use crate::machine_wire::{SpawnOptions, StdinMode};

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

/// How long a replaced same-instance link drains for in-flight RPC
/// replies (`DRAIN_GRACE`, `driver.ts:28-29`; stop race `:507-518`:
/// `race(drained, sleep 5s)` then `lose`). Chosen only when the
/// previous link still has pending waiters (`:436`).
pub const DRAIN_GRACE: Duration = Duration::from_secs(5);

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

/// Why a peer call could not settle (`PeerFailed|NotSent|Unknown`,
/// `driver.ts:102-110,227-230`): `PeerFailed{reason}` carries the
/// worker's reply `message` verbatim (or `"unexpected reply"` for a
/// wrong-typed answer, see the module deviation note); `NotSent` =
/// never sent (offline, retry-safe); `Unknown` = sent, link lost
/// mid-call (the worker-side operation may still complete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerError {
    PeerFailed { reason: String },
    NotSent,
    Unknown,
}

impl std::fmt::Display for PeerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PeerFailed { reason } => write!(f, "{reason}"),
            Self::NotSent => write!(f, "machine is offline, peer call not sent"),
            Self::Unknown => write!(f, "lost connection to machine; the peer call's outcome is unknown"),
        }
    }
}

impl std::error::Error for PeerError {}

/// How long a best-effort peer close/revoke waits for the worker's
/// answer before the home abandons it (`PEER_CLOSE_WAIT`,
/// `machines.ts:191,310-311,371-378`): abandonment only — the
/// worker-side operation may still complete, which is why
/// `lostAnswer`/`maybeListening` recovery exists (and why an
/// unsolicited `peer-closed` later still forgets the ended link).
pub const PEER_CLOSE_WAIT: Duration = Duration::from_secs(5);

/// Why a Machines-level peer operation failed (`Machines.PeerError`
/// = `NotFound | Machine.PeerFailed | Machine.NotSent |
/// Machine.Unknown`, `machines.ts:111`): the driver-level
/// [`PeerError`] plus the machine attribution upstream's tagged
/// errors carry, and `NotFound` for an unknown/removed machine
/// (`paired`/`changed`, `machines.ts:313-338`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachinesPeerError {
    NotFound { machine: String },
    PeerFailed { machine: String, reason: String },
    NotSent { machine: String },
    Unknown { machine: String },
}

/// Alias under the other plausible word order.
#[allow(dead_code)]
pub type PeerMachinesError = MachinesPeerError;

impl MachinesPeerError {
    fn peer_failed(machine: &str, reason: impl Into<String>) -> Self {
        Self::PeerFailed {
            machine: machine.to_owned(),
            reason: reason.into(),
        }
    }

    /// Attribute a driver-level [`PeerError`] to `machine`.
    fn from_driver(machine: &str, error: PeerError) -> Self {
        match error {
            PeerError::PeerFailed { reason } => Self::peer_failed(machine, reason),
            PeerError::NotSent => Self::NotSent {
                machine: machine.to_owned(),
            },
            PeerError::Unknown => Self::Unknown {
                machine: machine.to_owned(),
            },
        }
    }
}

impl std::fmt::Display for MachinesPeerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound { machine } => write!(f, "no such machine: {machine}"),
            Self::PeerFailed { machine, reason } => write!(f, "{machine}: {reason}"),
            Self::NotSent { machine } => write!(f, "{machine} is offline, peer call not sent"),
            Self::Unknown { machine } => {
                write!(f, "lost connection to {machine}; the peer call's outcome is unknown")
            }
        }
    }
}

impl std::error::Error for MachinesPeerError {}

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
    /// The single in-flight stdin waiter `(req, socket_id, sender)`,
    /// if any: tagged with the link it was sent on so drain/lose of
    /// that link (and only that link) fails it `Unknown`.
    stdin_pending: Mutex<Option<(u64, u64, oneshot::Sender<Result<(), StdinError>>)>>,
    /// Upstream `endOnDone` (`driver.ts:790,798-799`): `false`
    /// suppresses the EOF `write(null)` entirely.
    end_on_done: bool,
    /// Spawn-time kill signal (`driver.ts:715`): the fallback for
    /// later kills (`:648-656`) and the stdin-loss stop (`:802-804`).
    kill_signal: Signal,
    /// Spawn-time `forceKillAfter` (scope-release escalation only,
    /// `driver.ts:687`). Stored deferred: no scope-release path
    /// exists in this driver yet, so explicit `kill()` never
    /// escalates on it (audit §E3).
    force_kill_after: Option<Duration>,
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
    fn new(id: String, options: &SpawnOptions) -> Self {
        let (started, _) = watch::channel(None);
        let (exit, _) = watch::channel(None);
        Self {
            id,
            argv: options.argv.clone(),
            cwd: options.cwd.clone(),
            env: options.env.clone(),
            stdin_enabled: options.stdin.piped(),
            output_file: options.output_file.clone(),
            has_queues: options.output_file.is_none(),
            delivered: AtomicU64::new(0),
            buffers: Mutex::new(OutputBuffers::default()),
            started,
            exit,
            stdin_gate: tokio::sync::Mutex::new(()),
            stdin_pending: Mutex::new(None),
            end_on_done: options.stdin.end_on_done(),
            kill_signal: options.kill_signal,
            force_kill_after: options.force_kill_after,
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
/// channel (registered at hello-accept) plus the socket id and the
/// hello `instance` (the same-instance drain / new-instance lose
/// decision, `driver.ts:431-436`) so a superseded socket's exit
/// cannot fail calls sent on its successor.
struct DriverConn {
    socket_id: u64,
    /// Recorded hello instance (the live comparison reads
    /// `last_instance`, which persists across link loss).
    #[allow(dead_code)]
    instance: String,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
}

/// One in-flight RPC waiter, tagged with the link it was sent on
/// (upstream `Pending`, `driver.ts:246-250`): drain keeps a link's
/// entries alive, lose/new-instance/expiry fails exactly its own.
struct PendingEntry {
    socket_id: u64,
    tx: oneshot::Sender<Value>,
}

/// A superseded same-instance link still draining for in-flight
/// RPC replies (`drainLink`, `driver.ts:364-369`): removed when its
/// pending empties is upstream's early exit (`:449-452`); here the
/// entry expires at `expires_at` (`:507-518` stop race).
struct DrainingLink {
    expires_at: Instant,
}

/// What one [`MachineDriver::attach`] decided, for the wiring layer
/// (`tunnel_ws` claim): whether the new hello's instance restarted
/// the worker (reconcile via `on_connected_restarted`), and whether
/// the previous link entered the drain set (its socket must stay
/// open — bare-1008 close deferred to `expires_at` — instead of
/// closing at once).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnRegistration {
    pub restarted: bool,
    pub newly_draining: Option<(u64, Instant)>,
}

/// Per-machine driver state. `next_req` starts at 0 so the first
/// `req` is 1 (`driver.ts:336`), shared by fs, stdin, update and
/// peer/replays; the counter is per-driver while pending waiters
/// are per-link (audit §G4).
pub struct MachineDriver {
    machine: String,
    next_req: AtomicU64,
    pending: Mutex<HashMap<u64, PendingEntry>>,
    conn: Mutex<Option<DriverConn>>,
    /// Instance of the newest hello ever attached (`reported`,
    /// `driver.ts:431`); persists across link loss.
    last_instance: Mutex<Option<String>>,
    /// Superseded same-instance links draining for RPC replies.
    draining: Mutex<HashMap<u64, DrainingLink>>,
    /// Spawned processes by home-minted id; survives link loss.
    processes: Mutex<HashMap<String, Arc<ProcessState>>>,
    /// Worker capabilities from the newest hello (`"output-file"` gates spawnToFile).
    capabilities: Mutex<Vec<String>>,
    /// Peer links currently up on the active connection
    /// (`Link.links`, `driver.ts:266`): seeded from `hello.links` at
    /// registration, added on accept/connect `ok`, deleted on
    /// close `ok` and on unsolicited `peer-closed`, cleared on loss
    /// of the current link. (Upstream also counts this set toward
    /// `busy` hibernation safety, `driver.ts:325-332`; no Rust
    /// consumer of `busy` exists yet — P1 non-goal.)
    links: Mutex<HashSet<String>>,
    /// Told with the link id as the worker reports one over
    /// (unsolicited `peer-closed`): upstream's per-connection
    /// `closed` callback (`driver.ts:170,445,497,563`, wired from
    /// Machines `linkClosed` to `forgetEndedLink`). The registry
    /// sets it (see [`MachineDriver::ensure_registry_closed_hook`])
    /// to forget ended links queued for this machine; `None` on a
    /// driver no registry path has touched.
    closed_hook: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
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
            .field("links", &self.links.lock().map_or(0, |links| links.len()))
            .field("closed_hook", &self.closed_hook.lock().map_or(false, |hook| hook.is_some()))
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
            last_instance: Mutex::new(None),
            draining: Mutex::new(HashMap::new()),
            processes: Mutex::new(HashMap::new()),
            capabilities: Mutex::new(Vec::new()),
            links: Mutex::new(HashSet::new()),
            closed_hook: Mutex::new(None),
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
    /// one (a newer connection supersedes the old, `driver.ts:427`).
    /// The disposition of the previous link follows the instance
    /// comparison (`restarted = hello.instance !== reported`,
    /// `:431`): a new instance loses the previous link and every
    /// draining link at once (`:432-435`); the same instance moves a
    /// pending-bearing previous link into the draining set for
    /// `drain_grace` (`:436`, `:507-518`) and loses a zero-pending
    /// one at once. Losing fails exactly that link's pending RPC
    /// waiters (senders drop → `Lost`/`Unknown`) and its pending
    /// stdin waiters (`Unknown`, never replayed). The wiring layer
    /// follows with [`Self::on_connected`] /
    /// [`Self::on_connected_restarted`] per the returned
    /// [`ConnRegistration`] to reconcile processes.
    fn attach(&self, socket_id: u64, instance: &str, out_tx: mpsc::UnboundedSender<Vec<u8>>, drain_grace: Duration) -> ConnRegistration {
        self.sweep_expired_draining();
        let previous = { mlock(&self.conn).take() };
        let restarted = match mlock(&self.last_instance).as_deref() {
            None => true,
            Some(reported) => reported != instance,
        };
        *mlock(&self.last_instance) = Some(instance.to_owned());
        *mlock(&self.conn) = Some(DriverConn {
            socket_id,
            instance: instance.to_owned(),
            out_tx,
        });
        let mut newly_draining = None;
        let previous_id = previous.as_ref().map(|prev| prev.socket_id).filter(|id| *id != socket_id);
        if let Some(previous_id) = previous_id {
            if restarted {
                self.fail_link_pending(previous_id);
            } else if self.link_has_pending(previous_id) {
                let expires_at = Instant::now() + drain_grace;
                mlock(&self.draining).insert(previous_id, DrainingLink { expires_at });
                newly_draining = Some((previous_id, expires_at));
            } else {
                // Zero-pending previous: immediate lose (`:436`); only
                // a stdin waiter could still be tagged to it.
                self.fail_link_pending(previous_id);
            }
        }
        if restarted {
            // New instance: every draining link is lost too (`:432-435`).
            let drained_ids: Vec<u64> = mlock(&self.draining).keys().copied().collect();
            for drained_id in drained_ids {
                mlock(&self.draining).remove(&drained_id);
                self.fail_link_pending(drained_id);
            }
        }
        self.conn_gen.send_modify(|g| *g += 1);
        ConnRegistration { restarted, newly_draining }
    }

    /// Whether any RPC or stdin waiter is still tagged to `socket_id`.
    fn link_has_pending(&self, socket_id: u64) -> bool {
        if mlock(&self.pending).values().any(|entry| entry.socket_id == socket_id) {
            return true;
        }
        self.process_snapshot()
            .iter()
            .any(|state| matches!(mlock(&state.stdin_pending).as_ref(), Some((_, tagged, _)) if *tagged == socket_id))
    }

    /// Fail every waiter tagged to `socket_id`: RPC senders drop
    /// (callers read `Lost` → `Unknown` upstream) and stdin waiters
    /// settle [`StdinError::Unknown`] (unacknowledged input is never
    /// replayed, `driver.ts:774-775`). Other links' waiters survive.
    fn fail_link_pending(&self, socket_id: u64) {
        let senders: Vec<oneshot::Sender<Value>> = {
            let mut pending = mlock(&self.pending);
            let tags: Vec<u64> = pending
                .iter()
                .filter(|(_, entry)| entry.socket_id == socket_id)
                .map(|(req, _)| *req)
                .collect();
            tags.iter().filter_map(|req| pending.remove(req)).map(|entry| entry.tx).collect()
        };
        drop(senders);
        for state in self.process_snapshot() {
            let mut slot = mlock(&state.stdin_pending);
            if matches!(slot.as_ref(), Some((_, tagged, _)) if *tagged == socket_id) {
                let (_, _, sender) = slot.take().expect("checked present");
                drop(slot);
                let _ = sender.send(Err(StdinError::Unknown));
            }
        }
    }

    /// Expire draining links past their grace (`:507-518` stop race
    /// firing): remove each and fail its pending `Unknown`. Called
    /// on attach and on every socket-aware delivery so an
    /// after-expiry reply finds no waiter.
    fn sweep_expired_draining(&self) {
        let now = Instant::now();
        let expired: Vec<u64> = mlock(&self.draining)
            .iter()
            .filter(|(_, link)| link.expires_at <= now)
            .map(|(id, _)| *id)
            .collect();
        for socket_id in expired {
            self.expire_draining(socket_id);
        }
    }

    /// Force-expire one draining link: fail its pending `Unknown`
    /// and forget it. The wiring timer calls this at grace expiry;
    /// a no-op when the socket is not draining.
    pub fn expire_draining(&self, socket_id: u64) {
        if mlock(&self.draining).remove(&socket_id).is_some() {
            self.fail_link_pending(socket_id);
            self.conn_gen.send_modify(|g| *g += 1);
        }
    }

    /// Whether `socket_id` is the current link.
    fn is_current_socket(&self, socket_id: u64) -> bool {
        matches!(mlock(&self.conn).as_ref(), Some(conn) if conn.socket_id == socket_id)
    }

    /// Whether `socket_id` is a live (unexpired) draining link.
    fn is_draining_socket(&self, socket_id: u64) -> bool {
        mlock(&self.draining).contains_key(&socket_id)
    }

    /// The current link's socket id (stdin tagging).
    fn current_socket_id(&self) -> Option<u64> {
        mlock(&self.conn).as_ref().map(|conn| conn.socket_id)
    }

    /// The link serving `socket_id` ended: when it is still the
    /// current link, detach and fail its pending waiters `Lost`
    /// (their senders drop; `driver.ts` `lose`, `:352-362`); when it
    /// is a draining link, fail only its pending and forget it.
    /// A stale `socket_id` (already lost at attach) is a no-op, so a
    /// superseded socket's exit cannot touch its successor's calls.
    ///
    /// Spawn extension: pending stdin waiters on the lost link fail
    /// `Unknown` (unacknowledged input is never replayed) and —
    /// current-link loss only — every tracked process records the
    /// loss instant (anchoring the start grace); processes
    /// themselves survive: `started`/`exit` settle only via the
    /// grace deadline in `spawn_with_grace` or via
    /// [`Self::on_connected`] reconcile on the next link.
    fn lose(&self, socket_id: u64) {
        let is_current = {
            let mut conn = mlock(&self.conn);
            let current = matches!(conn.as_ref(), Some(c) if c.socket_id == socket_id);
            if current {
                *conn = None;
            }
            current
        };
        let was_draining = mlock(&self.draining).remove(&socket_id).is_some();
        if is_current {
            self.fail_link_pending(socket_id);
            // The links set is per-connection (`Link.links`): loss of
            // the current link clears it (`lose`, `driver.ts:360`);
            // the next hello re-seeds via `seed_links`. A draining
            // link's loss leaves the active set alone.
            mlock(&self.links).clear();
            let now = Instant::now();
            for state in self.process_snapshot() {
                if mlock(&state.link_lost_since).is_none() {
                    *mlock(&state.link_lost_since) = Some(now);
                }
            }
            self.conn_gen.send_modify(|g| *g += 1);
        } else if was_draining {
            self.fail_link_pending(socket_id);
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
    /// No socket context: the message is treated as arriving on the
    /// current link (compat entry point; the wiring uses
    /// [`Self::deliver_app_from`]).
    pub fn deliver_app(&self, app: &[u8]) -> bool {
        let Ok(value) = serde_json::from_slice::<Value>(app) else {
            return false;
        };
        self.deliver_value(&value)
    }

    /// [`Self::deliver_app`] with the delivering socket's id: the
    /// wiring route for one reassembled message from a specific
    /// link (active or draining).
    pub fn deliver_app_from(&self, socket_id: u64, app: &[u8]) -> bool {
        let Ok(value) = serde_json::from_slice::<Value>(app) else {
            return false;
        };
        self.deliver_value_from(Some(socket_id), &value)
    }

    /// [`Self::deliver_app`] over an already-parsed message (treated
    /// as arriving on the current link).
    pub fn deliver_value(&self, value: &Value) -> bool {
        self.deliver_value_from(None, value)
    }

    /// Socket-aware delivery (`receive`, `driver.ts:554-560`):
    /// process types (`started`/`failed`/`output`/`stdin`/`exit`)
    /// require the *active* socket even on a draining link — a
    /// reply from any other socket is ignored. RPC replies
    /// (`fs`/`update`/`peer`) may settle pending waiters of the
    /// current link or of a live draining link, including a reply on
    /// the active socket settling a draining entry (`deliverPending`,
    /// `:530-537`); a reply from a stale socket, or after the drain
    /// expired (swept first), matches nothing. Unsolicited
    /// `peer-closed` deletes its link from the active set
    /// (`:561-565`) from the current or a draining socket; a
    /// malformed `peer-closed`/`peer` shape drops silently (`false`
    /// here, never echoed — tunnel suppression is by type).
    /// `source: None` means the compat current-link route.
    pub fn deliver_value_from(&self, source: Option<u64>, value: &Value) -> bool {
        self.sweep_expired_draining();
        let msg_type = crate::machine_wire::message_type(value);
        if matches!(msg_type, Some("started" | "failed" | "output" | "stdin" | "exit")) {
            if source.is_some_and(|socket_id| !self.is_current_socket(socket_id)) {
                return false;
            }
            return parse_process_reply(value).is_some_and(|msg| self.deliver_process(msg));
        }
        if msg_type == Some("peer-closed") {
            if let Some(socket_id) = source
                && !self.is_current_socket(socket_id)
                && !self.is_draining_socket(socket_id)
            {
                return false;
            }
            return parse_peer_closed(value).is_some_and(|closed| self.deliver_peer_closed(&closed.link));
        }
        if !matches!(msg_type, Some("fs" | "update" | "peer")) {
            return false;
        }
        if let Some(socket_id) = source
            && !self.is_current_socket(socket_id)
            && !self.is_draining_socket(socket_id)
        {
            return false;
        }
        let Some(req) = value.get("req").and_then(Value::as_u64) else {
            return false;
        };
        let sender = mlock(&self.pending).remove(&req).map(|entry| entry.tx);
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
        let current = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.as_ref().map(|c| (c.socket_id, c.out_tx.clone()))
        };
        let Some((socket_id, out_tx)) = current else {
            return Err(DriverCallError::Offline);
        };
        let req = self.alloc_req();
        let (tx, rx) = oneshot::channel::<Value>();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req, PendingEntry { socket_id, tx });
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

    /// One peer call over the shared pending core, with no timeout
    /// (`driver.ts:942-961`): offline ⇒ [`PeerError::NotSent`]
    /// before sending (no `req` consumed); link loss mid-call ⇒
    /// [`PeerError::Unknown`]; an `ok:false` reply ⇒
    /// [`PeerError::PeerFailed`] with the worker's `message`
    /// verbatim. On `ok: true` the reply is returned and the links
    /// set is updated first (`peer-accept`/`peer-connect` insert,
    /// `peer-close` deletes — recorded on this driver's current set
    /// even when the reply arrived on a draining link,
    /// `driver.ts:952-957`). A reply whose `type` is not `"peer"`
    /// fails `PeerFailed{"unexpected reply"}` (module deviation
    /// note), and port `0` on allow/forward fails `PeerFailed`
    /// before anything is sent. (Synthetic peer-close replays on
    /// reconnect live in the registry layer below, not here.)
    pub async fn peer_call(self: &Arc<Self>, call: PeerCall) -> Result<PeerReply, PeerError> {
        if !call.is_valid() {
            return Err(PeerError::PeerFailed {
                reason: "invalid port: 0".to_owned(),
            });
        }
        let link = call.link().map(ToOwned::to_owned);
        let insert_on_ok = matches!(call, PeerCall::Accept { .. } | PeerCall::Connect { .. });
        let remove_on_ok = matches!(call, PeerCall::Close { .. });
        let reply = match self
            .call_raw(|req| serde_json::to_vec(&peer_request(&call, req)).unwrap_or_default(), None)
            .await
        {
            Ok(reply) => reply,
            Err(DriverCallError::Offline) => return Err(PeerError::NotSent),
            // Lost mid-call: sent, maybe applied worker-side.
            Err(DriverCallError::Lost | DriverCallError::Timeout) => return Err(PeerError::Unknown),
        };
        let Some(reply) = parse_peer_reply(&reply) else {
            return Err(PeerError::PeerFailed {
                reason: "unexpected reply".to_owned(),
            });
        };
        if !reply.ok {
            return Err(PeerError::PeerFailed {
                reason: reply.message.clone().unwrap_or_default(),
            });
        }
        if let Some(link) = &link {
            let mut links = mlock(&self.links);
            if insert_on_ok {
                links.insert(link.clone());
            } else if remove_on_ok {
                links.remove(link);
            }
        }
        Ok(reply)
    }

    /// Seed the links set from this connection's `hello.links`
    /// (replacing any prior set, `driver.ts:453-456`): the wiring
    /// (`tunnel_ws` claim) passes the accepted hello's links right
    /// after binding the connection, already filtered of ended
    /// links queued for this machine (P2: "links this home ended
    /// while the worker was away are not links of this connection",
    /// `driver.ts:437-455`), whose synthetic peer-close replays
    /// [`spawn_peer_close_replays`] sends on the new connection.
    pub fn seed_links(&self, links: Vec<String>) {
        *mlock(&self.links) = links.into_iter().collect();
    }

    /// Alias for [`Self::seed_links`] under doc §6's name.
    pub fn set_links_seed(&self, links: Vec<String>) {
        self.seed_links(links);
    }

    /// The peer links currently up on the active connection
    /// (`links()`, `driver.ts:1022`): the active set, or empty when
    /// offline/just lost.
    #[must_use]
    pub fn links(&self) -> HashSet<String> {
        mlock(&self.links).clone()
    }

    /// How many peer links are currently up (trivial count over
    /// [`Self::links`]; no `busy`/hibernation consumer exists in
    /// Rust yet, and `machine_list` overlays do not read it — P1
    /// exposes the count, nothing consumes it).
    #[must_use]
    pub fn link_count(&self) -> usize {
        mlock(&self.links).len()
    }

    /// Record an unsolicited `peer-closed{link}`: delete the link
    /// from the active set (`driver.ts:561-565`) and fire the
    /// closed hook so the registry forgets an ended link queued
    /// for this machine (`linkClosed` → `forgetEndedLink`,
    /// `driver.ts:563` + `machines.ts:341-346,569`). Always
    /// consumed (`true`) — a close for a link not in the set is
    /// dropped silently, like an unmatched reply.
    pub fn deliver_peer_closed(&self, link: &str) -> bool {
        mlock(&self.links).remove(link);
        let hook = { mlock(&self.closed_hook).clone() };
        if let Some(hook) = hook {
            hook(link);
        }
        true
    }

    /// Set (or clear) the unsolicited-peer-closed callback
    /// (`ConnectOptions.linkClosed`, passed per connection
    /// upstream; held per driver here since the Rust driver is
    /// per-machine for life). The registry installs its
    /// ended-link forgetting hook via `driver_for`; tests may
    /// replace it.
    #[allow(dead_code)] // P3/test seam: registry installs via driver_for
    pub fn set_peer_closed_hook(&self, hook: Option<Arc<dyn Fn(&str) + Send + Sync>>) {
        *mlock(&self.closed_hook) = hook;
    }

    /// Install the registry's ended-link forgetting hook if none
    /// is set (`forgetEndedLink` for this machine). Called by
    /// [`driver_for`] so every registry-touched driver reports
    /// unsolicited closes into the ended-links queue.
    fn ensure_registry_closed_hook(self: &Arc<Self>) {
        let mut slot = mlock(&self.closed_hook);
        if slot.is_none() {
            let machine = self.machine.clone();
            *slot = Some(Arc::new(move |link: &str| forget_ended_link(&machine, link)));
        }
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

    /// The handle for the tracked process `id`, if this driver still
    /// tracks it (round45 generic-spawn HTTP bridge). `&Arc<Self>`
    /// because [`ProcessHandle`] owns an `Arc<MachineDriver>` (the
    /// same receiver as [`Self::spawn`]). Settled exits are removed
    /// from the table, so an exited process reads `None` here even
    /// though a previously returned handle still reports its exit;
    /// callers that must poll past exit retain the handle.
    #[must_use]
    pub fn process(self: &Arc<Self>, id: &str) -> Option<ProcessHandle> {
        self.process_lookup(id).map(|state| ProcessHandle {
            driver: Arc::clone(self),
            state,
        })
    }

    /// Spawn a process on the current link and await `started` with
    /// [`START_GRACE`] (`startProcess`, `driver.ts:613-709`). Offline
    /// → [`SpawnError::NotSent`] before anything is registered or
    /// sent; an `output_file` spec without the worker capability →
    /// [`SpawnError::Unsupported`] likewise before sending.
    pub async fn spawn(self: &Arc<Self>, spec: SpawnSpec) -> Result<ProcessHandle, SpawnError> {
        self.spawn_with_options(spec.into()).await
    }

    /// [`Self::spawn`] over the closed [`SpawnOptions`] struct
    /// (round44 §I.5): upstream-unsupported combinations the types
    /// cannot express (piped stdin + `outputFile`) fail
    /// [`SpawnError::Unsupported`] before anything is registered or
    /// sent; piped commands / `shell: true` / `additionalFds` /
    /// missing `cwd` / other kill signals are unrepresentable in
    /// the struct itself (`driver.ts:711-725`).
    pub async fn spawn_with_options(self: &Arc<Self>, options: SpawnOptions) -> Result<ProcessHandle, SpawnError> {
        self.spawn_with_options_grace(options, START_GRACE).await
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
        self.spawn_with_options_grace(spec.into(), grace).await
    }

    /// Shared spawn core: validate options, gate on the live link
    /// and the `output-file` capability, register + send `start`,
    /// then await `started` under `grace` (see [`Self::spawn_with_grace`]).
    async fn spawn_with_options_grace(self: &Arc<Self>, options: SpawnOptions, grace: Duration) -> Result<ProcessHandle, SpawnError> {
        if let Err(what) = options.validate() {
            return Err(SpawnError::Unsupported(format!("{what} not supported on {}", self.machine)));
        }
        let out_tx = {
            let conn = mlock(&self.conn);
            conn.as_ref().map(|c| c.out_tx.clone())
        };
        let Some(out_tx) = out_tx else {
            return Err(SpawnError::NotSent);
        };
        if options.output_file.is_some() && !mlock(&self.capabilities).iter().any(|cap| cap == "output-file") {
            return Err(SpawnError::Unsupported(format!(
                "{}'s worker does not support output-file; update opencode-worker on that machine",
                self.machine
            )));
        }
        let id = crate::events::stream_id();
        let state = Arc::new(ProcessState::new(id.clone(), &options));
        mlock(&self.processes).insert(id.clone(), Arc::clone(&state));
        let frame = serde_json::to_vec(&start_request(&id, &options.to_spec())).unwrap_or_default();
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
    pub async fn spawn_to_file(self: &Arc<Self>, spec: SpawnSpec, output_file: impl Into<String>) -> Result<ProcessHandle, SpawnError> {
        let mut options = SpawnOptions::from(spec);
        options.output_file = Some(output_file.into());
        options.stdin = StdinMode::Ignore;
        options.kill_signal = Signal::Sigterm;
        self.spawn_with_options(options).await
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
                if matches!(slot.as_ref(), Some((pending_req, _, _)) if *pending_req == req) {
                    let (_, _, sender) = slot.take().expect("checked present");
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

    /// Non-blocking peek at the settled exit (round45 generic-spawn
    /// HTTP bridge): `Some(Ok(info))` once the worker's `exit`
    /// settled, `Some(Err(..))` once settled gone, `None` while
    /// unsettled — the clone of the outcome [`Self::wait_exit`]
    /// awaits, without waiting.
    #[must_use]
    pub fn exit_info(&self) -> Option<Result<ExitInfo, SpawnError>> {
        self.state.exit_outcome()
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

    /// The spawn-time kill signal (the fallback for later kills,
    /// `driver.ts:648-656`).
    #[must_use]
    pub fn kill_signal(&self) -> Signal {
        self.state.kill_signal
    }

    /// The spawn-time `forceKillAfter`, if any. Stored deferred:
    /// upstream applies it only at scope release (`driver.ts:687`,
    /// default 3 s there) and on explicit kills carrying one
    /// (`:648-656`); no scope-release path exists in this driver
    /// yet, so [`Self::kill`] never escalates on it (round44 §I.5).
    #[must_use]
    pub fn force_kill_after(&self) -> Option<Duration> {
        self.state.force_kill_after
    }

    /// Upstream `endOnDone` for this process's stdin
    /// (`driver.ts:790`): `false` suppresses the EOF frame.
    #[must_use]
    pub fn end_on_done(&self) -> bool {
        self.state.end_on_done
    }

    /// Kill the process once: records the request (re-sent by
    /// [`MachineDriver::on_connected`] on each new link until the
    /// exit settles, `driver.ts:634-647`) and sends one `kill` now
    /// when a link is live — no periodic resend on a live link and
    /// no `forceKillAfter` escalation: an explicit kill never
    /// escalates by default (upstream applies a `forceKillAfter`
    /// default only at scope release, `:687`); a spawn-time
    /// `force_kill_after` is stored on the process (see
    /// [`Self::force_kill_after`]) but not wired, there being no
    /// scope-release path here yet. No-op once settled gone (the
    /// requested signal is still recorded for a racing reconnect).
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
    /// (`driver.ts:783-789`). EOF suppression for stream-sourced
    /// inputs (`driver.ts:790,798-799`) is expressed at spawn time
    /// via [`StdinMode::Source`] `end_on_done: false` and applied by
    /// [`Self::write_eof`].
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

    /// Close stdin with a single `data: null` frame (EOF, never
    /// replayed) — unless the process was spawned with
    /// `end_on_done: false` (`StdinMode::Source`), which suppresses
    /// the EOF entirely and resolves `Ok` sending nothing
    /// (`driver.ts:790`, audit §D4).
    pub async fn write_eof(&self) -> Result<(), StdinError> {
        if !self.state.has_queues {
            return Err(StdinError::Unsupported("output-file run has no stdin".to_owned()));
        }
        if !self.state.stdin_enabled {
            return Err(StdinError::Unsupported("stdin was not enabled for this process".to_owned()));
        }
        if !self.state.end_on_done {
            return Ok(());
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
        // Tag with the sending link so drain/lose fails exactly the
        // link whose waiter this is (u64::MAX when offline: the send
        // below fails NotSent and clears the slot at once).
        let socket_id = self.driver.current_socket_id().unwrap_or(u64::MAX);
        // Overwrites any stale waiter left by a dropped write future.
        *mlock(&self.state.stdin_pending) = Some((req, socket_id, tx));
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
        if matches!(slot.as_ref(), Some((pending_req, _, _)) if *pending_req == req) {
            *slot = None;
        }
    }

    /// Mirror upstream's stdin tap: unacknowledged input stops the
    /// process with the spawn-time kill signal (default SIGTERM,
    /// recorded and re-sent on the next link; `driver.ts:802-804`
    /// uses the default killSignal with no forceKillAfter).
    fn stop_after_stdin_loss(&self) {
        if self.state.dead.load(Ordering::SeqCst) {
            return;
        }
        let mut requested = mlock(&self.state.kill_requested);
        if requested.is_none() {
            *requested = Some(self.state.kill_signal);
        }
        let signal = (*requested).unwrap_or(self.state.kill_signal);
        drop(requested);
        self.driver.send_value(&kill_request(&self.state.id, signal));
    }
}

fn unexpected_result(call: &FileCall, path: &str) -> FileError {
    FileError::failed(path, format!("Worker answered {} with an unexpected result", call.call_name()))
}

static DRIVERS: LazyLock<Mutex<HashMap<String, Arc<MachineDriver>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The driver for `machine`, created on first use and kept for the
/// process lifetime (counter monotonic across reconnects). Every
/// returned driver carries the registry's ended-link closed hook
/// (installed once, [`MachineDriver::ensure_registry_closed_hook`]).
#[must_use]
pub fn driver_for(machine: &str) -> Arc<MachineDriver> {
    let driver = {
        let mut guard = DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(machine.to_owned())
            .or_insert_with(|| Arc::new(MachineDriver::new(machine)))
            .clone()
    };
    driver.ensure_registry_closed_hook();
    driver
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
/// claim point), with the hello's `instance` for the
/// same-instance drain / new-instance lose decision
/// (`driver.ts:431-436`). Replaces any previous link; the returned
/// [`ConnRegistration`] tells the wiring whether the worker
/// restarted (reconcile restarted) and whether the previous socket
/// entered the drain set (defer its bare-1008 close to the expiry).
pub fn register_conn(machine: &str, socket_id: u64, instance: &str, out_tx: mpsc::UnboundedSender<Vec<u8>>) -> ConnRegistration {
    driver_for(machine).attach(socket_id, instance, out_tx, DRAIN_GRACE)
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

// ---- Machines peer orchestration + replay (round45 P2) ----
//
// Mirrors `Machines` above the driver (`machines.ts:205-475,
// 655-710`): all peer policy — pair reuse, per-pair locking,
// grant tokens, `unchanged`/`changed`, `lostAnswer`/
// `maybeListening` recovery, ended-link recording and replay —
// lives here over [`MachineDriver::peer_call`]. P3 (the
// `machine.copy/move/forward/unforward` tools) consumes exactly
// these free functions; there is no HTTP surface (upstream has
// none either).

/// The pair map (`links`, `machines.ts:261`): sorted pair key
/// (`[from, to].toSorted().join(" ")`, `:447`) → home-minted
/// `PeerLink`. Counts only while both workers report it up.
static PEER_PAIR_LINKS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Per-pair locks (`linking`, `machines.ts:265`): one async mutex
/// per sorted pair, held across stale-close + accept/connect.
static PEER_PAIR_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Links this home ended on purpose per surviving machine, whose
/// worker may have been away through the close (`endedLinks`,
/// `machines.ts:264`). A restart starts with none, so a live link
/// this home never ended is left alone on reconnect (`:1113-1155`
/// upstream test).
static PEER_ENDED_LINKS: LazyLock<Mutex<HashMap<String, HashSet<String>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// One recorded port forward (`forwards`, `machines.ts:282-285`):
/// the two machine drivers plus the grant token to revoke.
struct PeerForwardRecord {
    from_machine: String,
    to_machine: String,
    from: Arc<MachineDriver>,
    to: Arc<MachineDriver>,
    token: String,
}

static PEER_FORWARDS: LazyLock<Mutex<HashMap<String, PeerForwardRecord>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The sorted pair key (`[fromID, toID].toSorted().join(" ")`,
/// `machines.ts:447`); machine names never contain a space.
fn peer_pair_key(a: &str, b: &str) -> String {
    let (first, second) = if a <= b { (a, b) } else { (b, a) };
    format!("{first} {second}")
}

fn peer_pair_lock(pair: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut guard = mlock(&PEER_PAIR_LOCKS);
    guard
        .entry(pair.to_owned())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Mint one grant token: 32 random bytes → base64url
/// (`randomBytes(32).toString("base64url")`, `machines.ts:203`).
/// Entropy mirrors `routes_misc::random_bytes` (`/dev/urandom`,
/// private there); the encoding reuses the public
/// `machine_noise::base64url_encode`. The token is a bearer
/// grant — never logged.
fn peer_token() -> String {
    use std::io::Read as _;
    let mut buf = [0u8; 32];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        let _ = file.read_exact(&mut buf);
    }
    crate::machine_noise::base64url_encode(&buf)
}

/// One peer link this home made between two machines, and the keys
/// they wore when it was made (`SharedLink`, `machines.ts:206-214`).
struct SharedPeerLink {
    id: String,
    from_id: String,
    to_id: String,
    from: Arc<MachineDriver>,
    to: Arc<MachineDriver>,
    from_key: String,
    to_key: String,
}

/// `paired` (`machines.ts:313-320`): the machine must be known
/// (routes record exists → else `NotFound`) and paired (a proven
/// worker key → else `PeerFailed{"not paired"}`). The key lookup
/// goes through the routes store accessor
/// (`routes_misc::machine_worker_key`, outer `None` = no record).
fn paired_machine(id: &str) -> Result<(Arc<MachineDriver>, String), MachinesPeerError> {
    match crate::routes_misc::machine_worker_key(id) {
        None => Err(MachinesPeerError::NotFound { machine: id.to_owned() }),
        Some(None) => Err(MachinesPeerError::peer_failed(id, "not paired")),
        Some(Some(key)) => Ok((driver_for(id), key)),
    }
}

/// Whether both ends of `shared` are still the machines, wearing
/// the keys, that its link was made for (`unchanged`,
/// `machines.ts:322-327`): the routes record still exists, wears
/// the captured key, and resolves to the same driver instance.
fn shared_unchanged(shared: &SharedPeerLink) -> bool {
    matches!(crate::routes_misc::machine_worker_key(&shared.from_id), Some(Some(ref key)) if key == &shared.from_key)
        && matches!(crate::routes_misc::machine_worker_key(&shared.to_id), Some(Some(ref key)) if key == &shared.to_key)
        && Arc::ptr_eq(&driver_for(&shared.from_id), &shared.from)
        && Arc::ptr_eq(&driver_for(&shared.to_id), &shared.to)
}

/// The error for a link whose ends changed while it was being made
/// (`changed`, `machines.ts:329-338`): `NotFound` for the first end
/// whose record is gone, else `PeerFailed{"the machine was paired
/// again while linking"}` attributed to the end that changed
/// (the `from` end wins when it mismatches, as upstream).
fn shared_changed(shared: &SharedPeerLink) -> MachinesPeerError {
    for id in [&shared.from_id, &shared.to_id] {
        if crate::routes_misc::machine_worker_key(id).is_none() {
            return MachinesPeerError::NotFound { machine: (*id).clone() };
        }
    }
    let from_changed = !Arc::ptr_eq(&driver_for(&shared.from_id), &shared.from)
        || !matches!(crate::routes_misc::machine_worker_key(&shared.from_id), Some(Some(ref key)) if key == &shared.from_key);
    let repaired = if from_changed { &shared.from_id } else { &shared.to_id };
    MachinesPeerError::peer_failed(repaired, "the machine was paired again while linking")
}

/// Whether a failed call lost its answer (`lostAnswer`,
/// `machines.ts:223-228`): the error is `Unknown` — the worker may
/// still be doing what it was asked, as with a transfer's send.
fn lost_answer(error: &PeerError) -> bool {
    matches!(error, PeerError::Unknown)
}

/// Revoke one grant, bounded by `wait` and ignoring every outcome
/// (`revoke`, `machines.ts:310-311`: timeout `PEER_CLOSE_WAIT`,
/// then ignore). Abandonment only: the worker may still process
/// the revoke after the home stops waiting.
async fn revoke_bounded(driver: &Arc<MachineDriver>, token: &str, wait: Duration) {
    let _ = tokio::time::timeout(wait, driver.peer_call(PeerCall::Revoke { token: token.to_owned() })).await;
}

/// Record `link` as ended-for-`machine` (`recordEndedLinks` insert,
/// `machines.ts:349-359`): queued for replay on the machine's next
/// connection until the worker answers a close or reports
/// `peer-closed`. Unconditional — callers pass surviving machines;
/// the checked filter lives in [`live_endings`].
pub fn record_ended_link(machine: &str, link: &str) {
    mlock(&PEER_ENDED_LINKS)
        .entry(machine.to_owned())
        .or_default()
        .insert(link.to_owned());
}

/// Links queued as ended for `machine` (`endedLinks.get(machine)`,
/// sorted for deterministic replay order).
#[must_use]
pub fn ended_links(machine: &str) -> Vec<String> {
    let mut links: Vec<String> = mlock(&PEER_ENDED_LINKS)
        .get(machine)
        .map_or_else(Vec::new, |set| set.iter().cloned().collect());
    links.sort();
    links
}

/// Forget one queued ended link (`forgetEndedLink`,
/// `machines.ts:340-346`): delete it, dropping the machine's
/// queue entry when it empties.
pub fn forget_ended_link(machine: &str, link: &str) {
    let mut queues = mlock(&PEER_ENDED_LINKS);
    let Some(pending) = queues.get_mut(machine) else {
        return;
    };
    pending.remove(link);
    if pending.is_empty() {
        queues.remove(machine);
    }
}

/// Drop every ended link queued for `machine` (upstream
/// `endedLinks.delete(machine)` on removal, `machines.ts:510`).
pub fn forget_ended_links_for_machine(machine: &str) {
    mlock(&PEER_ENDED_LINKS).remove(machine);
}

/// Record before close, skipping machines no longer known
/// (`recordEndedLinks` liveness filter: `instances.get(id) !==
/// item.machine` skips; here: no routes record, e.g. a machine
/// removed mid-flight): returns the live endings and queues each
/// link ended for its machine.
fn live_endings(ending: &[(String, String)]) -> Vec<(String, String)> {
    let mut live = Vec::new();
    for (machine, link) in ending {
        // Outer `None` = no routes record (removed machine). The
        // routes lock is never held across a registry lock here:
        // the accessor clones out and releases before recording.
        if crate::routes_misc::machine_worker_key(machine).is_none() {
            continue;
        }
        record_ended_link(machine, link);
        live.push((machine.clone(), link.clone()));
    }
    live
}

/// Tell the machines keeping these links that they are over
/// (`endLinks`, `machines.ts:365-382`): record first, then
/// best-effort `peer-close` to each, bounded by `wait`, all
/// concurrently. Any worker *answer* forgets the link — `Ok`, or
/// `PeerFailed` (a worker without Iroh answers `ok:false`); only
/// `NotSent`/`Unknown`/timeout keeps it queued for reconnect
/// replay. Errors are otherwise ignored (`Effect.ignore`).
async fn end_peer_links_with_wait(ending: &[(String, String)], wait: Duration) {
    let live = live_endings(ending);
    if live.is_empty() {
        return;
    }
    let mut closes = tokio::task::JoinSet::new();
    for (machine, link) in live {
        closes.spawn(async move {
            let driver = driver_for(&machine);
            let answered = tokio::time::timeout(wait, driver.peer_call(PeerCall::Close { link: link.clone() })).await;
            let forget = matches!(answered, Ok(Ok(_)) | Ok(Err(PeerError::PeerFailed { .. })));
            if forget {
                forget_ended_link(&machine, &link);
            }
        });
    }
    while closes.join_next().await.is_some() {}
}

/// [`end_peer_links_with_wait`] at the production bound
/// [`PEER_CLOSE_WAIT`] (`machines.ts:191`).
pub async fn end_peer_links(ending: &[(String, String)]) {
    end_peer_links_with_wait(ending, PEER_CLOSE_WAIT).await
}

/// The mapped link for a pair, if any (`links.get(pair)`,
/// `machines.ts:451`).
#[must_use]
pub fn peer_pair_link(a: &str, b: &str) -> Option<String> {
    mlock(&PEER_PAIR_LINKS).get(&peer_pair_key(a, b)).cloned()
}

/// The links `machine` had, each with the machine that stays on
/// it, taken out of the pair map so none is reused meanwhile
/// (`takeLinks`, `machines.ts:397-408`): returns
/// `(survivor_machine, link)` pairs. Records nothing and sends
/// nothing — the caller records ([`record_ended_link`]) before
/// closing, mirroring removal/re-pair (`:514-522,642-646`).
pub fn take_peer_links_for_machine(machine: &str) -> Vec<(String, String)> {
    let mut pairs = mlock(&PEER_PAIR_LINKS);
    let taken: Vec<String> = pairs
        .keys()
        .filter(|pair| pair.split(' ').any(|end| end == machine))
        .cloned()
        .collect();
    let mut ending = Vec::new();
    for pair in taken {
        let Some(link) = pairs.remove(&pair) else {
            continue;
        };
        for end in pair.split(' ') {
            if end != machine {
                ending.push((end.to_owned(), link.clone()));
            }
        }
    }
    ending
}

/// Forget every forward involving `machine` without sending
/// (`forgetForwards`, `machines.ts:390-395`): removal and
/// key-replacement drop forwards silently (their grants die with
/// the link/machine ending).
pub fn forget_peer_forwards_for_machine(machine: &str) {
    mlock(&PEER_FORWARDS).retain(|_, forward| forward.from_machine != machine && forward.to_machine != machine);
}

/// Replay queued closes on a fresh connection (`driver.ts:488-503`
/// synthetic closes, fed by `closeLinks` in `machines.ts:566-570`):
/// one `peer-close` per link on the shared `req` counter with no
/// timeout. Any `peer` reply — `Ok` or `PeerFailed` (a pending/
/// absent link or a no-Iroh worker) — forgets the link;
/// `NotSent`/`Unknown` (link loss `fail` is a no-op upstream)
/// keeps it queued. Returns the links still queued, in input
/// order. Concurrent: every frame is sent up front, as upstream
/// registers every synthetic pending entry in the connect step.
async fn replay_peer_links(machine: &str, links: &[String]) -> Vec<String> {
    if links.is_empty() {
        return Vec::new();
    }
    let mut replays = tokio::task::JoinSet::new();
    for link in links {
        let machine = machine.to_owned();
        let link = link.clone();
        replays.spawn(async move {
            let driver = driver_for(&machine);
            let forget = matches!(
                driver.peer_call(PeerCall::Close { link: link.clone() }).await,
                Ok(_) | Err(PeerError::PeerFailed { .. })
            );
            if forget {
                forget_ended_link(&machine, &link);
            }
            (link, forget)
        });
    }
    let mut forgotten = HashSet::new();
    while let Some(Ok((link, forget))) = replays.join_next().await {
        if forget {
            forgotten.insert(link);
        }
    }
    links.iter().filter(|link| !forgotten.contains(*link)).cloned().collect()
}

/// Fire-and-forget replay at hello-accept (`Machines.connect`
/// passing `closeLinks` + `linkClosed`, `machines.ts:566-570`):
/// spawn [`replay_peer_links`] for the snapshot and return at
/// once — the connection's reply pump (tunnel run loop) settles
/// the synthetic closes through the shared pending core. No
/// runtime (a synchronous claim in tests): the links stay queued
/// and the next async claim replays them. Links are forgotten by
/// the replay itself on any answer; unsolicited `peer-closed`
/// forgets via the driver closed hook.
pub fn spawn_peer_close_replays(machine: &str, links: Vec<String>) {
    if links.is_empty() {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let machine = machine.to_owned();
        handle.spawn(async move {
            replay_peer_links(&machine, &links).await;
        });
    }
}

/// Link `from` dials and `to` accepts, reused while both still
/// have it (`link`, `machines.ts:440-475`), at the production
/// close bound [`PEER_CLOSE_WAIT`]: returns the home-minted
/// `PeerLink`. Same machine ⇒ `PeerFailed{"both ends are on the
/// same machine"}` (`:443-444`); unpaired end ⇒ `paired` errors.
/// Under the per-pair lock: reuse the mapped link iff both
/// workers currently report it up (`:452`), else close the stale
/// one and mint a new UUID, run `peer-accept` (to) + `peer-connect`
/// (from) concurrently — the copy/forward **source dials** (`:459-460`,
/// pinned by upstream `machines.test.ts:904-907`) — on error close
/// both ends, then verify nothing changed mid-flight (`unchanged`,
/// `:467-469`; else end the pair + `changed`, `:329-338`).
/// Deviation: `tokio::join!` waits for both ends (upstream's
/// `Effect.all` interrupts the loser) — a slow sibling delays the
/// cleanup close but cannot change its outcome.
#[allow(dead_code)] // P3 consumer lands separately
pub async fn peer_link(from: &str, to: &str) -> Result<String, MachinesPeerError> {
    Ok(peer_link_with_wait(from, to, PEER_CLOSE_WAIT).await?.id)
}

async fn peer_link_with_wait(from: &str, to: &str, wait: Duration) -> Result<SharedPeerLink, MachinesPeerError> {
    if from == to {
        return Err(MachinesPeerError::peer_failed(from, "both ends are on the same machine"));
    }
    let (from_driver, from_key) = paired_machine(from)?;
    let (to_driver, to_key) = paired_machine(to)?;
    let pair = peer_pair_key(from, to);
    let pair_lock = peer_pair_lock(&pair);
    let _pair_guard = pair_lock.lock_owned().await;
    let mut ends = SharedPeerLink {
        id: String::new(),
        from_id: from.to_owned(),
        to_id: to.to_owned(),
        from: from_driver,
        to: to_driver,
        from_key,
        to_key,
    };
    // Scoped so no std guard is ever held across an await below
    // (the pair tokio lock is the only guard carried).
    let current = { mlock(&PEER_PAIR_LINKS).get(&pair).cloned() };
    if let Some(current) = current {
        if ends.from.links().contains(&current) && ends.to.links().contains(&current) {
            ends.id = current;
            return Ok(ends);
        }
        end_peer_links_with_wait(&[(from.to_owned(), current.clone()), (to.to_owned(), current.clone())], wait).await;
        mlock(&PEER_PAIR_LINKS).remove(&pair);
    }
    let next = crate::events::stream_id();
    let (accept_result, connect_result) = tokio::join!(
        ends.to.peer_call(PeerCall::Accept {
            link: next.clone(),
            key: ends.from_key.clone(),
        }),
        ends.from.peer_call(PeerCall::Connect {
            link: next.clone(),
            key: ends.to_key.clone(),
        }),
    );
    if let Err(error) = accept_result {
        end_peer_links_with_wait(&[(from.to_owned(), next.clone()), (to.to_owned(), next)], wait).await;
        return Err(MachinesPeerError::from_driver(to, error));
    }
    if let Err(error) = connect_result {
        end_peer_links_with_wait(&[(from.to_owned(), next.clone()), (to.to_owned(), next)], wait).await;
        return Err(MachinesPeerError::from_driver(from, error));
    }
    ends.id = next;
    // A removal or re-pair while the workers were being linked
    // leaves a link nothing tracks: close it on whichever end is
    // still there instead of keeping a zombie (`:465-469`).
    if !shared_unchanged(&ends) {
        end_peer_links_with_wait(&[(from.to_owned(), ends.id.clone()), (to.to_owned(), ends.id.clone())], wait).await;
        return Err(shared_changed(&ends));
    }
    mlock(&PEER_PAIR_LINKS).insert(pair, ends.id.clone());
    Ok(ends)
}

/// Copy one file from one machine to another over their peer link,
/// which it opens when there is none (`copy`, `machines.ts:655-669`),
/// at the production revoke bound. Bytes flow worker↔worker; the
/// home sees only the two `peer` acks.
#[allow(dead_code)] // P3 consumer lands separately
pub async fn peer_copy(from_machine: &str, from_path: &str, to_machine: &str, to_path: &str) -> Result<(), MachinesPeerError> {
    peer_copy_with_wait(from_machine, from_path, to_machine, to_path, PEER_CLOSE_WAIT).await
}

async fn peer_copy_with_wait(
    from_machine: &str,
    from_path: &str,
    to_machine: &str,
    to_path: &str,
    wait: Duration,
) -> Result<(), MachinesPeerError> {
    let shared = peer_link_with_wait(from_machine, to_machine, wait).await?;
    let grant = peer_token();
    let (receive_result, send_result) = tokio::join!(
        shared.to.peer_call(PeerCall::Receive {
            link: shared.id.clone(),
            token: grant.clone(),
            path: to_path.to_owned(),
        }),
        shared.from.peer_call(PeerCall::Send {
            link: shared.id.clone(),
            token: grant.clone(),
            path: from_path.to_owned(),
        }),
    );
    let mut errors: Vec<(&str, PeerError)> = Vec::new();
    if let Err(error) = receive_result {
        errors.push((to_machine, error));
    }
    if let Err(error) = send_result {
        errors.push((from_machine, error));
    }
    if errors.is_empty() {
        return Ok(());
    }
    // A lost answer is no failure to revoke over: the transfer
    // goes on between the workers, but the home call still fails
    // `Unknown` (upstream `machines.test.ts:994-1021` pins both).
    // Any definite refusal (or interrupt upstream) revokes the
    // receive so it does not outlive the send meant for it
    // (`:665-667`). Rust deviation: both calls are joined to
    // completion (upstream interrupts the sibling), so
    // `lostAnswer` here means *every* observed error is `Unknown`
    // and the returned error is the first definite one if any.
    let all_lost = errors.iter().all(|(_, error)| lost_answer(error));
    if !all_lost {
        revoke_bounded(&shared.to, &grant, wait).await;
    }
    let (machine, error) = errors.iter().find(|(_, error)| !lost_answer(error)).unwrap_or(&errors[0]);
    Err(MachinesPeerError::from_driver(machine, error.clone()))
}

/// Map `from`'s loopback port to `to`'s over their peer link,
/// returning the forward's id (`forward`, `machines.ts:670-700`),
/// at the production revoke bound.
#[allow(dead_code)] // P3 consumer lands separately
pub async fn peer_forward(from_machine: &str, from_port: u16, to_machine: &str, to_port: u16) -> Result<String, MachinesPeerError> {
    peer_forward_with_wait(from_machine, from_port, to_machine, to_port, PEER_CLOSE_WAIT).await
}

async fn peer_forward_with_wait(
    from_machine: &str,
    from_port: u16,
    to_machine: &str,
    to_port: u16,
    wait: Duration,
) -> Result<String, MachinesPeerError> {
    let shared = peer_link_with_wait(from_machine, to_machine, wait).await?;
    let grant = peer_token();
    // Sequential grant: allow on the far end, then listen on the
    // near end, then re-check `unchanged` (`:673-677`).
    if let Err(error) = shared
        .to
        .peer_call(PeerCall::Allow {
            link: shared.id.clone(),
            token: grant.clone(),
            port: to_port,
        })
        .await
    {
        // A listener may already be up on either worker when the
        // connection is lost (`maybeListening`: interrupted or
        // lost answer, `:230-231,678-685`), so both ends are
        // revoked then; a definite refusal revokes only the far
        // end. (An interrupted — dropped — Rust future runs no
        // cleanup: deviation, no `onError` survives a drop.)
        if lost_answer(&error) {
            tokio::join!(revoke_bounded(&shared.to, &grant, wait), revoke_bounded(&shared.from, &grant, wait),);
        } else {
            revoke_bounded(&shared.to, &grant, wait).await;
        }
        return Err(MachinesPeerError::from_driver(to_machine, error));
    }
    if let Err(error) = shared
        .from
        .peer_call(PeerCall::Forward {
            link: shared.id.clone(),
            token: grant.clone(),
            port: from_port,
        })
        .await
    {
        if lost_answer(&error) {
            tokio::join!(revoke_bounded(&shared.to, &grant, wait), revoke_bounded(&shared.from, &grant, wait),);
        } else {
            revoke_bounded(&shared.to, &grant, wait).await;
        }
        return Err(MachinesPeerError::from_driver(from_machine, error));
    }
    if !shared_unchanged(&shared) {
        // The listen was granted to a worker that no longer
        // belongs here: take it back on both ends and end the
        // pair (`:687-696`). The pair map entry is left in place
        // (upstream deletes nothing here); the closing below
        // empties both drivers' link sets, so the next `link`
        // treats it as stale and remakes it.
        tokio::join!(revoke_bounded(&shared.to, &grant, wait), revoke_bounded(&shared.from, &grant, wait),);
        end_peer_links_with_wait(
            &[
                (from_machine.to_owned(), shared.id.clone()),
                (to_machine.to_owned(), shared.id.clone()),
            ],
            wait,
        )
        .await;
        return Err(shared_changed(&shared));
    }
    let id = crate::events::stream_id();
    mlock(&PEER_FORWARDS).insert(
        id.clone(),
        PeerForwardRecord {
            from_machine: from_machine.to_owned(),
            to_machine: to_machine.to_owned(),
            from: Arc::clone(&shared.from),
            to: Arc::clone(&shared.to),
            token: grant,
        },
    );
    Ok(id)
}

/// Ends a forward (`unforward`, `machines.ts:701-710`): forget it
/// and revoke both ends, bounded by [`PEER_CLOSE_WAIT`]. False
/// when there was no such forward. Revoke outcomes are ignored,
/// upstream (`revoke` ends in `Effect.ignore`), so this fails
/// only in the type, never in practice.
#[allow(dead_code)] // P3 consumer lands separately
pub async fn peer_unforward(id: &str) -> Result<bool, MachinesPeerError> {
    peer_unforward_with_wait(id, PEER_CLOSE_WAIT).await
}

async fn peer_unforward_with_wait(id: &str, wait: Duration) -> Result<bool, MachinesPeerError> {
    let Some(forward) = mlock(&PEER_FORWARDS).remove(id) else {
        return Ok(false);
    };
    tokio::join!(
        revoke_bounded(&forward.from, &forward.token, wait),
        revoke_bounded(&forward.to, &forward.token, wait),
    );
    Ok(true)
}

/// Revoke one grant on `machine`, bounded by [`PEER_CLOSE_WAIT`]
/// (`revoke`, `machines.ts:310-311`): a timeout is `Unknown`
/// (abandoned — the worker may still process it); a definite
/// answer maps through [`MachinesPeerError::from_driver`].
#[allow(dead_code)] // P3 consumer lands separately
pub async fn peer_revoke(machine: &str, token: &str) -> Result<(), MachinesPeerError> {
    peer_revoke_with_wait(machine, token, PEER_CLOSE_WAIT).await
}

async fn peer_revoke_with_wait(machine: &str, token: &str, wait: Duration) -> Result<(), MachinesPeerError> {
    let driver = driver_for(machine);
    match tokio::time::timeout(wait, driver.peer_call(PeerCall::Revoke { token: token.to_owned() })).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(MachinesPeerError::from_driver(machine, error)),
        Err(_) => Err(MachinesPeerError::Unknown {
            machine: machine.to_owned(),
        }),
    }
}

/// Test-only: seed the pair map directly (sorted key) so routes
/// removal/re-pair recording tests need no live link ceremony.
#[cfg(test)]
pub(crate) fn seed_peer_link_for_test(a: &str, b: &str, link: &str) {
    mlock(&PEER_PAIR_LINKS).insert(peer_pair_key(a, b), link.to_owned());
}

/// Test-only: seed a forward record directly (drivers resolved by
/// name) so forgetting-on-removal tests need no forward ceremony.
#[cfg(test)]
pub(crate) fn seed_peer_forward_for_test(id: &str, from: &str, to: &str, token: &str) {
    mlock(&PEER_FORWARDS).insert(
        id.to_owned(),
        PeerForwardRecord {
            from_machine: from.to_owned(),
            to_machine: to.to_owned(),
            from: driver_for(from),
            to: driver_for(to),
            token: token.to_owned(),
        },
    );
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
        driver.attach(1, "inst-a", out_tx, DRAIN_GRACE);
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
        driver.attach(2, "inst-a", out_tx2, DRAIN_GRACE);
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
        driver.attach(2, "inst-a", out_tx2, DRAIN_GRACE);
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
        driver.attach(2, "inst-a", out_tx2, DRAIN_GRACE);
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
        driver.attach(2, "inst-a", out_tx2, DRAIN_GRACE);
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
        driver.attach(2, "inst-a", out_tx2, DRAIN_GRACE);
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
        driver.attach(2, "inst-a", out_tx2, DRAIN_GRACE);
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
        let registration = register_conn("drv-spawn-secondlink", 2, "inst-a", out_tx2);
        assert!(!registration.restarted, "same instance re-register is not a restart");
        assert!(Arc::ptr_eq(&driver, &driver_for("drv-spawn-secondlink")));
        let handle = spawn_started(&driver, &mut rx2, spawn_spec(false), 95).await;
        assert!(rx1.try_recv().is_err(), "first conn gets nothing (second-link spawn)");
        assert!(handle.is_running());
    }

    // ---- round44 S4: per-link pending + drain (§I.6) ----

    #[tokio::test]
    async fn same_instance_replacement_pending_survives_reply_on_new_conn() {
        let (driver, mut rx1) = fake_driver("drv-drain-same");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.fs_call(FileCall::Stat { path: "/a".into() }).await });
        let req = req_of(&rx1.recv().await.expect("frame on conn1"));
        assert_eq!(driver.pending_count(), 1);
        let (out_tx2, _rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        let registration = driver.attach(2, "inst-a", out_tx2, DRAIN_GRACE);
        assert!(!registration.restarted, "same instance is not a restart");
        assert_eq!(
            registration.newly_draining.map(|(id, _)| id),
            Some(1),
            "pending-bearing previous link drains (driver.ts:436)"
        );
        assert_eq!(driver.pending_count(), 1, "pending survives same-instance replacement");
        assert!(!task.is_finished(), "waiter keeps waiting during drain");
        // Reply on the NEW conn settles the draining entry (deliverPending :530-537).
        assert!(driver.deliver_value_from(
            Some(2),
            &serde_json::json!({"type": "fs", "req": req, "ok": true, "result": {"type": "file", "size": 3, "mtimeMs": 9}})
        ));
        assert_eq!(
            task.await.expect("task").expect("pending settles on new conn"),
            FsOutcome::Stat(FileInfo {
                file_type: FileType::File,
                size: 3,
                mtime_ms: 9.0
            })
        );
        assert_eq!(driver.pending_count(), 0);
    }

    #[tokio::test]
    async fn new_instance_replacement_pending_fails_unknown_immediately() {
        let (driver, mut rx1) = fake_driver("drv-drain-restart");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.fs_call(FileCall::List { path: "/d".into() }).await });
        let _req = req_of(&rx1.recv().await.expect("frame on conn1"));
        let (out_tx2, _rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        let registration = driver.attach(2, "inst-b", out_tx2, DRAIN_GRACE);
        assert!(registration.restarted, "new instance is a restart (driver.ts:431)");
        assert_eq!(registration.newly_draining, None, "new instance never drains (:432-435)");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("waiter settles at once")
                .expect("task"),
            Err(FileError::failed_transient("/d", "Unknown")),
            "previous pending fails Unknown immediately on new instance"
        );
        assert_eq!(driver.pending_count(), 0);
    }

    #[tokio::test]
    async fn drain_reply_on_old_conn_delivers_but_process_reply_ignored() {
        let (driver, mut rx1) = fake_driver("drv-drain-oldconn");
        let handle = spawn_started(&driver, &mut rx1, spawn_spec(true), 300).await;
        let id = handle.id().to_owned();
        // One fs pending on conn1, then same-instance replacement (drain).
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.fs_call(FileCall::Stat { path: "/a".into() }).await });
        let req = req_of(&rx1.recv().await.expect("fs frame"));
        let (out_tx2, mut rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        let registration = driver.attach(2, "inst-a", out_tx2, DRAIN_GRACE);
        assert_eq!(registration.newly_draining.map(|(id, _)| id), Some(1));
        // Process reply on the draining socket: ignored (requires active, :554-560).
        assert!(!driver.deliver_value_from(
            Some(1),
            &serde_json::json!({"type": "output", "id": id, "offset": 0, "stream": "stdout", "data": "aGVsbG8="})
        ));
        assert_eq!(handle.delivered(), 0, "draining process output ignored");
        // RPC reply on the draining socket still settles its waiter (:530-537).
        assert!(driver.deliver_value_from(
            Some(1),
            &serde_json::json!({"type": "fs", "req": req, "ok": true, "result": {"type": "file", "size": 1, "mtimeMs": 0}})
        ));
        assert!(task.await.expect("task").is_ok(), "draining RPC reply delivers");
        // The same output on the active socket lands.
        assert!(driver.deliver_value_from(
            Some(2),
            &serde_json::json!({"type": "output", "id": id, "offset": 0, "stream": "stdout", "data": "aGVsbG8="})
        ));
        assert_eq!(handle.delivered(), 5);
        deliver_exit(&driver, &id, serde_json::json!({"type": "exit", "bytes": 5, "code": 0}));
        assert_eq!(handle.wait_exit().await.expect("exit").outcome, ExitOutcome::Exited(0));
        assert_eq!(
            frame_value(&rx2.recv().await.expect("release on conn2")),
            serde_json::json!({"type": "release", "id": id})
        );
    }

    #[tokio::test]
    async fn drain_expiry_drops_late_reply_and_fails_waiter_unknown() {
        let (driver, mut rx1) = fake_driver("drv-drain-expiry");
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.fs_call(FileCall::Stat { path: "/a".into() }).await });
        let req = req_of(&rx1.recv().await.expect("frame on conn1"));
        let (out_tx2, _rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        let registration = driver.attach(2, "inst-a", out_tx2, Duration::from_millis(60));
        assert_eq!(registration.newly_draining.map(|(id, _)| id), Some(1), "short drain entered");
        tokio::time::sleep(Duration::from_millis(150)).await;
        // After expiry a reply on either socket matches nothing (swept).
        assert!(!driver.deliver_value_from(
            Some(1),
            &serde_json::json!({"type": "fs", "req": req, "ok": true, "result": {"type": "file", "size": 1, "mtimeMs": 0}})
        ));
        assert!(!driver.deliver_value_from(
            Some(2),
            &serde_json::json!({"type": "fs", "req": req, "ok": true, "result": {"type": "file", "size": 1, "mtimeMs": 0}})
        ));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("waiter settles at expiry")
                .expect("task"),
            Err(FileError::failed_transient("/a", "Unknown")),
            "drain expiry fails pending Unknown (lose, :352-362)"
        );
        assert_eq!(driver.pending_count(), 0);
    }

    // ---- round44 P1: peer dispatch + links set (docs/r44-peer.md §6) ----

    fn peer_frame(req: u64, ok: bool, message: Option<&str>) -> Vec<u8> {
        let value = match message {
            Some(message) => serde_json::json!({"type": "peer", "req": req, "ok": ok, "message": message}),
            None => serde_json::json!({"type": "peer", "req": req, "ok": ok}),
        };
        serde_json::to_vec(&value).expect("peer reply encodes")
    }

    /// One peer call answered `ok:true`; returns (frame value, reply).
    async fn peer_ok_roundtrip(
        driver: &Arc<MachineDriver>,
        rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
        call: PeerCall,
    ) -> (Value, PeerReply) {
        let pending = Arc::clone(driver);
        let task = tokio::spawn(async move { pending.peer_call(call).await });
        let frame = frame_value(&rx.recv().await.expect("peer frame sent"));
        let req = frame.get("req").and_then(Value::as_u64).expect("peer req");
        assert!(driver.deliver_app(&peer_frame(req, true, None)), "peer ok settles req {req}");
        let reply = task.await.expect("task").expect("peer ok settles");
        (frame, reply)
    }

    #[tokio::test]
    async fn peer_call_success_shared_counter_fs_peer_update_and_errors() {
        // Offline: NotSent before sending, no req consumed.
        let offline = driver_for("drv-peer-offline");
        assert_eq!(
            offline.peer_call(PeerCall::Revoke { token: "t".into() }).await,
            Err(PeerError::NotSent)
        );
        assert_eq!(offline.next_req_peek(), 1, "offline peer call consumes no req");
        assert!(offline.links().is_empty());

        let (driver, mut rx) = fake_driver("drv-peer-ok");
        // fs = req 1 (shared counter).
        let pending = Arc::clone(&driver);
        let fs_task = tokio::spawn(async move { pending.fs_call(FileCall::Stat { path: "/a".into() }).await });
        assert_eq!(req_of(&rx.recv().await.expect("fs frame")), 1);
        assert!(driver.deliver_app(&fs_ok(1, serde_json::json!({"type": "file", "size": 1, "mtimeMs": 0}))));
        assert!(fs_task.await.expect("task").is_ok());
        // peer-accept = req 2, exact frame; ok adds the link.
        let (frame, reply) = peer_ok_roundtrip(
            &driver,
            &mut rx,
            PeerCall::Accept {
                link: "l1".into(),
                key: "k-other".into(),
            },
        )
        .await;
        assert_eq!(
            frame,
            serde_json::json!({"type": "peer-accept", "req": 2, "link": "l1", "key": "k-other"})
        );
        assert_eq!(
            reply,
            PeerReply {
                req: 2,
                ok: true,
                message: None
            }
        );
        assert_eq!(driver.links(), HashSet::from(["l1".to_owned()]));
        // update = req 3 on the same counter.
        let pending = Arc::clone(&driver);
        let upd_task = tokio::spawn(async move { pending.call_update("0.4.0", "force", Duration::from_secs(30)).await });
        let frame = rx.recv().await.expect("update frame");
        assert_eq!(req_of(&frame), 3, "fs=1, peer=2, update=3 share one counter");
        assert!(driver.deliver_app(br#"{"type":"update","req":3,"ok":true}"#));
        assert!(upd_task.await.expect("task").is_ok());
        // ok:false -> PeerFailed{reason} verbatim; links unchanged.
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move {
            pending
                .peer_call(PeerCall::Connect {
                    link: "l2".into(),
                    key: "k".into(),
                })
                .await
        });
        let req = req_of(&rx.recv().await.expect("connect frame"));
        assert!(driver.deliver_app(&peer_frame(req, false, Some("dial failed"))));
        assert_eq!(
            task.await.expect("task"),
            Err(PeerError::PeerFailed {
                reason: "dial failed".into()
            })
        );
        assert_eq!(driver.links(), HashSet::from(["l1".to_owned()]), "failed connect adds no link");
        // Wrong-typed reply (fs answer to a peer req) -> unexpected reply
        // (documented deviation: raw-Value core cannot keep waiting).
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.peer_call(PeerCall::Revoke { token: "t".into() }).await });
        let req = req_of(&rx.recv().await.expect("revoke frame"));
        assert!(
            driver.deliver_app(&fs_ok(req, Value::Null)),
            "fs-typed reply settles the raw waiter"
        );
        assert_eq!(
            task.await.expect("task"),
            Err(PeerError::PeerFailed {
                reason: "unexpected reply".into()
            })
        );
        // Port 0 is refused before sending: no frame, no req consumed.
        let peek = driver.next_req_peek();
        assert_eq!(
            driver
                .peer_call(PeerCall::Allow {
                    link: "l1".into(),
                    token: "t".into(),
                    port: 0
                })
                .await,
            Err(PeerError::PeerFailed {
                reason: "invalid port: 0".into()
            })
        );
        assert_eq!(driver.next_req_peek(), peek);
        assert!(rx.try_recv().is_err(), "invalid port sends nothing");
    }

    #[tokio::test]
    async fn peer_links_transitions_seed_accept_connect_close_and_peer_closed() {
        let (driver, mut rx) = fake_driver("drv-peer-links");
        driver.seed_links(vec!["seed1".into()]);
        assert_eq!(driver.links(), HashSet::from(["seed1".to_owned()]));
        assert_eq!(driver.link_count(), 1);
        driver.set_links_seed(vec!["seed1".into(), "seed2".into()]);
        assert_eq!(driver.link_count(), 2, "set_links_seed alias re-seeds (replaces)");
        // accept ok adds, connect ok adds.
        peer_ok_roundtrip(
            &driver,
            &mut rx,
            PeerCall::Accept {
                link: "l2".into(),
                key: "k".into(),
            },
        )
        .await;
        assert!(driver.links().contains("l2"));
        peer_ok_roundtrip(
            &driver,
            &mut rx,
            PeerCall::Connect {
                link: "l3".into(),
                key: "k".into(),
            },
        )
        .await;
        assert!(driver.links().contains("l3"));
        // close ok deletes only its link.
        let (frame, _) = peer_ok_roundtrip(&driver, &mut rx, PeerCall::Close { link: "l2".into() }).await;
        assert_eq!(frame.get("type").and_then(Value::as_str), Some("peer-close"));
        assert!(!driver.links().contains("l2") && driver.links().contains("l3"));
        // Unsolicited peer-closed deletes; direct deliver_peer_closed too.
        assert!(driver.deliver_value(&serde_json::json!({"type": "peer-closed", "link": "l3"})));
        assert!(!driver.links().contains("l3"));
        assert!(driver.deliver_peer_closed("seed1"));
        assert!(!driver.links().contains("seed1"));
        assert!(driver.deliver_peer_closed("ghost"), "unknown link close is consumed (dropped)");
        // Malformed peer-closed drops silently, set untouched.
        assert!(!driver.deliver_value(&serde_json::json!({"type": "peer-closed"})));
        assert!(!driver.deliver_value(&serde_json::json!({"type": "peer-closed", "link": 7})));
        assert_eq!(driver.links(), HashSet::from(["seed2".to_owned()]));
        // Draining leg: peer pending on conn1, same-instance replacement,
        // reply on the new conn settles and records on the active set
        // (driver.ts:952-957, machine.test.ts draining accept).
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move {
            pending
                .peer_call(PeerCall::Accept {
                    link: "l-drain".into(),
                    key: "k".into(),
                })
                .await
        });
        let req = req_of(&rx.recv().await.expect("drain peer frame"));
        let (out_tx2, _rx2) = mpsc::unbounded_channel::<Vec<u8>>();
        let registration = driver.attach(2, "inst-a", out_tx2, DRAIN_GRACE);
        assert_eq!(registration.newly_draining.map(|(id, _)| id), Some(1));
        assert!(driver.deliver_value_from(Some(2), &serde_json::json!({"type": "peer", "req": req, "ok": true})));
        assert!(task.await.expect("task").is_ok());
        assert!(driver.links().contains("l-drain"), "draining accept ok records on the active set");
        // Loss of the current link clears the set (driver.ts:360).
        driver.lose(2);
        assert!(driver.links().is_empty() && driver.link_count() == 0);
    }

    #[tokio::test]
    async fn peer_unknown_req_dropped_and_link_loss_unknown() {
        let (driver, mut rx) = fake_driver("drv-peer-loss");
        driver.seed_links(vec!["seed".into()]);
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.peer_call(PeerCall::Close { link: "seed".into() }).await });
        let _req = req_of(&rx.recv().await.expect("peer frame"));
        // Unknown-req peer reply matches nothing; waiter keeps waiting.
        assert!(!driver.deliver_app(&peer_frame(999, true, None)));
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "unknown-req reply does not settle the peer waiter");
        assert_eq!(driver.pending_count(), 1);
        // Link loss mid-peer -> Unknown, links cleared, late reply dropped.
        driver.lose(1);
        assert_eq!(task.await.expect("task"), Err(PeerError::Unknown));
        assert!(driver.links().is_empty(), "current-link loss clears the set");
        assert!(
            !driver.deliver_app(&peer_frame(_req, true, None)),
            "late peer reply matches nothing"
        );
    }

    // ---- round45 P2: Machines orchestration + replay ----
    //
    // In-process fake pair (upstream `machines.test.ts:1170-1195`
    // `driven` + fake worker): two `fake_driver`s whose outbound
    // frames the test answers through `deliver_app`. Machines are
    // seeded into the routes store (record + proven key) under
    // per-test unique names — the driver/pair/ended registries are
    // process-global. No black-box leg exists (doc §5): upstream
    // has no HTTP copy/forward trigger either.

    const P2_WAIT: Duration = Duration::from_millis(500);

    fn seed_paired_machine(name: &str, key_byte: u8) -> String {
        crate::routes_misc::seed_machine_record_for_test(name);
        let key = [key_byte; 32];
        let hello = crate::tunnel_ws::LinkHello {
            protocol: 3,
            os: "linux".to_owned(),
            arch: "x64".to_owned(),
            home: "/home/worker".to_owned(),
            shell: Some("sh".to_owned()),
            instance: "inst-p2".to_owned(),
            processes: Vec::new(),
            links: Vec::new(),
            version: None,
            capabilities: Vec::new(),
        };
        crate::routes_misc::machine_link_accepted(77, name, &hello, key, "websocket", None);
        let key_b64 = crate::machine_noise::base64url_encode(&key);
        assert_eq!(
            crate::routes_misc::machine_worker_key(name),
            Some(Some(key_b64.clone())),
            "seeded paired key is readable through the accessor"
        );
        key_b64
    }

    fn fake_paired_driver(name: &str, key_byte: u8) -> (Arc<MachineDriver>, mpsc::UnboundedReceiver<Vec<u8>>, String) {
        let key = seed_paired_machine(name, key_byte);
        let (driver, rx) = fake_driver(name);
        (driver, rx, key)
    }

    async fn recv_frame(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Value {
        let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("frame within 5s")
            .expect("frame sent");
        frame_value(&frame)
    }

    fn reply_peer(driver: &Arc<MachineDriver>, frame: &Value, ok: bool, message: Option<&str>) -> bool {
        let req = frame.get("req").and_then(Value::as_u64).expect("frame req");
        driver.deliver_app(&peer_frame(req, ok, message))
    }

    async fn await_outcome<T>(task: tokio::task::JoinHandle<T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("task settles within 5s")
            .expect("task")
    }

    /// Drive one `peer_link_with_wait` accept+connect exchange to
    /// success, asserting the concurrent frame shapes (sender
    /// dials: connect carries the receiver's key, accept the
    /// sender's, both name the same minted link). Returns
    /// `(link, accept_frame, connect_frame)`.
    async fn peer_link_ok(
        from_name: &str,
        to_name: &str,
        from_driver: &Arc<MachineDriver>,
        from_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
        to_driver: &Arc<MachineDriver>,
        to_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
        from_key: &str,
        to_key: &str,
    ) -> (String, Value, Value) {
        let from_owned = from_name.to_owned();
        let to_owned = to_name.to_owned();
        let task = tokio::spawn(async move { peer_link_with_wait(&from_owned, &to_owned, P2_WAIT).await });
        let accept = recv_frame(to_rx).await;
        let connect = recv_frame(from_rx).await;
        assert_eq!(accept.get("type").and_then(Value::as_str), Some("peer-accept"));
        assert_eq!(accept.get("key").and_then(Value::as_str), Some(from_key), "accept names sender key");
        assert_eq!(connect.get("type").and_then(Value::as_str), Some("peer-connect"));
        assert_eq!(
            connect.get("key").and_then(Value::as_str),
            Some(to_key),
            "connect names receiver key"
        );
        let link = accept.get("link").and_then(Value::as_str).expect("accept link").to_owned();
        assert_eq!(
            connect.get("link").and_then(Value::as_str),
            Some(link.as_str()),
            "same link both ends"
        );
        assert!(reply_peer(to_driver, &accept, true, None));
        assert!(reply_peer(from_driver, &connect, true, None));
        let shared = await_outcome(task).await.expect("link settles");
        assert_eq!(shared.id, link);
        (link, accept, connect)
    }

    /// A linked fake pair: `(from_name, to_name, from_driver, from_rx, from_key, to_driver, to_rx, to_key, link)`.
    #[allow(clippy::too_many_arguments)]
    async fn linked_pair(
        prefix: &str,
        from_byte: u8,
        to_byte: u8,
    ) -> (
        String,
        String,
        Arc<MachineDriver>,
        mpsc::UnboundedReceiver<Vec<u8>>,
        String,
        Arc<MachineDriver>,
        mpsc::UnboundedReceiver<Vec<u8>>,
        String,
        String,
    ) {
        let from_name = format!("{prefix}-a");
        let to_name = format!("{prefix}-b");
        let (from_driver, mut from_rx, _from_key) = fake_paired_driver(&from_name, from_byte);
        let (to_driver, mut to_rx, _to_key) = fake_paired_driver(&to_name, to_byte);
        let from_key = crate::routes_misc::machine_worker_key(&from_name).unwrap().unwrap();
        let to_key = crate::routes_misc::machine_worker_key(&to_name).unwrap().unwrap();
        let (link, _, _) = peer_link_ok(
            &from_name,
            &to_name,
            &from_driver,
            &mut from_rx,
            &to_driver,
            &mut to_rx,
            &from_key,
            &to_key,
        )
        .await;
        (from_name, to_name, from_driver, from_rx, from_key, to_driver, to_rx, to_key, link)
    }

    #[tokio::test]
    async fn peer_link_concurrent_shapes_then_reuse_sends_no_frames() {
        let from_name = "drv-p2-link-a";
        let to_name = "drv-p2-link-b";
        let (from_driver, mut from_rx, from_key) = fake_paired_driver(from_name, 11);
        let (to_driver, mut to_rx, to_key) = fake_paired_driver(to_name, 12);
        let (link, accept, connect) = peer_link_ok(
            from_name,
            to_name,
            &from_driver,
            &mut from_rx,
            &to_driver,
            &mut to_rx,
            &from_key,
            &to_key,
        )
        .await;
        assert_eq!(link.len(), 36, "home-minted UUID link: {link}");
        assert_eq!(
            accept,
            serde_json::json!({"type": "peer-accept", "req": 1, "link": link, "key": from_key})
        );
        assert_eq!(
            connect,
            serde_json::json!({"type": "peer-connect", "req": 1, "link": link, "key": to_key})
        );
        assert!(from_driver.links().contains(&link) && to_driver.links().contains(&link));
        assert_eq!(peer_pair_link(from_name, to_name).as_deref(), Some(link.as_str()));
        assert_eq!(
            peer_pair_link(to_name, from_name).as_deref(),
            Some(link.as_str()),
            "sorted pair key"
        );
        // Reuse: same pair, both report it up -> same link, no new
        // frames on either wire, no req consumed (machines.ts:452).
        let reused = tokio::time::timeout(Duration::from_secs(2), peer_link_with_wait(from_name, to_name, P2_WAIT))
            .await
            .expect("reuse settles at once")
            .expect("reuse ok");
        assert_eq!(reused.id, link);
        assert!(from_rx.try_recv().is_err() && to_rx.try_recv().is_err(), "reuse sends no frames");
        assert_eq!(from_driver.next_req_peek(), 2);
        assert_eq!(to_driver.next_req_peek(), 2);
    }

    #[tokio::test]
    async fn peer_link_refusals_same_machine_unpaired_and_unknown() {
        assert_eq!(
            peer_link_with_wait("drv-p2-same", "drv-p2-same", P2_WAIT)
                .await
                .map(|shared| shared.id),
            Err(MachinesPeerError::peer_failed("drv-p2-same", "both ends are on the same machine"))
        );
        seed_paired_machine("drv-p2-ref-from", 21);
        crate::routes_misc::seed_machine_record_for_test("drv-p2-ref-unpaired");
        assert_eq!(
            peer_link_with_wait("drv-p2-ref-from", "drv-p2-ref-unpaired", P2_WAIT)
                .await
                .map(|shared| shared.id),
            Err(MachinesPeerError::peer_failed("drv-p2-ref-unpaired", "not paired"))
        );
        assert_eq!(
            peer_link_with_wait("drv-p2-ref-from", "drv-p2-ref-unknown", P2_WAIT)
                .await
                .map(|shared| shared.id),
            Err(MachinesPeerError::NotFound {
                machine: "drv-p2-ref-unknown".into()
            })
        );
        assert_eq!(crate::routes_misc::machine_worker_key("drv-p2-ref-unknown"), None);
    }

    #[tokio::test]
    async fn peer_link_connect_failure_closes_both_ends() {
        let from_name = "drv-p2-fail-a";
        let to_name = "drv-p2-fail-b";
        let (from_driver, mut from_rx, _from_key) = fake_paired_driver(from_name, 31);
        let (to_driver, mut to_rx, _to_key) = fake_paired_driver(to_name, 32);
        let task = tokio::spawn(async move { peer_link_with_wait(from_name, to_name, P2_WAIT).await });
        let accept = recv_frame(&mut to_rx).await;
        let connect = recv_frame(&mut from_rx).await;
        let link = accept.get("link").and_then(Value::as_str).expect("link").to_owned();
        assert!(reply_peer(&to_driver, &accept, true, None));
        assert!(reply_peer(&from_driver, &connect, false, Some("dial failed")));
        // Failure closes the half-made link on both ends
        // (`endPair`, machines.ts:463): close frames, one answered
        // ok:false (any answer forgets the ended link), one ok.
        let close_to = recv_frame(&mut to_rx).await;
        let close_from = recv_frame(&mut from_rx).await;
        for frame in [&close_to, &close_from] {
            assert_eq!(frame.get("type").and_then(Value::as_str), Some("peer-close"));
            assert_eq!(frame.get("link").and_then(Value::as_str), Some(link.as_str()));
        }
        assert!(reply_peer(&to_driver, &close_to, false, Some("no iroh")));
        assert!(reply_peer(&from_driver, &close_from, true, None));
        assert_eq!(
            await_outcome(task).await.map(|shared| shared.id),
            Err(MachinesPeerError::peer_failed(from_name, "dial failed"))
        );
        assert_eq!(peer_pair_link(from_name, to_name), None, "failed link is not mapped");
        assert!(
            ended_links(from_name).is_empty() && ended_links(to_name).is_empty(),
            "answers forget"
        );
    }

    #[tokio::test]
    async fn peer_link_stale_pair_is_closed_and_remade() {
        let (from_name, to_name, from_driver, mut from_rx, _fk, to_driver, mut to_rx, _tk, old_link) =
            linked_pair("drv-p2-stale", 41, 42).await;
        // Both workers lose the link (unsolicited closes): the map
        // still points at it, but reuse requires both drivers to
        // report it up (machines.ts:452), so it is ended + remade.
        assert!(from_driver.deliver_peer_closed(&old_link));
        assert!(to_driver.deliver_peer_closed(&old_link));
        let (task_from, task_to) = (from_name.clone(), to_name.clone());
        let task = tokio::spawn(async move { peer_link_with_wait(&task_from, &task_to, P2_WAIT).await });
        // Stale close first, on both ends, naming the old link.
        let close_to = recv_frame(&mut to_rx).await;
        let close_from = recv_frame(&mut from_rx).await;
        assert_eq!(close_to.get("link").and_then(Value::as_str), Some(old_link.as_str()));
        assert_eq!(close_from.get("link").and_then(Value::as_str), Some(old_link.as_str()));
        assert!(reply_peer(&to_driver, &close_to, true, None));
        assert!(reply_peer(&from_driver, &close_from, true, None));
        // Then a fresh accept+connect pair under a new link.
        let accept = recv_frame(&mut to_rx).await;
        let connect = recv_frame(&mut from_rx).await;
        let new_link = accept.get("link").and_then(Value::as_str).expect("new link").to_owned();
        assert_ne!(new_link, old_link);
        assert_eq!(connect.get("link").and_then(Value::as_str), Some(new_link.as_str()));
        assert!(reply_peer(&to_driver, &accept, true, None));
        assert!(reply_peer(&from_driver, &connect, true, None));
        let shared = await_outcome(task).await.expect("relink settles");
        assert_eq!(shared.id, new_link);
        assert_eq!(peer_pair_link(&from_name, &to_name).as_deref(), Some(new_link.as_str()));
        assert!(ended_links(&from_name).is_empty() && ended_links(&to_name).is_empty());
    }

    #[tokio::test]
    async fn peer_link_changed_midflight_ends_pair_and_errors() {
        let from_name = "drv-p2-changed-a";
        let to_name = "drv-p2-changed-b";
        let (from_driver, mut from_rx, _fk) = fake_paired_driver(from_name, 51);
        let (to_driver, mut to_rx, _tk) = fake_paired_driver(to_name, 52);
        let task = tokio::spawn(async move { peer_link_with_wait(from_name, to_name, P2_WAIT).await });
        let accept = recv_frame(&mut to_rx).await;
        let connect = recv_frame(&mut from_rx).await;
        // Re-pair the from machine (fresh record, key None) while
        // its connect is in flight: `unchanged` must fail.
        crate::routes_misc::seed_machine_record_for_test(from_name);
        assert!(reply_peer(&to_driver, &accept, true, None));
        assert!(reply_peer(&from_driver, &connect, true, None));
        let close_to = recv_frame(&mut to_rx).await;
        let close_from = recv_frame(&mut from_rx).await;
        assert_eq!(close_to.get("type").and_then(Value::as_str), Some("peer-close"));
        assert_eq!(close_from.get("type").and_then(Value::as_str), Some("peer-close"));
        assert!(reply_peer(&to_driver, &close_to, true, None));
        assert!(reply_peer(&from_driver, &close_from, true, None));
        assert_eq!(
            await_outcome(task).await.map(|shared| shared.id),
            Err(MachinesPeerError::peer_failed(
                from_name,
                "the machine was paired again while linking"
            ))
        );
        assert_eq!(peer_pair_link(from_name, to_name), None, "changed link never enters the pair map");
    }

    #[tokio::test]
    async fn peer_copy_happy_revoke_on_send_failure_and_lost_answer() {
        // Happy: concurrent receive(to) + send(from), one token.
        let (from_name, to_name, from_driver, mut from_rx, _fk, to_driver, mut to_rx, _tk, link) =
            linked_pair("drv-p2-copy-ok", 61, 62).await;
        let task = tokio::spawn(async move { peer_copy_with_wait(&from_name, "/a", &to_name, "/b", P2_WAIT).await });
        let receive = recv_frame(&mut to_rx).await;
        let send = recv_frame(&mut from_rx).await;
        let token = receive.get("token").and_then(Value::as_str).expect("token").to_owned();
        assert_eq!(token.len(), 43, "32 random bytes base64url");
        assert_eq!(
            receive,
            serde_json::json!({"type": "peer-receive", "req": 2, "link": link, "token": token, "path": "/b"})
        );
        assert_eq!(
            send,
            serde_json::json!({"type": "peer-send", "req": 2, "link": link, "token": token, "path": "/a"})
        );
        assert!(reply_peer(&to_driver, &receive, true, None));
        assert!(reply_peer(&from_driver, &send, true, None));
        assert_eq!(await_outcome(task).await, Ok(()));

        // Send refused (missing source): the receive is revoked
        // with the same token and the refusal surfaces
        // (machines.ts:665-667, upstream test :927-945).
        let (from_name, to_name, from_driver, mut from_rx, _fk, to_driver, mut to_rx, _tk, _link) =
            linked_pair("drv-p2-copy-fail", 63, 64).await;
        let (task_from, task_to) = (from_name.clone(), to_name.clone());
        let task = tokio::spawn(async move { peer_copy_with_wait(&task_from, "/missing", &task_to, "/b", P2_WAIT).await });
        let receive = recv_frame(&mut to_rx).await;
        let grant = receive.get("token").and_then(Value::as_str).expect("token").to_owned();
        let send = recv_frame(&mut from_rx).await;
        assert!(reply_peer(&to_driver, &receive, true, None));
        assert!(reply_peer(&from_driver, &send, false, Some("no such file")));
        let revoke = recv_frame(&mut to_rx).await;
        assert_eq!(revoke.get("type").and_then(Value::as_str), Some("peer-revoke"));
        assert_eq!(revoke.get("token").and_then(Value::as_str), Some(grant.as_str()));
        assert!(reply_peer(&to_driver, &revoke, true, None));
        assert_eq!(
            await_outcome(task).await,
            Err(MachinesPeerError::peer_failed(&from_name, "no such file"))
        );
        assert!(from_rx.try_recv().is_err(), "revoke targets only the receiver");

        // Lost answer: send never answered, link dies -> Unknown,
        // NO revoke (the transfer goes on between the workers;
        // upstream machines.test.ts:994-1021 pins Unknown + bytes).
        let (from_name, to_name, from_driver, mut from_rx, _fk, to_driver, mut to_rx, _tk, _link) =
            linked_pair("drv-p2-copy-lost", 65, 66).await;
        let (task_from, task_to) = (from_name.clone(), to_name.clone());
        let task = tokio::spawn(async move { peer_copy_with_wait(&task_from, "/a", &task_to, "/c", P2_WAIT).await });
        let receive = recv_frame(&mut to_rx).await;
        let _send = recv_frame(&mut from_rx).await;
        assert!(reply_peer(&to_driver, &receive, true, None));
        from_driver.lose(1);
        assert_eq!(
            await_outcome(task).await,
            Err(MachinesPeerError::Unknown {
                machine: from_name.clone()
            })
        );
        assert!(to_rx.try_recv().is_err(), "lost answer must not revoke the receive");
    }

    #[tokio::test]
    async fn peer_forward_happy_reuses_link_and_unforward_revokes_both() {
        let (from_name, to_name, from_driver, mut from_rx, _fk, to_driver, mut to_rx, _tk, link) = linked_pair("drv-p2-fwd", 71, 72).await;
        // Drive one forward grant exchange; returns (id, token).
        async fn forward_ok(
            from_name: &str,
            to_name: &str,
            from_driver: &Arc<MachineDriver>,
            from_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
            to_driver: &Arc<MachineDriver>,
            to_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
            link: &str,
        ) -> (String, String) {
            let from_owned = from_name.to_owned();
            let to_owned = to_name.to_owned();
            let task = tokio::spawn(async move { peer_forward_with_wait(&from_owned, 3000, &to_owned, 8000, P2_WAIT).await });
            let allow = recv_frame(to_rx).await;
            assert_eq!(
                allow.get("type").and_then(Value::as_str),
                Some("peer-allow"),
                "no new accept frame: link reused"
            );
            assert_eq!(allow.get("link").and_then(Value::as_str), Some(link));
            assert_eq!(allow.get("port").and_then(Value::as_u64), Some(8000));
            let token = allow.get("token").and_then(Value::as_str).expect("token").to_owned();
            assert!(reply_peer(to_driver, &allow, true, None));
            let listen = recv_frame(from_rx).await;
            assert_eq!(listen.get("type").and_then(Value::as_str), Some("peer-forward"));
            assert_eq!(listen.get("port").and_then(Value::as_u64), Some(3000));
            assert_eq!(listen.get("token").and_then(Value::as_str), Some(token.as_str()));
            assert!(reply_peer(from_driver, &listen, true, None));
            (await_outcome(task).await.expect("forward settles"), token)
        }
        let (id1, token1) = forward_ok(&from_name, &to_name, &from_driver, &mut from_rx, &to_driver, &mut to_rx, &link).await;
        let (id2, token2) = forward_ok(&from_name, &to_name, &from_driver, &mut from_rx, &to_driver, &mut to_rx, &link).await;
        assert_ne!(id1, id2);
        assert_ne!(token1, token2, "each forward mints a fresh grant");
        // Unforward: revoke both ends with the first token.
        let task_id = id1.clone();
        let task = tokio::spawn(async move { peer_unforward_with_wait(&task_id, P2_WAIT).await });
        let revoke_from = recv_frame(&mut from_rx).await;
        let revoke_to = recv_frame(&mut to_rx).await;
        for frame in [&revoke_from, &revoke_to] {
            assert_eq!(frame.get("type").and_then(Value::as_str), Some("peer-revoke"));
            assert_eq!(frame.get("token").and_then(Value::as_str), Some(token1.as_str()));
        }
        assert!(reply_peer(&from_driver, &revoke_from, true, None));
        assert!(reply_peer(&to_driver, &revoke_to, true, None));
        assert_eq!(await_outcome(task).await, Ok(true));
        assert_eq!(
            peer_unforward_with_wait(&id1, P2_WAIT).await,
            Ok(false),
            "second unforward finds nothing"
        );
    }

    #[tokio::test]
    async fn peer_forward_refusal_and_lost_answer_revoke_scope() {
        // Definite refusal on the listen: revoke the far end only
        // (`maybeListening` false, machines.ts:680-685).
        let (from_name, to_name, from_driver, mut from_rx, _fk, to_driver, mut to_rx, _tk, _link) =
            linked_pair("drv-p2-fwd-ref", 73, 74).await;
        let (task_from, task_to) = (from_name.clone(), to_name.clone());
        let task = tokio::spawn(async move { peer_forward_with_wait(&task_from, 3000, &task_to, 8000, P2_WAIT).await });
        let allow = recv_frame(&mut to_rx).await;
        assert!(reply_peer(&to_driver, &allow, true, None));
        let listen = recv_frame(&mut from_rx).await;
        assert!(reply_peer(&from_driver, &listen, false, Some("listen failed")));
        let revoke = recv_frame(&mut to_rx).await;
        assert_eq!(revoke.get("type").and_then(Value::as_str), Some("peer-revoke"));
        assert!(reply_peer(&to_driver, &revoke, true, None));
        assert_eq!(
            await_outcome(task).await,
            Err(MachinesPeerError::peer_failed(&from_name, "listen failed"))
        );
        assert!(from_rx.try_recv().is_err(), "definite refusal revokes only the far end");

        // Lost answer on the allow: `maybeListening` -> both ends
        // revoked (the far end is offline here, so its revoke is
        // an immediate NotSent with no frame; the near revoke is
        // observable). Home call fails Unknown (upstream :1013).
        let (from_name, to_name, _from_driver, mut from_rx, _fk, to_driver, mut to_rx, _tk, _link) =
            linked_pair("drv-p2-fwd-lost", 75, 76).await;
        let (task_from, task_to) = (from_name.clone(), to_name.clone());
        let task = tokio::spawn(async move { peer_forward_with_wait(&task_from, 3000, &task_to, 8000, P2_WAIT).await });
        let _allow = recv_frame(&mut to_rx).await;
        to_driver.lose(1);
        let revoke = recv_frame(&mut from_rx).await;
        assert_eq!(
            revoke.get("type").and_then(Value::as_str),
            Some("peer-revoke"),
            "near end revoked on lost answer"
        );
        let from_driver = _from_driver;
        assert!(reply_peer(&from_driver, &revoke, true, None));
        assert_eq!(
            await_outcome(task).await,
            Err(MachinesPeerError::Unknown { machine: to_name.clone() })
        );
        assert!(to_rx.try_recv().is_err(), "offline far end gets no revoke frame");
    }

    #[tokio::test]
    async fn peer_forward_changed_midflight_revokes_and_ends_pair() {
        let (from_name, to_name, from_driver, mut from_rx, _fk, to_driver, mut to_rx, _tk, link) =
            linked_pair("drv-p2-fwd-changed", 77, 78).await;
        let (task_from, task_to) = (from_name.clone(), to_name.clone());
        let task = tokio::spawn(async move { peer_forward_with_wait(&task_from, 3000, &task_to, 8000, P2_WAIT).await });
        let allow = recv_frame(&mut to_rx).await;
        assert!(reply_peer(&to_driver, &allow, true, None));
        let listen = recv_frame(&mut from_rx).await;
        // Ends change after the listen lands: `unchanged` fails.
        crate::routes_misc::seed_machine_record_for_test(&from_name);
        assert!(reply_peer(&from_driver, &listen, true, None));
        // Both grants revoked, then the pair ended (machines.ts:689-696).
        let revoke_to = recv_frame(&mut to_rx).await;
        let revoke_from = recv_frame(&mut from_rx).await;
        assert_eq!(revoke_to.get("type").and_then(Value::as_str), Some("peer-revoke"));
        assert_eq!(revoke_from.get("type").and_then(Value::as_str), Some("peer-revoke"));
        assert!(reply_peer(&to_driver, &revoke_to, true, None));
        assert!(reply_peer(&from_driver, &revoke_from, true, None));
        let close_to = recv_frame(&mut to_rx).await;
        let close_from = recv_frame(&mut from_rx).await;
        assert_eq!(close_to.get("link").and_then(Value::as_str), Some(link.as_str()));
        assert_eq!(close_from.get("link").and_then(Value::as_str), Some(link.as_str()));
        assert!(reply_peer(&to_driver, &close_to, true, None));
        assert!(reply_peer(&from_driver, &close_from, true, None));
        assert_eq!(
            await_outcome(task).await,
            Err(MachinesPeerError::peer_failed(
                &from_name,
                "the machine was paired again while linking"
            ))
        );
        assert!(!from_driver.links().contains(&link) && !to_driver.links().contains(&link));
        assert!(ended_links(&from_name).is_empty() && ended_links(&to_name).is_empty());
    }

    #[tokio::test]
    async fn peer_revoke_bounded_wait_seam_and_production_bound() {
        assert_eq!(PEER_CLOSE_WAIT, Duration::from_secs(5), "production bound (machines.ts:191)");
        let (driver, mut rx, _key) = fake_paired_driver("drv-p2-revoke", 81);
        // Answer within the (shortened) bound: Ok.
        let task = tokio::spawn(async move { peer_revoke_with_wait("drv-p2-revoke", "tok-ok", P2_WAIT).await });
        let frame = recv_frame(&mut rx).await;
        assert_eq!(frame.get("type").and_then(Value::as_str), Some("peer-revoke"));
        assert_eq!(frame.get("token").and_then(Value::as_str), Some("tok-ok"));
        assert!(reply_peer(&driver, &frame, true, None));
        assert_eq!(await_outcome(task).await, Ok(()));
        // Never answered: the shortened 50ms bound abandons it as
        // Unknown (the 2s outer timeout proves the seam bound, not
        // the 5s production one) and drops the pending entry.
        let task = tokio::spawn(async move { peer_revoke_with_wait("drv-p2-revoke", "tok-silent", Duration::from_millis(50)).await });
        let frame = recv_frame(&mut rx).await;
        let req = frame.get("req").and_then(Value::as_u64).expect("revoke req");
        assert_eq!(
            await_outcome(task).await,
            Err(MachinesPeerError::Unknown {
                machine: "drv-p2-revoke".into()
            })
        );
        assert!(
            !driver.deliver_app(&peer_frame(req, true, None)),
            "timed-out revoke leaves no pending entry"
        );
    }

    #[tokio::test]
    async fn peer_replay_forgets_on_any_answer_keeps_on_lost_and_hook_forgets() {
        // Ok forgets, on the shared counter (req 2 after a req-1
        // revoke roundtrip); the seeded live link is untouched.
        let (driver, mut rx, _key) = fake_paired_driver("drv-p2-replay-ok", 83);
        peer_ok_roundtrip(&driver, &mut rx, PeerCall::Revoke { token: "tok-seed".into() }).await;
        record_ended_link("drv-p2-replay-ok", "ended-ok");
        driver.seed_links(vec!["ended-ok".into(), "live-1".into()]);
        let task = tokio::spawn(async move { replay_peer_links("drv-p2-replay-ok", &["ended-ok".to_owned()]).await });
        let frame = recv_frame(&mut rx).await;
        assert_eq!(
            frame,
            serde_json::json!({"type": "peer-close", "req": 2, "link": "ended-ok"}),
            "synthetic replay rides the shared req counter"
        );
        assert!(reply_peer(&driver, &frame, true, None));
        assert_eq!(await_outcome(task).await, Vec::<String>::new());
        assert!(ended_links("drv-p2-replay-ok").is_empty());
        assert_eq!(driver.links(), HashSet::from(["live-1".to_owned()]));

        // PeerFailed (no-Iroh worker) also forgets (driver.ts:494-497).
        let (driver, mut rx, _key) = fake_paired_driver("drv-p2-replay-pf", 84);
        record_ended_link("drv-p2-replay-pf", "ended-pf");
        let task = tokio::spawn(async move { replay_peer_links("drv-p2-replay-pf", &["ended-pf".to_owned()]).await });
        let frame = recv_frame(&mut rx).await;
        assert!(reply_peer(&driver, &frame, false, Some("no iroh")));
        assert_eq!(await_outcome(task).await, Vec::<String>::new());
        assert!(ended_links("drv-p2-replay-pf").is_empty());

        // Lost (link dies mid-replay) keeps it queued for the next
        // reconnect (`fail` no-op, driver.ts:500).
        let (driver, mut rx, _key) = fake_paired_driver("drv-p2-replay-lost", 85);
        record_ended_link("drv-p2-replay-lost", "ended-lost");
        let task = tokio::spawn(async move { replay_peer_links("drv-p2-replay-lost", &["ended-lost".to_owned()]).await });
        let _frame = recv_frame(&mut rx).await;
        driver.lose(1);
        assert_eq!(await_outcome(task).await, vec!["ended-lost".to_owned()]);
        assert_eq!(ended_links("drv-p2-replay-lost"), vec!["ended-lost".to_owned()]);

        // Unsolicited peer-closed forgets via the registry hook
        // (driver.ts:561-565 -> linkClosed -> forgetEndedLink).
        let (driver, _rx, _key) = fake_paired_driver("drv-p2-replay-hook", 86);
        record_ended_link("drv-p2-replay-hook", "ended-u");
        assert!(driver.deliver_value(&serde_json::json!({"type": "peer-closed", "link": "ended-u"})));
        assert!(
            ended_links("drv-p2-replay-hook").is_empty(),
            "hook forgets on unsolicited peer-closed"
        );

        // Nothing queued -> nothing sent (a home that never ended
        // a link leaves the worker's live link alone).
        let (driver, mut rx, _key) = fake_paired_driver("drv-p2-replay-none", 87);
        driver.seed_links(vec!["live-1".into()]);
        assert_eq!(replay_peer_links("drv-p2-replay-none", &[]).await, Vec::<String>::new());
        assert!(rx.try_recv().is_err());
        assert_eq!(driver.links(), HashSet::from(["live-1".to_owned()]));
    }

    #[tokio::test]
    async fn peer_ended_links_take_record_close_sequence_for_removed_machine() {
        // Mirrors the routes removal sequence (machines.ts:514-522):
        // take -> record for the survivor -> end the survivor's
        // side only; the removed end gets no frame.
        let (from_name, to_name, _from_driver, mut from_rx, _fk, to_driver, mut to_rx, _tk, link) =
            linked_pair("drv-p2-remove", 91, 92).await;
        seed_peer_forward_for_test("fwd-p2-remove", &from_name, &to_name, "tok-rm");
        let ending = take_peer_links_for_machine(&from_name);
        assert_eq!(ending, vec![(to_name.clone(), link.clone())]);
        for (survivor, ended) in &ending {
            record_ended_link(survivor, ended);
        }
        forget_peer_forwards_for_machine(&from_name);
        forget_ended_links_for_machine(&from_name);
        assert_eq!(ended_links(&to_name), vec![link.clone()]);
        assert_eq!(peer_pair_link(&from_name, &to_name), None);
        assert_eq!(
            peer_unforward_with_wait("fwd-p2-remove", P2_WAIT).await,
            Ok(false),
            "removal forgets forwards silently"
        );
        let task = tokio::spawn(async move { end_peer_links_with_wait(&ending, P2_WAIT).await });
        let close = recv_frame(&mut to_rx).await;
        assert_eq!(close.get("type").and_then(Value::as_str), Some("peer-close"));
        assert_eq!(close.get("link").and_then(Value::as_str), Some(link.as_str()));
        assert!(reply_peer(&to_driver, &close, true, None));
        await_outcome(task).await;
        assert!(ended_links(&to_name).is_empty(), "answered close forgets the ended link");
        assert!(from_rx.try_recv().is_err(), "removed machine receives no peer-close");
    }

    // ---- round44 §I.5: SpawnOptions ----

    fn spawn_options(stdin: StdinMode) -> SpawnOptions {
        SpawnOptions {
            argv: vec!["/bin/echo".into(), "hi".into()],
            cwd: "/work".into(),
            env: std::collections::BTreeMap::from([("A".to_owned(), "1".to_owned())]),
            stdin,
            kill_signal: Signal::Sigterm,
            force_kill_after: None,
            output_file: None,
        }
    }

    /// Spawn via options to a started handle, returning (handle, start-frame id).
    async fn spawn_options_started(
        driver: &Arc<MachineDriver>,
        rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
        options: SpawnOptions,
        pid: u64,
    ) -> (ProcessHandle, String) {
        let expected_piped = options.stdin.piped();
        let pending = Arc::clone(driver);
        let task = tokio::spawn(async move { pending.spawn_with_options(options).await });
        let value = frame_value(&rx.recv().await.expect("start frame"));
        assert_eq!(value.get("stdin"), Some(&Value::Bool(expected_piped)), "start stdin flag");
        let id = value.get("id").and_then(Value::as_str).expect("start id").to_owned();
        assert!(driver.deliver_value(&serde_json::json!({"type": "started", "id": id, "pid": pid})));
        let handle = task.await.expect("task").expect("spawn settles");
        (handle, id)
    }

    #[tokio::test]
    async fn spawn_options_validation_table_and_exact_frames() {
        let (driver, mut rx) = fake_driver("drv-options");
        // Unsupported combos: piped stdin + outputFile -> Unsupported, nothing sent.
        for stdin in [
            StdinMode::Pipe,
            StdinMode::Source { end_on_done: true },
            StdinMode::Source { end_on_done: false },
        ] {
            let options = SpawnOptions {
                stdin,
                output_file: Some("/out.log".into()),
                ..spawn_options(stdin)
            };
            assert_eq!(
                driver.spawn_with_options(options).await.unwrap_err(),
                SpawnError::Unsupported("stdin is not supported on drv-options".into()),
                "{stdin:?} + outputFile must fail Unsupported"
            );
            assert!(rx.try_recv().is_err(), "unsupported combo sends nothing");
        }
        // Ignore: stdin:false, no outputFile key.
        let (handle, id) = spawn_options_started(&driver, &mut rx, spawn_options(StdinMode::Ignore), 401).await;
        assert_eq!(handle.kill_signal(), Signal::Sigterm);
        assert_eq!(handle.force_kill_after(), None);
        assert!(handle.end_on_done());
        assert_eq!(
            handle.write_stdin(b"x").await,
            Err(StdinError::Unsupported("stdin was not enabled for this process".into()))
        );
        deliver_exit(&driver, &id, serde_json::json!({"type": "exit", "bytes": 0, "code": 0}));
        assert!(handle.wait_exit().await.is_ok());
        let _release = rx.recv().await.expect("release");
        // Pipe: stdin:true; spawn-time signal/force stored; explicit
        // kill sends exactly the caller's signal (no escalation wired).
        let options = SpawnOptions {
            stdin: StdinMode::Pipe,
            kill_signal: Signal::Sigint,
            force_kill_after: Some(Duration::from_secs(7)),
            ..spawn_options(StdinMode::Pipe)
        };
        let (handle, id) = spawn_options_started(&driver, &mut rx, options, 402).await;
        assert_eq!(handle.kill_signal(), Signal::Sigint);
        assert_eq!(
            handle.force_kill_after(),
            Some(Duration::from_secs(7)),
            "force_kill_after stored (deferred scope-release wiring)"
        );
        handle.kill(Signal::Sigterm);
        assert_eq!(
            frame_value(&rx.recv().await.expect("kill frame")),
            serde_json::json!({"type": "kill", "id": id, "signal": "SIGTERM"}),
            "explicit kill sends caller signal, no force escalation"
        );
        deliver_exit(&driver, &id, serde_json::json!({"type": "exit", "bytes": 0, "code": 0}));
        assert!(handle.wait_exit().await.is_ok());
        let _release = rx.recv().await.expect("release");
        // Source{end_on_done:false}: stdin:true and EOF suppressed (no frame).
        let (handle, id) = spawn_options_started(&driver, &mut rx, spawn_options(StdinMode::Source { end_on_done: false }), 403).await;
        assert!(!handle.end_on_done());
        assert_eq!(handle.write_eof().await, Ok(()));
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err(), "end_on_done:false suppresses the EOF frame (driver.ts:790)");
        deliver_exit(&driver, &id, serde_json::json!({"type": "exit", "bytes": 0, "code": 0}));
        assert!(handle.wait_exit().await.is_ok());
        let _release = rx.recv().await.expect("release");
        // Source{end_on_done:true}: EOF frame sent (data null).
        let (handle, id) = spawn_options_started(&driver, &mut rx, spawn_options(StdinMode::Source { end_on_done: true }), 404).await;
        assert!(handle.end_on_done());
        let eof_handle = handle.clone();
        let task = tokio::spawn(async move { eof_handle.write_eof().await });
        let eof = frame_value(&rx.recv().await.expect("eof frame"));
        assert_eq!(eof.get("data"), Some(&Value::Null));
        let req = eof.get("req").and_then(Value::as_u64).expect("eof req");
        assert!(driver.deliver_value(&serde_json::json!({"type": "stdin", "id": id, "req": req, "ok": true})));
        assert_eq!(task.await.expect("task"), Ok(()));
        deliver_exit(&driver, &id, serde_json::json!({"type": "exit", "bytes": 0, "code": 0}));
        assert!(handle.wait_exit().await.is_ok());
        let _release = rx.recv().await.expect("release");
        // outputFile + Ignore (spawnToFile shape): exact frame keys.
        driver.set_capabilities(vec!["output-file".into()]);
        let options = SpawnOptions {
            output_file: Some("/tmp/x.log".into()),
            ..spawn_options(StdinMode::Ignore)
        };
        let pending = Arc::clone(&driver);
        let task = tokio::spawn(async move { pending.spawn_with_options(options).await });
        let frame = frame_value(&rx.recv().await.expect("start frame"));
        assert_eq!(frame.get("stdin"), Some(&Value::Bool(false)));
        assert_eq!(frame.get("outputFile").and_then(Value::as_str), Some("/tmp/x.log"));
        let id = frame.get("id").and_then(Value::as_str).expect("id").to_owned();
        assert!(driver.deliver_value(&serde_json::json!({"type": "started", "id": id, "pid": 405})));
        let handle405 = task.await.expect("task").expect("spawn ok");
        deliver_exit(&driver, &id, serde_json::json!({"type": "exit", "bytes": 3, "code": 0}));
        assert_eq!(handle405.wait_exit().await.expect("exit").bytes, 3);
    }
}
