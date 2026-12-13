//! Stdio-shell PTY WebSocket transport (B-class slice, not a real PTY).
//!
//! Two pieces:
//!
//! - [`PtyHub`] / [`PtyHandle`]: control-plane bookkeeping. `create` spawns
//!   the command with piped stdin (held open in the handle) and piped
//!   stdout/stderr drained from spawn by reader
//!   threads into a per-terminal bounded replay ring ([`PtyHandle`]
//!   output APIs), independent of any WebSocket attach, records
//!   `id`/`pid`/`cmd`/`cwd` and the last recorded terminal size, and
//!   `kill` removes the entry and kills the child.
//! - [`ws_handler`]: data-plane transport. It spawns a fresh child per
//!   connection (`/bin/bash` when `cmd` is empty, otherwise
//!   `cmd[0]` + `cmd[1..]` as argv) in `cwd` with piped
//!   stdin/stdout/stderr. Dedicated std threads drain stdout/stderr into a
//!   tokio mpsc channel and feed stdin from another tokio mpsc channel;
//!   the async loop forwards output chunks as WebSocket text frames
//!   (valid UTF-8) or binary frames, and forwards text/binary input
//!   frames to the child's stdin. WebSocket close, a receive error, an
//!   output EOF (child exit), or a failed stdin write all end the loop,
//!   after which the child is killed and reaped.
//!
//! ## Limitations vs upstream PTY
//!
//! Upstream drives a real pseudo-terminal (`@opencode/pty`): termios line
//! discipline with echo and editing, job control, `isatty() == true`,
//! a single merged byte stream, replay on (re)connect, a cursor frame,
//! persistent sessions detached from any one socket, exit codes
//! `4404`/`1012`, and ticket-gated attach. This module is a stdio shell
//! reached through pipes, so none of that holds:
//!
//! - No PTY ioctl: there is no `TIOCSWINSZ`, so cols/rows cannot resize
//!   anything. Resize *messages* (HTTP `pty.update` handled by the future
//!   route layer through [`PtyHub::resize`], or a JSON text frame such as
//!   `{"cols":120,"rows":40}` arriving here) are only **recorded** as a
//!   [`TerminalSize`] on the handle / in `ws_handler`; programs never see
//!   a window-size change.
//! - No line discipline: the shell is non-interactive. No prompt, no
//!   echo of typed input by the kernel, no line editing, and control
//!   bytes are literal input — `0x03` (Ctrl-C) does not raise SIGINT and
//!   `0x1a` (Ctrl-Z) does not suspend. Programs also see
//!   `isatty() == false`, so many buffer their output or disable colour
//!   and paging.
//! - stdout and stderr are merged into one mpsc stream in arrival order.
//!   Frame boundaries follow the reader threads' chunk boundaries, not
//!   lines, and a multi-byte UTF-8 sequence split across chunks is sent
//!   as binary frames for the affected chunks.
//! - Ordinary [`ws_handler`] connections own one fresh child: no replay
//!   buffer, no cursor frame, and no reconnect-to-same-process attach.
//!   Hub sessions, by contrast, are persistent processes: their output
//!   is captured into the bounded ring from spawn (before any attach),
//!   and [`ws_handler_attached`] replays retained bytes from a cursor
//!   offset then streams live output while forwarding input to the same
//!   hub child, which survives disconnect. The persistent route
//!   handlers read this ring/handle directly (`output` in Info,
//!   snapshot/read text, and `persistent_connect` ->
//!   [`ws_handler_attached`]); there is no process-global bridge in
//!   [`PersistentPtyHub::snapshot`]. The `4404`/`1012` exit codes remain
//!   future work for the ordinary plane.
//! - Kill is `Child::kill` (SIGKILL) on the direct child only. There is
//!   no process-group kill, so grandchildren that outlive a shell (for
//!   example `bash -c sleep 30` without `exec`) can survive as orphans.
//! - Output queued after the socket closes is dropped: the loop breaks
//!   on the first failed WebSocket send and kills the child.
//!
//! Wiring (module declaration, `AppState` field, route registration, and
//! the connect-token check) is specified in `docs/r4-pty-notes.md`; this
//! file intentionally does not touch `main.rs` or `routes_misc.rs`.

use axum::extract::ws::{Message, WebSocket};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Shell spawned when the caller passes an empty `cmd`.
pub const DEFAULT_SHELL: &str = "/bin/bash";

/// Capacity of the output channel feeding [`ws_handler`] (one slot per
/// read chunk from each of the stdout/stderr threads).
pub const OUTPUT_CHANNEL_CAPACITY: usize = 256;

/// Capacity of the input channel feeding the child's stdin thread.
pub const INPUT_CHANNEL_CAPACITY: usize = 64;

/// Read size of the stdout/stderr drain threads.
const READ_CHUNK_BYTES: usize = 8192;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// Recorded terminal size. With a stdio shell this is bookkeeping only:
/// nothing performs the PTY window-size ioctl, so the child never
/// observes a resize (see the module-level limitations).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalSize {
    /// Columns (`cols` / `columns` in resize messages).
    pub cols: u16,
    /// Rows (`rows` / `lines` in resize messages).
    pub rows: u16,
}

impl TerminalSize {
    /// Build a size from explicit cols/rows.
    #[must_use]
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self { cols, rows }
    }
}

impl Default for TerminalSize {
    fn default() -> Self {
        Self { cols: 80, rows: 24 }
    }
}

fn json_dim(value: &serde_json::Value) -> Option<u16> {
    let n = value.as_u64()?;
    u16::try_from(n).ok().filter(|dim| *dim > 0)
}

/// Recognise a JSON resize text frame and return its recorded size.
///
/// Accepted shapes (top-level object only):
/// `{"cols":120,"rows":40}`, `{"columns":120,"lines":40}`, and the same
/// with `"type":"resize"` added. Any other object — including one with
/// more than three keys and no `type:"resize"` — returns `None`, so it
/// is treated as ordinary shell input. A recognised frame is *not*
/// written to the child's stdin; the size is recorded only.
#[must_use]
pub fn parse_resize(text: &str) -> Option<TerminalSize> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    let cols_value = obj.get("cols").or_else(|| obj.get("columns"))?;
    let rows_value = obj.get("rows").or_else(|| obj.get("lines"))?;
    let resize_typed = obj.get("type").and_then(serde_json::Value::as_str) == Some("resize");
    if !resize_typed && obj.len() > 3 {
        return None;
    }
    Some(TerminalSize {
        cols: json_dim(cols_value)?,
        rows: json_dim(rows_value)?,
    })
}

/// Split a caller command into program + argv. An empty command means
/// an interactive-style [`DEFAULT_SHELL`] with no arguments.
fn command_parts(cmd: &[String]) -> (String, Vec<String>) {
    match cmd.split_first() {
        Some((program, rest)) => (program.clone(), rest.to_vec()),
        None => (DEFAULT_SHELL.to_owned(), Vec::new()),
    }
}

fn spawn_child(cmd: &[String], cwd: &Path, capture_output: bool) -> io::Result<Child> {
    let (program, args) = command_parts(cmd);
    let mut command = Command::new(&program);
    command.args(&args).current_dir(cwd).stdin(Stdio::piped());
    if capture_output {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    command.spawn()
}

fn kill_and_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Bounded replay ring for one hub child's captured output.
///
/// Mirrors the upstream daemon's `ReplayBuffer`
/// (`packages/process-daemon/src/service.rs`): `total` is the absolute
/// next write offset (upstream `tail`, surfaced as spec `output.tail`),
/// the oldest retained offset is `total - bytes.len()` (upstream
/// `head`, surfaced as spec `output.head`), and appends beyond
/// `capacity` evict from the front. The hub capacity is the daemon's
/// `REPLAY_CAPACITY` ([`PERSISTENT_REPLAY_CAPACITY_BYTES`], 2 MiB).
#[derive(Debug)]
struct OutputBuffer {
    /// Retained bytes, oldest first.
    bytes: std::collections::VecDeque<u8>,
    /// Total bytes ever appended (absolute next write offset).
    total: u64,
    /// Maximum retained bytes.
    capacity: usize,
    /// Reader threads that have reached EOF (one per drained pipe).
    eof_readers: u32,
}

impl OutputBuffer {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            bytes: std::collections::VecDeque::with_capacity(capacity.min(64 * 1024)),
            total: 0,
            capacity,
            eof_readers: 0,
        }
    }

    /// Append `chunk`, evicting front bytes past capacity; returns the
    /// new absolute next write offset (`total`).
    fn append(&mut self, chunk: &[u8]) -> u64 {
        self.total = self.total.saturating_add(chunk.len() as u64);
        if self.capacity == 0 {
            self.bytes.clear();
            return self.total;
        }
        self.bytes.extend(chunk.iter().copied());
        if self.bytes.len() > self.capacity {
            let excess = self.bytes.len() - self.capacity;
            self.bytes.drain(..excess);
        }
        self.total
    }

    /// Oldest retained absolute offset (spec `output.head`).
    fn oldest(&self) -> u64 {
        self.total.saturating_sub(self.bytes.len() as u64)
    }

    fn retained(&self) -> Vec<u8> {
        self.bytes.iter().copied().collect()
    }

    /// Retained bytes in `[max(offset, oldest), total)` with eviction
    /// clamping, mirroring upstream `read_from`. `None` when `offset`
    /// is past the next write offset.
    fn read_from(&mut self, offset: u64) -> Option<PersistentReadRange> {
        if offset > self.total {
            return None;
        }
        let oldest = self.oldest();
        let available_offset = offset.max(oldest);
        let start = (available_offset - oldest) as usize;
        let bytes: Vec<u8> = self.bytes.make_contiguous()[start..].to_vec();
        Some(PersistentReadRange {
            bytes,
            requested_offset: offset,
            available_offset,
            end_offset: self.total,
            truncated: offset < oldest,
        })
    }
}

/// Handle for one hub-spawned child. Clones share the same child, stdin
/// and recorded size (all behind `Arc<Mutex<..>>`), so a handle obtained
/// from [`PtyHub::get`] stays meaningful after the hub entry is removed.
#[derive(Clone)]
pub struct PtyHandle {
    /// Session id (`pty_...` when generated by [`PtyHub::create`]).
    pub id: String,
    /// OS pid of the direct child.
    pub pid: u32,
    /// Command exactly as passed to `create` (empty means `/bin/bash`).
    pub cmd: Vec<String>,
    /// Working directory the child was spawned in.
    pub cwd: PathBuf,
    child: Arc<Mutex<Child>>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    size: Arc<Mutex<TerminalSize>>,
    /// Captured stdout/stderr ring, fed by reader threads from spawn
    /// (independent of any socket attach) and shared by all clones.
    output: Arc<Mutex<OutputBuffer>>,
    /// Number of reader threads draining this child's pipes (0 when the
    /// child was spawned without captured output).
    output_readers: u32,
}

impl PtyHandle {
    pub(crate) fn new(id: String, cmd: Vec<String>, cwd: PathBuf, mut child: Child) -> Self {
        let pid = child.id();
        let stdin = child.stdin.take();
        let output = Arc::new(Mutex::new(OutputBuffer::with_capacity(PERSISTENT_REPLAY_CAPACITY_BYTES)));
        let mut output_readers = 0u32;
        if let Some(stdout) = child.stdout.take() {
            spawn_buffer_reader(stdout, Arc::clone(&output));
            output_readers += 1;
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_buffer_reader(stderr, Arc::clone(&output));
            output_readers += 1;
        }
        Self {
            id,
            pid,
            cmd,
            cwd,
            child: Arc::new(Mutex::new(child)),
            stdin: Arc::new(Mutex::new(stdin)),
            size: Arc::new(Mutex::new(TerminalSize::default())),
            output,
            output_readers,
        }
    }

    /// Last recorded terminal size (default 80x24; resize is record-only).
    #[must_use]
    pub fn size(&self) -> TerminalSize {
        *lock(&self.size)
    }

    /// Record a new terminal size and return the previous one. No ioctl
    /// is performed: a stdio shell has no window size to change.
    pub fn set_size(&self, size: TerminalSize) -> TerminalSize {
        std::mem::replace(&mut *lock(&self.size), size)
    }

    /// `true` while the direct child has not exited.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        matches!(lock(&self.child).try_wait(), Ok(None))
    }

    /// `"running"` while alive, otherwise `"exited"` (including when the
    /// exit status can no longer be polled).
    #[must_use]
    pub fn status(&self) -> &'static str {
        if self.is_alive() { "running" } else { "exited" }
    }

    /// Write raw bytes to the child's stdin. Fails with `BrokenPipe`
    /// once the handle has been killed (stdin is closed first).
    pub fn write_input(&self, bytes: &[u8]) -> io::Result<()> {
        let mut stdin = lock(&self.stdin);
        let stdin = stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "pty stdin closed"))?;
        stdin.write_all(bytes)?;
        stdin.flush()
    }

    /// Append raw captured output to this terminal's replay ring and
    /// return the new absolute next write offset (spec `output.tail`).
    /// Reader threads feed this from spawn; it is also the manual feed
    /// for tests / callers that capture output themselves. Bytes past
    /// the 2 MiB daemon replay capacity evict from the front.
    pub fn append_output(&self, bytes: &[u8]) -> u64 {
        lock(&self.output).append(bytes)
    }

    /// Spec `output` offsets `(head, tail)`: `head` is the oldest
    /// retained absolute offset, `tail` the monotonic next write
    /// offset (total bytes ever captured). Both are `0` until the
    /// child produces output, and `tail > 0` after any output.
    #[must_use]
    pub fn output_offsets(&self) -> (u64, u64) {
        let output = lock(&self.output);
        (output.oldest(), output.total)
    }

    /// Spec `output.head`: oldest retained absolute offset.
    #[must_use]
    pub fn output_head(&self) -> u64 {
        self.output_offsets().0
    }

    /// Spec `output.tail`: absolute next write offset (total captured).
    #[must_use]
    pub fn output_tail(&self) -> u64 {
        self.output_offsets().1
    }

    /// Spec `output:{head,tail}` value for Info/snapshot payloads.
    #[must_use]
    pub fn output_value(&self) -> serde_json::Value {
        let (head, tail) = self.output_offsets();
        serde_json::json!({ "head": head, "tail": tail })
    }

    /// Retained captured bytes, oldest first (at most the replay
    /// capacity). Independent of attach state: output produced before
    /// any socket attaches is present here.
    #[must_use]
    pub fn retained_output(&self) -> Vec<u8> {
        lock(&self.output).retained()
    }

    /// Read retained output from absolute `offset`, mirroring upstream
    /// daemon `read_from`: offsets past the next write offset fail
    /// (`None`); evicted offsets clamp to the oldest retained offset
    /// with `truncated` set.
    pub fn read_range(&self, offset: u64) -> Option<PersistentReadRange> {
        lock(&self.output).read_from(offset)
    }

    /// Plain-text snapshot projection of the retained ring
    /// ([`snapshot_text`]: lossy UTF-8, ANSI stripped, CR handled).
    #[must_use]
    pub fn snapshot_text(&self) -> String {
        snapshot_text(&self.retained_output())
    }

    /// `true` once every output reader thread has reached EOF (child
    /// exited and its pipes drained into the ring).
    #[must_use]
    pub fn output_complete(&self) -> bool {
        self.output_readers > 0 && lock(&self.output).eof_readers >= self.output_readers
    }

    /// Close stdin, then SIGKILL the direct child and reap it.
    /// Idempotent: killing an already-exited child succeeds. Only the
    /// direct child is signalled (no process-group kill).
    pub fn kill(&self) -> io::Result<()> {
        {
            let mut stdin = lock(&self.stdin);
            *stdin = None;
        }
        let mut child = lock(&self.child);
        match child.try_wait()? {
            Some(_) => Ok(()),
            None => {
                child.kill()?;
                child.wait().map(|_| ())
            }
        }
    }
}

/// Registry of live [`PtyHandle`]s, keyed by session id.
///
/// `create` spawns the child immediately with captured stdio pipes:
/// reader threads append output to the handle's bounded replay ring
/// from spawn, before any socket attach (the upstream persistent-PTY
/// daemon capture semantics; the child itself is a stdio process, not
/// a real PTY — see the module limitations). See the module
/// limitations for the remaining route-wiring divergences.
pub struct PtyHub {
    /// Live sessions by id.
    pub sessions: Mutex<HashMap<String, PtyHandle>>,
}

impl Default for PtyHub {
    fn default() -> Self {
        Self::new()
    }
}

impl PtyHub {
    /// An empty hub.
    #[must_use]
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Spawn `cmd` in `cwd` under a fresh `pty_...` id and return it.
    /// An empty `cmd` spawns [`DEFAULT_SHELL`]. On spawn failure nothing
    /// is inserted.
    pub fn create(&self, cmd: Vec<String>, cwd: PathBuf) -> io::Result<String> {
        loop {
            let id = crate::types::gen_id("pty");
            match self.create_with_id(id, cmd.clone(), cwd.clone()) {
                Ok(id) => return Ok(id),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }

    /// Spawn `cmd` in `cwd` under a caller-chosen `id`.
    ///
    /// Fails with `InvalidInput` for an empty id and `AlreadyExists` for
    /// a duplicate id (checked before spawning, so no child leaks).
    pub fn create_with_id(&self, id: String, cmd: Vec<String>, cwd: PathBuf) -> io::Result<String> {
        if id.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "pty id must not be empty"));
        }
        // Hold the lock across spawn+insert so two concurrent creates
        // with the same id cannot both spawn and leak one child.
        let mut sessions = lock(&self.sessions);
        if sessions.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("pty session already exists: {id}"),
            ));
        }
        // Captured stdio pipes (not null, and not the `script` PTY):
        // reader threads in `PtyHandle::new` drain both pipes into the
        // replay ring from spawn. The stdio path also preserves the
        // spawn-failure contract (missing program/cwd -> `Err`, nothing
        // inserted) and direct-child kill semantics. A `script`-PTY hub
        // child would be an immortal orphan when the server dies (its
        // pty master never sees stdin EOF, and it inherits ancestor
        // fds such as a harness flock) — observed deadlocking later
        // flock-wrapped cargo runs; a stdio child's stdin pipe EOFs on
        // server death instead. Real-PTY fidelity for hub children is
        // future work once spawning can close inherited fds.
        let child = spawn_child(&cmd, &cwd, true)?;
        let handle = PtyHandle::new(id.clone(), cmd, cwd, child);
        sessions.insert(id.clone(), handle);
        Ok(id)
    }

    /// Look up a session. The returned handle shares the child with the
    /// registered one, so it stays usable after the entry is removed.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<PtyHandle> {
        lock(&self.sessions).get(id).cloned()
    }

    /// Remove a session and kill its child. Returns `false` when the id
    /// is unknown. The entry is removed before killing so lookups never
    /// block behind the reaping of the child.
    pub fn kill(&self, id: &str) -> bool {
        let handle = lock(&self.sessions).remove(id);
        match handle {
            Some(handle) => {
                let _ = handle.kill();
                true
            }
            None => false,
        }
    }

    /// Record a terminal size for a session (record-only, no ioctl).
    /// Returns `false` when the id is unknown.
    pub fn resize(&self, id: &str, size: TerminalSize) -> bool {
        match self.get(id) {
            Some(handle) => {
                handle.set_size(size);
                true
            }
            None => false,
        }
    }

    /// Spec `output:{head,tail}` offsets for a session (see
    /// [`PtyHandle::output_offsets`]). `None` for an unknown id.
    #[must_use]
    pub fn output_offsets(&self, id: &str) -> Option<(u64, u64)> {
        self.get(id).map(|handle| handle.output_offsets())
    }

    /// Retained captured output for a session, independent of attach
    /// state. `None` for an unknown id.
    #[must_use]
    pub fn retained_output(&self, id: &str) -> Option<Vec<u8>> {
        self.get(id).map(|handle| handle.retained_output())
    }

    /// Plain-text snapshot projection of a session's retained ring
    /// (see [`PtyHandle::snapshot_text`]). `None` for an unknown id.
    #[must_use]
    pub fn snapshot_text(&self, id: &str) -> Option<String> {
        self.get(id).map(|handle| handle.snapshot_text())
    }

    /// Append captured output to a session's ring; returns the new
    /// absolute next write offset. `None` for an unknown id.
    pub fn append_output(&self, id: &str, bytes: &[u8]) -> Option<u64> {
        self.get(id).map(|handle| handle.append_output(bytes))
    }

    /// All registered handles, sorted by id for deterministic listings.
    #[must_use]
    pub fn list(&self) -> Vec<PtyHandle> {
        let mut handles: Vec<PtyHandle> = lock(&self.sessions).values().cloned().collect();
        handles.sort_by(|a, b| a.id.cmp(&b.id));
        handles
    }

    /// Number of registered sessions.
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.sessions).len()
    }

    /// Whether no sessions are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn spawn_reader<R>(mut reader: R, tx: mpsc::Sender<Vec<u8>>)
where
    R: Read + Send + 'static,
{
    std::thread::spawn(move || {
        let mut buffer = [0u8; READ_CHUNK_BYTES];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.blocking_send(buffer[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
}

/// Drain one hub child pipe into its replay ring until EOF. Unlike
/// [`spawn_reader`] (the per-connection WebSocket feed) this runs from
/// spawn with no socket involved, so output produced before any attach
/// is retained. On exit the ring's EOF-reader count is incremented.
fn spawn_buffer_reader<R>(mut reader: R, output: Arc<Mutex<OutputBuffer>>)
where
    R: Read + Send + 'static,
{
    std::thread::spawn(move || {
        let mut buffer = [0u8; READ_CHUNK_BYTES];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    lock(&output).append(&buffer[..n]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        lock(&output).eof_readers += 1;
    });
}

fn spawn_stdin_writer(mut stdin: ChildStdin, mut input_rx: mpsc::Receiver<Vec<u8>>) {
    std::thread::spawn(move || {
        while let Some(bytes) = input_rx.blocking_recv() {
            if stdin.write_all(&bytes).is_err() {
                break;
            }
            if stdin.flush().is_err() {
                break;
            }
        }
    });
}

/// Encode one output chunk: text frame when valid UTF-8, binary frame
/// otherwise. Chunk (not line) boundaries are preserved.
fn output_frame(bytes: &[u8]) -> Message {
    match std::str::from_utf8(bytes) {
        Ok(text) => Message::Text(text.to_owned().into()),
        Err(_) => Message::Binary(bytes.to_vec().into()),
    }
}

/// Close code sent to live ordinary PTY sockets on location reload
/// (mirrors `CLIENT_MCP_CLOSE_SERVICE_RESTART` for client-MCP sockets:
/// the client reconnects and re-attaches to the fresh location).
pub const PTY_CLOSE_LOCATION_RELOAD: u16 = 1012;

static PTY_SOCKETS: std::sync::LazyLock<Mutex<HashMap<u64, mpsc::UnboundedSender<u16>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static PTY_SOCKET_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn register_pty_socket(sender: mpsc::UnboundedSender<u16>) -> u64 {
    let id = PTY_SOCKET_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    lock(&*PTY_SOCKETS).insert(id, sender);
    id
}

fn unregister_pty_socket(id: u64) {
    lock(&*PTY_SOCKETS).remove(&id);
}

/// Number of live ordinary PTY sockets currently registered (one per
/// running [`ws_handler`]).
#[must_use]
#[allow(dead_code)]
pub fn pty_socket_count() -> usize {
    lock(&*PTY_SOCKETS).len()
}

/// Signal every live ordinary PTY socket to close with `code` and return
/// how many sockets were signalled. Synchronous and non-blocking: the
/// per-socket channel is unbounded, so queueing a close never waits on
/// the receiving handler (which owns the WebSocket and sends the actual
/// `Close` frame with `code`). Sockets whose handler has already gone
/// away are skipped (not counted) and are removed from the registry by
/// the handler itself on exit, so this never clears the registry.
///
/// The reload route is expected to call
/// `close_all_pty_sockets(PTY_CLOSE_LOCATION_RELOAD)` (1012) so a
/// client reconnects and re-attaches to the fresh location.
pub fn close_all_pty_sockets(code: u16) -> usize {
    let senders: Vec<mpsc::UnboundedSender<u16>> = lock(&*PTY_SOCKETS).values().cloned().collect();
    let mut signalled = 0usize;
    for sender in &senders {
        if sender.send(code).is_ok() {
            signalled += 1;
        }
    }
    signalled
}

fn pty_close_frame(code: u16) -> Message {
    let reason = match code {
        PTY_CLOSE_LOCATION_RELOAD => "location reload",
        _ => "closing",
    };
    Message::Close(Some(axum::extract::ws::CloseFrame {
        code,
        reason: reason.into(),
    }))
}

/// Run one stdio shell over an established WebSocket until either side
/// ends.
///
/// Spawns `cmd` (empty = [`DEFAULT_SHELL`]) in `cwd` with piped
/// stdin/stdout/stderr. Text and binary input frames are written to the
/// child's stdin in arrival order — except a JSON resize frame
/// recognised by [`parse_resize`], which is only recorded. stdout and
/// stderr chunks are forwarded as text/binary frames. On WebSocket
/// close/error, output EOF (child exit), or a broken stdin pipe, the
/// loop ends, a close frame is attempted, and the child is killed and
/// reaped. If the spawn itself fails, a diagnostic text frame and a
/// close frame are sent instead (the socket is already upgraded, so no
/// HTTP status is possible at this point). The socket is registered in
/// the live-socket registry for its whole lifetime
/// ([`close_all_pty_sockets`] / [`pty_socket_count`]) and unregistered
/// on exit; a registry close request (e.g. location reload, 1012)
/// closes it with that code.
pub async fn ws_handler(mut ws: WebSocket, cmd: Vec<String>, cwd: PathBuf) {
    let (close_tx, mut close_rx) = mpsc::unbounded_channel::<u16>();
    let socket_id = register_pty_socket(close_tx);
    let mut child = match spawn_terminal(&cmd, &cwd, 80, 24) {
        Ok(tc) => tc.child,
        Err(err) => {
            tracing::warn!("pty_ws: failed to spawn {cmd:?} in {}: {err}", cwd.display());
            let _ = ws
                .send(Message::Text(format!("pty_ws: failed to spawn shell: {err}\n").into()))
                .await;
            let _ = ws.send(Message::Close(None)).await;
            unregister_pty_socket(socket_id);
            return;
        }
    };

    let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
        let _ = ws.send(Message::Close(None)).await;
        unregister_pty_socket(socket_id);
        kill_and_wait(&mut child);
        return;
    };

    let (output_tx, mut output_rx) = mpsc::channel::<Vec<u8>>(OUTPUT_CHANNEL_CAPACITY);
    spawn_reader(stdout, output_tx.clone());
    spawn_reader(stderr, output_tx);
    // Each reader thread owns a sender clone: output_rx reaches EOF
    // only once both threads have finished (child exited / pipes closed).
    let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>(INPUT_CHANNEL_CAPACITY);
    spawn_stdin_writer(stdin, input_rx);

    let mut last_size = TerminalSize::default();
    let mut sent_close_frame = false;
    loop {
        tokio::select! {
            biased;
            close_code = close_rx.recv() => {
                if let Some(code) = close_code {
                    let _ = ws.send(pty_close_frame(code)).await;
                    sent_close_frame = true;
                    // Drain the peer's close reply (bounded) so the TCP
                    // teardown is a clean WebSocket handshake.
                    let _ = tokio::time::timeout(Duration::from_millis(500), async {
                        while let Some(Ok(message)) = ws.next().await {
                            if matches!(message, Message::Close(_)) {
                                break;
                            }
                        }
                    })
                    .await;
                }
                break;
            }
            message = ws.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        let text = text.to_string();
                        if let Some(size) = parse_resize(&text) {
                            last_size = size;
                            tracing::debug!(
                                "pty_ws: recorded resize cols={} rows={} (no ioctl; stdio shell)",
                                size.cols,
                                size.rows
                            );
                            continue;
                        }
                        if input_tx.send(text.into_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        if input_tx.send(bytes.to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(err)) => {
                        tracing::debug!("pty_ws: websocket receive ended: {err}");
                        break;
                    }
                }
            }
            output = output_rx.recv() => {
                match output {
                    Some(bytes) => {
                        if ws.send(output_frame(&bytes)).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }

    unregister_pty_socket(socket_id);
    tracing::debug!("pty_ws: closing stdio shell cols={} rows={}", last_size.cols, last_size.rows);
    if !sent_close_frame {
        let _ = ws.send(Message::Close(None)).await;
    }
    drop(input_tx);
    // Kill + reap off the async runtime: wait() blocks until the child
    // is reaped (prompt after SIGKILL, barring an uninterruptible sleep).
    let _ = tokio::task::spawn_blocking(move || {
        let mut child = child;
        kill_and_wait(&mut child);
    })
    .await;
}

/// Attach one WebSocket to an existing persistent hub terminal
/// ([`PtyHandle`]): replay retained output from absolute `cursor`,
/// then stream live output and forward input to the same child.
///
/// Replay semantics mirror the upstream daemon subscribe path
/// (`packages/server/src/handlers/persistent-pty.ts` connect:
/// `cursor` defaults to `0`, the daemon clamps to the oldest retained
/// offset, replay bytes precede live output, and only then is the
/// attachment activated): the retained range
/// `[max(cursor, head), tail)` is sent first as one frame
/// (text/binary via [`output_frame`]), and every later byte the
/// reader threads append is forwarded in offset order (polled from
/// the ring every 10 ms; the read-and-advance under the ring lock
/// means bytes appended during replay are neither lost nor
/// duplicated). A `cursor` past the next write offset closes the
/// socket immediately and leaves the child untouched. Text/binary
/// input frames are written to the child's stdin (a JSON resize
/// frame recognised by [`parse_resize`] is recorded only, as in
/// [`ws_handler`]).
///
/// Deliberate divergences from upstream's socket protocol: no
/// `attached` / `replay_complete` JSON frames (replay is raw output
/// frames immediately followed by live ones), no controller/takeover
/// gating (any attached socket may write), and no framed-input
/// (input-protocol 1) decoding — binary frames are forwarded
/// verbatim. Disconnect detaches only this socket: the hub child and
/// its ring survive (unlike [`ws_handler`], which kills its fresh
/// per-connection child). The socket is registered in the live-socket
/// registry for reload closes (1012) exactly like [`ws_handler`].
#[allow(dead_code)] // route wiring (`persistent_connect`) is the integrator's step
pub async fn ws_handler_attached(mut ws: WebSocket, handle: PtyHandle, cursor: u64) {
    let (close_tx, mut close_rx) = mpsc::unbounded_channel::<u16>();
    let socket_id = register_pty_socket(close_tx);

    let Some(range) = handle.read_range(cursor) else {
        let _ = ws.send(Message::Close(None)).await;
        unregister_pty_socket(socket_id);
        return;
    };
    let mut last_offset = range.end_offset;
    if !range.bytes.is_empty() && ws.send(output_frame(&range.bytes)).await.is_err() {
        unregister_pty_socket(socket_id);
        return;
    }

    // Input writer thread: `write_input` is a blocking stdio write, so
    // it runs off the async runtime, fed by a bounded channel (the
    // same shape as `ws_handler`'s stdin writer).
    let (input_tx, mut input_rx) = mpsc::channel::<Vec<u8>>(INPUT_CHANNEL_CAPACITY);
    let writer_handle = handle.clone();
    std::thread::spawn(move || {
        while let Some(bytes) = input_rx.blocking_recv() {
            if writer_handle.write_input(&bytes).is_err() {
                break;
            }
        }
    });

    let mut sent_close_frame = false;
    loop {
        tokio::select! {
            biased;
            close_code = close_rx.recv() => {
                if let Some(code) = close_code {
                    let _ = ws.send(pty_close_frame(code)).await;
                    sent_close_frame = true;
                    let _ = tokio::time::timeout(Duration::from_millis(500), async {
                        while let Some(Ok(message)) = ws.next().await {
                            if matches!(message, Message::Close(_)) {
                                break;
                            }
                        }
                    })
                    .await;
                }
                break;
            }
            message = ws.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        let text = text.to_string();
                        if let Some(size) = parse_resize(&text) {
                            handle.set_size(size);
                            continue;
                        }
                        if input_tx.send(text.into_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        if input_tx.send(bytes.to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(err)) => {
                        tracing::debug!("pty_ws: attached websocket receive ended: {err}");
                        break;
                    }
                }
            }
            _tick = tokio::time::sleep(Duration::from_millis(10)) => {
                let Some(range) = handle.read_range(last_offset) else {
                    break;
                };
                if !range.bytes.is_empty() {
                    last_offset = range.end_offset;
                    if ws.send(output_frame(&range.bytes)).await.is_err() {
                        break;
                    }
                }
                if !handle.is_alive() && handle.output_complete() && last_offset >= handle.output_tail() {
                    break;
                }
            }
        }
    }

    unregister_pty_socket(socket_id);
    if !sent_close_frame {
        let _ = ws.send(Message::Close(None)).await;
    }
    drop(input_tx);
    // Detach only: the hub child and its captured ring survive for the
    // next attach / snapshot (persistent-terminal semantics).
}

/// Lifetime of a connect ticket, in seconds (matches the `expires_in: 300`
/// reported by the connect-token routes).
pub const TICKET_TTL_SECS: u64 = 300;

/// Lifetime of a connect ticket.
pub const TICKET_TTL: Duration = Duration::from_secs(TICKET_TTL_SECS);

/// Store of single-use PTY connect tickets, mapping ticket -> `(pty_id,
/// expiry)`. Minting returns a `ticket_...` id ([`crate::types::gen_id`])
/// bound to one PTY session; a connect attempt must present it to [`TicketStore::consume`].
///
/// Consumption semantics (upstream behaviour for a wrong-pty attempt is
/// unverified, so this is the documented choice):
///
/// - A matching, unexpired ticket is removed on success: single-use, so
///   replay fails.
/// - An expired ticket (expiry `<= now`, i.e. at or after `mint + 300s`)
///   is rejected *and* removed on sight. Expired entries are also pruned
///   opportunistically on every mint.
/// - A ticket presented for the wrong PTY is rejected but **not** removed
///   or consumed: a misrouted or mistyped attempt does not burn the
///   legitimate ticket, which stays usable by the correct PTY until it
///   expires (or is pruned on a later mint).
/// - An unknown ticket is rejected; there is nothing to remove.
pub struct TicketStore {
    /// Live tickets by id: ticket -> `(pty_id, expiry instant)`.
    pub inner: Mutex<HashMap<String, (String, Instant)>>,
}

impl Default for TicketStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TicketStore {
    /// An empty ticket store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    fn prune_expired(inner: &mut HashMap<String, (String, Instant)>, now: Instant) {
        inner.retain(|_, (_, expiry)| *expiry > now);
    }

    /// Mint a ticket for `pty_id`, expiring [`TICKET_TTL`] from now.
    /// Expired tickets are pruned first.
    #[must_use]
    pub fn mint(&self, pty_id: &str) -> String {
        self.mint_at(pty_id, Instant::now())
    }

    /// Like [`TicketStore::mint`], but stamped at the injected `now`
    /// (deterministic tests / clock injection).
    #[must_use]
    pub fn mint_at(&self, pty_id: &str, now: Instant) -> String {
        let expiry = now + TICKET_TTL;
        let mut inner = lock(&self.inner);
        Self::prune_expired(&mut inner, now);
        loop {
            let ticket = crate::types::gen_id("ticket");
            if !inner.contains_key(&ticket) {
                inner.insert(ticket.clone(), (pty_id.to_owned(), expiry));
                return ticket;
            }
        }
    }

    /// Consume `ticket` for `pty_id` at the current instant. See the
    /// struct docs for the single-use / expired / wrong-PTY semantics.
    pub fn consume(&self, ticket: &str, pty_id: &str) -> bool {
        self.consume_at(ticket, pty_id, Instant::now())
    }

    /// Like [`TicketStore::consume`], but evaluated at the injected
    /// `now` (deterministic tests / clock injection).
    pub fn consume_at(&self, ticket: &str, pty_id: &str, now: Instant) -> bool {
        let mut inner = lock(&self.inner);
        let Some((bound_pty, expiry)) = inner.get(ticket).cloned() else {
            return false;
        };
        if expiry <= now {
            inner.remove(ticket);
            return false;
        }
        if bound_pty != pty_id {
            // Wrong PTY: rejected, but the ticket is NOT consumed
            // (documented choice; see struct docs).
            return false;
        }
        inner.remove(ticket);
        true
    }

    /// Number of stored tickets (including expired ones not yet pruned
    /// by a mint or a consume attempt).
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.inner).len()
    }

    /// Whether no tickets are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sleep_cmd() -> Vec<String> {
        // `exec` so the killed process is the sleep itself, not a bash
        // parent that orphans it.
        vec!["/bin/bash".to_owned(), "-c".to_owned(), "exec sleep 30".to_owned()]
    }

    fn cwd() -> PathBuf {
        std::env::temp_dir()
    }

    #[test]
    fn create_get_and_kill_bookkeeping() {
        let hub = PtyHub::new();
        assert!(hub.is_empty());
        assert_eq!(hub.len(), 0);
        assert!(hub.get("pty_missing").is_none());

        let id = hub.create(sleep_cmd(), cwd()).expect("create sleep session");
        assert!(id.starts_with("pty_"), "generated id prefix: {id}");
        assert_eq!(hub.len(), 1);

        let handle = hub.get(&id).expect("session registered");
        assert_eq!(handle.id, id);
        assert!(handle.pid > 0, "real child pid recorded: {}", handle.pid);
        assert_eq!(handle.cmd, sleep_cmd());
        assert_eq!(handle.cwd, cwd());
        assert_eq!(handle.status(), "running");
        assert!(handle.is_alive());

        assert!(hub.kill(&id), "kill reports the removed session");
        assert_eq!(handle.status(), "exited", "clone observes the kill");
        assert!(!handle.is_alive());
        assert!(hub.get(&id).is_none());
        assert!(hub.is_empty());
    }

    #[test]
    fn create_with_id_rejects_empty_and_duplicate_without_spawning() {
        let hub = PtyHub::default();
        assert_eq!(hub.len(), 0);

        let empty = hub.create_with_id(String::new(), sleep_cmd(), cwd());
        assert_eq!(empty.expect_err("empty id rejected").kind(), io::ErrorKind::InvalidInput);

        let id = hub
            .create_with_id("pty_fixed".to_owned(), sleep_cmd(), cwd())
            .expect("first create_with_id");
        assert_eq!(id, "pty_fixed");

        let duplicate = hub.create_with_id("pty_fixed".to_owned(), sleep_cmd(), cwd());
        assert_eq!(duplicate.expect_err("duplicate id rejected").kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(hub.len(), 1, "duplicate attempt inserted nothing");

        assert!(hub.kill("pty_fixed"));
    }

    #[test]
    fn kill_unknown_id_is_false_and_kill_is_not_repeated() {
        let hub = PtyHub::new();
        assert!(!hub.kill("pty_never_existed"));

        let id = hub.create(sleep_cmd(), cwd()).expect("create");
        assert!(hub.kill(&id));
        assert!(!hub.kill(&id), "second kill finds no session");
        assert!(hub.is_empty());
    }

    #[test]
    fn spawn_failure_inserts_nothing() {
        let hub = PtyHub::new();
        let err = hub
            .create(vec!["/nonexistent/pty-ws-no-such-program".to_owned()], cwd())
            .expect_err("missing program must fail to spawn");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(hub.is_empty(), "failed spawn leaves no session behind");
    }

    #[test]
    fn resize_is_recorded_per_handle() {
        let hub = PtyHub::new();
        let id = hub.create(sleep_cmd(), cwd()).expect("create");

        let handle = hub.get(&id).expect("registered");
        assert_eq!(handle.size(), TerminalSize::default(), "80x24 default");

        assert!(!hub.resize("pty_missing", TerminalSize::new(120, 40)));
        assert!(hub.resize(&id, TerminalSize::new(120, 40)));

        let resized = hub.get(&id).expect("still registered");
        assert_eq!(resized.size(), TerminalSize::new(120, 40));
        assert_eq!(handle.size(), TerminalSize::new(120, 40), "clones share size");

        let previous = handle.set_size(TerminalSize::new(81, 25));
        assert_eq!(previous, TerminalSize::new(120, 40));

        assert!(hub.kill(&id));
    }

    #[test]
    fn create_with_empty_cmd_spawns_default_shell() {
        let hub = PtyHub::new();
        let id = hub.create(Vec::new(), cwd()).expect("create default shell");
        let handle = hub.get(&id).expect("registered");
        assert!(handle.cmd.is_empty(), "cmd stored exactly as passed");
        assert!(handle.pid > 0);
        assert_eq!(handle.status(), "running", "bash waits on its piped stdin");
        assert!(hub.kill(&id));
    }

    #[test]
    fn list_is_sorted_and_len_tracks_registrations() {
        let hub = PtyHub::new();
        hub.create_with_id("pty_bbb".to_owned(), sleep_cmd(), cwd()).expect("create bbb");
        hub.create_with_id("pty_aaa".to_owned(), sleep_cmd(), cwd()).expect("create aaa");
        assert_eq!(hub.len(), 2);

        let ids: Vec<String> = hub.list().into_iter().map(|h| h.id).collect();
        assert_eq!(ids, vec!["pty_aaa".to_owned(), "pty_bbb".to_owned()]);

        assert!(hub.kill("pty_aaa"));
        assert!(hub.kill("pty_bbb"));
        assert!(hub.is_empty());
    }

    #[test]
    fn ticket_mint_then_consume_once_and_replay_fails() {
        let store = TicketStore::new();
        assert!(store.is_empty());

        let ticket = store.mint("pty_1");
        assert!(ticket.starts_with("ticket_"), "ticket prefix: {ticket}");
        assert_eq!(store.len(), 1);

        assert!(store.consume(&ticket, "pty_1"), "first consume succeeds");
        assert!(store.is_empty(), "successful consume removes the ticket");
        assert!(!store.consume(&ticket, "pty_1"), "replay of a consumed ticket fails");
    }

    #[test]
    fn ticket_mints_are_distinct_and_unknown_ticket_fails() {
        let store = TicketStore::default();
        let first = store.mint("pty_1");
        let second = store.mint("pty_1");
        assert_ne!(first, second, "successive mints must differ");

        assert!(!store.consume("ticket_never_minted", "pty_1"));
        assert_eq!(store.len(), 2, "unknown-ticket attempt stores and removes nothing");

        assert!(store.consume(&first, "pty_1"));
        assert!(store.consume(&second, "pty_1"));
        assert!(store.is_empty());
    }

    #[test]
    fn ticket_wrong_pty_rejected_but_not_consumed() {
        let store = TicketStore::new();
        let ticket = store.mint("pty_right");

        assert!(!store.consume(&ticket, "pty_wrong"), "wrong PTY is rejected");
        assert_eq!(store.len(), 1, "wrong-PTY attempt must not burn the ticket");

        assert!(
            store.consume(&ticket, "pty_right"),
            "ticket still usable by the correct PTY after a wrong-PTY attempt"
        );
        assert!(!store.consume(&ticket, "pty_right"), "and only once");
    }

    #[test]
    fn ticket_valid_before_expiry_and_expired_at_ttl() {
        let store = TicketStore::new();
        let t0 = Instant::now();

        let just_in_time = store.mint_at("pty_1", t0);
        assert!(
            store.consume_at(&just_in_time, "pty_1", t0 + (TICKET_TTL - Duration::from_secs(1))),
            "valid one second before expiry"
        );

        let stale = store.mint_at("pty_1", t0);
        assert!(
            !store.consume_at(&stale, "pty_1", t0 + TICKET_TTL),
            "expired at exactly mint + 300s"
        );
        assert!(store.is_empty(), "expired ticket is removed on the consume attempt");
        assert!(
            !store.consume_at(&stale, "pty_1", t0),
            "removed ticket is not revivable, even at an earlier injected now"
        );
    }

    #[test]
    fn ticket_mint_prunes_expired_but_keeps_valid() {
        let store = TicketStore::new();
        let t0 = Instant::now();
        let stale = store.mint_at("pty_old", t0);

        let later = t0 + TICKET_TTL + Duration::from_secs(1);
        let fresh = store.mint_at("pty_fresh", later);

        assert_eq!(store.len(), 1, "mint pruned the expired ticket, kept only the fresh one");
        assert!(
            !store.consume_at(&stale, "pty_old", t0),
            "pruned ticket is gone, even at an earlier injected now"
        );
        assert!(store.consume_at(&fresh, "pty_fresh", later), "fresh ticket is valid");
        assert!(store.is_empty());
    }

    #[test]
    fn hub_output_buffer_caps_tail_and_clamps_reads() {
        // Small-capacity ring: same eviction/clamp semantics as the
        // 2 MiB daemon replay ring, without allocating 2 MiB here.
        let mut buffer = OutputBuffer::with_capacity(8);
        assert_eq!(buffer.append(b"0123456789"), 10, "tail is the total ever appended");
        assert_eq!(buffer.oldest(), 2, "head advances past evicted bytes");
        assert_eq!(buffer.retained(), b"23456789".to_vec());
        assert_eq!(buffer.append(b""), 10, "empty append is a no-op");

        let clamped = buffer.read_from(0).expect("offset 0 is in range");
        assert!(clamped.truncated, "offset 0 was evicted");
        assert_eq!(clamped.available_offset, 2);
        assert_eq!(clamped.end_offset, 10);
        assert_eq!(clamped.bytes, b"23456789".to_vec());

        let at_head = buffer.read_from(2).expect("offset at head");
        assert!(!at_head.truncated);
        assert_eq!(at_head.bytes, b"23456789".to_vec());
        assert!(buffer.read_from(11).is_none(), "offset past tail fails");

        // Zero capacity retains nothing but still advances the tail.
        let mut zero = OutputBuffer::with_capacity(0);
        assert_eq!(zero.append(b"abc"), 3);
        assert_eq!(zero.oldest(), 3);
        assert!(zero.retained().is_empty());
    }

    #[test]
    fn hub_child_output_captured_while_detached_without_any_attach() {
        let hub = PtyHub::new();
        let id = hub
            .create(
                vec!["/bin/sh".to_owned(), "-c".to_owned(), "printf hello-from-pty; exec cat".to_owned()],
                cwd(),
            )
            .expect("create printf+cat session");
        let handle = hub.get(&id).expect("registered");
        assert!(handle.is_alive(), "child alive and detached (no socket ever attached)");

        // Reader threads must capture the pre-attach output into the
        // ring on their own; poll briefly instead of sleeping a
        // fixed interval.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.snapshot_text().contains("hello-from-pty") {
            assert!(
                Instant::now() < deadline,
                "detached capture never arrived: tail={}",
                handle.output_tail()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(handle.output_tail() > 0, "spec output.tail monotonic after output");
        assert_eq!(handle.output_offsets().0, 0, "nothing evicted yet: head stays 0");
        let range = handle.read_range(0).expect("offset 0 in range");
        assert!(!range.truncated);
        assert!(String::from_utf8_lossy(&range.bytes).contains("hello-from-pty"));

        assert!(hub.kill(&id));
    }

    #[test]
    fn hub_append_output_while_detached_snapshot_shape_and_offsets() {
        let hub = PtyHub::new();
        let id = hub.create(sleep_cmd(), cwd()).expect("create sleep session");
        let handle = hub.get(&id).expect("registered");

        // No attach, no child output (sleep): manual appends populate
        // the same ring the readers feed.
        assert_eq!(handle.append_output(b"hello \xff world"), 13);
        assert_eq!(handle.output_offsets(), (0, 13));
        assert_eq!(handle.output_head(), 0);
        assert_eq!(handle.output_tail(), 13);
        assert_eq!(handle.output_value(), serde_json::json!({ "head": 0, "tail": 13 }));
        assert_eq!(handle.snapshot_text(), "hello \u{fffd} world");
        assert_eq!(hub.snapshot_text(&id).as_deref(), Some("hello \u{fffd} world"));
        assert_eq!(hub.output_offsets(&id), Some((0, 13)));

        let range = handle.read_range(6).expect("mid-ring offset");
        assert!(!range.truncated);
        assert_eq!(range.available_offset, 6);
        assert_eq!(range.end_offset, 13);
        assert_eq!(range.bytes, b"\xff world".to_vec());
        assert!(handle.read_range(14).is_none(), "past tail fails");
        assert!(hub.snapshot_text("pty_missing").is_none());

        assert!(hub.kill(&id));
    }

    #[test]
    fn hub_handle_ring_tail_caps_at_replay_capacity() {
        let hub = PtyHub::new();
        let id = hub.create(sleep_cmd(), cwd()).expect("create sleep session");
        let handle = hub.get(&id).expect("registered");

        assert_eq!(handle.append_output(b"hello"), 5);
        let full = vec![b'x'; PERSISTENT_REPLAY_CAPACITY_BYTES];
        assert_eq!(
            handle.append_output(&full),
            5 + PERSISTENT_REPLAY_CAPACITY_BYTES as u64,
            "tail counts every byte ever captured"
        );
        assert_eq!(handle.output_offsets(), (5, 5 + PERSISTENT_REPLAY_CAPACITY_BYTES as u64));
        assert_eq!(handle.retained_output().len(), PERSISTENT_REPLAY_CAPACITY_BYTES);

        let clamped = handle.read_range(0).expect("known handle");
        assert!(clamped.truncated, "offset 0 evicted by the 2 MiB fill");
        assert_eq!(clamped.available_offset, 5);
        assert_eq!(clamped.bytes.first(), Some(&b'x'));

        assert!(hub.kill(&id));
    }

    #[test]
    fn persistent_snapshot_does_not_bridge_live_hub_output() {
        // R23-17: the process-global live-hub bridge is removed now that
        // route handlers read the PtyHub handle directly
        // (persistent_info/snapshot/read/connect in routes_misc). A
        // hub-only id must therefore miss in a fresh PersistentPtyHub
        // even after the hub child produced output; locally registered
        // sessions still snapshot from their own ring.
        let hub = PtyHub::new();
        let id = "pty_persistent_nobridge1";
        hub.create_with_id(
            id.to_owned(),
            vec!["/bin/sh".to_owned(), "-c".to_owned(), "printf bridge-gone; exec cat".to_owned()],
            cwd(),
        )
        .expect("create hub-only persistent session");
        let handle = hub.get(id).expect("registered");

        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.output_tail() == 0 {
            assert!(Instant::now() < deadline, "hub child produced no output");
            std::thread::sleep(Duration::from_millis(20));
        }

        let persistent = PersistentPtyHub::new();
        assert!(
            persistent.snapshot(id).is_none(),
            "hub-only id must not bridge into PersistentPtyHub::snapshot (routes read the hub handle directly)"
        );

        // Locally registered sessions still snapshot from their own ring.
        let info = persistent.create(
            vec!["/bin/sh".to_owned(), "-c".to_owned(), "exec cat".to_owned()],
            cwd(),
            "local-only".to_owned(),
        );
        let local_id = info["id"].as_str().expect("local info id").to_owned();
        persistent.append_output(&local_id, b"local-hello");
        let snap = persistent.snapshot(&local_id).expect("local snapshot");
        assert_eq!(snap["text"], "local-hello");

        assert!(hub.kill(id));
        assert!(persistent.snapshot(id).is_none(), "still no bridge after hub kill");
    }
}

// ---------------------------------------------------------------------------
// Persistent PTY hub (R5/R6 slice): replay-ring session bookkeeping.
//
// This is deliberately the pure data-plane store, not a process owner: it
// spawns nothing, so `pid` stays `None` (reported as `0` in `Info`) until
// the integrator's spawn wiring sets it, a registered session always
// reports `status: "running"`, `exitCode` is omitted (spec-optional), and
// `foregroundProcess` is `null` (stdlib pipes have no foreground process;
// see `docs/r5-persistent-pty-notes.md` §3.1 Phase-5 note). Callers feed
// output in via [`PersistentPtyHub::append_output`].
//
// Offset naming is swapped relative to upstream and must not be conflated:
// internally `head` is the absolute next write offset (total bytes ever
// appended, upstream daemon `tail`) and `tail` is the oldest retained
// offset (upstream daemon `head`). [`PersistentReadRange`] fields use the
// daemon wire names (`availableOffset` = oldest retained, `endOffset` =
// next), and [`PersistentSession::info_value`] maps back to the spec
// `output:{head,tail}` shape (`head` = oldest retained, `tail` = next), so
// `output.tail` is monotonic and `> 0` after any output, as upstream tests
// assert. Ring capacity is the daemon's 2 MiB (`REPLAY_CAPACITY`).

/// Replay-ring capacity of a persistent session, in bytes (upstream daemon
/// `REPLAY_CAPACITY`: 2 MiB).
pub const PERSISTENT_REPLAY_CAPACITY_BYTES: usize = 2 * 1024 * 1024;

/// Result of [`PersistentPtyHub::read_range`], mirroring the daemon
/// `read_from` wire fields: `available_offset` is clamped up to the oldest
/// retained offset, and `truncated` is set when the requested offset was
/// already evicted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistentReadRange {
    /// Retained bytes in `[available_offset, end_offset)`.
    pub bytes: Vec<u8>,
    /// Offset exactly as requested by the caller.
    pub requested_offset: u64,
    /// First retained offset actually returned (`max(requested, tail)`).
    pub available_offset: u64,
    /// Absolute next write offset (internal `head`).
    pub end_offset: u64,
    /// `true` when `requested_offset < available_offset` (bytes were lost
    /// to ring eviction).
    pub truncated: bool,
}

/// One persistent-PTY session: identity plus its raw-output replay ring.
///
/// Invariants (maintained by [`PersistentPtyHub::append_output`]):
/// `head` is the total bytes ever appended (absolute next offset),
/// `tail == head - buffer.len()` is the oldest retained offset, and
/// `buffer.len() <= PERSISTENT_REPLAY_CAPACITY_BYTES`.
#[derive(Debug, Clone)]
pub struct PersistentSession {
    /// Session id (`pty_persistent_...` when generated by the hub).
    pub id: String,
    /// OS pid once spawn wiring sets it; `None` in this slice.
    pub pid: Option<u32>,
    /// Command exactly as passed to `create` (empty means the default shell).
    pub cmd: Vec<String>,
    /// Working directory recorded at creation.
    pub cwd: PathBuf,
    /// Creation title, reported as the effective `title` in `Info`.
    pub title: String,
    /// Owning session id for `Info.sessionID` (`""` when created via
    /// [`PersistentPtyHub::create`], which takes no session id).
    pub session_id: String,
    /// Raw output replay ring, oldest byte first.
    pub buffer: std::collections::VecDeque<u8>,
    /// Absolute next write offset (total bytes ever appended).
    pub head: u64,
    /// Absolute oldest retained offset (`head - buffer.len()`).
    pub tail: u64,
    /// Opaque checkpoint string surfaced by `snapshot` (`None` until set).
    pub checkpoint: Option<String>,
    /// Recorded terminal columns (default 80).
    pub cols: u16,
    /// Recorded terminal rows (default 24).
    pub rows: u16,
    /// Creation time, unix epoch milliseconds.
    pub created_ms: u64,
    /// Current controller stream/attachment id, if any. Set by
    /// [`PersistentPtyHub::attach`] when no controller is set (or the
    /// same stream re-attaches); cleared by [`PersistentPtyHub::detach`]
    /// when the owning stream detaches (promoting no one — the next
    /// `attach` becomes controller). `None` at creation.
    pub controller: Option<String>,
}

impl PersistentSession {
    /// Project to the spec `PersistentPty.Info` shape
    /// (`docs/spec/openapi.json`): required fields `id`, `title`, `command`,
    /// `args`, `cwd`, `status`, `pid`, `sessionID`, `userTitle`,
    /// `foregroundProcess`, `size{cols,rows}`, `output{head,tail}`.
    /// `exitCode` is omitted (optional; only present when exited).
    /// `output` maps internal offsets back to upstream naming:
    /// `head` = oldest retained (`tail`), `tail` = next (`head`).
    #[must_use]
    pub fn info_value(&self) -> serde_json::Value {
        let (command, args) = match self.cmd.split_first() {
            Some((program, rest)) => (program.clone(), rest.to_vec()),
            None => (DEFAULT_SHELL.to_owned(), Vec::new()),
        };
        serde_json::json!({
            "id": self.id,
            "title": self.title,
            "command": command,
            "args": args,
            "cwd": self.cwd.to_string_lossy(),
            "status": "running",
            "pid": self.pid.unwrap_or(0),
            "sessionID": self.session_id,
            "userTitle": serde_json::Value::Null,
            "foregroundProcess": serde_json::Value::Null,
            "size": { "cols": self.cols, "rows": self.rows },
            "output": { "head": self.tail, "tail": self.head },
        })
    }
}

/// Registry of persistent-PTY sessions with replay rings, keyed by id.
/// Separate from [`PtyHub`] (different id scheme and offset conventions);
/// see the section docs above.
pub struct PersistentPtyHub {
    /// Live sessions by id.
    pub sessions: Mutex<HashMap<String, PersistentSession>>,
}

impl Default for PersistentPtyHub {
    fn default() -> Self {
        Self::new()
    }
}

impl PersistentPtyHub {
    /// An empty hub.
    #[must_use]
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Register a session for `cmd` in `cwd` under `title` and return its
    /// spec `PersistentPty.Info` value (extract the id from `info["id"]`).
    /// Spawns nothing in this slice; `sessionID` is reported as `""`.
    pub fn create(&self, cmd: Vec<String>, cwd: PathBuf, title: String) -> serde_json::Value {
        self.create_in_session("", cmd, cwd, title)
    }

    /// Like [`PersistentPtyHub::create`], recording the owning `session_id`
    /// for `Info.sessionID` (for the session-scoped create/list routes).
    pub fn create_in_session(&self, session_id: &str, cmd: Vec<String>, cwd: PathBuf, title: String) -> serde_json::Value {
        let size = TerminalSize::default();
        let mut sessions = lock(&self.sessions);
        loop {
            let id = crate::types::gen_id("pty_persistent");
            if sessions.contains_key(&id) {
                continue;
            }
            let session = PersistentSession {
                id: id.clone(),
                pid: None,
                cmd,
                cwd,
                title,
                session_id: session_id.to_owned(),
                buffer: std::collections::VecDeque::with_capacity(PERSISTENT_REPLAY_CAPACITY_BYTES.min(64 * 1024)),
                head: 0,
                tail: 0,
                checkpoint: None,
                cols: size.cols,
                rows: size.rows,
                created_ms: u64::try_from(crate::types::now_ms()).unwrap_or(0),
                controller: None,
            };
            let info = session.info_value();
            sessions.insert(id, session);
            return info;
        }
    }

    /// Append raw output bytes to a session's replay ring and return the
    /// new absolute next offset (internal `head`). Bytes beyond the 2 MiB
    /// capacity are evicted from the front, advancing `tail`. Returns
    /// `None` for an unknown id; appending empty bytes is a no-op that
    /// still returns the current head.
    pub fn append_output(&self, id: &str, bytes: &[u8]) -> Option<u64> {
        let mut sessions = lock(&self.sessions);
        let session = sessions.get_mut(id)?;
        session.buffer.extend(bytes.iter().copied());
        session.head += bytes.len() as u64;
        if session.buffer.len() > PERSISTENT_REPLAY_CAPACITY_BYTES {
            let excess = session.buffer.len() - PERSISTENT_REPLAY_CAPACITY_BYTES;
            session.buffer.drain(..excess);
        }
        session.tail = session.head.saturating_sub(session.buffer.len() as u64);
        Some(session.head)
    }

    /// Read retained output from absolute `offset`. Returns `None` for an
    /// unknown id or when `offset` is past the next write offset (daemon
    /// `read_from` errors there). When `offset` was evicted, the read is
    /// clamped to `tail` and flagged `truncated`.
    pub fn read_range(&self, id: &str, offset: u64) -> Option<PersistentReadRange> {
        let mut sessions = lock(&self.sessions);
        let session = sessions.get_mut(id)?;
        if offset > session.head {
            return None;
        }
        let available_offset = offset.max(session.tail);
        let start = (available_offset - session.tail) as usize;
        let bytes = session.buffer.make_contiguous()[start..].to_vec();
        Some(PersistentReadRange {
            bytes,
            requested_offset: offset,
            available_offset,
            end_offset: session.head,
            truncated: offset < session.tail,
        })
    }

    /// Spec `PersistentPty.Snapshot` value:
    /// `{info, text, checkpoint, cursor:{x:0,y:0}}`, where `text` is
    /// [`snapshot_text`] of the retained ring (lossy UTF-8, ANSI escape
    /// sequences stripped, carriage-return handling applied; see the
    /// snapshot-text section at the end of this file) and `checkpoint` is
    /// the stored checkpoint string (empty when none was set). `None` for
    /// an unknown id.
    ///
    /// This store is local-only: it serves sessions registered here
    /// (`create`/`import_state`). Route-layer persistent terminals live
    /// in [`PtyHub`]; their handlers read the hub handle directly, so
    /// no process-global bridge synthesizes snapshots here any more.
    #[must_use]
    pub fn snapshot(&self, id: &str) -> Option<serde_json::Value> {
        let sessions = lock(&self.sessions);
        sessions.get(id).map(|session| {
            let retained: Vec<u8> = session.buffer.iter().copied().collect();
            serde_json::json!({
                "info": session.info_value(),
                "text": snapshot_text(&retained),
                "checkpoint": session.checkpoint.clone().unwrap_or_default(),
                "cursor": { "x": 0, "y": 0 },
            })
        })
    }

    /// `PersistentPty.Info` for a session, or `None` for an unknown id.
    #[must_use]
    pub fn info(&self, id: &str) -> Option<serde_json::Value> {
        lock(&self.sessions).get(id).map(PersistentSession::info_value)
    }

    /// Record a terminal size for a session (record-only, no ioctl, as in
    /// [`PtyHub::resize`]). Returns `false` for an unknown id.
    pub fn resize(&self, id: &str, size: TerminalSize) -> bool {
        match lock(&self.sessions).get_mut(id) {
            Some(session) => {
                session.cols = size.cols;
                session.rows = size.rows;
                true
            }
            None => false,
        }
    }

    /// Store the checkpoint string surfaced by [`PersistentPtyHub::snapshot`].
    /// Returns `false` for an unknown id.
    pub fn set_checkpoint(&self, id: &str, checkpoint: String) -> bool {
        match lock(&self.sessions).get_mut(id) {
            Some(session) => {
                session.checkpoint = Some(checkpoint);
                true
            }
            None => false,
        }
    }

    /// Remove a session and drop its ring. No process is signalled in this
    /// slice (none is spawned); returns `false` for an unknown id.
    pub fn kill(&self, id: &str) -> bool {
        lock(&self.sessions).remove(id).is_some()
    }

    /// Alias for [`PersistentPtyHub::kill`] (the `remove` operation name).
    pub fn remove(&self, id: &str) -> bool {
        self.kill(id)
    }

    /// All sessions as `Info` values, sorted by id for deterministic
    /// listings.
    #[must_use]
    pub fn list(&self) -> Vec<serde_json::Value> {
        let sessions = lock(&self.sessions);
        let mut registered: Vec<&PersistentSession> = sessions.values().collect();
        registered.sort_by(|a, b| a.id.cmp(&b.id));
        registered.into_iter().map(PersistentSession::info_value).collect()
    }

    /// Number of registered sessions.
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.sessions).len()
    }

    /// Whether no sessions are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod persistent_tests {
    use super::*;

    fn persistent_cwd() -> PathBuf {
        std::env::temp_dir()
    }

    fn create_echo(hub: &PersistentPtyHub) -> String {
        let info = hub.create(
            vec!["/bin/bash".to_owned(), "-c".to_owned(), "echo hi".to_owned()],
            persistent_cwd(),
            "my title".to_owned(),
        );
        info["id"].as_str().expect("info id is a string").to_owned()
    }

    #[test]
    fn persistent_ring_eviction_advances_tail_and_clamps_reads() {
        let hub = PersistentPtyHub::new();
        let id = create_echo(&hub);

        assert_eq!(hub.append_output(&id, b"hello"), Some(5));
        let full = vec![b'x'; PERSISTENT_REPLAY_CAPACITY_BYTES];
        assert_eq!(hub.append_output(&id, &full), Some(5 + PERSISTENT_REPLAY_CAPACITY_BYTES as u64));

        // The 5 `hello` bytes were evicted: tail clamps a read from 0.
        let clamped = hub.read_range(&id, 0).expect("known id");
        assert_eq!(clamped.requested_offset, 0);
        assert_eq!(clamped.available_offset, 5);
        assert_eq!(clamped.end_offset, 5 + PERSISTENT_REPLAY_CAPACITY_BYTES as u64);
        assert!(clamped.truncated, "offset 0 was evicted");
        assert_eq!(clamped.bytes.len(), PERSISTENT_REPLAY_CAPACITY_BYTES);
        assert_eq!(clamped.bytes.first(), Some(&b'x'));
        assert_eq!(clamped.bytes.last(), Some(&b'x'));

        // One more byte evicts one more: tail advances by exactly one.
        assert_eq!(hub.append_output(&id, b"y"), Some(6 + PERSISTENT_REPLAY_CAPACITY_BYTES as u64));
        let after = hub.read_range(&id, 6).expect("known id");
        assert_eq!(after.available_offset, 6);
        assert!(!after.truncated, "reading exactly at tail is not truncated");
        assert_eq!(after.bytes.len(), PERSISTENT_REPLAY_CAPACITY_BYTES);
        assert_eq!(after.bytes.last(), Some(&b'y'));

        // Spec mapping: output.head is the oldest retained, output.tail the
        // monotonic next offset.
        let info = hub.info(&id).expect("known id");
        assert_eq!(info["output"]["head"], 6);
        assert_eq!(info["output"]["tail"], 6 + PERSISTENT_REPLAY_CAPACITY_BYTES as u64);
    }

    #[test]
    fn persistent_read_range_truncated_flag_and_bounds() {
        let hub = PersistentPtyHub::new();
        let id = create_echo(&hub);
        assert_eq!(hub.append_output(&id, b"0123456789"), Some(10));

        let from_start = hub.read_range(&id, 0).expect("known id");
        assert!(!from_start.truncated);
        assert_eq!(from_start.available_offset, 0);
        assert_eq!(from_start.end_offset, 10);
        assert_eq!(from_start.bytes, b"0123456789".to_vec());

        let from_middle = hub.read_range(&id, 4).expect("known id");
        assert!(!from_middle.truncated);
        assert_eq!(from_middle.requested_offset, 4);
        assert_eq!(from_middle.available_offset, 4);
        assert_eq!(from_middle.bytes, b"456789".to_vec());

        let at_end = hub.read_range(&id, 10).expect("known id");
        assert!(!at_end.truncated);
        assert!(at_end.bytes.is_empty());

        assert!(
            hub.read_range(&id, 11).is_none(),
            "offset past the next write offset is an error (None)"
        );
        assert!(hub.read_range("pty_persistent_missing", 0).is_none());
        assert_eq!(hub.append_output("pty_persistent_missing", b"x"), None);
    }

    #[test]
    fn persistent_snapshot_shape_and_info_fields() {
        let hub = PersistentPtyHub::new();
        let id = create_echo(&hub);
        // 13 bytes; the 0xff exercises the lossy text rendering.
        assert_eq!(hub.append_output(&id, b"hello \xff world"), Some(13));

        let snapshot = hub.snapshot(&id).expect("known id");
        let object = snapshot.as_object().expect("snapshot is an object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["checkpoint", "cursor", "info", "text"]);
        assert_eq!(snapshot["text"], "hello \u{fffd} world");
        assert_eq!(snapshot["checkpoint"], "", "no checkpoint set yet");
        assert_eq!(snapshot["cursor"], serde_json::json!({ "x": 0, "y": 0 }));

        let info = &snapshot["info"];
        let info_object = info.as_object().expect("info is an object");
        let expected = [
            "id",
            "title",
            "command",
            "args",
            "cwd",
            "status",
            "pid",
            "sessionID",
            "userTitle",
            "foregroundProcess",
            "size",
            "output",
        ];
        for field in expected {
            assert!(info_object.contains_key(field), "info missing {field}");
        }
        assert_eq!(info_object.len(), expected.len(), "exitCode omitted");
        assert_eq!(info["id"], id);
        assert_eq!(info["title"], "my title");
        assert_eq!(info["command"], "/bin/bash");
        assert_eq!(info["args"], serde_json::json!(["-c", "echo hi"]));
        assert_eq!(info["status"], "running");
        assert_eq!(info["pid"], 0, "no spawn in this slice");
        assert_eq!(info["sessionID"], "");
        assert!(info["userTitle"].is_null());
        assert!(info["foregroundProcess"].is_null());
        assert_eq!(info["size"], serde_json::json!({ "cols": 80, "rows": 24 }));
        assert_eq!(info["output"], serde_json::json!({ "head": 0, "tail": 13 }));

        // resize is recorded and reflected in later snapshots.
        assert!(!hub.resize("pty_persistent_missing", TerminalSize::new(120, 40)));
        assert!(hub.resize(&id, TerminalSize::new(120, 40)));
        let resized = hub.snapshot(&id).expect("known id");
        assert_eq!(resized["info"]["size"], serde_json::json!({ "cols": 120, "rows": 40 }));

        // checkpoint set/get round-trip through snapshot.
        assert!(hub.set_checkpoint(&id, "abc".to_owned()));
        assert_eq!(hub.snapshot(&id).expect("known id")["checkpoint"], "abc");

        // list is sorted by id; kill/remove drop the session exactly once.
        let other = create_echo(&hub);
        let listed: Vec<String> = hub
            .list()
            .iter()
            .map(|entry| entry["id"].as_str().expect("id").to_owned())
            .collect();
        let mut sorted = listed.clone();
        sorted.sort();
        assert_eq!(listed, sorted);
        assert_eq!(listed.len(), 2);

        assert!(hub.remove(&id));
        assert!(hub.snapshot(&id).is_none());
        assert!(!hub.remove(&id), "second remove finds nothing");
        assert!(hub.kill(&other));
        assert!(hub.is_empty());
    }
}

// ---------------------------------------------------------------------------
// Persistent PTY attach/detach (R7 slice): single-controller bookkeeping
// plus replay on (re)attach.
//
// Model (deliberately simpler than upstream shared control, see
// `docs/r5-persistent-pty-notes.md` §3.1): one controller per session,
// no takeover, no subscriber registry, no generation counter. The first
// stream to attach while no controller is set becomes controller; a
// later attach by a different stream is an observer attach (it still
// receives replay, and `AttachState.controller` reports the incumbent).
// Detaching the controller clears it and promotes no one: whichever
// stream attaches next becomes controller. Detaching a non-controller
// (or an unknown session/stream) changes nothing.

/// Result of [`PersistentPtyHub::attach`]: who controls the session
/// after the attach, plus the replay bytes from the requested offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachState {
    /// Controller stream id after this attach (`Some` when a controller
    /// is set — the attaching stream if it just became controller, the
    /// incumbent otherwise).
    pub controller: Option<String>,
    /// Retained replay bytes in `[max(offset, tail), head)`, as returned
    /// by [`PersistentPtyHub::read_range`] for the requested offset.
    pub replay: Vec<u8>,
    /// `true` when the requested offset was already evicted from the
    /// ring (`offset < tail`); `replay` is then clamped to `tail`.
    pub truncated: bool,
}

impl PersistentPtyHub {
    /// Attach `stream_id` to session `id`, replaying retained output
    /// from absolute `offset`.
    ///
    /// If no controller is set, or the set controller is `stream_id`
    /// itself, `stream_id` becomes (or stays) controller; otherwise the
    /// incumbent controller is kept and the caller attaches as observer.
    /// Returns `None` for an unknown id or when `offset` is past the
    /// next write offset (same bounds as
    /// [`PersistentPtyHub::read_range`]); a failed attach does not
    /// change the controller.
    pub fn attach(&self, id: &str, stream_id: &str, offset: u64) -> Option<AttachState> {
        let mut sessions = lock(&self.sessions);
        let session = sessions.get_mut(id)?;
        if offset > session.head {
            return None;
        }
        // Same clamping as `read_range`, computed inline because the
        // sessions lock is already held (it is not reentrant).
        let available_offset = offset.max(session.tail);
        let start = (available_offset - session.tail) as usize;
        let replay = session.buffer.make_contiguous()[start..].to_vec();
        let truncated = offset < session.tail;
        if session.controller.is_none() || session.controller.as_deref() == Some(stream_id) {
            session.controller = Some(stream_id.to_owned());
        }
        Some(AttachState {
            controller: session.controller.clone(),
            replay,
            truncated,
        })
    }

    /// Detach `stream_id` from session `id`. Clears the controller only
    /// when `stream_id` owns it, promoting no one (the next
    /// [`PersistentPtyHub::attach`] becomes controller). Returns `true`
    /// only when the controller was cleared; unknown ids and
    /// non-controller streams return `false` and change nothing.
    pub fn detach(&self, id: &str, stream_id: &str) -> bool {
        let mut sessions = lock(&self.sessions);
        match sessions.get_mut(id) {
            Some(session) if session.controller.as_deref() == Some(stream_id) => {
                session.controller = None;
                true
            }
            _ => false,
        }
    }

    /// Whether `stream_id` is the current controller of session `id`.
    /// `false` for unknown ids and when no controller is set.
    #[must_use]
    pub fn is_controller(&self, id: &str, stream_id: &str) -> bool {
        let sessions = lock(&self.sessions);
        match sessions.get(id) {
            Some(session) => session.controller.as_deref() == Some(stream_id),
            None => false,
        }
    }

    /// Replay output from absolute `offset` as WebSocket-ready frames:
    /// `Some(vec![(is_binary, bytes)])` holding the whole retained
    /// range in one frame (mirroring upstream's single replay blob),
    /// where `is_binary` is `true` when `bytes` is not valid UTF-8
    /// (the same text/binary choice as `output_frame`). An empty range
    /// yields `Some(vec![])`. Returns `None` for an unknown id or an
    /// `offset` past the next write offset (see
    /// [`PersistentPtyHub::read_range`]); evicted offsets are clamped
    /// to `tail` exactly as `read_range` does.
    pub fn replay_frames(&self, id: &str, offset: u64) -> Option<Vec<(bool, Vec<u8>)>> {
        let range = self.read_range(id, offset)?;
        if range.bytes.is_empty() {
            return Some(Vec::new());
        }
        let is_binary = std::str::from_utf8(&range.bytes).is_err();
        Some(vec![(is_binary, range.bytes)])
    }
}

#[cfg(test)]
mod attach_tests {
    use super::*;

    fn attach_cwd() -> PathBuf {
        std::env::temp_dir()
    }

    fn hub_with_output(bytes: &[u8]) -> (PersistentPtyHub, String) {
        let hub = PersistentPtyHub::new();
        let info = hub.create(
            vec!["/bin/bash".to_owned(), "-c".to_owned(), "echo hi".to_owned()],
            attach_cwd(),
            "attach test".to_owned(),
        );
        let id = info["id"].as_str().expect("info id is a string").to_owned();
        assert_eq!(hub.append_output(&id, bytes), Some(bytes.len() as u64));
        (hub, id)
    }

    #[test]
    fn attach_first_stream_becomes_controller_and_replays_from_offset() {
        let (hub, id) = hub_with_output(b"0123456789");

        let state = hub.attach(&id, "stream-1", 4).expect("known id, in-range offset");
        assert_eq!(state.controller.as_deref(), Some("stream-1"));
        assert_eq!(state.replay, b"456789".to_vec());
        assert!(!state.truncated);
        assert!(hub.is_controller(&id, "stream-1"));
        assert!(!hub.is_controller(&id, "stream-2"));

        // Re-attach by the same stream at the end: stays controller,
        // replay is empty.
        let at_end = hub.attach(&id, "stream-1", 10).expect("offset at head is in range");
        assert_eq!(at_end.controller.as_deref(), Some("stream-1"));
        assert!(at_end.replay.is_empty());
        assert!(!at_end.truncated);
    }

    #[test]
    fn attach_unknown_id_or_past_end_offset_fails_without_setting_controller() {
        let (hub, id) = hub_with_output(b"abc");

        assert!(hub.attach("pty_persistent_missing", "stream-1", 0).is_none());
        assert!(hub.attach(&id, "stream-1", 4).is_none(), "offset past head (3) fails");
        assert!(!hub.is_controller(&id, "stream-1"), "a failed attach must not become controller");
        assert!(!hub.is_controller("pty_persistent_missing", "stream-1"));
    }

    #[test]
    fn attach_replay_truncated_when_offset_evicted() {
        let (hub, id) = hub_with_output(b"hello");
        let full = vec![b'x'; PERSISTENT_REPLAY_CAPACITY_BYTES];
        assert_eq!(hub.append_output(&id, &full), Some(5 + PERSISTENT_REPLAY_CAPACITY_BYTES as u64));

        let state = hub.attach(&id, "stream-1", 0).expect("known id");
        assert_eq!(state.controller.as_deref(), Some("stream-1"));
        assert!(state.truncated, "offset 0 was evicted by the 2 MiB fill");
        assert_eq!(state.replay.len(), PERSISTENT_REPLAY_CAPACITY_BYTES);
        assert_eq!(state.replay.first(), Some(&b'x'));
    }

    #[test]
    fn detach_non_controller_is_noop_and_owner_detach_clears() {
        let (hub, id) = hub_with_output(b"data");
        let first = hub.attach(&id, "stream-1", 0).expect("known id");
        assert_eq!(first.controller.as_deref(), Some("stream-1"));

        // A second stream attaches as observer: replay still delivered,
        // controller stays with the first stream.
        let second = hub.attach(&id, "stream-2", 0).expect("known id");
        assert_eq!(second.controller.as_deref(), Some("stream-1"));
        assert_eq!(second.replay, b"data".to_vec());
        assert!(hub.is_controller(&id, "stream-1"));
        assert!(!hub.is_controller(&id, "stream-2"));

        // Non-owner detach: no-op.
        assert!(!hub.detach(&id, "stream-2"), "only the owner can clear control");
        assert!(hub.is_controller(&id, "stream-1"));

        // Unknown session / repeated detach: no-op.
        assert!(!hub.detach("pty_persistent_missing", "stream-1"));
        assert_eq!(hub.detach(&id, "stream-1"), true, "owner detach clears");
        assert!(!hub.is_controller(&id, "stream-1"));
        assert!(!hub.detach(&id, "stream-1"), "second detach finds no controller");
        assert!(!hub.is_controller(&id, "stream-2"), "detach promotes no one");
    }

    #[test]
    fn promotion_after_detach_second_attach_becomes_controller() {
        let (hub, id) = hub_with_output(b"0123");

        let first = hub.attach(&id, "stream-1", 0).expect("known id");
        assert_eq!(first.controller.as_deref(), Some("stream-1"));

        let observer = hub.attach(&id, "stream-2", 0).expect("known id");
        assert_eq!(observer.controller.as_deref(), Some("stream-1"), "observer while stream-1 holds");
        assert!(!hub.is_controller(&id, "stream-2"));

        assert!(hub.detach(&id, "stream-1"), "owner detach clears control, promotes none");

        // The second stream's next attach now becomes controller.
        let promoted = hub.attach(&id, "stream-2", 2).expect("known id");
        assert_eq!(promoted.controller.as_deref(), Some("stream-2"));
        assert_eq!(promoted.replay, b"23".to_vec());
        assert!(!promoted.truncated);
        assert!(hub.is_controller(&id, "stream-2"));
        assert!(!hub.is_controller(&id, "stream-1"));
    }

    #[test]
    fn replay_frames_text_binary_empty_and_missing() {
        let (hub, id) = hub_with_output(b"hello \xff world");

        // One frame for the whole range; is_binary iff not valid UTF-8.
        assert_eq!(
            hub.replay_frames(&id, 0),
            Some(vec![(true, b"hello \xff world".to_vec())]),
            "range containing 0xff is a single binary frame"
        );
        assert_eq!(
            hub.replay_frames(&id, 6),
            Some(vec![(true, b"\xff world".to_vec())]),
            "range starting at the invalid byte is binary"
        );
        assert_eq!(
            hub.replay_frames(&id, 8),
            Some(vec![(false, b"world".to_vec())]),
            "valid UTF-8 range is a text frame"
        );
        assert_eq!(hub.replay_frames(&id, 13), Some(Vec::new()), "empty range, no frames");
        assert!(hub.replay_frames(&id, 14).is_none(), "offset past head fails");
        assert!(hub.replay_frames("pty_persistent_missing", 0).is_none());
    }
}

// ---------------------------------------------------------------------------
// Real-PTY child spawn (R9 slice): preferred util-linux `script` path.
//
// [`spawn_terminal`] upgrades the stdio shell above when a util-linux
// `script` binary is found on `PATH`: `script -qec <inner> /dev/null`
// allocates a real pseudo-terminal for the command (all three stdio fds
// are the pty slave), so the child gets line discipline, job-control
// signals from control bytes, and `isatty() == true`, while this process
// still holds ordinary pipes to `script`'s stdin/stdout. Child stdout
// and stderr are merged by the pty and arrive on `script`'s stdout;
// `script`'s own stderr pipe carries only `script` diagnostics.
//
// Window size: `script` copies the winsize from its own stdio, which is
// pipes here, so the fresh pty starts at 0x0 (verified: `stty size`
// prints `0 0`). [`script_command`] therefore prefixes the command run
// inside `script` with `stty cols <cols> rows <rows>; exec <cmd>`, which
// performs `TIOCSWINSZ` on the slave before `exec`. A zero dimension is
// replaced by the [`TerminalSize`] default (80x24).
//
// Limitations (script path):
//
// - No resize after spawn: this process holds no fd for the pty slave,
//   so there is nothing to `TIOCSWINSZ` later. A later resize is only
//   recorded (see [`PtyHub::resize`] / [`PersistentPtyHub::resize`] /
//   [`parse_resize`]) and the running program never sees it. True
//   post-spawn resize needs a directly opened pty (`openpty`/`forkpty`).
// - The argv is joined into one string for `script`'s shell with POSIX
//   single-quoting ([`shell_quote`]). `exec` means shell builtins,
//   aliases and functions are unavailable (PATH lookup applies), and a
//   missing program surfaces as that shell's error output / exit 127
//   rather than a spawn `Err`.
// - Only the presence of a `script` binary on `PATH` is checked, not
//   its flavour: the `-qec ... /dev/null` form is util-linux syntax
//   (BSD/macOS `script` differs). If spawning `script` itself fails,
//   [`spawn_terminal`] falls back to stdio pipes and reports
//   `is_real_pty == false`.
// - Killing the returned child signals `script`, not a process group;
//   grandchildren of the command can survive as orphans, as with the
//   stdio paths above.
//
// This primitive is wired into `ws_handler` (fresh per-connection
// child). Persistent hub children (`PtyHub::create_with_id`) use
// captured stdio pipes instead: a `script` hub child orphaned by
// server death never sees stdin EOF on its pty master and inherits
// ancestor fds (observed holding a harness flock indefinitely).
// When `script` is absent the
// behaviour is exactly the existing stdio fallback ([`spawn_child`]
// with captured output): separate piped stdout/stderr, `isatty() ==
// false`, no line discipline, and cols/rows recorded nowhere in the
// child (they are dropped on this path).

/// A child spawned by [`spawn_terminal`]: the direct `Child` (the
/// `script` process on the real-PTY path, the command itself on the
/// stdio fallback) plus whether it drives the command through a real
/// pseudo-terminal. Stdio is piped on both paths, so the caller drains
/// `child.stdout` (the merged terminal stream on the PTY path) and
/// writes `child.stdin` exactly as with `spawn_child`.
#[derive(Debug)]
pub struct TerminalChild {
    /// Direct child process. On the `script` path this is `script`
    /// itself; the command runs as its child on the pty slave.
    pub child: Child,
    /// `true` when the command runs on a real PTY slave allocated by
    /// util-linux `script`; `false` for the stdio-pipe fallback.
    #[allow(dead_code)]
    pub is_real_pty: bool,
}

/// Alias matching the `ChildProcess` name used for this return type in
/// the R9 task description.
#[allow(dead_code)]
pub type ChildProcess = TerminalChild;

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.is_file() && path.metadata().is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn find_on_path_in(program: &str, path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    if program.contains('/') {
        let candidate = Path::new(program);
        return is_executable_file(candidate).then_some(candidate.to_path_buf());
    }
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Resolve `program` against this process's `PATH` (the first
/// executable file wins). A program containing `/` is checked as a
/// path directly, bypassing `PATH`. Returns `None` when `PATH` is unset
/// or no executable candidate exists. Unix `PATH` semantics: the
/// executable bit is required.
#[must_use]
pub fn find_on_path(program: &str) -> Option<PathBuf> {
    find_on_path_in(program, std::env::var_os("PATH").as_deref())
}

/// Quote one argv element for the POSIX shell that `script -c` runs the
/// command under. Safe characters (`[A-Za-z0-9_+.,/:=-]`) stay bare;
/// embedded single quotes use the `'\''` close-escape-reopen idiom and
/// the empty string becomes `''`.
fn shell_quote(arg: &str) -> String {
    let bare = !arg.is_empty()
        && arg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/' | b':' | b'+' | b'='));
    if bare {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// Inner command run inside `script`'s shell: set the pty winsize with
/// `stty` (0 dimensions fall back to the [`TerminalSize`] defaults),
/// then `exec` the argv joined with [`shell_quote`].
fn script_command(program: &str, args: &[String], cols: u16, rows: u16) -> String {
    let default = TerminalSize::default();
    let cols = if cols == 0 { default.cols } else { cols };
    let rows = if rows == 0 { default.rows } else { rows };
    let mut joined = shell_quote(program);
    for arg in args {
        joined.push(' ');
        joined.push_str(&shell_quote(arg));
    }
    format!("stty cols {cols} rows {rows}; exec {joined}")
}

/// Spawn `cmd` (empty = [`DEFAULT_SHELL`]) in `cwd` for terminal use.
///
/// Preferred path: when util-linux `script` is found on `PATH`
/// ([`find_on_path`]), spawn `script -qec <inner> /dev/null` with piped
/// stdin/stdout/stderr, where `<inner>` is
/// `stty cols <cols> rows <rows>; exec <joined cmd>` (see
/// `script_command`). The command then runs on a real PTY slave
/// (`isatty() == true`, line discipline active) whose initial size is
/// the requested cols/rows; the returned child is `script` itself and
/// `is_real_pty` is `true`. If spawning `script` fails, this falls
/// through to the stdio path below.
///
/// Fallback path (no `script`, or `script` spawn failure): spawn the
/// command directly with piped stdin/stdout/stderr — exactly
/// `spawn_child` with captured output — and report
/// `is_real_pty == false`. Cols/rows have no effect on this path.
///
/// Errors are returned as `String` (this slice's spawn API keeps the
/// existing `io::Error` details in the message). Note the asymmetry:
/// on the fallback path a missing program is an `Err` here, while on
/// the PTY path it is the inner shell's exit-127 output.
pub fn spawn_terminal(cmd: &[String], cwd: &Path, cols: u16, rows: u16) -> Result<TerminalChild, String> {
    let (program, args) = command_parts(cmd);
    if let Some(script) = find_on_path("script") {
        let inner = script_command(&program, &args, cols, rows);
        let spawned = Command::new(&script)
            .args(["-qec", inner.as_str(), "/dev/null"])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        match spawned {
            Ok(child) => {
                return Ok(TerminalChild { child, is_real_pty: true });
            }
            Err(err) => {
                tracing::warn!(
                    "pty_ws: failed to spawn script {} for {cmd:?} in {}: {err}; falling back to stdio",
                    script.display(),
                    cwd.display()
                );
            }
        }
    }
    match spawn_child(cmd, cwd, true) {
        Ok(child) => Ok(TerminalChild { child, is_real_pty: false }),
        Err(err) => Err(format!("spawn_terminal: failed to spawn {cmd:?} in {}: {err}", cwd.display())),
    }
}

#[cfg(test)]
mod spawn_terminal_tests {
    use super::*;
    use std::ffi::OsStr;

    fn terminal_cwd() -> PathBuf {
        std::env::temp_dir()
    }

    /// Close stdin, drain stdout to EOF and reap. Asserts the child
    /// exited successfully; returns `(is_real_pty, lossy stdout)`.
    fn collect_output(mut term: TerminalChild) -> (bool, String) {
        drop(term.child.stdin.take());
        let mut stdout = term.child.stdout.take().expect("stdout is piped");
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).expect("read child stdout");
        let status = term.child.wait().expect("wait for child");
        assert!(status.success(), "child exited with {status}");
        (term.is_real_pty, String::from_utf8_lossy(&out).into_owned())
    }

    #[test]
    fn spawn_terminal_echo_hello_and_flag_matches_script_presence() {
        let script_present = find_on_path("script").is_some();
        let term = spawn_terminal(&["echo".to_owned(), "hello".to_owned()], &terminal_cwd(), 120, 40).expect("spawn echo");
        let (is_real_pty, output) = collect_output(term);
        assert_eq!(
            is_real_pty, script_present,
            "is_real_pty must match script presence on PATH (present: {script_present})"
        );
        assert!(output.contains("hello"), "output contains hello: {output:?}");
        if is_real_pty {
            assert!(output.contains("hello\r\n"), "real PTY applies ONLCR (\\n -> \\r\\n): {output:?}");
        }
    }

    #[test]
    fn spawn_terminal_script_sets_winsize_before_exec() {
        if find_on_path("script").is_none() {
            return;
        }
        let term = spawn_terminal(&["stty".to_owned(), "size".to_owned()], &terminal_cwd(), 123, 37).expect("spawn stty size");
        let (is_real_pty, output) = collect_output(term);
        assert!(is_real_pty, "script path must report a real PTY");
        assert!(
            output.contains("37 123"),
            "stty size reports <rows> <cols> set by the stty prefix: {output:?}"
        );
    }

    #[test]
    fn spawn_terminal_empty_cmd_spawns_default_shell() {
        let script_present = find_on_path("script").is_some();
        let mut term = spawn_terminal(&[], &terminal_cwd(), 80, 24).expect("spawn default shell");
        assert_eq!(term.is_real_pty, script_present);
        // An interactive default shell may ignore stdin EOF when `script`
        // owns the PTY (CI util-linux builds do), so never block reading it
        // to EOF: reap explicitly. Spawn success is the behaviour under test.
        drop(term.child.stdin.take());
        let _ = term.child.kill();
        let _ = term.child.wait();
    }

    #[test]
    fn script_command_sets_size_execs_and_quotes_args() {
        let cmd = script_command("/bin/echo", &["a b".to_owned(), "it's".to_owned(), String::new()], 120, 40);
        assert!(
            cmd.starts_with("stty cols 120 rows 40; exec /bin/echo"),
            "size prefix then exec: {cmd}"
        );
        assert!(cmd.contains("'a b'"), "space arg single-quoted: {cmd}");
        assert!(cmd.contains(r"'it'\''s'"), "embedded quote escaped: {cmd}");
        assert!(cmd.ends_with(" ''"), "empty arg quoted: {cmd}");

        let zero = script_command("/bin/echo", &[], 0, 0);
        assert!(
            zero.starts_with("stty cols 80 rows 24; exec /bin/echo"),
            "zero dimensions fall back to 80x24: {zero}"
        );
    }

    #[test]
    fn find_on_path_uses_path_dirs_and_slash_exec_paths() {
        assert_eq!(find_on_path_in("script", Some(OsStr::new("/nonexistent-pty-ws-dir"))), None);
        assert_eq!(find_on_path_in("echo", None), None, "unset PATH finds nothing bare");
        assert!(find_on_path_in("/bin/echo", None).is_some(), "slash path bypasses PATH");
        assert_eq!(find_on_path_in("/nonexistent/pty-ws-echo", None), None);

        if let Some(script) = find_on_path("script") {
            assert_eq!(script.file_name().and_then(|name| name.to_str()), Some("script"));
            assert!(is_executable_file(&script), "found script is executable: {script:?}");
        }
        assert!(find_on_path("opencode-rust-no-such-program-pty-ws").is_none());
    }
}

// ---------------------------------------------------------------------------
// Snapshot plain-text projection (R10 slice): ANSI stripping + CR handling.
//
// Pure helpers over replay bytes — no I/O, no hub state — so output
// captured from a real PTY ([`spawn_terminal`], whose merged stream carries
// colour/cursor escapes, echo, and ONLCR `\r\n`) can be rendered as the
// plain `text` of a snapshot without a terminal emulator.
// [`PersistentPtyHub::snapshot`] is wired to [`snapshot_text`] over the
// retained ring.
//
// Honesty caveat: `PersistentPtyHub` itself spawns nothing, so a pure
// persistent-store session (create/import without a hub child) has an
// empty ring until output is fed via `append_output` / import.
// Hub-spawned children via `PtyHub` are captured from spawn. These
// helpers only project bytes already in the ring; they invent no output.
//
// Deliberate simplifications vs upstream's ghostty plain-text dump:
//
// - Escape sequences are *removed*, not interpreted: cursor addressing,
//   erase, scrolling, and alternate-screen sequences have no effect on
//   the projected lines, so full-screen programs will not render as
//   their screen looked. Line-oriented output (`echo`, `seq`, prompts,
//   progress lines) projects faithfully.
// - Backspace pops the previous character (see [`ansi_strip`]); carriage
//   return rewinds to column 0 of the current line so following text
//   overwrites it, and `\r\n` collapses to `\n` (see [`snapshot_text`]).
// - Tab counts as one column and wide (CJK) characters as one character
//   for overwrite purposes; no width/grid emulation is attempted.
// - A replay ring evicted mid-sequence can begin with the tail of an
//   escape sequence or a split UTF-8 scalar; the former passes through
//   as ordinary characters (no emulator state exists to resume it) and
//   the latter surfaces as U+FFFD via the lossy conversion.

/// Strip ANSI/ECMA-48 escape sequences from `s`, leaving plain text.
///
/// Removed: CSI sequences (`ESC [` + parameter bytes `0x30..=0x3F` +
/// intermediate bytes `0x20..=0x2F` + one final byte `0x40..=0x7E`, e.g.
/// `\x1b[31m`, `\x1b[1;2H`, `\x1b[?25l`); OSC and the other string
/// sequences (`ESC ]`, `ESC P`, `ESC X`, `ESC ^`, `ESC _` … terminated
/// by BEL or by ST `ESC \`); `nF` sequences (`ESC` + intermediates
/// `0x20..=0x2F` + final `0x30..=0x7E`, e.g. charset selection
/// `\x1b(B`); and any other `ESC` plus the single following character
/// (e.g. `\x1bc` reset, a stray `ESC \`).
///
/// Also applied: backspace (`0x08`) pops the last output character (a
/// no-op when the output is empty); C0 controls other than `\t`, `\n`,
/// `\r` (kept, for [`snapshot_text`] to handle), DEL, and C1 controls
/// are dropped.
///
/// An unterminated sequence at end of input is dropped. A malformed CSI
/// (no final byte where one was expected) is aborted before the
/// offending character, which is then processed as ordinary input.
#[must_use]
pub fn ansi_strip(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    i += 1;
                    while i < bytes.len() && (0x30..=0x3f).contains(&bytes[i]) {
                        i += 1;
                    }
                    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                }
                b']' | b'P' | b'X' | b'^' | b'_' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b {
                            // ST (`ESC \`) terminates the string; any
                            // other ESC aborts it and is reprocessed as
                            // a fresh escape by the outer loop.
                            if i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                                i += 2;
                            }
                            break;
                        }
                        i += 1;
                    }
                }
                0x20..=0x2f => {
                    // nF sequence: intermediates, then one final char.
                    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() && (0x30..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                }
                _ => {
                    // Fe/Fs two-character sequence, or ESC followed by a
                    // non-ASCII character: swallow exactly one character.
                    if let Some(ch) = s[i..].chars().next() {
                        i += ch.len_utf8();
                    }
                }
            }
            continue;
        }
        if byte == 0x08 {
            out.pop();
            i += 1;
            continue;
        }
        if byte < 0x20 || byte == 0x7f {
            if matches!(byte, b'\t' | b'\n' | b'\r') {
                out.push(byte as char);
            }
            i += 1;
            continue;
        }
        let Some(ch) = s[i..].chars().next() else {
            break;
        };
        if !ch.is_control() {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out
}

/// Project raw replay bytes to snapshot plain text: lossy UTF-8, then
/// [`ansi_strip`], then carriage-return handling.
///
/// `\r\n` (the PTY's ONLCR line ending) collapses to `\n`. A lone `\r`
/// rewinds the cursor to column 0 of the current line, so text after it
/// overwrites the line from its start — `10%\r100%\r\n` projects to
/// `100%\n`, and `abcdef\rxy\n` to `xycdef\n` (characters past the
/// overwritten prefix survive, as on a real screen). A trailing lone
/// `\r` has no following text to overwrite with and disappears. An
/// empty replay projects to `""`.
#[must_use]
pub fn snapshot_text(replay: &[u8]) -> String {
    let stripped = ansi_strip(&String::from_utf8_lossy(replay));
    let mut lines: Vec<String> = Vec::new();
    let mut current: Vec<char> = Vec::new();
    let mut col: usize = 0;
    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => {
                lines.push(current.drain(..).collect());
                col = 0;
            }
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    col = 0;
                }
            }
            _ => {
                if col < current.len() {
                    current[col] = ch;
                } else {
                    current.push(ch);
                }
                col += 1;
            }
        }
    }
    lines.push(current.into_iter().collect());
    lines.join("\n")
}

impl PersistentPtyHub {
    /// Terminal snapshot for a session: the [`PersistentPtyHub::snapshot`]
    /// value, whose `text` is [`snapshot_text`] over the retained replay
    /// ring buffer (ANSI stripped, CR handled). `None` for an unknown id.
    /// Named alias for callers that think in terms of the terminal
    /// projection rather than the spec `Snapshot` shape.
    #[must_use]
    pub fn snapshot_terminal(&self, id: &str) -> Option<serde_json::Value> {
        self.snapshot(id)
    }
}

#[cfg(test)]
mod snapshot_text_tests {
    use super::*;

    #[test]
    fn ansi_strip_removes_csi_color_cursor_and_private_sequences() {
        assert_eq!(
            ansi_strip("\x1b[31mred\x1b[0m plain \x1b[1;2H\x1b[2K\x1b[?25l\x1b[?25hdone"),
            "red plain done"
        );
        assert_eq!(ansi_strip("\x1b[m\x1b[H\x1b[2Jx"), "x", "bare-final CSI forms");
    }

    #[test]
    fn ansi_strip_removes_osc_bel_and_st_terminated_strings() {
        // Title OSC ended by BEL, hyperlink OSC ended by ST (ESC \).
        assert_eq!(
            ansi_strip("\x1b]2;my title\x07hello\x1b]8;;http://example.test\x1b\\world\x1b]0;t\x07!"),
            "helloworld!"
        );
        // DCS string sequence, also ST-terminated.
        assert_eq!(ansi_strip("a\x1bPz$rgdata\x1b\\b"), "ab");
    }

    #[test]
    fn ansi_strip_removes_other_escapes_and_drops_controls_but_keeps_whitespace() {
        // ESC c (reset), ESC ( B (charset), ESC # 8 (DECALN) all removed;
        // BEL/NUL/DEL dropped; tab and newline preserved; CR preserved
        // here (snapshot_text owns CR handling).
        assert_eq!(
            ansi_strip("\x1bcreset \x1b(Bascii \x1b#8box\x07\x00\x7fkeep\tme\nnext\r\n"),
            "reset ascii boxkeep\tme\nnext\r\n"
        );
    }

    #[test]
    fn ansi_strip_backspace_pops_last_character() {
        assert_eq!(ansi_strip("abc\x08\x08xy\x08\x08z"), "az");
        assert_eq!(ansi_strip("\x08\x08a"), "a", "leading backspace is a no-op");
        // Pop removes a whole multi-byte character, not one byte.
        assert_eq!(ansi_strip("héllo \u{2603}\x08!"), "héllo !");
    }

    #[test]
    fn ansi_strip_unterminated_and_malformed_sequences() {
        assert_eq!(ansi_strip("hello\x1b"), "hello");
        assert_eq!(ansi_strip("hello\x1b[31"), "hello", "unterminated CSI at EOF");
        assert_eq!(ansi_strip("hello\x1b]2;title"), "hello", "unterminated OSC at EOF");
        assert_eq!(
            ansi_strip("a\x1b[31\nb"),
            "a\nb",
            "malformed CSI aborts before the offending char, kept as input"
        );
        assert_eq!(ansi_strip(""), "");
        assert_eq!(ansi_strip("plain"), "plain");
    }

    #[test]
    fn snapshot_text_strips_echo_escapes_and_normalizes_crlf() {
        // Script-PTY echo shape: colour escapes plus ONLCR `\r\n`.
        let replay = b"\x1b[32mhello\x1b[0m\r\n\x1b[1mbold\x1b[0m world\r\n";
        assert_eq!(snapshot_text(replay), "hello\nbold world\n");
        assert_eq!(snapshot_text(b"plain\nlines\n"), "plain\nlines\n");
        assert_eq!(snapshot_text(b"\r\n"), "\n", "blank CRLF line");
        assert_eq!(snapshot_text(b""), "", "empty replay (uncaptured stdio hub)");
    }

    #[test]
    fn snapshot_text_cr_rewinds_and_overwrites_current_line() {
        assert_eq!(snapshot_text(b"10%\r20%\r100%\r\ndone\r\n"), "100%\ndone\n");
        assert_eq!(
            snapshot_text(b"abcdef\rxy\n"),
            "xycdef\n",
            "overwrite covers the prefix only; the tail survives"
        );
        assert_eq!(snapshot_text(b"abc\r"), "abc", "trailing lone CR overwrites nothing");
        assert_eq!(snapshot_text(b"abc\rdef"), "def");
    }

    #[test]
    fn snapshot_text_applies_backspace_and_lossy_utf8() {
        assert_eq!(snapshot_text(b"hi\x08!\r\n"), "h!\n");
        assert_eq!(snapshot_text(b"hello \xff world\r\n"), "hello \u{fffd} world\n");
        assert_eq!(snapshot_text(b"\x1b]2;title\x07echo \x1b[31mhi\x1b[0m\r\n"), "echo hi\n");
    }

    #[test]
    fn snapshot_terminal_and_snapshot_project_replay_ring_to_plain_text() {
        let hub = PersistentPtyHub::new();
        let info = hub.create(
            vec!["/bin/bash".to_owned(), "-c".to_owned(), "echo hi".to_owned()],
            std::env::temp_dir(),
            "snapshot text test".to_owned(),
        );
        let id = info["id"].as_str().expect("info id is a string").to_owned();

        assert_eq!(hub.snapshot_terminal(&id).expect("known id")["text"], "");
        let replay = b"\x1b[32m$ echo hi\x1b[0m\r\nhi\r\n";
        assert_eq!(hub.append_output(&id, replay), Some(replay.len() as u64));

        let terminal = hub.snapshot_terminal(&id).expect("known id");
        assert_eq!(terminal["text"], "$ echo hi\nhi\n");
        assert_eq!(terminal["text"], snapshot_text(replay));
        assert_eq!(
            hub.snapshot(&id).expect("known id")["text"],
            "$ echo hi\nhi\n",
            "snapshot() uses the same projection"
        );
        assert!(hub.snapshot_terminal("pty_persistent_missing").is_none());
    }
}

// ---------------------------------------------------------------------------
// Persistent-state export/import + client-MCP WebSocket (R12 slice).
//
// `export_state`/`import_state` snapshot every persistent session as one
// JSON row each (sorted by id) and recreate them in a fresh hub without
// spawning anything: the replay buffer is carried base64 (`buffer`), so
// `snapshot` text / offsets / checkpoint survive a restart exactly. Rows
// with a missing/empty/duplicate `id` or an undecodable `buffer` are
// skipped; unknown extra fields are ignored, and `sessionID` is accepted
// as an alias of `session_id` on import.
//
// The MCP half is a minimal JSON-RPC peer for the client-MCP WebSocket:
// `initialize` echoes the client's `protocolVersion` (default
// `2024-11-05`), `ping` answers `{}`, `tools/list` answers an empty tool
// list, `notifications/initialized` (and any notification / response /
// non-object input) gets no reply, and an unknown method carrying an
// `id` gets `-32601`.

/// Standard-alphabet base64 (padded), local to this module so the export
/// format does not depend on another module's encode helper.
fn pty_b64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let mut n: u32 = 0;
        for (i, b) in chunk.iter().enumerate() {
            n |= (*b as u32) << (16 - 8 * i);
        }
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// Inverse of [`pty_b64_encode`]: whitespace ignored, `=` padding optional
/// but trailing-only, urlsafe `-_` accepted alongside `+/`. `None` for a
/// lone trailing sextet (`len % 4 == 1`) or any non-alphabet byte.
fn pty_b64_decode(input: &str) -> Option<Vec<u8>> {
    let mut vals: Vec<u32> = Vec::with_capacity(input.len());
    let mut seen_pad = false;
    for &b in input.as_bytes() {
        match b {
            b'=' => seen_pad = true,
            b if b.is_ascii_whitespace() => {}
            b if !seen_pad => {
                let v = match b {
                    b'A'..=b'Z' => u32::from(b - b'A'),
                    b'a'..=b'z' => u32::from(b - b'a' + 26),
                    b'0'..=b'9' => u32::from(b - b'0' + 52),
                    b'+' | b'-' => 62,
                    b'/' | b'_' => 63,
                    _ => return None,
                };
                vals.push(v);
            }
            _ => return None,
        }
    }
    if vals.len() % 4 == 1 {
        return None;
    }
    let mut out: Vec<u8> = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for &v in chunk {
            n = (n << 6) | v;
        }
        n <<= 6 * (4 - chunk.len());
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

impl PersistentPtyHub {
    /// Export every session as one JSON row, sorted by id. Row fields:
    /// `id`, `session_id` (also aliased as `sessionID`), `cols`, `rows`,
    /// `title`, `checkpoint` (string or `null`), `buffer` (retained replay
    /// bytes, standard base64), plus `cmd`, `cwd`, `head`/`tail` (internal
    /// absolute offsets), `pid`, `created_ms`, and `controller` so an
    /// imported session's `info`/`snapshot` match the original.
    #[must_use]
    pub fn export_state(&self) -> Vec<serde_json::Value> {
        let sessions = lock(&self.sessions);
        let mut registered: Vec<&PersistentSession> = sessions.values().collect();
        registered.sort_by(|a, b| a.id.cmp(&b.id));
        registered
            .into_iter()
            .map(|session| {
                let buffer: Vec<u8> = session.buffer.iter().copied().collect();
                serde_json::json!({
                    "id": session.id,
                    "session_id": session.session_id,
                    "sessionID": session.session_id,
                    "cols": session.cols,
                    "rows": session.rows,
                    "title": session.title,
                    "checkpoint": session.checkpoint,
                    "buffer": pty_b64_encode(&buffer),
                    "cmd": session.cmd,
                    "cwd": session.cwd.to_string_lossy(),
                    "head": session.head,
                    "tail": session.tail,
                    "pid": session.pid,
                    "created_ms": session.created_ms,
                    "controller": session.controller,
                })
            })
            .collect()
    }

    /// Recreate sessions from [`PersistentPtyHub::export_state`] rows
    /// without spawning anything (imported sessions report `pid` from the
    /// row, `0` when absent/`null`). Buffer bytes are restored verbatim
    /// (front-truncated to the replay capacity if oversized) with
    /// `head` derived from the row's `head`/`tail` when consistent, else
    /// `tail + buffer.len()`, so `snapshot` text and offsets round-trip.
    /// Rows with a missing/empty/duplicate `id` or an undecodable
    /// `buffer` are skipped. Returns the number of sessions imported.
    pub fn import_state(&self, rows: &[serde_json::Value]) -> usize {
        let mut sessions = lock(&self.sessions);
        let mut imported = 0usize;
        for row in rows {
            let Some(id) = row.get("id").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            if sessions.contains_key(id) {
                continue;
            }
            let bytes: Vec<u8> = match row.get("buffer") {
                Some(value) if value.is_string() => match pty_b64_decode(value.as_str().unwrap_or_default()) {
                    Some(bytes) => bytes,
                    None => continue,
                },
                Some(value) if value.is_array() => value
                    .as_array()
                    .map(|items| items.iter().filter_map(|n| n.as_u64().and_then(|n| u8::try_from(n).ok())).collect())
                    .unwrap_or_default(),
                Some(_) => continue,
                None => Vec::new(),
            };
            let mut buffer = std::collections::VecDeque::from(bytes);
            if buffer.len() > PERSISTENT_REPLAY_CAPACITY_BYTES {
                let excess = buffer.len() - PERSISTENT_REPLAY_CAPACITY_BYTES;
                buffer.drain(..excess);
            }
            let len = buffer.len() as u64;
            let tail_raw = row.get("tail").and_then(serde_json::Value::as_u64).unwrap_or(0);
            let head = row
                .get("head")
                .and_then(serde_json::Value::as_u64)
                .filter(|head| *head >= len)
                .unwrap_or_else(|| tail_raw.saturating_add(len));
            let tail = head.saturating_sub(len);
            let default_size = TerminalSize::default();
            let cmd = row
                .get("cmd")
                .and_then(serde_json::Value::as_array)
                .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            let session = PersistentSession {
                id: id.to_owned(),
                pid: row
                    .get("pid")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|pid| u32::try_from(pid).ok()),
                cmd,
                cwd: row
                    .get("cwd")
                    .and_then(serde_json::Value::as_str)
                    .map(PathBuf::from)
                    .unwrap_or_default(),
                title: row.get("title").and_then(serde_json::Value::as_str).unwrap_or_default().to_owned(),
                session_id: row
                    .get("session_id")
                    .or_else(|| row.get("sessionID"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                buffer,
                head,
                tail,
                checkpoint: row.get("checkpoint").and_then(serde_json::Value::as_str).map(str::to_owned),
                cols: row.get("cols").and_then(json_dim).unwrap_or(default_size.cols),
                rows: row.get("rows").and_then(json_dim).unwrap_or(default_size.rows),
                created_ms: row.get("created_ms").and_then(serde_json::Value::as_u64).unwrap_or(0),
                controller: row.get("controller").and_then(serde_json::Value::as_str).map(str::to_owned),
            };
            sessions.insert(id.to_owned(), session);
            imported += 1;
        }
        imported
    }
}

/// Pure JSON-RPC reply for one client-MCP request value, or `None` when
/// no reply is owed (notifications, responses, non-objects, missing
/// method). The response `id` echoes the request `id` verbatim (string
/// or number; `null` when absent on a recognised method).
#[must_use]
pub fn mcp_rpc_reply(req: &serde_json::Value) -> Option<serde_json::Value> {
    let obj = req.as_object()?;
    let method = obj.get("method")?.as_str()?;
    let has_id = obj.contains_key("id");
    let id = obj.get("id").cloned().unwrap_or(serde_json::Value::Null);
    let reply = |result: serde_json::Value| Some(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}));
    match method {
        "initialize" => {
            let protocol_version = req
                .pointer("/params/protocolVersion")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("2024-11-05");
            reply(serde_json::json!({
                "protocolVersion": protocol_version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "opencode-rust", "version": "0.1.0"},
            }))
        }
        "notifications/initialized" => None,
        "ping" => reply(serde_json::json!({})),
        "tools/list" => reply(serde_json::json!({"tools": []})),
        _ if has_id => Some(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": format!("Method not found: {method}")},
        })),
        _ => None,
    }
}

/// Close code when client-MCP attach fails its initialize handshake
/// (upstream `client-mcp.test.ts` "closes with 1011 when the client
/// rejects initialize": attach failure is deliberately not a normal
/// close).
pub const CLIENT_MCP_CLOSE_ATTACH_FAILED: u16 = 1011;

/// Close code sent to live client-MCP sockets on location reload /
/// service restart (upstream `client-mcp.test.ts` reload test expects
/// the socket to close with 1012 so the client reconnects and
/// re-attaches to the fresh location).
pub const CLIENT_MCP_CLOSE_SERVICE_RESTART: u16 = 1012;

static CLIENT_MCP_SOCKETS: std::sync::LazyLock<Mutex<HashMap<u64, mpsc::UnboundedSender<u16>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static CLIENT_MCP_SOCKET_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn register_client_mcp_socket(sender: mpsc::UnboundedSender<u16>) -> u64 {
    let id = CLIENT_MCP_SOCKET_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    lock(&*CLIENT_MCP_SOCKETS).insert(id, sender);
    id
}

fn unregister_client_mcp_socket(id: u64) {
    lock(&*CLIENT_MCP_SOCKETS).remove(&id);
}

/// Number of live client-MCP sockets currently registered (one per
/// running [`client_mcp_ws_handler`]).
#[must_use]
#[allow(dead_code)]
pub fn client_mcp_socket_count() -> usize {
    lock(&*CLIENT_MCP_SOCKETS).len()
}

/// Signal every live client-MCP socket to close with `code` and return
/// how many sockets were signalled. Synchronous and non-blocking: the
/// per-socket channel is unbounded, so queueing a close never waits on
/// the receiving handler (which owns the WebSocket and sends the actual
/// `Close` frame with `code`). Sockets whose handler has already gone
/// away are skipped (not counted) and are removed from the registry by
/// the handler itself on exit, so this never clears the registry.
///
/// The reload route is expected to call
/// `close_all_client_mcp(CLIENT_MCP_CLOSE_SERVICE_RESTART)` (1012) so a
/// client reconnects and re-attaches to the fresh location.
pub fn close_all_client_mcp(code: u16) -> usize {
    let senders: Vec<mpsc::UnboundedSender<u16>> = lock(&*CLIENT_MCP_SOCKETS).values().cloned().collect();
    let mut signalled = 0usize;
    for sender in &senders {
        if sender.send(code).is_ok() {
            signalled += 1;
        }
    }
    signalled
}

fn client_mcp_close_frame(code: u16) -> Message {
    let reason = match code {
        CLIENT_MCP_CLOSE_ATTACH_FAILED => "client-mcp attach failed",
        CLIENT_MCP_CLOSE_SERVICE_RESTART => "service restart",
        _ => "closing",
    };
    Message::Close(Some(axum::extract::ws::CloseFrame {
        code,
        reason: reason.into(),
    }))
}

/// Stateful counterpart of [`mcp_rpc_reply`]: same replies, plus the
/// attach handshake lifecycle. Returns `(reply, close_code)` where
/// `close_code` is `Some(1011)` ([`CLIENT_MCP_CLOSE_ATTACH_FAILED`])
/// for a lifecycle violation — no reply is owed in that case, the
/// caller closes the socket with that code.
///
/// Rules (deliberately stricter than the stateless compat fn, whose
/// existing behaviour and tests are unchanged):
///
/// - `initialize` with missing, empty, or non-string
///   `params.protocolVersion` is rejected for any later frame too:
///   `(None, Some(1011))`, `initialized` unchanged. A valid initialize
///   sets `*initialized = true` and replies exactly like
///   [`mcp_rpc_reply`] (echoing `protocolVersion`).
/// - A JSON-RPC error *response* (`error` present, no `method`) before
///   initialize — the upstream shape where the client rejects the
///   server's initialize with `-32603 "not today"` — closes 1011.
///   Result responses, and responses after initialize, are ignored.
/// - `tools/*` requests (`tools/list`, `tools/call`, ...) before a
///   valid initialize close 1011: tools only exist once the socket is
///   attached, and attach happens at initialize (upstream attaches a
///   client's tools only after its initialize succeeds).
/// - Everything else keeps stateless compat behaviour: `ping` and
///   unknown methods get their usual replies even before initialize,
///   notifications get none, and after initialize `tools/call` still
///   falls through to `-32601` (executing tools is the server->client
///   direction upstream; this peer does not host tool execution).
#[must_use]
pub fn mcp_rpc_reply_state(req: &serde_json::Value, initialized: &mut bool) -> (Option<serde_json::Value>, Option<u16>) {
    let Some(obj) = req.as_object() else {
        return (None, None);
    };
    let Some(method) = obj.get("method").and_then(serde_json::Value::as_str) else {
        // JSON-RPC response (result/error, no method).
        if !*initialized && obj.contains_key("error") {
            return (None, Some(CLIENT_MCP_CLOSE_ATTACH_FAILED));
        }
        return (None, None);
    };
    match method {
        "initialize" => {
            let valid = req
                .pointer("/params/protocolVersion")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|version| !version.is_empty());
            if !valid {
                return (None, Some(CLIENT_MCP_CLOSE_ATTACH_FAILED));
            }
            *initialized = true;
            (mcp_rpc_reply(req), None)
        }
        _ if !*initialized && method.starts_with("tools/") => (None, Some(CLIENT_MCP_CLOSE_ATTACH_FAILED)),
        _ => (mcp_rpc_reply(req), None),
    }
}

/// Run the client-MCP JSON-RPC loop over an established WebSocket until
/// either side ends. The socket is registered in the live-socket
/// registry for its whole lifetime ([`close_all_client_mcp`] /
/// [`client_mcp_socket_count`]) and unregistered on exit. Each
/// text/binary frame is parsed as one JSON-RPC value and answered via
/// [`mcp_rpc_reply_state`] when a reply is owed; invalid JSON and
/// notifications are silently ignored. A lifecycle violation from
/// [`mcp_rpc_reply_state`] (invalid or rejected initialize, `tools/*`
/// before initialize) closes the socket with 1011, and a registry
/// close request (e.g. reload, 1012) closes it with that code. Close,
/// receive error, or a failed send ends the loop silently.
pub async fn client_mcp_ws_handler(mut ws: WebSocket) {
    let (close_tx, mut close_rx) = mpsc::unbounded_channel::<u16>();
    let socket_id = register_client_mcp_socket(close_tx);
    let mut initialized = false;
    loop {
        tokio::select! {
            biased;
            close_code = close_rx.recv() => {
                if let Some(code) = close_code {
                    let _ = ws.send(client_mcp_close_frame(code)).await;
                    // Complete the WebSocket close handshake: without
                    // reading the peer's close reply, CI clients that echo
                    // the close immediately after ours can see ECONNRESET
                    // when the socket is dropped.
                    let _ = tokio::time::timeout(Duration::from_millis(500), async {
                        while let Some(Ok(message)) = ws.next().await {
                            if matches!(message, Message::Close(_)) {
                                break;
                            }
                        }
                    })
                    .await;
                }
                break;
            }
            message = ws.next() => {
                let Some(message) = message else { break };
                let Ok(message) = message else { break };
                match message {
                    Message::Text(text) => {
                        let parsed = serde_json::from_str::<serde_json::Value>(&text.to_string()).ok();
                        let (reply, close_code) = match parsed {
                            Some(req) => mcp_rpc_reply_state(&req, &mut initialized),
                            None => (None, None),
                        };
                        if let Some(reply) = reply {
                            if ws.send(Message::Text(reply.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        if let Some(code) = close_code {
                            let _ = ws.send(client_mcp_close_frame(code)).await;
                            break;
                        }
                    }
                    Message::Binary(bytes) => {
                        let parsed = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
                        let (reply, close_code) = match parsed {
                            Some(req) => mcp_rpc_reply_state(&req, &mut initialized),
                            None => (None, None),
                        };
                        if let Some(reply) = reply {
                            if ws.send(Message::Text(reply.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        if let Some(code) = close_code {
                            let _ = ws.send(client_mcp_close_frame(code)).await;
                            break;
                        }
                    }
                    Message::Ping(payload) => {
                        if ws.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Message::Pong(_) => {}
                    Message::Close(_) => break,
                }
            }
        }
    }
    unregister_client_mcp_socket(socket_id);
}

#[cfg(test)]
mod export_import_mcp_tests {
    use super::*;

    #[test]
    fn export_import_roundtrip_restores_snapshot_text_and_fields() {
        let hub = PersistentPtyHub::new();
        let info = hub.create_in_session(
            "sess-1",
            vec!["/bin/bash".to_owned(), "-c".to_owned(), "echo hi".to_owned()],
            std::env::temp_dir(),
            "roundtrip".to_owned(),
        );
        let id = info["id"].as_str().expect("info id is a string").to_owned();
        let replay: &[u8] = b"\x1b[32mhello\x1b[0m\r\nworld \xff\r\n";
        assert_eq!(hub.append_output(&id, replay), Some(replay.len() as u64));
        assert!(hub.resize(&id, TerminalSize::new(120, 40)));
        assert!(hub.set_checkpoint(&id, "ckpt-1".to_owned()));
        let before = hub.snapshot(&id).expect("known id");

        let rows = hub.export_state();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], id);
        assert_eq!(rows[0]["session_id"], "sess-1");
        assert_eq!(rows[0]["sessionID"], "sess-1");
        assert_eq!(rows[0]["cols"], 120);
        assert_eq!(rows[0]["rows"], 40);
        assert_eq!(rows[0]["title"], "roundtrip");
        assert_eq!(rows[0]["checkpoint"], "ckpt-1");
        assert_eq!(rows[0]["buffer"], pty_b64_encode(replay));

        let fresh = PersistentPtyHub::new();
        assert_eq!(fresh.import_state(&rows), 1, "one session recreated, nothing spawned");
        assert_eq!(fresh.import_state(&rows), 0, "duplicate id is not overwritten");
        let after = fresh.snapshot(&id).expect("imported id resolves");
        assert_eq!(after["text"], before["text"], "snapshot text round-trips");
        assert_eq!(after["checkpoint"], "ckpt-1");
        assert_eq!(after["info"], before["info"], "info (incl. offsets) round-trips");
        assert_eq!(after["info"]["pid"], 0, "import spawns nothing");
        assert_eq!(
            fresh.read_range(&id, 0).expect("known id").bytes,
            replay.to_vec(),
            "buffer bytes restored verbatim"
        );

        // Malformed rows are skipped without creating sessions.
        assert_eq!(
            fresh.import_state(&[
                serde_json::json!({"session_id": "x"}),
                serde_json::json!({"id": "", "buffer": ""}),
                serde_json::json!({"id": "pty_bad", "buffer": "!!!not-base64"}),
            ]),
            0
        );
        assert!(fresh.snapshot("pty_bad").is_none());
        assert_eq!(
            pty_b64_decode(&rows[0]["buffer"].as_str().expect("buffer string")),
            Some(replay.to_vec())
        );
    }

    #[test]
    fn mcp_rpc_reply_table() {
        let cases: Vec<(serde_json::Value, Option<serde_json::Value>)> = vec![
            (
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "c", "version": "1"}}}),
                Some(
                    serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "opencode-rust", "version": "0.1.0"}}}),
                ),
            ),
            (
                serde_json::json!({"jsonrpc": "2.0", "id": "abc", "method": "initialize", "params": {}}),
                Some(
                    serde_json::json!({"jsonrpc": "2.0", "id": "abc", "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "opencode-rust", "version": "0.1.0"}}}),
                ),
            ),
            (serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), None),
            (
                serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
                Some(serde_json::json!({"jsonrpc": "2.0", "id": 2, "result": {}})),
            ),
            (
                serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}}),
                Some(serde_json::json!({"jsonrpc": "2.0", "id": 3, "result": {"tools": []}})),
            ),
            (
                serde_json::json!({"jsonrpc": "2.0", "id": 4, "method": "frobnicate"}),
                Some(serde_json::json!({"jsonrpc": "2.0", "id": 4, "error": {"code": -32601, "message": "Method not found: frobnicate"}})),
            ),
            (
                serde_json::json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 4}}),
                None,
            ),
            (serde_json::json!({"jsonrpc": "2.0", "id": 9, "result": {}}), None),
            (serde_json::json!(["not", "an", "object"]), None),
            (serde_json::json!({"jsonrpc": "2.0", "id": 5}), None),
        ];
        for (req, expected) in cases {
            assert_eq!(mcp_rpc_reply(&req), expected, "request: {req}");
        }
    }
}

#[cfg(test)]
mod client_mcp_lifecycle_tests {
    use super::*;

    fn valid_initialize() -> serde_json::Value {
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "c", "version": "1"}}})
    }

    #[test]
    fn initialize_without_protocol_version_closes_1011() {
        let invalid = [
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": ""}}),
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 123}}),
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": null}}),
        ];
        for req in &invalid {
            let mut initialized = false;
            assert_eq!(
                mcp_rpc_reply_state(req, &mut initialized),
                (None, Some(CLIENT_MCP_CLOSE_ATTACH_FAILED)),
                "invalid initialize must close 1011 with no reply: {req}"
            );
            assert!(!initialized, "rejected initialize must not mark initialized: {req}");
            assert_eq!(CLIENT_MCP_CLOSE_ATTACH_FAILED, 1011);
        }
        // Stateless compat fn is unchanged: it still defaults a missing
        // protocolVersion instead of rejecting (see mcp_rpc_reply_table).
        let compat = mcp_rpc_reply(&invalid[0]).expect("compat reply");
        assert_eq!(compat["result"]["protocolVersion"], "2024-11-05");
    }

    #[test]
    fn valid_initialize_then_tools_list_and_call_do_not_close() {
        let mut initialized = false;
        let (reply, close) = mcp_rpc_reply_state(&valid_initialize(), &mut initialized);
        assert_eq!(close, None);
        assert!(initialized, "valid initialize marks the socket initialized");
        assert_eq!(
            reply,
            Some(
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "opencode-rust", "version": "0.1.0"}}})
            )
        );

        let tools_list = serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}});
        assert_eq!(
            mcp_rpc_reply_state(&tools_list, &mut initialized),
            (Some(serde_json::json!({"jsonrpc": "2.0", "id": 3, "result": {"tools": []}})), None),
            "tools/list after initialize is answered, not closed"
        );

        // tools/call after initialize does not close either; execution
        // is the server->client direction upstream, so the compat
        // -32601 answer is preserved.
        let tools_call = serde_json::json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "open_terminal"}});
        assert_eq!(
            mcp_rpc_reply_state(&tools_call, &mut initialized),
            (
                Some(serde_json::json!({"jsonrpc": "2.0", "id": 4, "error": {"code": -32601, "message": "Method not found: tools/call"}})),
                None
            )
        );
        assert!(initialized);
    }

    #[test]
    fn tools_before_initialize_close_1011() {
        for method in ["tools/call", "tools/list"] {
            let mut initialized = false;
            let req = serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": {}});
            assert_eq!(
                mcp_rpc_reply_state(&req, &mut initialized),
                (None, Some(1011)),
                "{method} before initialize must close 1011 with no reply"
            );
            assert!(!initialized);
            // The pure fn does not latch closed: a later valid
            // initialize still succeeds (the handler closes the socket
            // on Some(close_code), so this is unreachable over the wire).
            let (reply, close) = mcp_rpc_reply_state(&valid_initialize(), &mut initialized);
            assert_eq!(close, None);
            assert!(reply.is_some());
            assert!(initialized);
        }
    }

    #[test]
    fn error_response_before_initialize_closes_1011_upstream_rejection() {
        // Upstream client-mcp.test.ts:286-314 shape: the peer answers
        // initialize with JSON-RPC error -32603 "not today" and the
        // server closes the socket 1011.
        let rejected = serde_json::json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32603, "message": "not today"}});
        let mut initialized = false;
        assert_eq!(mcp_rpc_reply_state(&rejected, &mut initialized), (None, Some(1011)));
        assert!(!initialized);

        // Result responses are never a rejection, and an error response
        // after initialize is ignored (no reply, no close).
        let ok_response = serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {}});
        assert_eq!(mcp_rpc_reply_state(&ok_response, &mut initialized), (None, None));
        initialized = true;
        assert_eq!(mcp_rpc_reply_state(&rejected, &mut initialized), (None, None));
    }

    #[test]
    fn ping_and_unknown_method_before_initialize_keep_compat_replies() {
        let mut initialized = false;
        let ping = serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"});
        assert_eq!(
            mcp_rpc_reply_state(&ping, &mut initialized),
            (Some(serde_json::json!({"jsonrpc": "2.0", "id": 2, "result": {}})), None)
        );
        let unknown = serde_json::json!({"jsonrpc": "2.0", "id": 5, "method": "frobnicate"});
        assert_eq!(
            mcp_rpc_reply_state(&unknown, &mut initialized),
            (
                Some(serde_json::json!({"jsonrpc": "2.0", "id": 5, "error": {"code": -32601, "message": "Method not found: frobnicate"}})),
                None
            )
        );
        assert!(!initialized, "ping/unknown do not initialize the socket");
    }

    #[test]
    fn registry_close_all_signals_registered_sockets_and_count_tracks() {
        // Single registry-touching test in this module, so exact
        // counts hold against the global registry baseline.
        let before = client_mcp_socket_count();

        let (tx1, mut rx1) = mpsc::unbounded_channel::<u16>();
        let (tx2, mut rx2) = mpsc::unbounded_channel::<u16>();
        let id1 = register_client_mcp_socket(tx1);
        let id2 = register_client_mcp_socket(tx2);
        assert_eq!(client_mcp_socket_count(), before + 2);

        assert_eq!(CLIENT_MCP_CLOSE_SERVICE_RESTART, 1012);
        let signalled = close_all_client_mcp(CLIENT_MCP_CLOSE_SERVICE_RESTART);
        assert!(signalled >= 2, "every live socket is signalled, got {signalled}");
        assert_eq!(rx1.try_recv(), Ok(1012), "first socket got the reload close code");
        assert_eq!(rx2.try_recv(), Ok(1012), "second socket got the reload close code");

        unregister_client_mcp_socket(id1);
        assert_eq!(client_mcp_socket_count(), before + 1, "unregister removes exactly one");
        unregister_client_mcp_socket(id2);
        assert_eq!(client_mcp_socket_count(), before);
        assert_eq!(close_all_client_mcp(1012), before, "nothing left of ours to signal");

        // A sender whose receiver is gone is not counted as signalled.
        let (tx3, rx3) = mpsc::unbounded_channel::<u16>();
        let id3 = register_client_mcp_socket(tx3);
        drop(rx3);
        assert_eq!(close_all_client_mcp(1012), before, "dead receiver is skipped");
        unregister_client_mcp_socket(id3);
        assert_eq!(client_mcp_socket_count(), before);
    }
}

#[cfg(test)]
mod pty_socket_registry_tests {
    use super::*;

    #[test]
    fn registry_close_all_signals_registered_sockets_and_count_tracks() {
        // Single registry-touching test in this module, so exact
        // counts hold against the global registry baseline.
        let before = pty_socket_count();

        let (tx1, mut rx1) = mpsc::unbounded_channel::<u16>();
        let (tx2, mut rx2) = mpsc::unbounded_channel::<u16>();
        let id1 = register_pty_socket(tx1);
        let id2 = register_pty_socket(tx2);
        assert_eq!(pty_socket_count(), before + 2);

        assert_eq!(PTY_CLOSE_LOCATION_RELOAD, 1012);
        let signalled = close_all_pty_sockets(PTY_CLOSE_LOCATION_RELOAD);
        assert!(signalled >= 2, "every live socket is signalled, got {signalled}");
        assert_eq!(rx1.try_recv(), Ok(1012), "first socket got the reload close code");
        assert_eq!(rx2.try_recv(), Ok(1012), "second socket got the reload close code");

        // The handler sends this frame on a registry close request.
        match pty_close_frame(PTY_CLOSE_LOCATION_RELOAD) {
            Message::Close(Some(frame)) => assert_eq!(frame.code, 1012),
            _ => panic!("expected Close frame with code 1012"),
        }

        unregister_pty_socket(id1);
        assert_eq!(pty_socket_count(), before + 1, "unregister removes exactly one");
        unregister_pty_socket(id2);
        assert_eq!(pty_socket_count(), before);
        assert_eq!(close_all_pty_sockets(1012), before, "nothing left of ours to signal");

        // A sender whose receiver is gone is not counted as signalled.
        let (tx3, rx3) = mpsc::unbounded_channel::<u16>();
        let id3 = register_pty_socket(tx3);
        drop(rx3);
        assert_eq!(close_all_pty_sockets(1012), before, "dead receiver is skipped");
        unregister_pty_socket(id3);
        assert_eq!(pty_socket_count(), before);
    }
}
