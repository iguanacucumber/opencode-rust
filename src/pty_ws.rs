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
//! - Winsize is real (initial *and* post-spawn) on the master-backed
//!   path: sized hub spawns ([`spawn_terminal_clean`]) and the classic
//!   [`ws_handler`] spawn prefer a directly opened PTY pair via the
//!   `portable-pty` dependency (see the spawn section below; the
//!   dependency's unix `pre_exec` closes inherited fds >2 in the
//!   child, so this crate's `#![forbid(unsafe_code)]` and the flock
//!   fd hygiene both hold). This process holds the master fd, so a
//!   later resize *message* (HTTP persistent `pty.update` through
//!   [`PtyHub::resize`] / [`PtyHandle::set_size`], an attach
//!   `control`/`resize`, or a JSON text frame such as
//!   `{"cols":120,"rows":40}` arriving here) performs a real
//!   `TIOCSWINSZ` and the running program observes the new size
//!   (plus `SIGWINCH`). On the `script` fallback (no master spawn:
//!   the util-linux `script` + fd-scrubbing wrapper chain, whose
//!   initial winsize is set by an inner `stty cols/rows` prefix before
//!   `exec`) no master fd is held, but post-spawn resize is still
//!   applied for real on Linux via the slave-`stty` relay (see
//!   `script_fallback_resize`); elsewhere it stays recorded-only. On
//!   plain stdio pipes there is no tty at all, so resize stays
//!   **recorded-only** as a [`TerminalSize`].
//! - Line discipline (`isatty() == true`, kernel echo, canonical
//!   input, ONLCR) holds only on that real-PTY path. On the stdio
//!   fallback the shell is non-interactive: no prompt, no echo of
//!   typed input by the kernel, no line editing, and control bytes
//!   are literal input — `0x03` (Ctrl-C) does not raise SIGINT and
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

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Config as VtConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

/// Shell spawned when the caller passes an empty `cmd`.
pub const DEFAULT_SHELL: &str = "/bin/bash";

/// Capacity of the output channel feeding [`ws_handler`] (one slot per
/// read chunk from each of the stdout/stderr threads).
pub const OUTPUT_CHANNEL_CAPACITY: usize = 256;

/// Capacity of the input channel feeding the child's stdin thread.
pub const INPUT_CHANNEL_CAPACITY: usize = 64;

/// Persistent PTY WebSocket idle keepalive (upstream
/// `handlers/persistent-pty.ts`: 20 second interval, JSON text frame).
pub const PERSISTENT_PTY_KEEPALIVE_SECONDS: u64 = 20;
pub(crate) const PERSISTENT_PTY_KEEPALIVE_JSON: &str = r#"{"type":"keepalive"}"#;

fn keepalive_due(elapsed: Duration) -> bool {
    elapsed >= Duration::from_secs(PERSISTENT_PTY_KEEPALIVE_SECONDS)
}

fn keepalive_message() -> Message {
    Message::Text(PERSISTENT_PTY_KEEPALIVE_JSON.into())
}

#[cfg(test)]
mod persistent_keepalive_tests {
    use super::*;

    #[test]
    fn keepalive_frame_and_interval_match_upstream() {
        assert_eq!(PERSISTENT_PTY_KEEPALIVE_SECONDS, 20);
        assert_eq!(PERSISTENT_PTY_KEEPALIVE_JSON, r#"{"type":"keepalive"}"#);
        let Message::Text(frame) = keepalive_message() else {
            panic!("keepalive must be a text frame");
        };
        assert_eq!(frame.as_str(), PERSISTENT_PTY_KEEPALIVE_JSON);

        // Re-emitted only once nothing else was written for the full interval.
        assert!(!keepalive_due(Duration::from_secs(19)));
        assert!(keepalive_due(Duration::from_secs(20)));
        assert!(keepalive_due(Duration::from_millis(20_001)));
        // A write resets the timer to zero.
        assert!(!keepalive_due(Duration::ZERO));
    }
}

/// Read size of the stdout/stderr drain threads.
const READ_CHUNK_BYTES: usize = 8192;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// Recorded terminal size. Named at create, it becomes the child's
/// real initial winsize on the master-backed spawn path (see
/// [`spawn_terminal_clean`]) and, on that path, post-spawn changes
/// are applied with a real PTY window-size ioctl; on the
/// `script`+wrapper fallback post-spawn changes are applied for real
/// via the slave-`stty` relay on Linux (record-only elsewhere), and
/// with a stdio shell the size is bookkeeping only (see the
/// module-level limitations).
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

/// Effective size for spawn/record: a zero dimension falls back to the
/// [`TerminalSize`] default (80x24), matching `script_command`.
fn effective_size(size: TerminalSize) -> TerminalSize {
    let default = TerminalSize::default();
    TerminalSize {
        cols: if size.cols == 0 { default.cols } else { size.cols },
        rows: if size.rows == 0 { default.rows } else { size.rows },
    }
}

/// Shared handle to an opened PTY master (`portable-pty`): `resize`
/// takes `&self`, but the trait object is only `Send` (the unix
/// implementation guards its writer-taken flag with a `RefCell`), so
/// the master sits behind a `Mutex` for cross-thread sharing.
type MasterPtyHandle = Arc<Mutex<Box<dyn portable_pty::MasterPty + Send>>>;

/// [`TerminalSize`] as a `portable-pty` size (pixel dimensions 0).
fn pty_size(size: TerminalSize) -> portable_pty::PtySize {
    portable_pty::PtySize {
        rows: size.rows,
        cols: size.cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Apply a real window-size change to an opened PTY master
/// (`TIOCSWINSZ`; the child also receives `SIGWINCH`). A zero
/// dimension falls back to the [`TerminalSize`] default, matching
/// spawn. Failures are logged and swallowed: callers treat resize as
/// record-plus-best-effort-ioctl, exactly as the record-only paths
/// behave.
fn master_resize(master: &MasterPtyHandle, size: TerminalSize) {
    let size = effective_size(size);
    if let Err(err) = lock(master).resize(pty_size(size)) {
        tracing::warn!("pty_ws: master winsize resize to {}x{} failed: {err}", size.cols, size.rows);
    }
}

/// Slave device path (`/dev/pts/N`) serving a `script`-fallback child
/// rooted at `root_pid` (the `script` process), discovered on Linux by
/// walking `/proc` descendants (shallowest first) for a std fd whose
/// target is the slave. `None` off Linux, when no descendant holds a
/// pts std fd (stdio fallback, child already gone), or on any `/proc`
/// read failure.
#[cfg(target_os = "linux")]
fn script_slave_path(root_pid: u32) -> Option<PathBuf> {
    if root_pid == 0 {
        return None;
    }
    let mut parents: HashMap<u32, u32> = HashMap::new();
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else { continue };
        let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        // rest[0] = state, rest[1] = ppid.
        let Some(ppid) = rest.get(1).and_then(|v| v.parse::<u32>().ok()) else {
            continue;
        };
        parents.insert(pid, ppid);
    }
    let mut candidates: Vec<(usize, u32)> = Vec::new();
    for &pid in parents.keys() {
        if pid == root_pid {
            continue;
        }
        let mut cur = pid;
        let mut depth = 0usize;
        loop {
            if cur == root_pid {
                candidates.push((depth, pid));
                break;
            }
            let Some(&next) = parents.get(&cur) else { break };
            cur = next;
            depth += 1;
            if depth > 64 {
                break;
            }
        }
    }
    candidates.sort_unstable();
    for (_, pid) in candidates {
        for fd in ["0", "1", "2"] {
            let Ok(target) = std::fs::read_link(format!("/proc/{pid}/fd/{fd}")) else {
                continue;
            };
            if target.to_str().is_some_and(|path| path.starts_with("/dev/pts/")) {
                return Some(target);
            }
        }
    }
    None
}

/// Non-Linux stub for [`script_slave_path`]: no `/proc` discovery, so
/// the `script` fallback stays record-only there.
#[cfg(not(target_os = "linux"))]
fn script_slave_path(_root_pid: u32) -> Option<PathBuf> {
    None
}

/// Best-effort real resize for the `script(1)` fallback, whose PTY
/// master lives inside the `script` process (this process holds only
/// pipes to its stdio, so there is no master fd to `TIOCSWINSZ`).
///
/// Mechanism (probe-verified on Linux, child `stty size` observed the
/// new size): discover the slave path from a descendant's std fd
/// ([`script_slave_path`], cached — the pts number is stable for the
/// session), open it `O_RDWR|O_NOCTTY`, and run external `stty cols …
/// rows …` with that fd as stdin; `stty`'s `TIOCSWINSZ` on the slave
/// resizes the pair and the kernel `SIGWINCH`es the foreground group.
/// Rejected alternatives, also probed: `SIGWINCH` to `script`/child
/// group alone changes nothing (no size change to announce; `script`'s
/// stdin is a pipe, so it propagates no size); opening
/// `/proc/<script-pid>/fd/<ptmx fd>` creates a NEW unrelated PTY
/// (`stty` exits 0, child size unchanged — do not use); injecting
/// `stty …` text into the terminal input would be consumed as program
/// input. Safe std cannot issue the ioctl itself (`#![forbid(
/// unsafe_code)]`, no `libc` dependency), hence the external `stty`,
/// the same tool the spawn-time prefix uses. Any failure (no slave,
/// no `stty`, open/spawn error) is logged and leaves the caller's
/// recorded size standing (record-only degradation).
fn script_fallback_resize(root_pid: u32, slave_cache: &Mutex<Option<PathBuf>>, size: TerminalSize) {
    let size = effective_size(size);
    let slave = {
        let mut cached = lock(slave_cache);
        if cached.is_none() {
            *cached = script_slave_path(root_pid);
        }
        cached.clone()
    };
    let Some(slave) = slave else {
        tracing::debug!(
            "pty_ws: script fallback resize to {}x{} record-only: no pts slave discovered for pid {root_pid}",
            size.cols,
            size.rows
        );
        return;
    };
    let Some(stty) = find_on_path("stty") else {
        tracing::warn!(
            "pty_ws: script fallback resize to {}x{} record-only: no stty on PATH",
            size.cols,
            size.rows
        );
        return;
    };
    let mut open_options = std::fs::OpenOptions::new();
    open_options.read(true).write(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOCTTY: never acquire the slave as this process's
        // controlling terminal.
        open_options.custom_flags(0o400);
    }
    let slave_file = match open_options.open(&slave) {
        Ok(file) => file,
        Err(err) => {
            tracing::warn!(
                "pty_ws: script fallback resize to {}x{} failed to open slave {}: {err}; record-only",
                size.cols,
                size.rows,
                slave.display()
            );
            *lock(slave_cache) = None;
            return;
        }
    };
    let cols = size.cols.to_string();
    let rows = size.rows.to_string();
    let clear_cache = |cache: &Mutex<Option<PathBuf>>| *lock(cache) = None;
    match Command::new(&stty)
        .args(["cols", &cols, "rows", &rows])
        .stdin(Stdio::from(slave_file))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) if status.success() => {
            tracing::debug!(
                "pty_ws: script fallback resize to {}x{} applied via stty on {}",
                size.cols,
                size.rows,
                slave.display()
            );
        }
        Ok(status) => {
            tracing::warn!(
                "pty_ws: script fallback resize to {}x{} via stty {} failed: {status}; record-only",
                size.cols,
                size.rows,
                stty.display()
            );
            clear_cache(slave_cache);
        }
        Err(err) => {
            tracing::warn!(
                "pty_ws: script fallback resize to {}x{} failed to spawn stty {}: {err}; record-only",
                size.cols,
                size.rows,
                stty.display()
            );
            clear_cache(slave_cache);
        }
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
    spawn_child_env(cmd, cwd, capture_output, &[])
}

/// [`spawn_child`] with explicit extra environment entries (daemon-owned
/// `create_pty` env). Entries override the inherited environment.
fn spawn_child_env(cmd: &[String], cwd: &Path, capture_output: bool, env: &[(String, String)]) -> io::Result<Child> {
    let (program, args) = command_parts(cmd);
    let mut command = Command::new(&program);
    command.args(&args).current_dir(cwd).stdin(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    if capture_output {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    command.spawn()
}

fn kill_and_wait(child: &mut (dyn portable_pty::Child + Send + Sync)) {
    let _ = child.kill();
    let _ = child.wait();
}

/// [`Dimensions`] adapter wrapping a recorded [`TerminalSize`] for the
/// `alacritty_terminal` emulator (probe `TermSize`, r42 doc §4/§6).
#[derive(Debug, Clone, Copy)]
struct VtSize {
    cols: usize,
    rows: usize,
}

impl VtSize {
    fn from_terminal(size: TerminalSize) -> Self {
        let size = effective_size(size);
        Self {
            cols: usize::from(size.cols),
            rows: usize::from(size.rows),
        }
    }
}

impl Dimensions for VtSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// Stateful VT emulator fed incrementally with every captured output
/// chunk (r42 doc §6): one `Processor` + `Term` per terminal, tapped at
/// [`OutputBuffer::append`] (and, for store-only sessions, at
/// [`PersistentPtyHub::append_output`]). Keeping a single stateful
/// `Processor` per terminal means arbitrary chunk boundaries cannot
/// lose escape sequences or split UTF-8: `advance` carries partial
/// sequences across calls.
///
/// Bound on parser query replies queued between output appends (DA/DSR,
/// mode reports, etc.). Real PTYs drain this after every output chunk;
/// store-only sessions discard replies so this caps memory even for a
/// child that spams query sequences.
const VT_REPLY_BUFFER_CAP: usize = 64 * 1024;

/// Listener that captures parser `PtyWrite` query replies for forwarding
/// to the child stdin (upstream daemon `forward_replies`).
#[derive(Clone, Default)]
struct VtEventProxy {
    replies: Arc<Mutex<Vec<u8>>>,
}

impl EventListener for VtEventProxy {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(text) = event {
            let mut replies = lock(&self.replies);
            let room = VT_REPLY_BUFFER_CAP.saturating_sub(replies.len());
            if room > 0 {
                let bytes = text.as_bytes();
                replies.extend_from_slice(&bytes[..bytes.len().min(room)]);
            }
        }
    }
}

impl VtEventProxy {
    fn take_replies(&self) -> Vec<u8> {
        std::mem::take(&mut *lock(&self.replies))
    }
}

/// Query replies (DA/DSR responses the parser generates) are collected in
/// `proxy` and drained after each output append: hub children forward
/// them to the child stdin, store-only sessions discard them.
/// Scrolling history is 0 (visible screen only), bounding memory to
/// roughly `cols * rows` cells (24 B each, primary + alt grids).
struct VtFeed {
    parser: Processor,
    term: Term<VtEventProxy>,
    proxy: VtEventProxy,
}

impl std::fmt::Debug for VtFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VtFeed").finish()
    }
}

impl VtFeed {
    fn new(size: TerminalSize) -> Self {
        let mut config = VtConfig::default();
        config.scrolling_history = 0;
        let proxy = VtEventProxy::default();
        Self {
            parser: Processor::new(),
            term: Term::new(config, &VtSize::from_terminal(size), proxy.clone()),
            proxy,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.parser.advance(&mut self.term, bytes);
        }
    }

    fn take_replies(&self) -> Vec<u8> {
        self.proxy.take_replies()
    }

    fn resize(&mut self, size: TerminalSize) {
        self.term.resize(VtSize::from_terminal(size));
    }

    /// Emulator cursor as wire `(x, y)`: column, then 0-based row from
    /// the top (`Line(0)` is the top row in alacritty_terminal 0.26).
    fn cursor(&self) -> (u32, u32) {
        let point = self.term.grid().cursor.point;
        let x = u32::try_from(point.column.0).unwrap_or(0);
        let y = u32::try_from(point.line.0).unwrap_or(0);
        (x, y)
    }

    fn checkpoint_bytes(&self) -> Vec<u8> {
        format_vt(&self.term)
    }

    fn checkpoint_base64(&self) -> String {
        base64_encode(&self.checkpoint_bytes())
    }
}

/// Shareable [`VtFeed`] for store-only sessions: clones share one
/// emulator (same-session semantics), keeping
/// [`PersistentSession`]'s `Clone` derive compiling.
#[derive(Clone)]
struct SharedVtFeed(Arc<Mutex<VtFeed>>);

impl std::fmt::Debug for SharedVtFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedVtFeed").finish()
    }
}

impl SharedVtFeed {
    fn new(size: TerminalSize) -> Self {
        Self(Arc::new(Mutex::new(VtFeed::new(size))))
    }

    fn feed(&self, bytes: &[u8]) {
        let mut feed = lock(&self.0);
        feed.feed(bytes);
        // Store-only sessions own no child stdin; discard parser replies.
        let _ = feed.take_replies();
    }

    fn resize(&self, size: TerminalSize) {
        lock(&self.0).resize(size);
    }

    fn cursor(&self) -> (u32, u32) {
        lock(&self.0).cursor()
    }

    fn checkpoint_base64(&self) -> String {
        lock(&self.0).checkpoint_base64()
    }
}

fn vt_is_default_blank(cell: &Cell) -> bool {
    cell.c == ' ' && *cell == Cell::default()
}

#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
fn vt_push_color(out: &mut String, color: &Color, fg: bool) {
    match color {
        Color::Named(NamedColor::Foreground) if fg => {}
        Color::Named(NamedColor::Background) if !fg => {}
        Color::Named(n) => {
            let v = *n as u16;
            if v <= 7 {
                out.push_str(&format!(";{}", if fg { 30 } else { 40 } + v));
            } else if v <= 15 {
                out.push_str(&format!(";{}", if fg { 90 } else { 100 } + v - 8));
            }
            // Dim/cursor named colors (v > 15) have no SGR form here;
            // the probe formatter dropped them too (documented loss).
        }
        Color::Indexed(i) => out.push_str(&format!(";{};5;{}", if fg { 38 } else { 48 }, i)),
        Color::Spec(rgb) => out.push_str(&format!(";{};2;{};{};{}", if fg { 38 } else { 48 }, rgb.r, rgb.g, rgb.b)),
    }
}

#[allow(clippy::cast_possible_truncation)]
fn vt_push_sgr(out: &mut String, cell: &Cell) {
    out.push_str("\x1b[0");
    let f = cell.flags;
    if f.contains(Flags::BOLD) {
        out.push_str(";1");
    }
    if f.contains(Flags::DIM) {
        out.push_str(";2");
    }
    if f.contains(Flags::ITALIC) {
        out.push_str(";3");
    }
    if f.contains(Flags::UNDERLINE) {
        out.push_str(";4");
    }
    if f.contains(Flags::DOUBLE_UNDERLINE) {
        out.push_str(";4:2");
    }
    if f.contains(Flags::UNDERCURL) {
        out.push_str(";4:3");
    }
    if f.contains(Flags::DOTTED_UNDERLINE) {
        out.push_str(";4:4");
    }
    if f.contains(Flags::DASHED_UNDERLINE) {
        out.push_str(";4:5");
    }
    if f.contains(Flags::INVERSE) {
        out.push_str(";7");
    }
    if f.contains(Flags::HIDDEN) {
        out.push_str(";8");
    }
    if f.contains(Flags::STRIKEOUT) {
        out.push_str(";9");
    }
    vt_push_color(out, &cell.fg, true);
    vt_push_color(out, &cell.bg, false);
    out.push('m');
}

/// Semantic VT repaint of the visible screen (probe formatter, r42 doc
/// §6): clear+home, optional alt-screen entry, per-row SGR-on-change
/// (named/256/RGB fg+bg, bold/dim/italic/underline kinds/inverse/
/// hidden/strike), trailing default blanks trimmed, reset, optional
/// insert-mode / bracketed-paste re-emit, then a final cursor CUP
/// (mirroring upstream daemon's appended `\x1b[{y+1};{x+1}H`) plus
/// cursor visibility. Wide-char spacers are skipped; `'\0'` cells
/// emit as spaces. This is segment-equivalent, NOT byte-identical to
/// upstream libghostty output: tabstops, scroll region, charsets,
/// OSC-7 pwd, protection and the kitty-keyboard stack are not
/// recovered (alacritty_terminal keeps scroll-region/tabstops in
/// private fields with no getters) — known losses per r42 doc §5.
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
fn format_vt<L: EventListener>(term: &Term<L>) -> Vec<u8> {
    let cols = term.columns();
    let rows = term.screen_lines();
    let mode = *term.mode();
    let mut out = String::from("\x1b[0m\x1b[2J\x1b[H");
    if mode.contains(TermMode::ALT_SCREEN) {
        out.push_str("\x1b[?1049h");
    }
    let mut last_row: Option<usize> = None;
    for r in 0..rows {
        let line = Line(r as i32);
        if (0..cols).any(|c| !vt_is_default_blank(&term.grid()[line][Column(c)])) {
            last_row = Some(r);
        }
    }
    let default = Cell::default();
    let mut cur_style: Option<Cell> = None;
    for r in 0..=last_row.unwrap_or(0) {
        let Some(last) = last_row else { break };
        let line = Line(r as i32);
        let mut last_col = 0usize;
        for c in 0..cols {
            let cell = &term.grid()[line][Column(c)];
            if !(cell.c == ' '
                && cell.flags.intersects(
                    Flags::BOLD | Flags::DIM | Flags::ITALIC | Flags::UNDERLINE | Flags::INVERSE | Flags::HIDDEN | Flags::STRIKEOUT,
                )
                && *cell == default)
            {
                if !vt_is_default_blank(cell) {
                    last_col = c;
                }
            }
        }
        for c in 0..=last_col {
            let cell = &term.grid()[line][Column(c)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let style_key = Cell { c: ' ', ..cell.clone() };
            if cur_style.as_ref() != Some(&style_key) {
                vt_push_sgr(&mut out, cell);
                cur_style = Some(style_key);
            }
            out.push(if cell.c == '\0' { ' ' } else { cell.c });
        }
        if r < last {
            out.push_str("\r\n");
        }
    }
    out.push_str("\x1b[0m");
    if mode.contains(TermMode::INSERT) {
        out.push_str("\x1b[4h");
    }
    if mode.contains(TermMode::BRACKETED_PASTE) {
        out.push_str("\x1b[?2004h");
    }
    let cur = term.grid().cursor.point;
    out.push_str(&format!("\x1b[{};{}H", cur.line.0 + 1, cur.column.0 + 1));
    out.push_str(if mode.contains(TermMode::SHOW_CURSOR) {
        "\x1b[?25h"
    } else {
        "\x1b[?25l"
    });
    out.into_bytes()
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
    /// Shell-set title from the last complete OSC 0/2 sequence in the
    /// appended output (`None` after an empty OSC 0/2, mirroring the
    /// upstream daemon actor's `osc_title` handling).
    shell_title: Option<String>,
    /// Unmatched OSC tail carried across appends (`ESC ] …` with no BEL
    /// or ST yet, or a lone trailing ESC).
    osc_pending: Vec<u8>,
    /// Stateful VT emulator fed every appended chunk under this
    /// buffer's lock (single-lock discipline, r42 doc §6), so the
    /// checkpoint mint never replays the ring and chunk boundaries
    /// cannot lose escape sequences.
    vt: VtFeed,
}

/// Cap on a carried unterminated OSC sequence; longer garbage tails are
/// dropped instead of growing without bound.
const OSC_PENDING_CAP: usize = 8192;

impl OutputBuffer {
    fn with_capacity(capacity: usize) -> Self {
        Self::with_capacity_and_size(capacity, TerminalSize::default())
    }

    fn with_capacity_and_size(capacity: usize, vt_size: TerminalSize) -> Self {
        Self {
            bytes: std::collections::VecDeque::with_capacity(capacity.min(64 * 1024)),
            total: 0,
            capacity,
            eof_readers: 0,
            shell_title: None,
            osc_pending: Vec::new(),
            vt: VtFeed::new(vt_size),
        }
    }

    /// Scan `data` (previous partial tail + fresh chunk) for OSC 0/2
    /// title sequences (`ESC ] 0;title BEL`, `ESC ] 2;title ST`, …),
    /// updating `shell_title`; any unterminated tail is kept in
    /// `osc_pending` for the next append.
    fn scan_osc_titles(&mut self, chunk: &[u8]) {
        let mut data = std::mem::take(&mut self.osc_pending);
        data.extend_from_slice(chunk);
        let mut i = 0usize;
        while i < data.len() {
            let Some(rel) = data[i..].iter().position(|b| *b == 0x1b) else {
                break;
            };
            let esc = i + rel;
            if esc + 1 >= data.len() {
                // Lone trailing ESC: may open an OSC next chunk.
                self.osc_pending = data[esc..].to_vec();
                return;
            }
            if data[esc + 1] != b']' {
                i = esc + 2;
                continue;
            }
            // OSC: find BEL or ST (ESC \) terminator.
            let mut term: Option<(usize, usize)> = None;
            let mut j = esc + 2;
            while j < data.len() {
                match data[j] {
                    0x07 => {
                        term = Some((j, j + 1));
                        break;
                    }
                    0x1b if j + 1 < data.len() && data[j + 1] == b'\\' => {
                        term = Some((j, j + 2));
                        break;
                    }
                    _ => j += 1,
                }
            }
            let Some((term_start, next)) = term else {
                if data.len() - esc <= OSC_PENDING_CAP {
                    self.osc_pending = data[esc..].to_vec();
                }
                return;
            };
            let content = &data[esc + 2..term_start];
            if let Some(semi) = content.iter().position(|b| *b == b';') {
                let code = &content[..semi];
                if code == b"0" || code == b"2" {
                    let title = String::from_utf8_lossy(&content[semi + 1..]).into_owned();
                    self.shell_title = if title.is_empty() { None } else { Some(title) };
                }
            }
            i = next;
        }
    }

    /// Append `chunk`, evicting front bytes past capacity; returns the
    /// new absolute next write offset (`total`).
    fn append(&mut self, chunk: &[u8]) -> u64 {
        self.scan_osc_titles(chunk);
        // Feed the emulator incrementally (stateful parser: partial
        // escapes/UTF-8 survive chunk boundaries) under this same
        // lock, even when the ring capacity is 0 or evicts below.
        self.vt.feed(chunk);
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

    /// Drain parser query replies produced by output appended so far.
    fn take_replies(&self) -> Vec<u8> {
        self.vt.take_replies()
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
    child: Arc<Mutex<Box<dyn portable_pty::Child + Send + Sync>>>,
    stdin: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    /// Opened PTY master for master-backed spawns: post-spawn
    /// [`PtyHandle::set_size`] performs a real `TIOCSWINSZ` through
    /// it. `None` on the `script`/stdio fallback paths.
    master: Option<MasterPtyHandle>,
    /// `true` only for the `script(1)` fallback spawn (real PTY, no
    /// master held): `set_size` then applies the resize for real via
    /// the slave-`stty` relay ([`script_fallback_resize`], Linux).
    /// `false` on the master path (`master` is `Some`) and the stdio
    /// fallback (no tty at all: record-only resize).
    script_fallback: bool,
    /// Cached slave path discovered by [`script_fallback_resize`]
    /// (`None` until first successful discovery; cleared on relay
    /// failure so the next resize re-discovers).
    script_slave: Arc<Mutex<Option<PathBuf>>>,
    size: Arc<Mutex<TerminalSize>>,
    /// Captured stdout/stderr ring, fed by reader threads from spawn
    /// (independent of any socket attach) and shared by all clones.
    output: Arc<Mutex<OutputBuffer>>,
    /// Number of reader threads draining this child's output streams
    /// (merged PTY stream on the master/`script` paths, stdout+stderr
    /// pipes on the stdio path; 0 when spawned without captured output).
    output_readers: u32,
    /// Upstream-connect attachment/controller state (see
    /// [`HandleAttachState`]); shared by all clones of this handle.
    attach: Arc<Mutex<HandleAttachState>>,
}

/// One attached subscriber in [`HandleAttachState`]: broadcast events are
/// daemon-shaped JSON values (`controller_changed` with
/// `attachment_id`, `resized` with `checkpoint_base64`) queued on a
/// std channel; the local WS handler polls it on its 10 ms tick and
/// the daemon `serve_subscribe` loop drains it between output polls.
struct AttachSubscriber {
    events: std::sync::mpsc::Sender<serde_json::Value>,
    controller: bool,
    last_control: u64,
}

/// Controller/attachment registry for one terminal, mirroring the
/// upstream daemon actor (`packages/process-daemon/src/service.rs`):
/// one controller at a time, a generation counter bumped on every
/// controller change, `control`/`input` from any subscriber promotes
/// that subscriber, and detaching the controller promotes the
/// subscriber with the latest `last_control`.
#[derive(Default)]
struct HandleAttachState {
    controller: Option<String>,
    generation: u64,
    subscribers: HashMap<String, AttachSubscriber>,
}

/// Granted role + generation + broadcast receiver from
/// [`PtyHandle::attach_subscribe`].
pub(crate) struct AttachGrant {
    pub controller: bool,
    pub generation: u64,
    pub events: std::sync::mpsc::Receiver<serde_json::Value>,
}

fn attach_broadcast_locked(state: &mut HandleAttachState, event: &serde_json::Value) {
    let mut failed: Vec<String> = Vec::new();
    for (id, sub) in state.subscribers.iter() {
        if sub.events.send(event.clone()).is_err() {
            failed.push(id.clone());
        }
    }
    if failed.is_empty() {
        return;
    }
    let controller_dropped = failed.iter().any(|id| state.controller.as_deref() == Some(id.as_str()));
    for id in &failed {
        state.subscribers.remove(id);
    }
    if controller_dropped {
        state.generation = state.generation.saturating_add(1);
        let promoted = attach_promote_latest_locked(state);
        let changed = serde_json::json!({
            "type": "controller_changed",
            "attachment_id": promoted,
            "generation": state.generation,
        });
        for sub in state.subscribers.values() {
            let _ = sub.events.send(changed.clone());
        }
    }
}

fn attach_promote_latest_locked(state: &mut HandleAttachState) -> Option<String> {
    let Some(best) = state
        .subscribers
        .iter()
        .max_by_key(|(_, sub)| sub.last_control)
        .map(|(id, _)| id.clone())
    else {
        // No survivors (e.g. sole-controller detach): clear the stale
        // controller, mirroring upstream `controller = promote_latest(..)`
        // -> `None`, so the next non-takeover controller attach is granted
        // instead of refused forever behind a phantom controller.
        state.controller = None;
        return None;
    };
    if let Some(sub) = state.subscribers.get_mut(&best) {
        sub.controller = true;
        sub.last_control = state.generation;
    }
    state.controller = Some(best.clone());
    Some(best)
}

impl PtyHandle {
    /// Create a handle for a spawned stdio child (a plain [`Child`])
    /// with the create-time recorded size (zero dimensions fall back
    /// to 80x24). Such children have no PTY master and no tty, so
    /// post-spawn resize is record-only.
    pub(crate) fn new_with_size(id: String, cmd: Vec<String>, cwd: PathBuf, mut child: Child, size: TerminalSize) -> Self {
        let stdin = child.stdin.take().map(|stdin| Box::new(stdin) as Box<dyn Write + Send>);
        let mut readers: Vec<Box<dyn Read + Send>> = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            readers.push(Box::new(stdout));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(Box::new(stderr));
        }
        Self::from_parts(id, cmd, cwd, Box::new(child), stdin, readers, size, None, false)
    }

    /// Create a handle for a [`TerminalChild`] from
    /// [`spawn_terminal_clean`] (master-backed on unix when the
    /// master spawn succeeded): the child's stdin/stdout are the
    /// trait-object writer/reader and the opened master is retained
    /// so [`PtyHandle::set_size`] performs a real winsize ioctl.
    pub(crate) fn new_with_terminal(id: String, cmd: Vec<String>, cwd: PathBuf, term: TerminalChild, size: TerminalSize) -> Self {
        // Real PTY without a retained master == the `script` fallback:
        // post-spawn resize goes through the slave-`stty` relay.
        let script_fallback = term.is_real_pty && term.master.is_none();
        let mut readers: Vec<Box<dyn Read + Send>> = Vec::new();
        if let Some(stdout) = term.stdout {
            readers.push(stdout);
        }
        if let Some(stderr) = term.stderr {
            readers.push(stderr);
        }
        Self::from_parts(id, cmd, cwd, term.child, term.stdin, readers, size, term.master, script_fallback)
    }

    /// Shared constructor: one buffer-reader thread per output
    /// stream (two pipes on the stdio path, one merged PTY stream on
    /// the master/`script` paths), the child boxed behind the
    /// `portable-pty` [`portable_pty::Child`] trait (implemented for
    /// `std::process::Child`, so both paths share kill/wait logic).
    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        id: String,
        cmd: Vec<String>,
        cwd: PathBuf,
        child: Box<dyn portable_pty::Child + Send + Sync>,
        stdin: Option<Box<dyn Write + Send>>,
        readers: Vec<Box<dyn Read + Send>>,
        size: TerminalSize,
        master: Option<MasterPtyHandle>,
        script_fallback: bool,
    ) -> Self {
        let pid = child.process_id().unwrap_or(0);
        let stdin = Arc::new(Mutex::new(stdin));
        let output = Arc::new(Mutex::new(OutputBuffer::with_capacity_and_size(
            PERSISTENT_REPLAY_CAPACITY_BYTES,
            size,
        )));
        let mut output_readers = 0u32;
        for reader in readers {
            spawn_buffer_reader(reader, Arc::clone(&output), Arc::clone(&stdin));
            output_readers += 1;
        }
        Self {
            id,
            pid,
            cmd,
            cwd,
            child: Arc::new(Mutex::new(child)),
            stdin,
            master,
            script_fallback,
            script_slave: Arc::new(Mutex::new(None)),
            size: Arc::new(Mutex::new(effective_size(size))),
            output,
            output_readers,
            attach: Arc::new(Mutex::new(HandleAttachState::default())),
        }
    }

    /// Last recorded terminal size (the create size, default 80x24;
    /// on master-backed handles, the last size applied to the child).
    #[must_use]
    pub fn size(&self) -> TerminalSize {
        *lock(&self.size)
    }

    /// Record a new terminal size and return the previous one. On a
    /// master-backed handle (directly opened PTY) the new size is
    /// also applied to the running child with a real `TIOCSWINSZ`
    /// (best-effort: ioctl failures are logged, the record stands).
    /// On the `script` fallback the size is applied for real via the
    /// slave-`stty` relay (Linux; [`script_fallback_resize`], likewise
    /// best-effort). On the stdio fallback there is no tty, so the
    /// change stays record-only.
    pub fn set_size(&self, size: TerminalSize) -> TerminalSize {
        let previous = std::mem::replace(&mut *lock(&self.size), size);
        if let Some(master) = &self.master {
            master_resize(master, size);
        } else if self.script_fallback {
            script_fallback_resize(self.pid, &self.script_slave, size);
        }
        // Resize the VT emulator before any checkpoint mint that
        // follows (upstream resize-then-format ordering, r42 doc §6).
        lock(&self.output).vt.resize(size);
        previous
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
        let (total, replies) = {
            let mut output = lock(&self.output);
            let total = output.append(bytes);
            let replies = output.take_replies();
            (total, replies)
        };
        if !replies.is_empty() {
            let mut stdin = lock(&self.stdin);
            if let Some(stdin) = stdin.as_mut() {
                let _ = stdin.write_all(&replies);
                let _ = stdin.flush();
            }
        }
        total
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

    /// Atomic `(text, output)` snapshot under one lock: callers that
    /// report both must not read them in two separate locked passes
    /// (a reader-thread append between the reads would pair new text
    /// with a stale zero tail).
    #[must_use]
    pub fn snapshot_text_and_output(&self) -> (String, serde_json::Value) {
        let buf = lock(&self.output);
        let text = snapshot_text(&buf.retained());
        let output = serde_json::json!({ "head": buf.oldest(), "tail": buf.total });
        (text, output)
    }

    /// Segment-equivalent VT checkpoint (base64), minted from the
    /// stateful emulator fed at [`OutputBuffer::append`]: visible
    /// screen repaint with colors/cursor/alt-screen (r42 doc §6).
    /// This is the single mint path for every `checkpoint` /
    /// `checkpoint_base64` wire field on this handle; the plain
    /// `text` projection ([`PtyHandle::snapshot_text`]) is unchanged.
    /// Never empty: even an empty screen formats to clear/home/CUP VT.
    #[must_use]
    pub fn checkpoint_base64(&self) -> String {
        lock(&self.output).vt.checkpoint_base64()
    }

    /// Emulator cursor as wire `(x, y)` (0-based column, row from top).
    #[must_use]
    pub fn vt_cursor(&self) -> (u32, u32) {
        lock(&self.output).vt.cursor()
    }

    /// Atomic `(text, checkpoint_base64, cursor)` under one output
    /// lock, so snapshot replies never pair stale text with a newer
    /// checkpoint/cursor from a reader-thread append in between.
    #[must_use]
    pub fn snapshot_text_checkpoint_cursor(&self) -> (String, String, (u32, u32)) {
        let buf = lock(&self.output);
        (snapshot_text(&buf.retained()), buf.vt.checkpoint_base64(), buf.vt.cursor())
    }

    /// Shell-set title parsed from OSC 0/2 sequences in the captured
    /// output (upstream daemon `osc_title`), if any. Cleared when the
    /// shell emits an empty OSC 0/2 title.
    #[must_use]
    pub fn shell_title(&self) -> Option<String> {
        lock(&self.output).shell_title.clone()
    }

    /// Exit code of the direct child once it has exited (`None` while
    /// running, after signal death, or when unpollable).
    #[must_use]
    pub fn exit_code(&self) -> Option<i32> {
        lock(&self.child).try_wait().ok().flatten().and_then(|status| {
            if status.signal().is_some() {
                None
            } else {
                i32::try_from(status.exit_code()).ok()
            }
        })
    }

    /// Foreground process name for this terminal. On Linux this walks
    /// `/proc`: candidates are the child pid and its descendants, and
    /// the deepest (then highest-pid) process's `comm` wins — the
    /// stdio-pipe analogue of upstream's PTY foreground-group scan
    /// (`foreground_process` in the process-daemon), so
    /// `sh -c "…; cat"` reports `"cat"`. `None` off Linux or when no
    /// candidate process remains.
    #[must_use]
    pub fn foreground_process(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            foreground_process_linux(self.pid)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = self.pid;
            None
        }
    }

    /// Close the child's stdin (the stdio analogue of a terminal EOF):
    /// a shell blocked in `read` sees EOF and exits, as a canonical
    /// PTY `^D` at line start would cause.
    pub fn close_stdin(&self) {
        let mut stdin = lock(&self.stdin);
        *stdin = None;
    }

    /// Register one upstream-connect attachment. Mirrors the daemon
    /// actor's `Attach`: a requested controller fails when another
    /// controller holds the terminal and `takeover` is false,
    /// otherwise it demotes the previous controller, bumps the
    /// generation when the controller changes, and broadcasts
    /// `controller_changed` to every subscriber (including the new
    /// one). Observers register without a broadcast.
    pub(crate) fn attach_subscribe(&self, attachment_id: &str, requested_controller: bool, takeover: bool) -> Result<AttachGrant, String> {
        let (tx, rx) = std::sync::mpsc::channel::<serde_json::Value>();
        let mut state = lock(&self.attach);
        if requested_controller {
            if let Some(current) = state.controller.clone() {
                if current != attachment_id && !takeover {
                    return Err(format!("terminal already has controller {current}"));
                }
                if current != attachment_id {
                    if let Some(prev) = state.subscribers.get_mut(&current) {
                        prev.controller = false;
                    }
                }
            }
            if state.controller.as_deref() != Some(attachment_id) {
                state.generation = state.generation.saturating_add(1);
                state.controller = Some(attachment_id.to_owned());
            }
        }
        let granted = requested_controller;
        let last_control = if granted { state.generation } else { 0 };
        state.subscribers.insert(
            attachment_id.to_owned(),
            AttachSubscriber {
                events: tx,
                controller: granted,
                last_control,
            },
        );
        if granted {
            let changed = serde_json::json!({
                "type": "controller_changed",
                "attachment_id": state.controller.clone(),
                "generation": state.generation,
            });
            attach_broadcast_locked(&mut state, &changed);
        }
        Ok(AttachGrant {
            controller: granted,
            generation: state.generation,
            events: rx,
        })
    }

    /// Remove an attachment (socket disconnect). When the departing
    /// attachment held control, the generation bumps and the
    /// latest-control subscriber is promoted, with a
    /// `controller_changed` broadcast to the survivors.
    pub(crate) fn detach_subscriber(&self, attachment_id: &str) {
        let mut state = lock(&self.attach);
        let Some(removed) = state.subscribers.remove(attachment_id) else {
            return;
        };
        if removed.controller && state.controller.as_deref() == Some(attachment_id) {
            state.generation = state.generation.saturating_add(1);
            let promoted = attach_promote_latest_locked(&mut state);
            let changed = serde_json::json!({
                "type": "controller_changed",
                "attachment_id": promoted,
                "generation": state.generation,
            });
            attach_broadcast_locked(&mut state, &changed);
        }
    }

    /// `control`/`input` activity (daemon `Control` actor message):
    /// requires the attachment to be subscribed; promotes it to
    /// controller when it is not already (broadcasting
    /// `controller_changed`), then resizes when the size changed
    /// (broadcasting `resized`). Returns `Err` for unknown attachments.
    pub(crate) fn attach_control(&self, attachment_id: &str, cols: u16, rows: u16) -> Result<(), String> {
        let size_changed = self.size() != TerminalSize::new(cols, rows);
        let mut state = lock(&self.attach);
        if !state.subscribers.contains_key(attachment_id) {
            return Err(format!("attachment {attachment_id} is not subscribed"));
        }
        if state.controller.as_deref() != Some(attachment_id) {
            if let Some(current) = state.controller.clone() {
                if let Some(prev) = state.subscribers.get_mut(&current) {
                    prev.controller = false;
                }
            }
            state.generation = state.generation.saturating_add(1);
            state.controller = Some(attachment_id.to_owned());
            let generation = state.generation;
            if let Some(sub) = state.subscribers.get_mut(attachment_id) {
                sub.controller = true;
                sub.last_control = generation;
            }
            let changed = serde_json::json!({
                "type": "controller_changed",
                "attachment_id": attachment_id,
                "generation": state.generation,
            });
            attach_broadcast_locked(&mut state, &changed);
        }
        if size_changed {
            drop(state);
            self.set_size(TerminalSize::new(cols, rows));
            let checkpoint_base64 = self.checkpoint_base64();
            let mut state = lock(&self.attach);
            let resized = serde_json::json!({
                "type": "resized",
                "cols": cols,
                "rows": rows,
                "generation": state.generation,
                "checkpoint_base64": checkpoint_base64,
            });
            attach_broadcast_locked(&mut state, &resized);
        }
        Ok(())
    }

    /// `resize` activity (daemon `Resize` actor message): authorized
    /// when `attachment_id` is the controller, or `None` while no
    /// controller exists. Records the size and always broadcasts
    /// `resized` (upstream `Resize` does not gate on change).
    pub(crate) fn attach_resize(&self, attachment_id: Option<&str>, cols: u16, rows: u16) -> Result<(), String> {
        {
            let state = lock(&self.attach);
            let authorized = match attachment_id {
                None => state.controller.is_none(),
                Some(id) => state.controller.as_deref() == Some(id),
            };
            if !authorized {
                return Err("attachment is not the terminal controller".to_owned());
            }
        }
        self.set_size(TerminalSize::new(cols, rows));
        let checkpoint_base64 = self.checkpoint_base64();
        let mut state = lock(&self.attach);
        let resized = serde_json::json!({
            "type": "resized",
            "cols": cols,
            "rows": rows,
            "generation": state.generation,
            "checkpoint_base64": checkpoint_base64,
        });
        attach_broadcast_locked(&mut state, &resized);
        Ok(())
    }

    /// Whether `attachment_id` may write/resize under the daemon
    /// `authorize_controller` rule: the controller itself, or `None`
    /// while no controller exists.
    #[must_use]
    pub(crate) fn attach_authorized(&self, attachment_id: Option<&str>) -> bool {
        let state = lock(&self.attach);
        match attachment_id {
            None => state.controller.is_none(),
            Some(id) => state.controller.as_deref() == Some(id),
        }
    }

    /// Current controller generation (0 before any controller).
    #[must_use]
    pub(crate) fn attach_generation(&self) -> u64 {
        lock(&self.attach).generation
    }

    /// `true` once every output reader thread has reached EOF (child
    /// exited and its pipes drained into the ring).
    #[must_use]
    pub fn output_complete(&self) -> bool {
        self.output_readers > 0 && lock(&self.output).eof_readers >= self.output_readers
    }

    /// Close stdin, then terminate the direct child and reap it.
    /// Termination goes through the `portable-pty` `Child::kill`
    /// contract for a `std` child: `SIGHUP`, a brief grace poll, then
    /// `SIGKILL` if still running. Idempotent: killing an
    /// already-exited child succeeds. Only the direct child is
    /// signalled (no process-group kill).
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

/// Linux `/proc` foreground scan for a stdio child: among the child
/// pid and its descendants pick the deepest (then highest pid) and
/// report its `comm`. Mirrors upstream's deepest-in-group pick
/// without a PTY foreground group to consult.
#[cfg(target_os = "linux")]
fn foreground_process_linux(root_pid: u32) -> Option<String> {
    let mut parents: HashMap<u32, u32> = HashMap::new();
    let mut names: HashMap<u32, String> = HashMap::new();
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(open) = stat.find('(') else { continue };
        let Some(close) = stat.rfind(')') else { continue };
        if close <= open + 1 {
            continue;
        }
        let name = stat[open + 1..close].to_owned();
        let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        // rest[0] = state, rest[1] = ppid, rest[2] = pgrp.
        let Some(ppid) = rest.get(1).and_then(|v| v.parse::<u32>().ok()) else {
            continue;
        };
        parents.insert(pid, ppid);
        names.insert(pid, name);
    }
    let depth_of = |mut pid: u32| -> Option<usize> {
        let mut depth = 0usize;
        loop {
            if pid == root_pid {
                return Some(depth);
            }
            pid = *parents.get(&pid)?;
            depth += 1;
            if depth > 64 {
                return None;
            }
        }
    };
    let mut best: Option<(usize, u32, String)> = None;
    for (pid, name) in &names {
        let Some(depth) = depth_of(*pid) else { continue };
        let candidate = (depth, *pid, name.clone());
        if best.as_ref().is_none_or(|b| (candidate.0, candidate.1) > (b.0, b.1)) {
            best = Some(candidate);
        }
    }
    best.map(|(_, _, name)| name)
}

/// Session -> selected terminal (`current` in upstream core
/// `PersistentPty`): set when a controller attaches or any
/// subscriber performs control/input activity (core `command()`),
/// or an HTTP resize lands. Read paths validate the id still names
/// a terminal of that session before using it.
static PERSISTENT_SELECTION: std::sync::LazyLock<Mutex<HashMap<String, String>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Record `pty_id` as `session_id`'s selected (current) terminal.
pub fn persistent_select(session_id: &str, pty_id: &str) {
    if session_id.is_empty() || pty_id.is_empty() {
        return;
    }
    PERSISTENT_SELECTION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.to_owned(), pty_id.to_owned());
}

/// The selected terminal for a session, if any.
#[must_use]
pub fn persistent_selected(session_id: &str) -> Option<String> {
    PERSISTENT_SELECTION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .cloned()
}

/// Drop a selection when it still points at `pty_id`.
pub fn persistent_clear_selection(session_id: &str, pty_id: &str) {
    let mut guard = PERSISTENT_SELECTION.lock().unwrap_or_else(|e| e.into_inner());
    if guard.get(session_id).is_some_and(|v| v == pty_id) {
        guard.remove(session_id);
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

    /// Like [`PtyHub::create`] with an explicit create-time
    /// [`TerminalSize`] (see [`PtyHub::create_with_id_env_size`]).
    pub fn create_with_size(&self, cmd: Vec<String>, cwd: PathBuf, size: TerminalSize) -> io::Result<String> {
        loop {
            let id = crate::types::gen_id("pty");
            match self.create_with_id_size(id, cmd.clone(), cwd.clone(), size) {
                Ok(id) => return Ok(id),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }

    /// Spawn `cmd` in `cwd` under a caller-chosen `id` (stdio pipes,
    /// recorded size 80x24).
    ///
    /// Fails with `InvalidInput` for an empty id and `AlreadyExists` for
    /// a duplicate id (checked before spawning, so no child leaks).
    pub fn create_with_id(&self, id: String, cmd: Vec<String>, cwd: PathBuf) -> io::Result<String> {
        self.create_with_id_env(id, cmd, cwd, &[])
    }

    /// Like [`PtyHub::create_with_id`] with a create-time size.
    pub fn create_with_id_size(&self, id: String, cmd: Vec<String>, cwd: PathBuf, size: TerminalSize) -> io::Result<String> {
        self.create_with_id_env_size(id, cmd, cwd, &[], size)
    }

    /// Like [`PtyHub::create_with_id`], with explicit extra environment
    /// entries for the child (daemon-owned `create_pty`).
    pub fn create_with_id_env(&self, id: String, cmd: Vec<String>, cwd: PathBuf, env: &[(String, String)]) -> io::Result<String> {
        self.create_with_id_env_inner(id, cmd, cwd, env, None)
    }

    /// Like [`PtyHub::create_with_id_env`] with an explicit create-time
    /// [`TerminalSize`]: the size is recorded on the handle and, when
    /// the master spawn or the `script`+wrapper chain is available,
    /// becomes the child's real initial winsize
    /// ([`spawn_terminal_clean`]). Without a real PTY the child is a
    /// stdio pipe and the size is record-only. Post-spawn resize is
    /// real on both real-PTY paths (master ioctl, or the
    /// slave-`stty` relay on the `script` fallback) and record-only
    /// on the stdio path.
    pub fn create_with_id_env_size(
        &self,
        id: String,
        cmd: Vec<String>,
        cwd: PathBuf,
        env: &[(String, String)],
        size: TerminalSize,
    ) -> io::Result<String> {
        self.create_with_id_env_inner(id, cmd, cwd, env, Some(size))
    }

    fn create_with_id_env_inner(
        &self,
        id: String,
        cmd: Vec<String>,
        cwd: PathBuf,
        env: &[(String, String)],
        size: Option<TerminalSize>,
    ) -> io::Result<String> {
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
        // Sized creates go through `spawn_terminal_clean`: reader
        // threads in `PtyHandle::new_with_terminal` drain the output
        // stream(s) into the replay ring from spawn. On unix the
        // clean spawn prefers a directly opened PTY pair
        // (`portable-pty`): the child runs on a real PTY slave at the
        // requested initial winsize, the handle keeps the master so
        // post-spawn resize is a real ioctl, and the dependency's
        // `pre_exec` closes every inherited fd >2 before exec (its
        // `/dev/fd` scan), so no ancestor flock (or other harness fd)
        // copy survives into the long-lived child. That fd hygiene
        // is what makes this safe where a bare `script` hub child
        // deadlocked later flock-wrapped cargo runs (it held the
        // lock description forever as an orphan: its pty master
        // never sees stdin EOF). When the master spawn is
        // unavailable, `spawn_terminal_clean` falls back to the
        // `script`+fd-closing-wrapper chain (real initial winsize,
        // post-spawn resize via the slave-`stty` relay), then to the
        // stdio spawn, preserving
        // the spawn-failure contract (missing program/cwd -> `Err`,
        // nothing inserted). Unsized creates keep that stdio spawn
        // unconditionally (the ordinary `pty_create` registration
        // child has no size and no output consumer;
        // `docs/r29-winsize.md` §10 step 2).
        let handle = match size {
            Some(size) => {
                let size = effective_size(size);
                let term = spawn_terminal_clean(&cmd, &cwd, size.cols, size.rows, env)?;
                PtyHandle::new_with_terminal(id.clone(), cmd, cwd, term, size)
            }
            None => {
                let child = spawn_child_env(&cmd, &cwd, true, env)?;
                PtyHandle::new_with_size(id.clone(), cmd, cwd, child, TerminalSize::default())
            }
        };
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

    /// Record a terminal size for a session and, on master-backed
    /// handles, apply it to the running child with a real winsize
    /// ioctl (see [`PtyHandle::set_size`]). Returns `false` when the
    /// id is unknown.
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
fn spawn_buffer_reader<R>(mut reader: R, output: Arc<Mutex<OutputBuffer>>, stdin: Arc<Mutex<Option<Box<dyn Write + Send>>>>)
where
    R: Read + Send + 'static,
{
    std::thread::spawn(move || {
        let mut buffer = [0u8; READ_CHUNK_BYTES];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    let replies = {
                        let mut output = lock(&output);
                        output.append(&buffer[..n]);
                        output.take_replies()
                    };
                    if !replies.is_empty() {
                        let mut stdin_guard = lock(&stdin);
                        if let Some(stdin) = stdin_guard.as_mut() {
                            if stdin.write_all(&replies).is_err() {
                                break;
                            }
                            let _ = stdin.flush();
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        lock(&output).eof_readers += 1;
    });
}

fn spawn_stdin_writer(mut stdin: Box<dyn Write + Send>, mut input_rx: mpsc::Receiver<Vec<u8>>) {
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

/// Terminal outcome of one side of a PTY websocket pump. Upstream
/// `runPtySocket` races its drain and read fibers (`raceFirst`):
/// whichever settles first wins and the loser is interrupted —
/// including a drain blocked inside `write`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PumpOutcome {
    /// Client sent a websocket Close frame.
    ClientClose,
    /// Client stream ended (EOF / receive error).
    ReadEnded,
    /// Input channel to the writer thread closed.
    InputClosed,
    /// Output source ended (`read_range` returned `None`).
    OutputEnded,
    /// Terminal process exited; normal close already sent.
    ProcessExited,
    /// Sink send failed.
    WriteFailed,
    /// Registry reload signalled a close with this code.
    RegistryClose(u16),
    /// Registry signalling channel closed.
    RegistryGone,
}

/// First-terminal-wins outcome cell shared by the two pump tasks
/// and the supervisor of one PTY websocket (r57 two-task pump).
struct PumpTerminal {
    tx: watch::Sender<Option<PumpOutcome>>,
}

impl PumpTerminal {
    fn new() -> Self {
        Self {
            tx: watch::channel(None).0,
        }
    }

    fn subscribe(&self) -> watch::Receiver<Option<PumpOutcome>> {
        self.tx.subscribe()
    }

    /// Record `outcome` if no terminal outcome exists yet; returns
    /// whether this call won the race.
    fn trigger(&self, outcome: PumpOutcome) -> bool {
        self.tx.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(outcome);
                true
            } else {
                false
            }
        })
    }
}

/// Current terminal outcome as seen by a pump side, defaulting to
/// `fallback` when the cell is still empty (lost race with a
/// `changed()` wakeup).
fn stopped_outcome(rx: &watch::Receiver<Option<PumpOutcome>>, fallback: PumpOutcome) -> PumpOutcome {
    (*rx.borrow()).unwrap_or(fallback)
}

/// Result of a pump send raced against the terminal cell.
enum PumpSend {
    Sent,
    WriteFailed,
    Stopped,
}

/// Send one frame unless a terminal outcome has been recorded.
/// A blocked send loses to the terminal cell (upstream interrupts
/// the blocked drain); the in-flight frame is dropped, matching
/// `raceFirst` cancellation.
async fn send_unless_stopped<S>(sink: &mut S, message: Message, stopped: &mut watch::Receiver<Option<PumpOutcome>>) -> PumpSend
where
    S: futures_util::Sink<Message> + Unpin,
{
    if stopped.borrow().is_some() {
        return PumpSend::Stopped;
    }
    tokio::select! {
        biased;
        _ = stopped.changed() => PumpSend::Stopped,
        result = sink.send(message) => {
            if result.is_ok() { PumpSend::Sent } else { PumpSend::WriteFailed }
        }
    }
}

/// Forward one input chunk to the writer-thread channel unless a
/// terminal outcome has been recorded (same race as
/// [`send_unless_stopped`]).
async fn send_input_unless_stopped<T>(tx: &mpsc::Sender<T>, value: T, stopped: &mut watch::Receiver<Option<PumpOutcome>>) -> PumpSend {
    if stopped.borrow().is_some() {
        return PumpSend::Stopped;
    }
    tokio::select! {
        biased;
        _ = stopped.changed() => PumpSend::Stopped,
        result = tx.send(value) => {
            if result.is_ok() { PumpSend::Sent } else { PumpSend::WriteFailed }
        }
    }
}

/// Run `f` at most once across pump-teardown paths (detach is
/// already idempotent underneath; this pins the single call site).
struct DetachOnce(std::sync::atomic::AtomicBool);

impl DetachOnce {
    const fn new() -> Self {
        Self(std::sync::atomic::AtomicBool::new(false))
    }

    fn run(&self, f: impl FnOnce()) {
        if !self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
            f();
        }
    }
}

/// Number of live ordinary PTY sockets currently registered (one per
/// running [`ws_handler`]).
#[must_use]
#[allow(dead_code)]
/// Serializes tests that assert exact global [`PTY_SOCKETS`]
/// counts (registry test + classic-handler socket test below).
#[cfg(test)]
pub(super) static PTY_REGISTRY_TEST_SERIAL: Mutex<()> = Mutex::new(());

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

/// Normal-closure frame sent after a terminal `exited` event
/// (upstream `runPtySocket` queues `CloseEvent(1000)` on end: code
/// 1000, empty reason).
fn normal_close_frame() -> Message {
    Message::Close(Some(axum::extract::ws::CloseFrame {
        code: 1000,
        reason: "".into(),
    }))
}

/// Close frame carrying an explicit code and reason (ordinary connect
/// `4404` "session exited"/"session not found").
fn reason_close_frame(code: u16, reason: &'static str) -> Message {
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
/// recognised by [`parse_resize`], which is recorded and, on a
/// master-backed spawn, applied with a real winsize ioctl. stdout and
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
    // Prefer a directly opened PTY master (real post-spawn resize,
    // fd-scrubbed child via the dependency's `pre_exec`); fall back
    // to the `script`/stdio spawn when the master spawn is
    // unavailable (non-unix, `openpty` failure).
    let term = match spawn_terminal_master(&cmd, &cwd, 80, 24, &[]) {
        Ok(term) => term,
        Err(master_err) => {
            tracing::debug!(
                "pty_ws: master pty spawn unavailable for {cmd:?} in {}: {master_err}; falling back to script/stdio spawn",
                cwd.display()
            );
            match spawn_terminal(&cmd, &cwd, 80, 24) {
                Ok(term) => term,
                Err(err) => {
                    tracing::warn!("pty_ws: failed to spawn {cmd:?} in {}: {err}", cwd.display());
                    let _ = ws
                        .send(Message::Text(format!("pty_ws: failed to spawn shell: {err}\n").into()))
                        .await;
                    let _ = ws.send(Message::Close(None)).await;
                    unregister_pty_socket(socket_id);
                    return;
                }
            }
        }
    };
    // `script` fallback (real PTY, no retained master): post-spawn
    // resize goes through the slave-`stty` relay keyed by the script
    // pid (see `script_fallback_resize`); stdio fallback stays None.
    let script_fallback_pid = (term.is_real_pty && term.master.is_none())
        .then(|| term.child.process_id().unwrap_or(0))
        .filter(|pid| *pid > 0);
    let script_slave_cache = Mutex::new(None);
    let mut child = term.child;
    let master = term.master;
    let Some(stdin) = term.stdin else {
        let _ = ws.send(Message::Close(None)).await;
        unregister_pty_socket(socket_id);
        kill_and_wait(&mut *child);
        return;
    };

    let (output_tx, mut output_rx) = mpsc::channel::<Vec<u8>>(OUTPUT_CHANNEL_CAPACITY);
    if let Some(stdout) = term.stdout {
        spawn_reader(stdout, output_tx.clone());
    }
    if let Some(stderr) = term.stderr {
        spawn_reader(stderr, output_tx.clone());
    }
    drop(output_tx);
    // Each reader thread owns a sender clone: output_rx reaches EOF
    // only once every reader thread has finished (child exited /
    // streams closed).
    let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>(INPUT_CHANNEL_CAPACITY);
    spawn_stdin_writer(stdin, input_rx);

    let last_size = Arc::new(Mutex::new(TerminalSize::default()));
    let script_slave_cache = Arc::new(script_slave_cache);
    // Two-task pump (r60): same split as ordinary/attached/daemon.
    // Classic semantics preserved verbatim: binary input is NOT
    // UTF-8 gated, a client Close ends via the former Close(None)
    // attempt (tungstenite refuses send-after-closing, as before),
    // the registry-close peer drain stays, and the post-loop
    // kill+reap is unchanged.
    let (mut write_half, read_half) = ws.split();
    let terminal = Arc::new(PumpTerminal::new());

    let out_terminal = Arc::clone(&terminal);
    let mut out_task = tokio::spawn(async move {
        let mut output_rx = output_rx;
        let mut stopped = out_terminal.subscribe();
        let outcome = loop {
            if stopped.borrow().is_some() {
                break stopped_outcome(&stopped, PumpOutcome::OutputEnded);
            }
            tokio::select! {
                biased;
                _ = stopped.changed() => {
                    break stopped_outcome(&stopped, PumpOutcome::OutputEnded);
                }
                output = output_rx.recv() => {
                    match output {
                        Some(bytes) => {
                            match send_unless_stopped(&mut write_half, output_frame(&bytes), &mut stopped).await {
                                PumpSend::Sent => {}
                                PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::OutputEnded),
                                PumpSend::WriteFailed => {
                                    out_terminal.trigger(PumpOutcome::WriteFailed);
                                    break PumpOutcome::WriteFailed;
                                }
                            }
                        }
                        None => {
                            out_terminal.trigger(PumpOutcome::OutputEnded);
                            break PumpOutcome::OutputEnded;
                        }
                    }
                }
            }
        };
        match outcome {
            PumpOutcome::RegistryClose(code) => {
                let _ = write_half.send(pty_close_frame(code)).await;
            }
            PumpOutcome::ClientClose
            | PumpOutcome::ReadEnded
            | PumpOutcome::InputClosed
            | PumpOutcome::OutputEnded
            | PumpOutcome::WriteFailed
            | PumpOutcome::RegistryGone
            | PumpOutcome::ProcessExited => {
                let _ = write_half.send(Message::Close(None)).await;
            }
        }
        outcome
    });

    let in_terminal = Arc::clone(&terminal);
    let in_tx = input_tx.clone();
    let in_master = master.clone();
    let in_script_pid = script_fallback_pid;
    let in_slave_cache = Arc::clone(&script_slave_cache);
    let in_last_size = Arc::clone(&last_size);
    let mut in_task = tokio::spawn(async move {
        let mut read_half = read_half;
        let mut stopped = in_terminal.subscribe();
        let outcome = loop {
            if let Some(done) = *stopped.borrow() {
                break done;
            }
            tokio::select! {
                biased;
                _ = stopped.changed() => {
                    break stopped_outcome(&stopped, PumpOutcome::ReadEnded);
                }
                message = read_half.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            let text = text.to_string();
                            if let Some(size) = parse_resize(&text) {
                                *lock(&in_last_size) = size;
                                if let Some(master) = &in_master {
                                    master_resize(master, size);
                                } else if let Some(pid) = in_script_pid {
                                    script_fallback_resize(pid, &in_slave_cache, size);
                                }
                                tracing::debug!(
                                    "pty_ws: resize cols={} rows={} (real ioctl on master/`script`-fallback spawn, record-only on stdio)",
                                    size.cols,
                                    size.rows
                                );
                                continue;
                            }
                            match send_input_unless_stopped(&in_tx, text.into_bytes(), &mut stopped).await {
                                PumpSend::Sent => {}
                                PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::InputClosed),
                                PumpSend::WriteFailed => {
                                    in_terminal.trigger(PumpOutcome::InputClosed);
                                    break PumpOutcome::InputClosed;
                                }
                            }
                        }
                        Some(Ok(Message::Binary(bytes))) => {
                            match send_input_unless_stopped(&in_tx, bytes.to_vec(), &mut stopped).await {
                                PumpSend::Sent => {}
                                PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::InputClosed),
                                PumpSend::WriteFailed => {
                                    in_terminal.trigger(PumpOutcome::InputClosed);
                                    break PumpOutcome::InputClosed;
                                }
                            }
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        Some(Ok(Message::Close(_))) => {
                            in_terminal.trigger(PumpOutcome::ClientClose);
                            break PumpOutcome::ClientClose;
                        }
                        None => {
                            in_terminal.trigger(PumpOutcome::ReadEnded);
                            break PumpOutcome::ReadEnded;
                        }
                        Some(Err(err)) => {
                            tracing::debug!("pty_ws: websocket receive ended: {err}");
                            in_terminal.trigger(PumpOutcome::ReadEnded);
                            break PumpOutcome::ReadEnded;
                        }
                    }
                }
            }
        };
        if let PumpOutcome::RegistryClose(_) = outcome {
            // Former close-arm peer drain: let the client's close
            // echo arrive (up to 500ms) before the output tail runs.
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                while let Some(Ok(message)) = read_half.next().await {
                    if matches!(message, Message::Close(_)) {
                        break;
                    }
                }
            })
            .await;
        }
        outcome
    });

    tokio::select! {
        biased;
        close_code = close_rx.recv() => {
            terminal.trigger(match close_code {
                Some(code) => PumpOutcome::RegistryClose(code),
                None => PumpOutcome::RegistryGone,
            });
        }
        _ = &mut out_task => {}
        _ = &mut in_task => {}
    }
    // First terminal wins: give both pumps a bounded grace to run
    // their tails, then abort as backstop.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !(out_task.is_finished() && in_task.is_finished()) {
        if Instant::now() >= deadline {
            out_task.abort();
            in_task.abort();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Handles dropped here: tasks are finished (or aborted);
    // awaiting a JoinHandle already polled to Ready in the
    // supervisor select would hang.
    unregister_pty_socket(socket_id);
    {
        let last_size = lock(&last_size);
        tracing::debug!("pty_ws: closing stdio shell cols={} rows={}", last_size.cols, last_size.rows);
    }
    drop(input_tx);
    // Kill + reap off the async runtime: wait() blocks until the child
    // is reaped (prompt after SIGKILL, barring an uninterruptible sleep).
    let _ = tokio::task::spawn_blocking(move || {
        let mut child = child;
        kill_and_wait(&mut *child);
    })
    .await;
}

/// Connection parameters for one persistent-PTY WebSocket attach,
/// parsed by the route handler from the connect query
/// (`cursor`/`attachment_id`/`role`/`takeover`/`input_protocol`)
/// plus the attach-time `Info` value the route already computed.
#[derive(Debug, Clone)]
pub struct PersistentAttachParams {
    /// Absolute replay cursor (upstream `cursor`, default 0).
    pub cursor: u64,
    /// Attachment id (`attachment_id` query or a generated id).
    pub attachment_id: String,
    /// Requested role is controller (`role` absent or `controller`).
    pub role_controller: bool,
    /// `takeover=true` query flag.
    pub takeover: bool,
    /// Framed input negotiated (`input_protocol=1`).
    pub framed_input: bool,
    /// Process-time `Info` value (routes-built); refreshed from the
    /// live handle/daemon before the `attached` frame is sent.
    pub info: serde_json::Value,
    /// Owning session id for selection recording (may be empty).
    pub session_id: String,
}

fn ws_text_json(value: &serde_json::Value) -> Message {
    Message::Text(serde_json::to_string(value).unwrap_or_default().into())
}

/// Close frame for a terminal that cannot be attached (upstream
/// server handler queues `CloseEvent(4404, "terminal unavailable")`
/// when the daemon attach fails).
pub fn terminal_unavailable_close() -> Message {
    Message::Close(Some(axum::extract::ws::CloseFrame {
        code: 4404,
        reason: "terminal unavailable".into(),
    }))
}

/// Upgrade-then-close handler for attaches naming a missing
/// terminal (upstream upgrades first, then closes 4404).
pub async fn ws_handler_terminal_unavailable(mut ws: WebSocket) {
    let _ = ws.send(terminal_unavailable_close()).await;
}

/// Convert one daemon-shaped broadcast event (as stored in
/// [`AttachState`]) to the upstream WebSocket shape:
/// `controller_changed.attachment_id` -> `attachmentID` (omitted when
/// null), `resized.checkpoint_base64` -> `checkpoint`, `exited`
/// `exit_code`/`final_offset` -> `exitCode`/`finalOffset`.
pub(crate) fn daemon_event_to_ws(event: &serde_json::Value) -> serde_json::Value {
    let ty = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match ty {
        "controller_changed" => {
            let mut out = serde_json::json!({"type": "controller_changed"});
            if let Some(id) = event.get("attachment_id").and_then(|v| v.as_str()) {
                out["attachmentID"] = serde_json::json!(id);
            }
            out["generation"] = event.get("generation").cloned().unwrap_or(serde_json::json!(0));
            out
        }
        "resized" => serde_json::json!({
            "type": "resized",
            "cols": event.get("cols").cloned().unwrap_or(serde_json::json!(0)),
            "rows": event.get("rows").cloned().unwrap_or(serde_json::json!(0)),
            "generation": event.get("generation").cloned().unwrap_or(serde_json::json!(0)),
            "checkpoint": event.get("checkpoint_base64").cloned().unwrap_or(serde_json::json!("")),
        }),
        "exited" => {
            let mut out = serde_json::json!({"type": "exited"});
            if let Some(code) = event.get("exit_code").and_then(|v| v.as_i64()) {
                out["exitCode"] = serde_json::json!(code);
            }
            out["finalOffset"] = event.get("final_offset").cloned().unwrap_or(serde_json::json!(0));
            out
        }
        _ => event.clone(),
    }
}

/// Parse one input-protocol-1 frame: byte 0 = type (0 control,
/// 1 input), BE u16 cols at 1, BE u16 rows at 3, payload at 5.
/// `None` for short frames, unknown types, or zero dimensions
/// (upstream server handler ignores those).
fn parse_framed_input(bytes: &[u8]) -> Option<(u8, u16, u16)> {
    if bytes.len() < 5 {
        return None;
    }
    let ty = bytes[0];
    if ty != 0 && ty != 1 {
        return None;
    }
    let cols = u16::from_be_bytes([bytes[1], bytes[2]]);
    let rows = u16::from_be_bytes([bytes[3], bytes[4]]);
    if cols == 0 || rows == 0 {
        return None;
    }
    Some((ty, cols, rows))
}

/// Effective title for an attach-time Info value given the handle's
/// current shell (OSC) title: user title wins, then shell title,
/// then the Info title captured at route time.
fn attached_effective_title(info: &serde_json::Value, shell_title: Option<String>) -> String {
    if let Some(user) = info.get("userTitle").and_then(|v| v.as_str()) {
        if !user.is_empty() {
            return user.to_owned();
        }
    }
    if let Some(shell) = shell_title {
        return shell;
    }
    info.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned()
}

/// Attach one WebSocket to an existing persistent hub terminal
/// ([`PtyHandle`]), speaking the upstream connect protocol
/// (`packages/server/src/handlers/persistent-pty.ts`): first an
/// `attached` JSON frame (attachmentID, inputProtocol, refreshed
/// Info, granted role, generation, replay offsets), then the replay
/// range `[max(cursor, head), tail)` as one **binary** frame, then
/// `replay_complete`; live output follows as binary frames and
/// daemon events (`resized`/`controller_changed`/`title_changed`/
/// `foreground_process_changed`/`exited`) as JSON text frames.
/// String frames are therefore always JSON, never raw shell output.
///
/// Input: with `input_protocol=1`, frames are the 5-byte-header
/// control/input shapes (see [`parse_framed_input`]); without it,
/// raw text/binary frames are input bytes. Both paths run the
/// daemon `control` (+bytes) semantics via
/// [`PtyHandle::attach_control`]: the sender is promoted to
/// controller (broadcasting `controller_changed`), a size change
/// broadcasts `resized`, and the session selection is recorded. A
/// lone `0x04` input byte closes the child's stdin instead of being
/// written (the stdio analogue of canonical-mode `^D` EOF, which
/// ends a `read` in the shell).
///
/// Replay semantics are unchanged from the daemon subscribe path:
/// cursor replay first (no re-run), bytes appended during replay
/// are neither lost nor duplicated (ring read-and-advance under the
/// output lock, polled every 10 ms). A cursor past the next write
/// offset, or a controller attach refused by the takeover rule,
/// closes with 4404 `terminal unavailable`. Disconnect detaches
/// only this socket (promoting the next controller): the hub child
/// and its ring survive. The socket is registered in the
/// live-socket registry for reload closes (1012) like [`ws_handler`].
/// Input arriving before the attach handshake completes is dropped
/// (upstream `onMessage` drops pre-attach input); after the `exited`
/// frame the socket closes 1000 with an empty reason, and a clean
/// client close is echoed by flushing tungstenite's queued reply.
pub async fn ws_handler_attached(mut ws: WebSocket, handle: PtyHandle, params: PersistentAttachParams) {
    let (close_tx, mut close_rx) = mpsc::unbounded_channel::<u16>();
    let socket_id = register_pty_socket(close_tx);

    let Some(range) = handle.read_range(params.cursor) else {
        let _ = ws.send(terminal_unavailable_close()).await;
        unregister_pty_socket(socket_id);
        return;
    };
    let grant = match handle.attach_subscribe(&params.attachment_id, params.role_controller, params.takeover) {
        Ok(grant) => grant,
        Err(_) => {
            let _ = ws.send(terminal_unavailable_close()).await;
            unregister_pty_socket(socket_id);
            return;
        }
    };
    if grant.controller {
        persistent_select(&params.session_id, &handle.id);
    }

    // Attach-time Info, refreshed from the live handle.
    let mut info = params.info.clone();
    if !info.is_object() {
        let (command, args) = match handle.cmd.split_first() {
            Some((first, rest)) => (first.clone(), rest.to_vec()),
            None => (DEFAULT_SHELL.to_owned(), Vec::new()),
        };
        info = serde_json::json!({
            "id": handle.id,
            "title": "",
            "command": command,
            "args": args,
            "cwd": handle.cwd.display().to_string(),
            "status": handle.status(),
            "pid": handle.pid,
            "sessionID": params.session_id,
            "userTitle": serde_json::Value::Null,
            "foregroundProcess": serde_json::Value::Null,
            "size": {"cols": 80, "rows": 24},
            "output": {"head": 0, "tail": 0},
        });
    }
    let size = handle.size();
    let info_title = attached_effective_title(&info, handle.shell_title());
    if let Some(obj) = info.as_object_mut() {
        obj.insert("id".to_string(), serde_json::json!(handle.id));
        obj.insert("pid".to_string(), serde_json::json!(handle.pid));
        obj.insert("status".to_string(), serde_json::json!(handle.status()));
        obj.insert("size".to_string(), serde_json::json!({"cols": size.cols, "rows": size.rows}));
        obj.insert("output".to_string(), handle.output_value());
        let foreground = handle.foreground_process();
        obj.insert(
            "foregroundProcess".to_string(),
            foreground.map_or(serde_json::Value::Null, |name| serde_json::json!(name)),
        );
        obj.insert("title".to_string(), serde_json::json!(info_title));
        if !params.session_id.is_empty() {
            obj.insert("sessionID".to_string(), serde_json::json!(params.session_id));
        }
    }

    let attached_frame = serde_json::json!({
        "type": "attached",
        "attachmentID": params.attachment_id,
        "inputProtocol": if params.framed_input { 1 } else { 0 },
        "info": info,
        "role": if grant.controller { "controller" } else { "observer" },
        "generation": grant.generation,
        "replay": {
            "requestedOffset": range.requested_offset,
            "availableOffset": range.available_offset,
            "endOffset": range.end_offset,
            "truncated": range.truncated,
        },
    });
    let replay_complete = serde_json::json!({
        "type": "replay_complete",
        "endOffset": range.end_offset,
    });
    let mut last_offset = range.end_offset;

    // Drop input that arrived before the attach completed (upstream
    // `onMessage` drops input while `attachment` is unset,
    // `handlers/persistent-pty.ts:285`; upstream sets `attachment`
    // when the subscribe returns, before the attached/replay frames
    // stream): drain every frame already buffered at this point —
    // a zero-timeout poll consumes at most the frames that arrived
    // during the attach preparation above — without waiting for new
    // ones, and before the `attached` frame is sent. Frames arriving
    // after the drain (e.g. a client typing as soon as the replay
    // binary lands, before `replay_complete`) reach the loop. A peer
    // close seen here skips the sends and the main loop entirely
    // (cleanup still echoes it, see below).
    let mut client_close_received = false;
    let mut ended_early = false;
    loop {
        match tokio::time::timeout(Duration::ZERO, ws.next()).await {
            Ok(Some(Ok(Message::Close(_)))) => {
                client_close_received = true;
                break;
            }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) | Ok(None) => {
                ended_early = true;
                break;
            }
            Err(_) => break,
        }
    }

    let mut send_failed = false;
    if !client_close_received && !ended_early {
        send_failed = ws.send(ws_text_json(&attached_frame)).await.is_err();
    }
    if !send_failed && !client_close_received && !ended_early && !range.bytes.is_empty() {
        send_failed = ws.send(Message::Binary(range.bytes.clone().into())).await.is_err();
    }
    if !send_failed && !client_close_received && !ended_early {
        send_failed = ws.send(ws_text_json(&replay_complete)).await.is_err();
    }
    if send_failed {
        handle.detach_subscriber(&params.attachment_id);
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

    let events_rx = Arc::new(Mutex::new(grant.events));

    if client_close_received || ended_early {
        // Former main-loop immediate break: detach, echo the peer
        // close (or attempt a close on the dead stream), done.
        handle.detach_subscriber(&params.attachment_id);
        unregister_pty_socket(socket_id);
        if client_close_received {
            let _ = tokio::time::timeout(Duration::from_millis(500), ws.flush()).await;
        } else {
            let _ = ws.send(Message::Close(None)).await;
        }
        drop(input_tx);
        return;
    }

    // Two-task pump (r57 phase 3): same split as the ordinary
    // handler — output task owns the sink half (10ms tick verbatim:
    // broadcast events, binary output, title, foreground, exited),
    // input task owns the stream half (framed/unframed delivery
    // verbatim). The events receiver stays in an `Arc<Mutex<_>>`
    // whose supervisor clone outlives both tasks, so the hub's
    // lazy subscriber removal cannot drop it (and double-bump the
    // generation) before the supervisor's detach.
    let (mut write_half, read_half) = ws.split();
    let terminal = Arc::new(PumpTerminal::new());

    let out_terminal = Arc::clone(&terminal);
    let out_handle = handle.clone();
    let out_events = Arc::clone(&events_rx);
    let out_info = info.clone();
    let mut out_task = tokio::spawn(async move {
        let mut stopped = out_terminal.subscribe();
        let mut last_title = attached_effective_title(&out_info, out_handle.shell_title());
        let mut last_foreground = out_handle.foreground_process();
        let mut tick_count: u64 = 0;
        let mut exited_sent = false;
        let mut last_write = Instant::now();
        let outcome = loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            tick_count = tick_count.saturating_add(1);
            if stopped.borrow().is_some() {
                break stopped_outcome(&stopped, PumpOutcome::OutputEnded);
            }
            // Broadcast events queued since the last tick: drain
            // the std channel under a short lock (never held across
            // an await), then send in order.
            let queued: Vec<serde_json::Value> = {
                let mut rx = lock(&out_events);
                let mut drained = Vec::new();
                loop {
                    match rx.try_recv() {
                        Ok(event) => drained.push(event),
                        Err(std::sync::mpsc::TryRecvError::Empty | std::sync::mpsc::TryRecvError::Disconnected) => break,
                    }
                }
                drained
            };
            let mut event_stop: Option<PumpOutcome> = None;
            for event in queued {
                match send_unless_stopped(&mut write_half, ws_text_json(&daemon_event_to_ws(&event)), &mut stopped).await {
                    PumpSend::Sent => last_write = Instant::now(),
                    PumpSend::Stopped => {
                        event_stop = Some(stopped_outcome(&stopped, PumpOutcome::OutputEnded));
                        break;
                    }
                    PumpSend::WriteFailed => {
                        event_stop = Some(PumpOutcome::WriteFailed);
                        break;
                    }
                }
            }
            if let Some(stop) = event_stop {
                if stop == PumpOutcome::WriteFailed {
                    out_terminal.trigger(PumpOutcome::WriteFailed);
                }
                break stop;
            }
            let Some(range) = out_handle.read_range(last_offset) else {
                out_terminal.trigger(PumpOutcome::OutputEnded);
                break PumpOutcome::OutputEnded;
            };
            if !range.bytes.is_empty() {
                last_offset = range.end_offset;
                match send_unless_stopped(&mut write_half, Message::Binary(range.bytes.into()), &mut stopped).await {
                    PumpSend::Sent => last_write = Instant::now(),
                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::OutputEnded),
                    PumpSend::WriteFailed => {
                        out_terminal.trigger(PumpOutcome::WriteFailed);
                        break PumpOutcome::WriteFailed;
                    }
                }
            }
            let title = attached_effective_title(&out_info, out_handle.shell_title());
            if title != last_title {
                last_title = title.clone();
                let frame = serde_json::json!({"type": "title_changed", "title": title});
                match send_unless_stopped(&mut write_half, ws_text_json(&frame), &mut stopped).await {
                    PumpSend::Sent => last_write = Instant::now(),
                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::OutputEnded),
                    PumpSend::WriteFailed => {
                        out_terminal.trigger(PumpOutcome::WriteFailed);
                        break PumpOutcome::WriteFailed;
                    }
                }
            }
            if tick_count % 10 == 0 {
                let foreground = out_handle.foreground_process();
                if foreground != last_foreground {
                    last_foreground = foreground.clone();
                    let frame = serde_json::json!({
                        "type": "foreground_process_changed",
                        "process": foreground,
                    });
                    match send_unless_stopped(&mut write_half, ws_text_json(&frame), &mut stopped).await {
                        PumpSend::Sent => last_write = Instant::now(),
                        PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::OutputEnded),
                        PumpSend::WriteFailed => {
                            out_terminal.trigger(PumpOutcome::WriteFailed);
                            break PumpOutcome::WriteFailed;
                        }
                    }
                }
            }
            if keepalive_due(last_write.elapsed()) {
                match send_unless_stopped(&mut write_half, keepalive_message(), &mut stopped).await {
                    PumpSend::Sent => last_write = Instant::now(),
                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::OutputEnded),
                    PumpSend::WriteFailed => {
                        out_terminal.trigger(PumpOutcome::WriteFailed);
                        break PumpOutcome::WriteFailed;
                    }
                }
            }
            if !out_handle.is_alive() && out_handle.output_complete() && last_offset >= out_handle.output_tail() {
                if !exited_sent {
                    exited_sent = true;
                    let mut frame = serde_json::json!({"type": "exited"});
                    if let Some(code) = out_handle.exit_code() {
                        frame["exitCode"] = serde_json::json!(code);
                    }
                    frame["finalOffset"] = serde_json::json!(last_offset);
                    let _ = write_half.send(ws_text_json(&frame)).await;
                }
                out_terminal.trigger(PumpOutcome::ProcessExited);
                break PumpOutcome::ProcessExited;
            }
        };
        // Tail sends (verbatim former post-loop close behavior).
        match outcome {
            PumpOutcome::RegistryClose(code) => {
                let _ = write_half.send(pty_close_frame(code)).await;
            }
            PumpOutcome::ProcessExited => {
                let _ = write_half.send(normal_close_frame()).await;
            }
            PumpOutcome::ClientClose => {
                let _ = tokio::time::timeout(Duration::from_millis(500), write_half.flush()).await;
            }
            PumpOutcome::OutputEnded
            | PumpOutcome::ReadEnded
            | PumpOutcome::InputClosed
            | PumpOutcome::WriteFailed
            | PumpOutcome::RegistryGone => {
                let _ = write_half.send(Message::Close(None)).await;
            }
        }
        outcome
    });

    let in_terminal = Arc::clone(&terminal);
    let in_handle = handle.clone();
    let in_tx = input_tx.clone();
    let in_attachment_id = params.attachment_id.clone();
    let in_session_id = params.session_id.clone();
    let in_framed = params.framed_input;
    let mut in_task = tokio::spawn(async move {
        let mut read_half = read_half;
        let mut stopped = in_terminal.subscribe();
        let outcome = loop {
            if let Some(done) = *stopped.borrow() {
                break done;
            }
            tokio::select! {
                biased;
                _ = stopped.changed() => {
                    break stopped_outcome(&stopped, PumpOutcome::ReadEnded);
                }
                message = read_half.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            let text = text.to_string();
                            if in_framed {
                                let bytes = text.into_bytes();
                                if let Some((ty, cols, rows)) = parse_framed_input(&bytes) {
                                    if in_handle.attach_control(&in_attachment_id, cols, rows).is_ok() {
                                        persistent_select(&in_session_id, &in_handle.id);
                                        if ty == 1 {
                                            let payload = &bytes[5..];
                                            if payload == [4] {
                                                in_handle.close_stdin();
                                            } else {
                                                match send_input_unless_stopped(&in_tx, payload.to_vec(), &mut stopped).await {
                                                    PumpSend::Sent => {}
                                                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::InputClosed),
                                                    PumpSend::WriteFailed => {
                                                        in_terminal.trigger(PumpOutcome::InputClosed);
                                                        break PumpOutcome::InputClosed;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            if let Some(size) = parse_resize(&text) {
                                in_handle.set_size(size);
                                persistent_select(&in_session_id, &in_handle.id);
                                continue;
                            }
                            let current = in_handle.size();
                            if in_handle.attach_control(&in_attachment_id, current.cols, current.rows).is_ok() {
                                persistent_select(&in_session_id, &in_handle.id);
                            }
                            let bytes = text.into_bytes();
                            if bytes == [4] {
                                in_handle.close_stdin();
                            } else {
                                match send_input_unless_stopped(&in_tx, bytes, &mut stopped).await {
                                    PumpSend::Sent => {}
                                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::InputClosed),
                                    PumpSend::WriteFailed => {
                                        in_terminal.trigger(PumpOutcome::InputClosed);
                                        break PumpOutcome::InputClosed;
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Binary(bytes))) => {
                            let bytes = bytes.to_vec();
                            if in_framed {
                                if let Some((ty, cols, rows)) = parse_framed_input(&bytes) {
                                    if in_handle.attach_control(&in_attachment_id, cols, rows).is_ok() {
                                        persistent_select(&in_session_id, &in_handle.id);
                                        if ty == 1 {
                                            let payload = &bytes[5..];
                                            if payload == [4] {
                                                in_handle.close_stdin();
                                            } else {
                                                match send_input_unless_stopped(&in_tx, payload.to_vec(), &mut stopped).await {
                                                    PumpSend::Sent => {}
                                                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::InputClosed),
                                                    PumpSend::WriteFailed => {
                                                        in_terminal.trigger(PumpOutcome::InputClosed);
                                                        break PumpOutcome::InputClosed;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            let current = in_handle.size();
                            if in_handle.attach_control(&in_attachment_id, current.cols, current.rows).is_ok() {
                                persistent_select(&in_session_id, &in_handle.id);
                            }
                            if bytes == [4] {
                                in_handle.close_stdin();
                            } else {
                                match send_input_unless_stopped(&in_tx, bytes, &mut stopped).await {
                                    PumpSend::Sent => {}
                                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::InputClosed),
                                    PumpSend::WriteFailed => {
                                        in_terminal.trigger(PumpOutcome::InputClosed);
                                        break PumpOutcome::InputClosed;
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        Some(Ok(Message::Close(_))) => {
                            in_terminal.trigger(PumpOutcome::ClientClose);
                            break PumpOutcome::ClientClose;
                        }
                        None => {
                            in_terminal.trigger(PumpOutcome::ReadEnded);
                            break PumpOutcome::ReadEnded;
                        }
                        Some(Err(err)) => {
                            tracing::debug!("pty_ws: attached websocket receive ended: {err}");
                            in_terminal.trigger(PumpOutcome::ReadEnded);
                            break PumpOutcome::ReadEnded;
                        }
                    }
                }
            }
        };
        if let PumpOutcome::RegistryClose(_) = outcome {
            // Former close-arm peer drain: let the client's close
            // echo arrive (up to 500ms) before the output tail runs.
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                while let Some(Ok(message)) = read_half.next().await {
                    if matches!(message, Message::Close(_)) {
                        break;
                    }
                }
            })
            .await;
        }
        outcome
    });

    tokio::select! {
        biased;
        close_code = close_rx.recv() => {
            terminal.trigger(match close_code {
                Some(code) => PumpOutcome::RegistryClose(code),
                None => PumpOutcome::RegistryGone,
            });
        }
        _ = &mut out_task => {}
        _ = &mut in_task => {}
    }
    // First terminal wins: give both pumps a bounded grace to run
    // their tails, then abort as backstop.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !(out_task.is_finished() && in_task.is_finished()) {
        if Instant::now() >= deadline {
            out_task.abort();
            in_task.abort();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Handles dropped here: tasks are finished (or aborted);
    // awaiting a JoinHandle already polled to Ready in the
    // supervisor select would hang.

    let exited = *terminal.tx.borrow() == Some(PumpOutcome::ProcessExited);
    let detach_once = DetachOnce::new();
    detach_once.run(|| handle.detach_subscriber(&params.attachment_id));
    if exited {
        // Upstream core removes a terminal that exits while visible
        // (attached): forget the meta (the child is already exited).
        if let Some(num) = handle.id.strip_prefix("pty_persistent_").and_then(|s| s.parse::<u64>().ok()) {
            let _ = crate::routes_misc::persistent_daemon_terminate(num);
        }
    }
    unregister_pty_socket(socket_id);
    drop(input_tx);
    // Detach only: the hub child and its captured ring survive for the
    // next attach / snapshot (persistent-terminal semantics).
}

/// WebSocket handler for the ordinary `/api/pty/{ptyID}/connect` route.
///
/// Attaches to the existing hub child ([`PtyHandle`]) using the same
/// subscriber/replay machinery as [`ws_handler_attached`], but speaks
/// the ordinary PTY transport protocol (`handlers/pty.ts` +
/// `PtyProtocol`): retained output is replayed as raw terminal chunks
/// (valid UTF-8 as text, otherwise binary), followed by one binary
/// cursor meta frame (`0x00` + `{"cursor":N}`), followed by live output
/// as raw text/binary chunks. Text and binary input frames are forwarded
/// to the child's stdin (`decodeInput` semantics: invalid UTF-8 binary
/// input is dropped); a JSON resize frame recognised by [`parse_resize`]
/// (e.g. `{"cols":120,"rows":40}`) is applied through
/// [`PtyHandle::set_size`] instead of being written to the terminal.
///
/// `cursor`: `None` replays the full retained buffer, `Some(-1)` starts
/// at the current end, and a non-negative offset replays from that
/// absolute output offset (clamped to the retained ring). Disconnect
/// detaches only this socket: the hub child and its replay ring survive
/// for reconnects. An exited session closes with `4404` `"session exited"`
/// before any frame; a session that vanished before attach closes `4404`
/// `"session not found"`.
pub async fn ws_handler_ordinary(mut ws: WebSocket, handle: PtyHandle, cursor: Option<i64>) {
    let (close_tx, mut close_rx) = mpsc::unbounded_channel::<u16>();
    let socket_id = register_pty_socket(close_tx);

    if !handle.is_alive() {
        let _ = ws.send(reason_close_frame(4404, "session exited")).await;
        unregister_pty_socket(socket_id);
        return;
    }
    let attachment_id = crate::types::gen_id("attach");
    let grant = match handle.attach_subscribe(&attachment_id, false, false) {
        Ok(grant) => grant,
        Err(_) => {
            let _ = ws.send(reason_close_frame(4404, "session not found")).await;
            unregister_pty_socket(socket_id);
            return;
        }
    };
    // Keep the broadcast receiver alive for the lifetime of this
    // attachment; ordinary clients do not consume persistent daemon
    // broadcast frames, but dropping it would make the hub treat the
    // subscriber as disconnected.
    let _events = grant.events;
    if !handle.is_alive() {
        let _ = ws.send(reason_close_frame(4404, "session exited")).await;
        handle.detach_subscriber(&attachment_id);
        unregister_pty_socket(socket_id);
        return;
    }

    let tail = handle.output_tail();
    let from = match cursor {
        Some(-1) => tail,
        Some(n) if n >= 0 => u64::try_from(n).unwrap_or(0),
        _ => 0,
    };
    let (replay, replay_end) = if from > tail {
        (Vec::new(), tail)
    } else {
        match handle.read_range(from) {
            Some(range) => (range.bytes, range.end_offset),
            None => (Vec::new(), tail),
        }
    };
    let mut last_offset = replay_end;
    let mut send_failed = false;
    if !replay.is_empty() && ws.send(output_frame(&replay)).await.is_err() {
        send_failed = true;
    }
    if !send_failed {
        // Cursor meta frame: 0x00 byte followed by UTF-8 JSON.
        let meta = serde_json::json!({"cursor": replay_end}).to_string();
        let mut frame = Vec::with_capacity(meta.len() + 1);
        frame.push(0);
        frame.extend_from_slice(meta.as_bytes());
        if ws.send(Message::Binary(frame.into())).await.is_err() {
            send_failed = true;
        }
    }
    if send_failed {
        handle.detach_subscriber(&attachment_id);
        unregister_pty_socket(socket_id);
        return;
    }

    let (input_tx, mut input_rx) = mpsc::channel::<Vec<u8>>(INPUT_CHANNEL_CAPACITY);
    let writer_handle = handle.clone();
    std::thread::spawn(move || {
        while let Some(bytes) = input_rx.blocking_recv() {
            if writer_handle.write_input(&bytes).is_err() {
                break;
            }
        }
    });

    // Two-task pump (r57): upstream `runPtySocket` races drain vs
    // read (`raceFirst`); the former single-task `select!` let a
    // blocked `ws.send()` starve close/read noticing. The output
    // task owns the sink half (sequential sends, frame order by
    // construction); the input task owns the stream half (serial
    // delivery). First terminal outcome wins via `PumpTerminal`.
    // The pre-loop handshake above stays single-task.
    let (mut write_half, read_half) = ws.split();
    let terminal = Arc::new(PumpTerminal::new());

    let out_terminal = Arc::clone(&terminal);
    let out_handle = handle.clone();
    let mut out_task = tokio::spawn(async move {
        let mut stopped = out_terminal.subscribe();
        let outcome = loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if stopped.borrow().is_some() {
                break stopped_outcome(&stopped, PumpOutcome::OutputEnded);
            }
            let Some(range) = out_handle.read_range(last_offset) else {
                out_terminal.trigger(PumpOutcome::OutputEnded);
                break PumpOutcome::OutputEnded;
            };
            if !range.bytes.is_empty() {
                last_offset = range.end_offset;
                match send_unless_stopped(&mut write_half, output_frame(&range.bytes), &mut stopped).await {
                    PumpSend::Sent => {}
                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::OutputEnded),
                    PumpSend::WriteFailed => {
                        out_terminal.trigger(PumpOutcome::WriteFailed);
                        break PumpOutcome::WriteFailed;
                    }
                }
            }
            if !out_handle.is_alive() && out_handle.output_complete() && last_offset >= out_handle.output_tail() {
                let _ = write_half.send(normal_close_frame()).await;
                out_terminal.trigger(PumpOutcome::ProcessExited);
                break PumpOutcome::ProcessExited;
            }
        };
        // Tail sends (verbatim former post-loop close behavior).
        match outcome {
            PumpOutcome::RegistryClose(code) => {
                let _ = write_half.send(pty_close_frame(code)).await;
            }
            PumpOutcome::ClientClose => {
                let _ = tokio::time::timeout(Duration::from_millis(500), write_half.flush()).await;
            }
            PumpOutcome::ProcessExited => {}
            PumpOutcome::OutputEnded
            | PumpOutcome::ReadEnded
            | PumpOutcome::InputClosed
            | PumpOutcome::WriteFailed
            | PumpOutcome::RegistryGone => {
                let _ = write_half.send(Message::Close(None)).await;
            }
        }
        outcome
    });

    let in_terminal = Arc::clone(&terminal);
    let in_handle = handle.clone();
    let in_tx = input_tx.clone();
    let mut in_task = tokio::spawn(async move {
        let mut read_half = read_half;
        let mut stopped = in_terminal.subscribe();
        let outcome = loop {
            if let Some(done) = *stopped.borrow() {
                break done;
            }
            tokio::select! {
                biased;
                _ = stopped.changed() => {
                    break stopped_outcome(&stopped, PumpOutcome::ReadEnded);
                }
                message = read_half.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            let text = text.to_string();
                            if let Some(size) = parse_resize(&text) {
                                in_handle.set_size(size);
                                continue;
                            }
                            match send_input_unless_stopped(&in_tx, text.into_bytes(), &mut stopped).await {
                                PumpSend::Sent => {}
                                PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::InputClosed),
                                PumpSend::WriteFailed => {
                                    in_terminal.trigger(PumpOutcome::InputClosed);
                                    break PumpOutcome::InputClosed;
                                }
                            }
                        }
                        Some(Ok(Message::Binary(bytes))) => {
                            let bytes = bytes.to_vec();
                            // `PtyProtocol.decodeInput` decodes binary frames
                            // as fatal UTF-8 and drops invalid input.
                            if std::str::from_utf8(&bytes).is_ok() {
                                match send_input_unless_stopped(&in_tx, bytes, &mut stopped).await {
                                    PumpSend::Sent => {}
                                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::InputClosed),
                                    PumpSend::WriteFailed => {
                                        in_terminal.trigger(PumpOutcome::InputClosed);
                                        break PumpOutcome::InputClosed;
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        Some(Ok(Message::Close(_))) => {
                            in_terminal.trigger(PumpOutcome::ClientClose);
                            break PumpOutcome::ClientClose;
                        }
                        None => {
                            in_terminal.trigger(PumpOutcome::ReadEnded);
                            break PumpOutcome::ReadEnded;
                        }
                        Some(Err(err)) => {
                            tracing::debug!("pty_ws: ordinary websocket receive ended: {err}");
                            in_terminal.trigger(PumpOutcome::ReadEnded);
                            break PumpOutcome::ReadEnded;
                        }
                    }
                }
            }
        };
        if let PumpOutcome::RegistryClose(_) = outcome {
            // Former close-arm peer drain: let the client's close
            // echo arrive (up to 500ms) before the output tail runs.
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                while let Some(Ok(message)) = read_half.next().await {
                    if matches!(message, Message::Close(_)) {
                        break;
                    }
                }
            })
            .await;
        }
        outcome
    });

    tokio::select! {
        biased;
        close_code = close_rx.recv() => {
            terminal.trigger(match close_code {
                Some(code) => PumpOutcome::RegistryClose(code),
                None => PumpOutcome::RegistryGone,
            });
        }
        _ = &mut out_task => {}
        _ = &mut in_task => {}
    }
    // First terminal wins: give both pumps a bounded grace to run
    // their tails, then abort as backstop.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !(out_task.is_finished() && in_task.is_finished()) {
        if Instant::now() >= deadline {
            out_task.abort();
            in_task.abort();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Handles dropped here: tasks are finished (or aborted);
    // awaiting a JoinHandle already polled to Ready in the
    // supervisor select would hang.

    let detach_once = DetachOnce::new();
    detach_once.run(|| handle.detach_subscriber(&attachment_id));
    unregister_pty_socket(socket_id);
    drop(input_tx);
}

/// Lifetime of a connect ticket, in seconds (matches the `expires_in: 300`
/// reported by the connect-token routes).
pub const TICKET_TTL_SECS: u64 = 300;

/// Lifetime of a connect ticket.
pub const TICKET_TTL: Duration = Duration::from_secs(TICKET_TTL_SECS);

/// Scoped ticket stored in [`TicketStore`]: bound to a PTY id and the
/// request location directory (upstream `PtyTicket` target + directory).
#[derive(Debug, Clone)]
struct ScopedTicket {
    pty_id: String,
    directory: String,
    expiry: Instant,
}

/// Store of single-use PTY connect tickets, mapping ticket -> binding +
/// expiry. Minting returns a `ticket_...` id ([`crate::types::gen_id`])
/// bound to one PTY session (legacy [`TicketStore::mint`]) or to one
/// PTY session + directory ([`TicketStore::mint_scoped`]); a connect
/// attempt must present it to the matching consume method.
///
/// Consumption semantics (upstream behaviour for a wrong-pty attempt is
/// unverified, so this is the documented choice):
///
/// - A matching, unexpired ticket is removed on success: single-use, so
///   replay fails.
/// - An expired ticket (expiry `<= now`, i.e. at or after `mint + 300s`)
///   is rejected *and* removed on sight. Expired entries are also pruned
///   opportunistically on every mint.
/// - A ticket presented for the wrong PTY (or, for scoped tickets, the
///   wrong directory) is rejected but **not** removed or consumed: a
///   misrouted or mistyped attempt does not burn the legitimate ticket,
///   which stays usable by the correct target until it expires (or is
///   pruned on a later mint).
/// - An unknown ticket is rejected; there is nothing to remove.
pub struct TicketStore {
    /// Legacy live tickets by id: ticket -> `(target, expiry instant)`.
    pub inner: Mutex<HashMap<String, (String, Instant)>>,
    /// Scoped tickets by id: ticket -> `(pty_id, directory, expiry)`.
    scoped: Mutex<HashMap<String, ScopedTicket>>,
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
            scoped: Mutex::new(HashMap::new()),
        }
    }

    fn prune_expired(inner: &mut HashMap<String, (String, Instant)>, now: Instant) {
        inner.retain(|_, (_, expiry)| *expiry > now);
    }

    fn prune_scoped_expired(inner: &mut HashMap<String, ScopedTicket>, now: Instant) {
        inner.retain(|_, ticket| ticket.expiry > now);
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

    /// Mint a ticket bound to `pty_id` *and* `directory`, expiring
    /// [`TICKET_TTL`] from now. Used by the ordinary `/api/pty` connect
    /// flow so a ticket minted for one location cannot be replayed in
    /// another.
    #[must_use]
    pub fn mint_scoped(&self, pty_id: &str, directory: &str) -> String {
        self.mint_scoped_at(pty_id, directory, Instant::now())
    }

    /// Like [`TicketStore::mint_scoped`], stamped at the injected `now`.
    #[must_use]
    pub fn mint_scoped_at(&self, pty_id: &str, directory: &str, now: Instant) -> String {
        let expiry = now + TICKET_TTL;
        let mut scoped = lock(&self.scoped);
        Self::prune_scoped_expired(&mut scoped, now);
        loop {
            let ticket = crate::types::gen_id("ticket");
            if !scoped.contains_key(&ticket) {
                scoped.insert(
                    ticket.clone(),
                    ScopedTicket {
                        pty_id: pty_id.to_owned(),
                        directory: directory.to_owned(),
                        expiry,
                    },
                );
                return ticket;
            }
        }
    }

    /// Consume a scoped `ticket` for `pty_id` + `directory` at the
    /// current instant. Single-use; expiry removes; a wrong binding is
    /// rejected without burning the ticket.
    pub fn consume_scoped(&self, ticket: &str, pty_id: &str, directory: &str) -> bool {
        self.consume_scoped_at(ticket, pty_id, directory, Instant::now())
    }

    /// Like [`TicketStore::consume_scoped`], evaluated at the injected
    /// `now` (deterministic tests / clock injection).
    pub fn consume_scoped_at(&self, ticket: &str, pty_id: &str, directory: &str, now: Instant) -> bool {
        let mut scoped = lock(&self.scoped);
        let Some(bound) = scoped.get(ticket).cloned() else {
            return false;
        };
        if bound.expiry <= now {
            scoped.remove(ticket);
            return false;
        }
        if bound.pty_id != pty_id || bound.directory != directory {
            // Wrong binding: rejected, but the ticket is NOT consumed.
            return false;
        }
        scoped.remove(ticket);
        true
    }

    /// Number of stored tickets (including expired ones not yet pruned
    /// by a mint or a consume attempt).
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.inner).len() + lock(&self.scoped).len()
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
    fn osc_titles_parse_from_appended_output_across_chunks() {
        let hub = PtyHub::new();
        let id = hub.create(sleep_cmd(), cwd()).expect("create");
        let handle = hub.get(&id).expect("registered");
        assert_eq!(handle.shell_title(), None);
        handle.append_output(b"hi\x1b]2;from-shell\x07ready");
        assert_eq!(handle.shell_title().as_deref(), Some("from-shell"));
        // OSC 0 with ST terminator, split across appends.
        handle.append_output(b"\x1b]0;split-");
        handle.append_output(b"title\x1b\\rest");
        assert_eq!(handle.shell_title().as_deref(), Some("split-title"));
        // Other OSC codes do not touch the title.
        handle.append_output(b"\x1b]8;;http://example.test\x1b\\link");
        assert_eq!(handle.shell_title().as_deref(), Some("split-title"));
        // Empty OSC 2 clears the shell title.
        handle.append_output(b"\x1b]2;\x07");
        assert_eq!(handle.shell_title(), None);
        assert!(hub.kill(&id));
    }

    #[test]
    fn hub_forwards_vt_query_replies_to_child_stdin() {
        let hub = PtyHub::new();
        let id = hub
            .create(
                vec![
                    "/bin/sh".to_owned(),
                    "-c".to_owned(),
                    "stty raw -echo 2>/dev/null; printf '\\033[c'; dd bs=1 count=5 2>/dev/null".to_owned(),
                ],
                cwd(),
            )
            .expect("create query-reply session");
        let handle = hub.get(&id).expect("registered");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut captured = Vec::new();
        while Instant::now() < deadline {
            captured = handle.retained_output();
            if captured.windows(5).any(|window| window == b"\x1b[?6c") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            captured.windows(5).any(|window| window == b"\x1b[?6c"),
            "child received forwarded DA reply; captured={captured:?}"
        );
        assert!(hub.kill(&id));
    }

    #[test]
    fn attach_control_promotes_observer_and_detach_repromotes() {
        fn drain(rx: &std::sync::mpsc::Receiver<serde_json::Value>) -> Vec<serde_json::Value> {
            let mut out = Vec::new();
            while let Ok(event) = rx.try_recv() {
                out.push(event);
            }
            out
        }
        let hub = PtyHub::new();
        let id = hub.create(sleep_cmd(), cwd()).expect("create");
        let handle = hub.get(&id).expect("registered");

        let obs = handle.attach_subscribe("obs", false, false).expect("observer attach");
        assert!(!obs.controller);
        let ctrl = handle.attach_subscribe("ctrl", true, false).expect("controller attach");
        assert!(ctrl.controller);
        assert_eq!(ctrl.generation, 1);
        // A second controller without takeover is refused.
        assert!(handle.attach_subscribe("other", true, false).is_err());
        let _ = drain(&obs.events);
        let _ = drain(&ctrl.events);

        handle.append_output(b"hello screen");

        // Observer control activity promotes it (generation bumps,
        // both subscribers see controller_changed, size recorded).
        handle.attach_control("obs", 90, 25).expect("observer control");
        assert_eq!(handle.size(), TerminalSize::new(90, 25));
        let obs_events = drain(&obs.events);
        assert!(
            obs_events
                .iter()
                .any(|e| e["type"] == "controller_changed" && e["attachment_id"] == "obs" && e["generation"] == 2),
            "observer sees its promotion: {obs_events:?}"
        );
        let ctrl_events = drain(&ctrl.events);
        assert!(
            ctrl_events
                .iter()
                .any(|e| e["type"] == "controller_changed" && e["attachment_id"] == "obs"),
            "previous controller sees demotion broadcast: {ctrl_events:?}"
        );
        assert!(
            ctrl_events.iter().any(|e| {
                e["type"] == "resized"
                    && e["cols"] == 90
                    && e["rows"] == 25
                    && e["checkpoint_base64"]
                        .as_str()
                        .and_then(base64_decode)
                        .is_some_and(|bytes| bytes.starts_with(b"\x1b[0m\x1b[2J") && bytes.windows(12).any(|w| w == b"hello screen"))
            }),
            "resized checkpoint is segment-equivalent VT repaint: {ctrl_events:?}"
        );

        // Detaching the controller re-promotes the latest-control
        // remaining subscriber ("ctrl" attached as controller at
        // generation 1, "obs" left) and broadcasts again.
        handle.detach_subscriber("obs");
        let ctrl_events = drain(&ctrl.events);
        assert!(
            ctrl_events
                .iter()
                .any(|e| e["type"] == "controller_changed" && e["attachment_id"] == "ctrl"),
            "survivor re-promoted on detach: {ctrl_events:?}"
        );
        assert!(hub.kill(&id));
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
    fn scoped_ticket_binds_pty_and_directory_single_use() {
        let store = TicketStore::new();
        let ticket = store.mint_scoped("pty_1", "/work/a");
        assert_eq!(store.len(), 1);

        assert!(!store.consume_scoped(&ticket, "pty_1", "/work/b"), "wrong directory rejected");
        assert!(!store.consume_scoped(&ticket, "pty_2", "/work/a"), "wrong PTY rejected");
        assert_eq!(store.len(), 1, "wrong-binding attempts do not burn the ticket");
        assert!(store.consume_scoped(&ticket, "pty_1", "/work/a"), "matching binding consumes once");
        assert!(store.is_empty());
        assert!(!store.consume_scoped(&ticket, "pty_1", "/work/a"), "replay fails");

        let t0 = Instant::now();
        let stale = store.mint_scoped_at("pty_1", "/work/a", t0);
        assert!(!store.consume_scoped_at(&stale, "pty_1", "/work/a", t0 + TICKET_TTL));
        assert!(store.is_empty(), "expired scoped ticket removed on consume attempt");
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
    /// Stateful VT emulator fed in [`PersistentPtyHub::append_output`]
    /// (shared across clones); backs the `snapshot` checkpoint/cursor
    /// fallback when no stored checkpoint was set (r42 doc §6).
    vt: SharedVtFeed,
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
                vt: SharedVtFeed::new(size),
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
        session.vt.feed(bytes);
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
    /// `{info, text, checkpoint, cursor:{x,y}}`, where `text` is
    /// [`snapshot_text`] of the retained ring (lossy UTF-8, ANSI escape
    /// sequences stripped, carriage-return handling applied; see the
    /// snapshot-text section at the end of this file) and `checkpoint` is
    /// the stored checkpoint string when one was set, otherwise the
    /// segment-equivalent VT checkpoint from the session emulator
    /// (r42 doc §6; never empty). `cursor` is the emulator cursor.
    /// `None` for an unknown id.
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
            let text = snapshot_text(&retained);
            let checkpoint = session.checkpoint.clone().unwrap_or_else(|| session.vt.checkpoint_base64());
            let (cursor_x, cursor_y) = session.vt.cursor();
            serde_json::json!({
                "info": session.info_value(),
                "text": text,
                "checkpoint": checkpoint,
                "cursor": { "x": cursor_x, "y": cursor_y },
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
                // Resize emulator before any later checkpoint mint.
                session.vt.resize(size);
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

// ---------------------------------------------------------------------------
// Persistent daemon filesystem layout (R24-3): `<root>/<daemon-uuid>/service.json`
// plus a minimum protocol-9 unix-socket server.
//
// Upstream shape (read from `packages/process-daemon/src/daemon.rs`,
// `daemon/unix.rs`, `protocol.rs` and `packages/core/src/persistent-pty/
// daemon.ts`): ONE daemon process owns every terminal. Its runtime
// directory is `<root>/<id>` where `<id>` is a random UUID minted by the
// *server* (`crypto.randomUUID()`, passed as `--name`); inside it the
// daemon writes `service.json` (registration) with exactly
// `{instance_id, pid, protocol: 9, socket, token, features}` (daemon dir
// mode 0700, file 0600, tmp+rename), and binds a unix socket at
// `/tmp/opencode-pty-<uid>/<sha256(canonical dir)[..32]>.sock` (root
// overridable via upstream's `OPENCODE_PTY_SOCKET_DIR`). The server
// *discovers* that daemon by reading `service.json` and speaking framed
// protocol 9 (`ping` -> `pong`, `own` -> `owned`, `prepare_handoff` ->
// `handoff{ticket, expires_at}`, `list`/`get`/... on 4-byte-BE-length
// JSON envelopes `{token, request}`).
//
// Rust-side env contract (forwarded by the shim team, which owns
// `fetch.ts`; this module only reads them):
// - `OPENCODE_RUST_PTY_ROOT`: upstream `options.pty.root`. When set and
//   non-empty, the first successful persistent create lazily creates the
//   daemon directory + `service.json` + socket listener (never on
//   list/get/handoff/read — upstream starts the daemon only on create,
//   and tests assert the root does not exist before that). Unset/empty
//   preserves the pre-R24 hub behaviour exactly (no dir, no socket).
// - `OPENCODE_RUST_PTY_HANDOFF_DIRECTORY` / `_INSTANCE_ID` / `_TICKET` /
//   `_EXPIRES_AT`: upstream `options.pty.handoff` for a replacement
//   server. When the directory's `service.json` still parses, names the
//   same instance, and speaks protocol 9, this process adopts that
//   directory (rewriting `pid` to ours, rebinding the same deterministic
//   socket path); when it is gone/stale the replacement boots fresh
//   under `OPENCODE_RUST_PTY_ROOT` (upstream test 7 semantics).
// - `OPENCODE_PTY_SOCKET_DIR`: upstream's own socket-root override,
//   honoured verbatim.
//
// R25-2 detached mode: when `OPENCODE_RUST_PTY_ROOT` is set the
// server spawns this binary as `__pty-daemon <root>` (see
// `ensure_external_daemon` / `run_pty_daemon` below); that process
// owns the terminals and replay ring, `service.json` pid is the
// *daemon* pid, and a replacement server adopts it via the socket
// (list/get/snapshot/subscribe) — terminals survive server SIGKILL.
// The in-process listener remains only for handoff-directory legacy
// adoption when no root is configured. Daemon ops: `ping`/`own`/
// `prepare_handoff`/`shutdown`/`list`/`get`/`snapshot`/`read_rows`/
// `rename`/`terminate` plus `create_pty`/`write`/`input`/`control`/
// `resize`/`subscribe` (streaming, see `serve_subscribe`). Unsupported:
// `create_pipe`, `signal`, `wait`, `replay`,
// `set_metadata` (upstream-style `unsupported request`). Terminals
// are still stdio pipes, not real PTYs (module limitations): replay
// fidelity is the daemon's bounded ring, resize is record-only.

/// Protocol version of the upstream process-daemon (protocol 9).
pub const PERSISTENT_DAEMON_PROTOCOL_VERSION: u32 = 9;
/// Largest accepted protocol-9 frame (upstream `MAX_FRAME_BYTES`).
pub const PERSISTENT_DAEMON_MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Daemon handoff ticket lifetime (upstream ownership `HANDOFF_TIMEOUT`).
pub const PERSISTENT_DAEMON_HANDOFF_TTL_MS: u64 = 120_000;
/// Env: persistent-PTY daemon root (upstream `pty.root`).
pub const PTY_ROOT_ENV: &str = "OPENCODE_RUST_PTY_ROOT";
/// Env: inherited handoff daemon directory (absolute).
pub const PTY_HANDOFF_DIRECTORY_ENV: &str = "OPENCODE_RUST_PTY_HANDOFF_DIRECTORY";
/// Env: inherited handoff instance id.
pub const PTY_HANDOFF_INSTANCE_ID_ENV: &str = "OPENCODE_RUST_PTY_HANDOFF_INSTANCE_ID";
/// Env: inherited handoff ticket.
pub const PTY_HANDOFF_TICKET_ENV: &str = "OPENCODE_RUST_PTY_HANDOFF_TICKET";
/// Env: inherited handoff expiry, unix epoch milliseconds.
pub const PTY_HANDOFF_EXPIRES_AT_ENV: &str = "OPENCODE_RUST_PTY_HANDOFF_EXPIRES_AT";
/// Upstream's own socket-root env (honoured verbatim).
pub const PTY_SOCKET_DIR_ENV: &str = "OPENCODE_PTY_SOCKET_DIR";

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn env_path(name: &str) -> Option<PathBuf> {
    let raw = env_nonempty(name)?;
    let path = PathBuf::from(raw.trim());
    if path.is_absolute() {
        Some(path)
    } else {
        Some(std::env::current_dir().ok()?.join(path))
    }
}

/// `OPENCODE_RUST_PTY_ROOT` as a path, if set and non-empty.
#[must_use]
pub fn persistent_pty_root_from_env() -> Option<PathBuf> {
    env_path(PTY_ROOT_ENV)
}

/// `OPENCODE_RUST_PTY_HANDOFF_DIRECTORY` as a path, if set and non-empty.
#[must_use]
pub fn persistent_handoff_directory_from_env() -> Option<PathBuf> {
    env_path(PTY_HANDOFF_DIRECTORY_ENV)
}

/// Whether an upstream-parity mode is configured (daemon root or an
/// inherited handoff directory). In this mode persistent
/// info/snapshot/handoff responses carry exactly the upstream schema
/// fields (no local diagnostic extras); with neither env set the legacy
/// local shapes (handoff signal fields in Info) are preserved for the
/// already-ported Rust tests.
#[must_use]
pub fn persistent_upstream_exact_shapes() -> bool {
    persistent_pty_root_from_env().is_some() || persistent_handoff_directory_from_env().is_some()
}

fn daemon_random_bytes(count: usize) -> Vec<u8> {
    use std::io::Read as _;
    let mut buf = vec![0u8; count];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        if file.read_exact(&mut buf).is_ok() {
            return buf;
        }
    }
    // Fallback (no /dev/urandom): xorshift seeded from time+pid. Only
    // uniqueness matters here (dir/instance/token names).
    let mut state = (crate::types::now_ms() as u64) ^ (u64::from(std::process::id()) << 32) ^ 0x9e37_79b9_7f4a_7c15;
    for byte in &mut buf {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = (state >> 32) as u8;
    }
    buf
}

fn daemon_random_hex(bytes: usize) -> String {
    daemon_random_bytes(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Random UUID-shaped (8-4-4-4-12 hex, 36 chars) daemon directory name,
/// matching upstream's `crypto.randomUUID()` dir naming (test regex
/// `^[0-9a-f-]{36}$`).
#[must_use]
pub fn persistent_daemon_dir_name() -> String {
    let mut b = daemon_random_bytes(16);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex = |range: std::ops::Range<usize>| b[range].iter().map(|x| format!("{x:02x}")).collect::<String>();
    format!("{}-{}-{}-{}-{}", hex(0..4), hex(4..6), hex(6..8), hex(8..10), hex(10..16))
}

/// Standard base64 (with padding) encoding, for protocol-9
/// `checkpoint_base64` fields (no base64 crate in this workspace).
#[must_use]
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b[2] & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Standard base64 decoding (with padding), inverse of
/// [`base64_encode`]. `None` on malformed input. Used for protocol-9
/// `subscribe` output frames and `write`/`input` payloads.
#[must_use]
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    fn value_of(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some(u32::from(byte - b'A')),
            b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = text.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().filter(|b| **b == b'=').count();
        if pad > 2 {
            return None;
        }
        let mut acc: u32 = 0;
        for (i, byte) in chunk.iter().enumerate() {
            let v = if *byte == b'=' {
                0
            } else if i < 4 - pad {
                value_of(*byte)?
            } else {
                return None;
            };
            acc = (acc << 6) | v;
        }
        out.push((acc >> 16) as u8);
        if pad < 2 {
            out.push((acc >> 8) as u8);
        }
        if pad < 1 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

fn effective_uid() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                // Fields: real, effective, saved, fs — effective is index 1.
                if let Some(uid) = rest.split_whitespace().nth(1).and_then(|v| v.parse().ok()) {
                    return uid;
                }
            }
        }
    }
    0
}

/// Upstream unix socket path for a daemon directory:
/// `<socket-root>/opencode-pty-<uid>/<sha256(canonical dir)[..32]>.sock`
/// where the socket root is `OPENCODE_PTY_SOCKET_DIR` (absolute, no
/// `..`) or `/tmp`. Short enough for `sun_path` regardless of how long
/// the runtime root is (upstream `socket_file`).
pub fn persistent_daemon_socket_path(directory: &Path) -> io::Result<PathBuf> {
    let canonical = directory.canonicalize()?;
    let base = match std::env::var_os(PTY_SOCKET_DIR_ENV).map(PathBuf::from) {
        Some(dir) if dir.is_absolute() && !dir.components().any(|c| matches!(c, std::path::Component::ParentDir)) => dir,
        _ => PathBuf::from("/tmp"),
    };
    let root = base.join(format!("opencode-pty-{}", effective_uid()));
    std::fs::create_dir_all(&root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
    }
    let digest = crate::storage::sha256_hex(canonical.to_string_lossy().as_bytes());
    Ok(root.join(format!("{}.sock", &digest[..32])))
}

/// Upstream daemon registration (`service.json`) fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistentDaemonRegistration {
    pub instance_id: String,
    pub pid: u32,
    pub protocol: u32,
    pub socket: PathBuf,
    pub token: String,
    pub features: Vec<String>,
}

impl PersistentDaemonRegistration {
    /// Exact wire value: `{instance_id, pid, protocol, socket, token, features}`.
    #[must_use]
    pub fn value(&self) -> serde_json::Value {
        serde_json::json!({
            "instance_id": self.instance_id,
            "pid": self.pid,
            "protocol": self.protocol,
            "socket": self.socket.to_string_lossy(),
            "token": self.token,
            "features": self.features,
        })
    }

    /// Read `<directory>/service.json` (upstream `read_registration`).
    #[must_use]
    pub fn read_from(directory: &Path) -> Option<Self> {
        let data = std::fs::read(directory.join("service.json")).ok()?;
        let value: serde_json::Value = serde_json::from_slice(&data).ok()?;
        Some(Self {
            instance_id: value.get("instance_id")?.as_str()?.to_owned(),
            pid: u32::try_from(value.get("pid")?.as_u64()?).ok()?,
            protocol: u32::try_from(value.get("protocol")?.as_u64()?).ok()?,
            socket: PathBuf::from(value.get("socket")?.as_str()?),
            token: value.get("token")?.as_str()?.to_owned(),
            features: value
                .get("features")?
                .as_array()?
                .iter()
                .filter_map(|f| f.as_str().map(str::to_owned))
                .collect(),
        })
    }

    /// Write `<directory>/service.json` atomically (tmp+rename, mode
    /// 0600 on unix), like upstream `write_registration`. The directory
    /// must already exist.
    pub fn write_to(&self, directory: &Path) -> io::Result<()> {
        let temporary = directory.join(format!("service.{}.tmp", self.instance_id));
        let data = serde_json::to_string_pretty(&self.value()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        {
            let mut file = options.open(&temporary)?;
            file.write_all(data.as_bytes())?;
            file.sync_all()?;
        }
        std::fs::rename(&temporary, directory.join("service.json"))
    }
}

/// Create `<root>/<uuid>/service.json` with a fresh registration whose
/// `pid` is the current (server) process id, and return
/// `(directory, registration)`. Used by the env-driven ensure path and
/// by unit tests. The socket path is computed (and its parent created)
/// but nothing binds it here.
pub fn init_persistent_daemon_layout(root: &Path) -> io::Result<(PathBuf, PersistentDaemonRegistration)> {
    let directory = root.join(persistent_daemon_dir_name());
    std::fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700));
    }
    let registration = PersistentDaemonRegistration {
        instance_id: daemon_random_hex(16),
        pid: std::process::id(),
        protocol: PERSISTENT_DAEMON_PROTOCOL_VERSION,
        socket: persistent_daemon_socket_path(&directory)?,
        token: daemon_random_hex(16),
        features: Vec::new(),
    };
    registration.write_to(&directory)?;
    Ok((directory, registration))
}

/// One terminal owned directly by a [`PersistentDaemon`] (the
/// detached-daemon mode): the hub child plus the `ProcessInfo` fields
/// the protocol-9 wire reports. In the legacy in-process listener these
/// are empty and ops fall back to the routes_misc daemon hooks.
#[derive(Clone)]
struct DaemonTerminal {
    id: u64,
    handle: PtyHandle,
    command: Vec<String>,
    cwd: String,
    group_id: String,
    title: String,
    user_title: Option<String>,
    cols: u16,
    rows: u16,
    started_ms: u64,
}

impl DaemonTerminal {
    /// Upstream daemon `ProcessInfo` wire shape (same fields as
    /// routes_misc `daemon_process_value`).
    fn process_value(&self) -> serde_json::Value {
        let status = self.handle.status();
        let lifecycle = if status == "running" {
            serde_json::json!({"status": "running"})
        } else {
            serde_json::json!({"status": "exited", "exit_code": serde_json::Value::Null})
        };
        let (head, tail) = self.handle.output_offsets();
        let command: Vec<serde_json::Value> = if self.command.is_empty() {
            vec![serde_json::json!(DEFAULT_SHELL)]
        } else {
            self.command.iter().map(|c| serde_json::json!(c)).collect()
        };
        let size = self.handle.size();
        let foreground = self.handle.foreground_process();
        serde_json::json!({
            "id": self.id,
            "mode": "pty",
            "pid": self.handle.pid,
            "command": command,
            "cwd": self.cwd,
            "group_id": self.group_id,
            "lifecycle": lifecycle,
            "output_head": head,
            "output_tail": tail,
            "started_at": self.started_ms,
            "exited_at": serde_json::Value::Null,
            "pty": {
                "title": self
                    .user_title
                    .clone()
                    .filter(|t| !t.is_empty())
                    .or_else(|| self.handle.shell_title())
                    .unwrap_or_else(|| self.title.clone()),
                "user_title": self.user_title,
                "foreground_process": foreground,
                "cols": size.cols,
                "rows": size.rows,
            },
        })
    }
}

/// The persistent daemon: registration + ticket state +
/// unix-socket listener thread. In root mode the server spawns a
/// detached process running [`run_pty_daemon`] (this struct with its
/// own [`PtyHub`] of daemon-owned terminals, surviving server death);
/// the legacy in-process listener (handoff-directory adoption only)
/// delegates terminal data to the routes_misc daemon hooks.
pub struct PersistentDaemon {
    pub directory: PathBuf,
    pub registration: PersistentDaemonRegistration,
    ticket: Mutex<Option<(String, u64)>>,
    running: std::sync::atomic::AtomicBool,
    /// Hub owning daemon-spawned terminal children (detached mode).
    hub: Arc<PtyHub>,
    /// Daemon-owned terminals by numeric protocol id.
    terminals: Mutex<HashMap<u64, DaemonTerminal>>,
    /// Next numeric terminal id to assign (`create_pty`). Upstream
    /// ids are random 53-bit values, not sequential from 1.
    next_id: std::sync::atomic::AtomicU64,
    /// Pid of the server process that spawned (or last claimed via a
    /// handoff ticket) this daemon; the detached daemon exits when
    /// it dies with no valid handoff ticket outstanding (upstream
    /// owner-disconnect lifetime). 0 = unknown.
    spawner_pid: Mutex<u32>,
    /// A successor claimed this daemon via a handoff ticket at least
    /// once (upstream ownership lifecycle is active).
    owner_claimed: std::sync::atomic::AtomicBool,
    /// A handoff ticket was prepared at least once.
    handoff_prepared: std::sync::atomic::AtomicBool,
}

/// Parent pid of this process from `/proc/self/stat` (0 off Linux or
/// on parse failure).
fn current_parent_pid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string("/proc/self/stat") {
            if let Some(close) = stat.rfind(')') {
                let mut fields = stat[close + 1..].split_whitespace();
                let _state = fields.next();
                if let Some(ppid) = fields.next().and_then(|v| v.parse::<u32>().ok()) {
                    return ppid;
                }
            }
        }
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

impl PersistentDaemon {
    /// Build a daemon handle for an existing directory/registration
    /// (no files written, no listener bound).
    #[must_use]
    pub fn new(directory: PathBuf, registration: PersistentDaemonRegistration) -> Self {
        let raw = daemon_random_bytes(8);
        let mut random_id = u64::from_le_bytes(raw.try_into().unwrap_or([1u8; 8])) & ((1u64 << 53) - 1);
        if random_id == 0 {
            random_id = 1;
        }
        Self {
            directory,
            registration,
            ticket: Mutex::new(None),
            running: std::sync::atomic::AtomicBool::new(false),
            hub: Arc::new(PtyHub::new()),
            terminals: Mutex::new(HashMap::new()),
            next_id: std::sync::atomic::AtomicU64::new(random_id),
            spawner_pid: Mutex::new(current_parent_pid()),
            owner_claimed: std::sync::atomic::AtomicBool::new(false),
            handoff_prepared: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether the recorded spawner/owner server process has exited
    /// (Linux `/proc` state `Z` counts as exited; unknown spawner
    /// never reads exited).
    fn spawner_exited(&self) -> bool {
        let pid = *lock(&self.spawner_pid);
        if pid <= 1 {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(_) => true,
                Ok(stat) => match stat.rfind(')') {
                    Some(close) => stat[close + 1..].split_whitespace().next() == Some("Z"),
                    None => false,
                },
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Whether a prepared handoff ticket is still valid (the daemon
    /// must outlive its dead spawner until the successor claims or
    /// the ticket expires).
    fn handoff_ticket_valid(&self) -> bool {
        let now = crate::types::now_ms().max(0) as u64;
        lock(&self.ticket).as_ref().is_some_and(|(_, expires)| *expires > now)
    }

    fn own_terminal(&self, id: u64) -> Option<DaemonTerminal> {
        lock(&self.terminals).get(&id).cloned()
    }

    /// Spawn a daemon-owned terminal from a `create_pty` request and
    /// return its `ProcessInfo` value. Accepted request fields (flat,
    /// or nested under `pty`/`spec`/`input`): `command` (argv array or
    /// program string plus `args`), `cwd`, `cols`/`columns`,
    /// `rows`/`lines` (or nested `size`), `title`,
    /// `group_id`/`sessionID`, `env` (object of strings).
    fn create_own_pty(&self, request: &serde_json::Value) -> Result<serde_json::Value, String> {
        let field = |keys: &[&str]| -> Option<serde_json::Value> {
            for key in keys {
                if let Some(v) = request.get(*key) {
                    return Some(v.clone());
                }
            }
            for nest in ["pty", "spec", "input", "request"] {
                if let Some(inner) = request.get(nest) {
                    for key in keys {
                        if let Some(v) = inner.get(*key) {
                            return Some(v.clone());
                        }
                    }
                }
            }
            None
        };
        let text = |keys: &[&str]| field(keys).and_then(|v| v.as_str().map(str::to_owned));
        let dim = |keys: &[&str], fallback: u16| -> u16 {
            let direct = field(keys)
                .and_then(|v| v.as_u64())
                .and_then(|n| u16::try_from(n).ok())
                .filter(|n| *n > 0);
            let size = field(&["size"]).and_then(|size| {
                keys.iter().find_map(|k| {
                    size.get(*k)
                        .and_then(|v| v.as_u64())
                        .and_then(|n| u16::try_from(n).ok())
                        .filter(|n| *n > 0)
                })
            });
            direct.or(size).unwrap_or(fallback)
        };
        let cols = dim(&["cols", "columns"], 80);
        let rows = dim(&["rows", "lines"], 24);
        let mut cmd: Vec<String> = Vec::new();
        if let Some(command) = field(&["command", "argv", "cmd"]) {
            match &command {
                serde_json::Value::Array(items) => {
                    cmd = items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
                }
                serde_json::Value::String(single) if !single.is_empty() => cmd.push(single.clone()),
                _ => {}
            }
        }
        if let Some(args) = field(&["args"]).and_then(|v| v.as_array().cloned()) {
            // `args` without a program is meaningless; with an empty
            // command the hub spawns the default shell (args ignored).
            if !cmd.is_empty() {
                cmd.extend(args.iter().filter_map(|v| v.as_str().map(str::to_owned)));
            }
        }
        let cwd_raw = text(&["cwd"]).unwrap_or_else(|| "/".to_owned());
        let cwd_path = {
            let p = PathBuf::from(&cwd_raw);
            if p.is_absolute() {
                p
            } else {
                std::env::current_dir().unwrap_or_default().join(p)
            }
        };
        if !cwd_path.is_dir() {
            return Err(format!("cwd is not a directory: {cwd_raw}"));
        }
        let env: Vec<(String, String)> = field(&["env"])
            .and_then(|v| v.as_object().cloned())
            .map(|obj| obj.into_iter().filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_owned()))).collect())
            .unwrap_or_default();
        let title = text(&["title"]).unwrap_or_default();
        let group_id = text(&["group_id", "session_id", "sessionID", "sessionId"]).unwrap_or_default();
        let stored_cmd = cmd.clone();
        for _ in 0..64 {
            let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let string_id = format!("pty_persistent_{id}");
            // Sized at spawn (real initial winsize via the
            // fd-scrubbing wrapper chain when present); the handle's
            // recorded size is already `cols`/`rows`, no post-hoc
            // `set_size` needed.
            match self.hub.create_with_id_env_size(
                string_id.clone(),
                cmd.clone(),
                cwd_path.clone(),
                &env,
                TerminalSize::new(cols, rows),
            ) {
                Ok(_) => {
                    let handle = self.hub.get(&string_id).ok_or_else(|| "terminal vanished after spawn".to_owned())?;
                    let terminal = DaemonTerminal {
                        id,
                        handle,
                        command: stored_cmd,
                        cwd: cwd_path.display().to_string(),
                        group_id,
                        title,
                        user_title: None,
                        cols,
                        rows,
                        started_ms: u64::try_from(crate::types::now_ms()).unwrap_or(0),
                    };
                    let process = terminal.process_value();
                    lock(&self.terminals).insert(id, terminal);
                    return Ok(process);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("failed to start terminal: {e}")),
            }
        }
        Err("failed to allocate terminal id".to_owned())
    }

    /// Decode a `write`/`input` payload: `data` (string bytes),
    /// `input` (string), `data_base64`/`base64`, or `bytes` (numbers).
    fn input_bytes(request: &serde_json::Value) -> Option<Vec<u8>> {
        if let Some(s) = request.get("data").and_then(|v| v.as_str()) {
            return Some(s.as_bytes().to_vec());
        }
        if let Some(s) = request.get("input").and_then(|v| v.as_str()) {
            return Some(s.as_bytes().to_vec());
        }
        if let Some(s) = request
            .get("data_base64")
            .or_else(|| request.get("base64"))
            .and_then(|v| v.as_str())
        {
            return base64_decode(s);
        }
        if let Some(items) = request.get("bytes").and_then(|v| v.as_array()) {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(u8::try_from(item.as_u64()?).ok()?);
            }
            return Some(out);
        }
        None
    }

    fn own_snapshot(&self, terminal: &DaemonTerminal) -> serde_json::Value {
        // One mint path (r42 doc §6): segment-equivalent VT checkpoint
        // + real emulator cursor; `text` stays the retained-ring
        // projection. Atomic under one output lock.
        let (text, checkpoint_base64, (cursor_x, cursor_y)) = terminal.handle.snapshot_text_checkpoint_cursor();
        serde_json::json!({
            "type": "snapshot",
            "process": terminal.process_value(),
            "text": text,
            "checkpoint_base64": checkpoint_base64,
            "cursor_x": cursor_x,
            "cursor_y": cursor_y,
        })
    }

    /// Protocol-9 snapshot for a legacy (routes_misc-owned) terminal
    /// reached through the daemon listener: same single mint path via
    /// the live handle when one exists. Falls back to the routes_misc
    /// helper only for metas with no live handle in this process
    /// (imported metas; their checkpoint stays empty there).
    fn daemon_snapshot_via_handle(&self, id: u64) -> Option<serde_json::Value> {
        let handle = crate::routes_misc::persistent_daemon_handle(id)?;
        let process = crate::routes_misc::persistent_daemon_get(id)?;
        let (text, checkpoint_base64, (cursor_x, cursor_y)) = handle.snapshot_text_checkpoint_cursor();
        Some(serde_json::json!({
            "type": "snapshot",
            "process": process,
            "text": text,
            "checkpoint_base64": checkpoint_base64,
            "cursor_x": cursor_x,
            "cursor_y": cursor_y,
        }))
    }

    fn own_read_rows(&self, terminal: &DaemonTerminal, rows: Option<u64>) -> serde_json::Value {
        let text = terminal.handle.snapshot_text();
        let mut lines: Vec<&str> = text.split('\n').collect();
        if lines.last() == Some(&"") {
            lines.pop();
        }
        let want = rows
            .filter(|n| *n > 0)
            .unwrap_or_else(|| u64::from(terminal.handle.size().rows.max(1))) as usize;
        if lines.len() > want {
            lines = lines[lines.len() - want..].to_vec();
        }
        let (cursor_x, cursor_y) = terminal.handle.vt_cursor();
        serde_json::json!({
            "type": "rows",
            "process": terminal.process_value(),
            "lines": lines,
            "cursor_x": cursor_x,
            "cursor_y": cursor_y,
        })
    }

    /// Whether the socket listener is currently bound.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Prepare (or reuse the unexpired) handoff ticket; returns
    /// `(ticket, expires_at_ms)`. Mirrors upstream `prepare_handoff`
    /// (120 s TTL, cached while valid).
    pub fn prepare_handoff(&self) -> (String, u64) {
        self.handoff_prepared.store(true, std::sync::atomic::Ordering::Release);
        let now = crate::types::now_ms().max(0) as u64;
        let mut guard = lock(&self.ticket);
        if let Some((ticket, expires)) = guard.as_ref() {
            if *expires > now {
                return (ticket.clone(), *expires);
            }
        }
        let ticket = daemon_random_hex(16);
        let expires = now + PERSISTENT_DAEMON_HANDOFF_TTL_MS;
        *guard = Some((ticket.clone(), expires));
        (ticket, expires)
    }

    /// Seed the prepared ticket from an inherited handoff
    /// (`OPENCODE_RUST_PTY_HANDOFF_TICKET`/`_EXPIRES_AT`) when adopting
    /// a daemon directory in a replacement process, so a successor
    /// `own` claim carrying that ticket validates as upstream's would.
    pub fn seed_handoff_ticket(&self, ticket: String, expires_at_ms: u64) {
        *lock(&self.ticket) = Some((ticket, expires_at_ms));
    }

    /// Whether `ticket` is the currently prepared, unexpired ticket.
    #[must_use]
    pub fn claim_ticket_valid(&self, ticket: &str) -> bool {
        let now = crate::types::now_ms().max(0) as u64;
        match lock(&self.ticket).as_ref() {
            Some((prepared, expires)) => prepared == ticket && *expires > now,
            None => false,
        }
    }

    /// Upstream `PersistentPty.Handoff` value for `POST …/handoff`:
    /// `{directory, instanceID, ticket, expiresAt}`.
    #[must_use]
    pub fn handoff_value(&self) -> serde_json::Value {
        let (ticket, expires_at) = self.prepare_handoff();
        serde_json::json!({
            "directory": self.directory.to_string_lossy(),
            "instanceID": self.registration.instance_id,
            "ticket": ticket,
            "expiresAt": expires_at,
        })
    }

    /// Stop the listener and remove `service.json` + the socket file
    /// (only the registration naming this instance). Idempotent. A
    /// later create restarts the listener in the same directory
    /// (upstream's same-id daemon respawn after `shutdown`).
    pub fn shutdown(&self) {
        *lock(&self.ticket) = None;
        // Detached mode: daemon-owned terminals die with the daemon
        // (upstream `pty.shutdown` stops the daemon process).
        let owned: Vec<u64> = {
            let mut terminals = lock(&self.terminals);
            terminals.drain().map(|(id, _)| id).collect()
        };
        for id in owned {
            self.hub.kill(&format!("pty_persistent_{id}"));
        }
        if let Some(current) = PersistentDaemonRegistration::read_from(&self.directory) {
            if current.instance_id == self.registration.instance_id {
                let _ = std::fs::remove_file(self.directory.join("service.json"));
            }
        }
        let _ = std::fs::remove_file(&self.registration.socket);
        // Flip `running` last: the detached daemon's main thread
        // parks on this flag (`run_pty_daemon`) and process exit on
        // main-thread return would truncate a shutdown still
        // killing terminals / removing the registration (R30-4:
        // the portable-pty kill grace widened that window past the
        // park poll).
        self.running.store(false, std::sync::atomic::Ordering::Release);
    }

    /// (Re)write `service.json` with our pid and bind the unix socket
    /// listener thread. No-op on non-unix, or when a live foreign owner
    /// already accepts on the socket path (client-mode adoption while
    /// the original owner lives is not implemented; see blockers).
    pub fn start_listener(self: &Arc<Self>) {
        if self.is_running() {
            return;
        }
        let ours = PersistentDaemonRegistration {
            pid: std::process::id(),
            ..self.registration.clone()
        };
        let _ = ours.write_to(&self.directory);
        #[cfg(unix)]
        {
            if self.registration.socket.exists() && std::os::unix::net::UnixStream::connect(&self.registration.socket).is_ok() {
                return; // live foreign owner; do not clobber
            }
            let _ = std::fs::remove_file(&self.registration.socket);
            let listener = match std::os::unix::net::UnixListener::bind(&self.registration.socket) {
                Ok(listener) => listener,
                Err(_) => return,
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&self.registration.socket, std::fs::Permissions::from_mode(0o600));
            }
            let _ = listener.set_nonblocking(true);
            self.running.store(true, std::sync::atomic::Ordering::Release);
            let daemon = Arc::clone(self);
            std::thread::spawn(move || {
                while daemon.is_running() {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let daemon = Arc::clone(&daemon);
                            std::thread::spawn(move || daemon.serve_connection(stream));
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
        }
        #[cfg(not(unix))]
        {
            self.running.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    #[cfg(unix)]
    fn serve_connection(&self, mut stream: std::os::unix::net::UnixStream) {
        let mut owner = false;
        loop {
            let payload = match read_daemon_frame(&mut stream) {
                Ok(payload) => payload,
                Err(_) => return,
            };
            let envelope: serde_json::Value = match serde_json::from_slice(&payload) {
                Ok(value) => value,
                Err(_) => return,
            };
            let token = envelope.get("token").and_then(|v| v.as_str()).unwrap_or("");
            let request = envelope.get("request").cloned().unwrap_or(serde_json::Value::Null);
            // Streaming attach turns the connection into a subscribe
            // stream (replay + live output frames, interleaved write
            // frames handled by the reader thread in serve_subscribe).
            if !owner && token == self.registration.token && request.get("op").and_then(|v| v.as_str()) == Some("subscribe") {
                self.serve_subscribe(stream, token.to_owned(), &request);
                return;
            }
            let (response, close) = self.handle_request(token, &request, &mut owner);
            if write_daemon_frame(&mut stream, &response).is_err() {
                return;
            }
            if close {
                return;
            }
        }
    }

    /// Streaming `subscribe`: register the attachment (upstream
    /// daemon `Attach` controller rules), send the `attached` frame
    /// (`process`, granted `role`, `generation`, requested/available/
    /// end offsets, `truncated`, `replay_base64`), then forward
    /// broadcast events (`controller_changed`/`resized` queued by
    /// [`PtyHandle::attach_control`] and peers), `output` frames for
    /// live bytes (10 ms ring poll), polled `title_changed` /
    /// `foreground_process_changed` frames, and a final `exited`
    /// frame. A reader thread handles interleaved
    /// `input`/`control`/`resize` envelopes. Cursor past the tail,
    /// unknown terminal, or a refused controller attach answers one
    /// `error` frame and closes.
    #[cfg(unix)]
    fn serve_subscribe(&self, mut stream: std::os::unix::net::UnixStream, token: String, request: &serde_json::Value) {
        let error = |message: &str| serde_json::json!({"type": "error", "message": message});
        let id = request.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
        let cursor = request
            .get("offset")
            .or_else(|| request.get("cursor"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let attachment_id = request
            .get("attachment_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| daemon_random_hex(16));
        let requested_controller = request.get("role").and_then(|v| v.as_str()) != Some("observer");
        let takeover = request.get("takeover").and_then(|v| v.as_bool()).unwrap_or(false);
        let (handle, process) = match self.own_terminal(id) {
            Some(terminal) => (terminal.handle.clone(), terminal.process_value()),
            None => match crate::routes_misc::persistent_daemon_handle(id) {
                Some(handle) => {
                    let process = crate::routes_misc::persistent_daemon_get(id).unwrap_or(serde_json::json!({"id": id}));
                    (handle, process)
                }
                None => {
                    let _ = write_daemon_frame(&mut stream, &error(&format!("terminal {id} not found")));
                    return;
                }
            },
        };
        let Some(range) = handle.read_range(cursor) else {
            let _ = write_daemon_frame(&mut stream, &error("cursor past end of output"));
            return;
        };
        let grant = match handle.attach_subscribe(&attachment_id, requested_controller, takeover) {
            Ok(grant) => grant,
            Err(message) => {
                let _ = write_daemon_frame(&mut stream, &error(&message));
                return;
            }
        };
        let mut last_title = process.pointer("/pty/title").and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let mut last_foreground = process
            .pointer("/pty/foreground_process")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let attached = serde_json::json!({
            "type": "attached",
            "process": process,
            "role": if grant.controller { "controller" } else { "observer" },
            "generation": grant.generation,
            "requested_offset": range.requested_offset,
            "available_offset": range.available_offset,
            "end_offset": range.end_offset,
            "truncated": range.truncated,
            "replay_base64": base64_encode(&range.bytes),
        });
        if write_daemon_frame(&mut stream, &attached).is_err() {
            handle.detach_subscriber(&attachment_id);
            return;
        }
        let mut last_offset = range.end_offset;
        // Reader thread: interleaved input/control frames on clones.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if let Ok(mut reader) = stream.try_clone() {
            let reader_handle = handle.clone();
            let reader_stop = Arc::clone(&stop);
            let reader_token = token;
            let reader_attachment = attachment_id.clone();
            std::thread::spawn(move || {
                let dims = |req: &serde_json::Value, fallback: TerminalSize| -> (u16, u16) {
                    let cols = req
                        .get("cols")
                        .and_then(|v| v.as_u64())
                        .and_then(|n| u16::try_from(n).ok())
                        .unwrap_or(fallback.cols);
                    let rows = req
                        .get("rows")
                        .and_then(|v| v.as_u64())
                        .and_then(|n| u16::try_from(n).ok())
                        .unwrap_or(fallback.rows);
                    (cols, rows)
                };
                loop {
                    let Ok(payload) = read_daemon_frame(&mut reader) else { break };
                    let Ok(envelope) = serde_json::from_slice::<serde_json::Value>(&payload) else {
                        break;
                    };
                    if envelope.get("token").and_then(|v| v.as_str()) != Some(reader_token.as_str()) {
                        break;
                    }
                    let req = envelope.get("request").cloned().unwrap_or(serde_json::Value::Null);
                    let their_id = req
                        .get("attachment_id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(reader_attachment.as_str());
                    match req.get("op").and_then(|v| v.as_str()).unwrap_or("") {
                        "input" => {
                            if let Some(bytes) = Self::input_bytes(&req) {
                                let (cols, rows) = dims(&req, reader_handle.size());
                                if reader_handle.attach_control(their_id, cols, rows).is_ok() {
                                    if bytes == [4] {
                                        reader_handle.close_stdin();
                                    } else if reader_handle.write_input(&bytes).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        "control" => {
                            let (cols, rows) = dims(&req, reader_handle.size());
                            let _ = reader_handle.attach_control(their_id, cols, rows);
                        }
                        "write" => {
                            if let Some(bytes) = Self::input_bytes(&req) {
                                if bytes == [4] {
                                    reader_handle.close_stdin();
                                } else if reader_handle.write_input(&bytes).is_err() {
                                    break;
                                }
                            }
                        }
                        "resize" | "set_size" => {
                            let cols = req.get("cols").and_then(|v| v.as_u64()).and_then(|n| u16::try_from(n).ok());
                            let rows = req.get("rows").and_then(|v| v.as_u64()).and_then(|n| u16::try_from(n).ok());
                            if let (Some(cols), Some(rows)) = (cols, rows) {
                                let attachment = req.get("attachment_id").and_then(|v| v.as_str());
                                let _ = reader_handle.attach_resize(attachment, cols, rows);
                            }
                        }
                        "unsubscribe" => break,
                        _ => {}
                    }
                }
                reader_stop.store(true, std::sync::atomic::Ordering::Release);
            });
        }
        let events_rx = grant.events;
        let mut tick: u64 = 0;
        loop {
            if stop.load(std::sync::atomic::Ordering::Acquire) {
                handle.detach_subscriber(&attachment_id);
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return;
            }
            tick = tick.saturating_add(1);
            loop {
                match events_rx.try_recv() {
                    Ok(event) => {
                        if write_daemon_frame(&mut stream, &event).is_err() {
                            handle.detach_subscriber(&attachment_id);
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                            return;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty | std::sync::mpsc::TryRecvError::Disconnected) => break,
                }
            }
            if tick % 10 == 0 {
                let current = match self.own_terminal(id) {
                    Some(terminal) => terminal.process_value(),
                    None => crate::routes_misc::persistent_daemon_get(id).unwrap_or(serde_json::json!({})),
                };
                let title = current.pointer("/pty/title").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                if title != last_title {
                    last_title = title.clone();
                    let frame = serde_json::json!({"type": "title_changed", "title": title});
                    if write_daemon_frame(&mut stream, &frame).is_err() {
                        handle.detach_subscriber(&attachment_id);
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                }
                let foreground = current
                    .pointer("/pty/foreground_process")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                if foreground != last_foreground {
                    last_foreground = foreground.clone();
                    let frame = serde_json::json!({"type": "foreground_process_changed", "process": foreground});
                    if write_daemon_frame(&mut stream, &frame).is_err() {
                        handle.detach_subscriber(&attachment_id);
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                }
            }
            match handle.read_range(last_offset) {
                Some(range) if !range.bytes.is_empty() => {
                    last_offset = range.end_offset;
                    let frame = serde_json::json!({
                        "type": "output",
                        "id": id,
                        "offset": range.available_offset,
                        "end_offset": range.end_offset,
                        "truncated": range.truncated,
                        "data_base64": base64_encode(&range.bytes),
                    });
                    if write_daemon_frame(&mut stream, &frame).is_err() {
                        handle.detach_subscriber(&attachment_id);
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                }
                Some(_) => {
                    if !handle.is_alive() && handle.output_complete() {
                        let frame = serde_json::json!({
                            "type": "exited",
                            "id": id,
                            "exit_code": handle.exit_code(),
                            "final_offset": last_offset,
                            "exited_at": crate::types::now_ms().max(0),
                        });
                        let _ = write_daemon_frame(&mut stream, &frame);
                        handle.detach_subscriber(&attachment_id);
                        // Wake the reader thread + signal client EOF.
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                None => {
                    handle.detach_subscriber(&attachment_id);
                    return;
                }
            }
        }
    }

    /// One protocol-9 request. Returns `(response, close_after_write)`.
    /// Factored out of the socket loop for unit tests.
    pub fn handle_request(&self, token: &str, request: &serde_json::Value, owner: &mut bool) -> (serde_json::Value, bool) {
        let error = |message: &str| (serde_json::json!({"type": "error", "message": message}), true);
        if token != self.registration.token {
            return error("authentication failed");
        }
        let op = request.get("op").and_then(|v| v.as_str()).unwrap_or("");
        if op.is_empty() {
            return error("invalid request: missing field `op`");
        }
        if *owner {
            return match op {
                "prepare_handoff" => {
                    let (ticket, expires_at) = self.prepare_handoff();
                    (
                        serde_json::json!({"type": "handoff", "ticket": ticket, "expires_at": expires_at}),
                        false,
                    )
                }
                "shutdown" => {
                    self.shutdown();
                    (serde_json::json!({"type": "ok"}), true)
                }
                _ => error("owner connection only accepts prepare_handoff or shutdown"),
            };
        }
        match op {
            "ping" => (
                serde_json::json!({
                    "type": "pong",
                    "instance_id": self.registration.instance_id,
                    "pid": self.registration.pid,
                    "protocol": PERSISTENT_DAEMON_PROTOCOL_VERSION,
                    "features": self.registration.features,
                }),
                true,
            ),
            "own" => {
                let instance_id = request.get("instance_id").and_then(|v| v.as_str()).unwrap_or("");
                if instance_id != self.registration.instance_id {
                    return error("daemon instance_id mismatch");
                }
                let ticket_claim = request.get("ticket").and_then(|v| v.as_str()).filter(|ticket| !ticket.is_empty());
                if let Some(ticket) = ticket_claim {
                    if !self.claim_ticket_valid(ticket) {
                        return error("handoff ticket invalid or expired");
                    }
                    // Successor claim: the ticket is consumed and the
                    // claiming server becomes the spawner whose death
                    // ends the daemon (no ticket protects it now).
                    *lock(&self.ticket) = None;
                    self.owner_claimed.store(true, std::sync::atomic::Ordering::Release);
                    if let Some(pid) = request.get("pid").and_then(|v| v.as_u64()).and_then(|n| u32::try_from(n).ok()) {
                        *lock(&self.spawner_pid) = pid;
                    }
                }
                *owner = true;
                (serde_json::json!({"type": "owned"}), false)
            }
            "prepare_handoff" => error("handoff requires the owner connection"),
            "shutdown" => {
                self.shutdown();
                (serde_json::json!({"type": "ok"}), true)
            }
            "list" => {
                let pipe_mode = request.get("mode").and_then(|v| v.as_str()) == Some("pipe");
                // Daemon-owned terminals first (detached mode); the
                // routes_misc hook supplies legacy in-process metas.
                // Own entries win on id collision; merged + sorted.
                let mut by_id: std::collections::BTreeMap<u64, serde_json::Value> = std::collections::BTreeMap::new();
                if !pipe_mode {
                    for process in crate::routes_misc::persistent_daemon_list(false) {
                        if let Some(id) = process.get("id").and_then(|v| v.as_u64()) {
                            by_id.insert(id, process);
                        }
                    }
                    for terminal in lock(&self.terminals).values() {
                        by_id.insert(terminal.id, terminal.process_value());
                    }
                }
                (
                    serde_json::json!({
                        "type": "processes",
                        "processes": by_id.into_values().collect::<Vec<_>>(),
                    }),
                    true,
                )
            }
            "get" | "snapshot" | "read_rows" => {
                let id = request.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let own = self.own_terminal(id);
                let response = match op {
                    "get" => match own {
                        Some(t) => Some(serde_json::json!({"type": "process", "process": t.process_value()})),
                        None => crate::routes_misc::persistent_daemon_get(id)
                            .map(|process| serde_json::json!({"type": "process", "process": process})),
                    },
                    "snapshot" => match own {
                        Some(t) => Some(self.own_snapshot(&t)),
                        None => self
                            .daemon_snapshot_via_handle(id)
                            .or_else(|| crate::routes_misc::persistent_daemon_snapshot(id)),
                    },
                    _ => match own {
                        Some(t) => Some(self.own_read_rows(&t, request.get("rows").and_then(|v| v.as_u64()))),
                        None => crate::routes_misc::persistent_daemon_read_rows(id, request.get("rows").and_then(|v| v.as_u64())),
                    },
                };
                match response {
                    Some(response) => (response, true),
                    None => error(&format!("terminal {id} not found")),
                }
            }
            "create_pty" => match self.create_own_pty(request) {
                Ok(process) => (serde_json::json!({"type": "process", "process": process}), true),
                Err(message) => error(&message),
            },
            "write" => {
                let id = request.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let handle = self
                    .own_terminal(id)
                    .map(|t| t.handle)
                    .or_else(|| crate::routes_misc::persistent_daemon_handle(id));
                match (handle, Self::input_bytes(request)) {
                    (Some(handle), Some(bytes)) => {
                        if bytes == [4] {
                            handle.close_stdin();
                            (serde_json::json!({"type": "ok"}), true)
                        } else {
                            match handle.write_input(&bytes) {
                                Ok(()) => (serde_json::json!({"type": "ok"}), true),
                                Err(e) => error(&format!("terminal {id} write failed: {e}")),
                            }
                        }
                    }
                    (None, _) => error(&format!("terminal {id} not found")),
                    (_, None) => error("invalid request: missing input data"),
                }
            }
            "control" | "input" => {
                // Upstream `Control`/`Input` actor messages: promote the
                // sending attachment to controller (+bytes for input).
                let id = request.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let handle = self
                    .own_terminal(id)
                    .map(|t| t.handle)
                    .or_else(|| crate::routes_misc::persistent_daemon_handle(id));
                let Some(handle) = handle else {
                    return error(&format!("terminal {id} not found"));
                };
                let attachment_id = request.get("attachment_id").and_then(|v| v.as_str()).map(str::to_owned);
                let current = handle.size();
                let cols = request
                    .get("cols")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u16::try_from(n).ok())
                    .unwrap_or(current.cols);
                let rows = request
                    .get("rows")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u16::try_from(n).ok())
                    .unwrap_or(current.rows);
                let promoted = match &attachment_id {
                    Some(attachment) => handle.attach_control(attachment, cols, rows),
                    None => {
                        if handle.attach_authorized(None) {
                            handle.set_size(TerminalSize::new(cols, rows));
                            Ok(())
                        } else {
                            Err("attachment is not the terminal controller".to_owned())
                        }
                    }
                };
                if let Err(message) = promoted {
                    return error(&message);
                }
                if op == "control" {
                    (serde_json::json!({"type": "ok"}), true)
                } else {
                    match Self::input_bytes(request) {
                        Some(bytes) => {
                            if bytes == [4] {
                                handle.close_stdin();
                                (serde_json::json!({"type": "ok"}), true)
                            } else {
                                match handle.write_input(&bytes) {
                                    Ok(()) => (serde_json::json!({"type": "ok"}), true),
                                    Err(e) => error(&format!("terminal {id} write failed: {e}")),
                                }
                            }
                        }
                        None => error("invalid request: missing input data"),
                    }
                }
            }
            "resize" | "set_size" => {
                let id = request.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let cols = request.get("cols").and_then(|v| v.as_u64()).and_then(|n| u16::try_from(n).ok());
                let rows = request.get("rows").and_then(|v| v.as_u64()).and_then(|n| u16::try_from(n).ok());
                let (Some(cols), Some(rows)) = (cols, rows) else {
                    return error("invalid request: resize requires cols and rows");
                };
                let handle = self
                    .own_terminal(id)
                    .map(|t| t.handle)
                    .or_else(|| crate::routes_misc::persistent_daemon_handle(id));
                let Some(handle) = handle else {
                    return error(&format!("terminal {id} not found"));
                };
                let attachment_id = request.get("attachment_id").and_then(|v| v.as_str());
                match handle.attach_resize(attachment_id.map(str::to_owned).as_deref(), cols, rows) {
                    Ok(()) => {
                        if let Some(mut t) = lock(&self.terminals).get_mut(&id) {
                            t.cols = cols;
                            t.rows = rows;
                        }
                        (serde_json::json!({"type": "ok"}), true)
                    }
                    Err(message) => error(&message),
                }
            }
            "subscribe" => {
                // Single-frame form (the socket path streams via
                // serve_subscribe): the upstream `Attached` frame
                // shape. No subscriber is registered for a one-shot
                // request, so the role reads `observer` at the
                // terminal's current generation.
                let id = request.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let cursor = request
                    .get("offset")
                    .or_else(|| request.get("cursor"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let resolved = self.own_terminal(id).map(|t| (t.handle.clone(), t.process_value())).or_else(|| {
                    crate::routes_misc::persistent_daemon_handle(id).map(|h| {
                        (
                            h,
                            crate::routes_misc::persistent_daemon_get(id).unwrap_or(serde_json::json!({"id": id})),
                        )
                    })
                });
                match resolved {
                    Some((handle, process)) => match handle.read_range(cursor) {
                        Some(range) => (
                            serde_json::json!({
                                "type": "attached",
                                "process": process,
                                "role": "observer",
                                "generation": handle.attach_generation(),
                                "requested_offset": range.requested_offset,
                                "available_offset": range.available_offset,
                                "end_offset": range.end_offset,
                                "truncated": range.truncated,
                                "replay_base64": base64_encode(&range.bytes),
                            }),
                            true,
                        ),
                        None => error("cursor past end of output"),
                    },
                    None => error(&format!("terminal {id} not found")),
                }
            }
            "rename" => {
                let id = request.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let title = request.get("title").and_then(|v| v.as_str()).map(str::to_owned);
                let renamed = {
                    let mut terminals = lock(&self.terminals);
                    match terminals.get_mut(&id) {
                        Some(t) => {
                            t.user_title = title.clone().filter(|s| !s.is_empty());
                            true
                        }
                        None => false,
                    }
                };
                if renamed || crate::routes_misc::persistent_daemon_rename(id, title) {
                    (serde_json::json!({"type": "ok"}), true)
                } else {
                    error(&format!("terminal {id} not found"))
                }
            }
            "terminate" => {
                let id = request.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let own = lock(&self.terminals).remove(&id);
                if let Some(t) = own {
                    let _ = t.handle.kill();
                    self.hub.kill(&format!("pty_persistent_{id}"));
                    (serde_json::json!({"type": "ok"}), true)
                } else if crate::routes_misc::persistent_daemon_terminate(id) {
                    (serde_json::json!({"type": "ok"}), true)
                } else {
                    error(&format!("terminal {id} not found"))
                }
            }
            // Still unsupported (upstream ops with no local analogue):
            // pipe processes (`create_pipe`), `signal`
            // (no job control on stdio children), `wait` (poll `get`
            // lifecycle instead), `replay` (use `subscribe` cursor /
            // `read_rows`), `set_metadata`. Answered upstream-style
            // so clients fail cleanly.
            _ => error(&format!("unsupported request: {op}")),
        }
    }
}

/// Frame read that tolerates socket read timeouts at frame
/// boundaries: retries `WouldBlock`/`TimedOut` reads while tracking
/// bytes already consumed for the current frame, and aborts when
/// `stop` is set before a new frame starts. Used by the client
/// subscribe reader so a long-idle terminal never times out.
fn read_daemon_frame_retry(reader: &mut impl Read, stop: &std::sync::atomic::AtomicBool) -> io::Result<Vec<u8>> {
    let mut header = [0u8; 4];
    let mut filled = 0usize;
    while filled < header.len() {
        match reader.read(&mut header[filled..filled + 1]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "daemon stream eof")),
            Ok(n) => filled += n,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                if filled == 0 && stop.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "subscribe reader stopped"));
                }
            }
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_be_bytes(header) as usize;
    if len > PERSISTENT_DAEMON_MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut payload = vec![0u8; len];
    let mut off = 0usize;
    while off < payload.len() {
        match reader.read(&mut payload[off..]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "daemon stream eof")),
            Ok(n) => off += n,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(payload)
}

fn read_daemon_frame(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len > PERSISTENT_DAEMON_MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok(payload)
}

fn write_daemon_frame(writer: &mut impl Write, value: &serde_json::Value) -> io::Result<()> {
    let payload = serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if payload.len() > PERSISTENT_DAEMON_MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    writer.write_all(&(payload.len() as u32).to_be_bytes())?;
    writer.write_all(&payload)?;
    writer.flush()
}

static PERSISTENT_DAEMON: Mutex<Option<Arc<PersistentDaemon>>> = Mutex::new(None);

/// The daemon created by this process, if any. Never creates files or
/// a listener (safe to call from `POST …/handoff`, which upstream must
/// not start the daemon).
#[must_use]
pub fn persistent_daemon_if_created() -> Option<Arc<PersistentDaemon>> {
    lock(&PERSISTENT_DAEMON).clone()
}

/// Stop the daemon and remove its `service.json`. Called by the
/// persistent shutdown route. In root mode the daemon is the detached
/// child process: send it the protocol-9 `shutdown` op, which kills
/// its terminals, removes `service.json`, and exits the process.
pub fn persistent_daemon_shutdown() {
    if let Some(daemon) = persistent_daemon_if_created() {
        daemon.shutdown();
        return;
    }
    if let Some((_, registration)) = daemon_registration_from_env() {
        let _ = daemon_request_once(&registration, &serde_json::json!({"op": "shutdown"}));
    }
}

/// Lazily create (or adopt) the persistent daemon for this process.
/// Returns `None` when neither `OPENCODE_RUST_PTY_ROOT` nor an
/// adoptable `OPENCODE_RUST_PTY_HANDOFF_DIRECTORY` is configured, or
/// when a live foreign daemon owns the adopted directory. Called only
/// on successful persistent create (and re-called after shutdown to
/// restart the listener in the same directory).
#[must_use]
pub fn ensure_persistent_daemon() -> Option<Arc<PersistentDaemon>> {
    if let Some(existing) = persistent_daemon_if_created() {
        if !existing.is_running() {
            existing.start_listener();
        }
        return Some(existing);
    }
    // Adopt a handed-off directory whose registration still names the
    // expected instance at protocol 9 (upstream replacement claim);
    // otherwise boot fresh under the root (registration gone == test 7).
    let adopted = persistent_handoff_directory_from_env().and_then(|dir| {
        let registration = PersistentDaemonRegistration::read_from(&dir)?;
        if registration.protocol != PERSISTENT_DAEMON_PROTOCOL_VERSION {
            return None;
        }
        if let Some(expected) = env_nonempty(PTY_HANDOFF_INSTANCE_ID_ENV) {
            if expected != registration.instance_id {
                return None;
            }
        }
        Some((dir, registration))
    });
    let (directory, mut registration) = match adopted {
        Some((dir, reg)) => (dir, reg),
        None => {
            let root = persistent_pty_root_from_env()?;
            let (directory, registration) = init_persistent_daemon_layout(&root).ok()?;
            // Layout written; bind below via the shared Arc path.
            let daemon = Arc::new(PersistentDaemon::new(directory, registration));
            daemon.start_listener();
            let mut guard = lock(&PERSISTENT_DAEMON);
            if guard.is_none() {
                *guard = Some(Arc::clone(&daemon));
            }
            return guard.clone();
        }
    };
    // Adopted: keep instance/token, take the deterministic socket path
    // for this directory, and refuse to clobber a live foreign owner.
    #[cfg(unix)]
    {
        if let Ok(socket) = persistent_daemon_socket_path(&directory) {
            if socket.exists() && std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                return None;
            }
            registration.socket = socket;
        }
    }
    registration.pid = std::process::id();
    registration.protocol = PERSISTENT_DAEMON_PROTOCOL_VERSION;
    let _ = registration.write_to(&directory);
    let daemon = Arc::new(PersistentDaemon::new(directory, registration));
    if let (Some(ticket), Some(expires)) = (
        env_nonempty(PTY_HANDOFF_TICKET_ENV),
        env_nonempty(PTY_HANDOFF_EXPIRES_AT_ENV).and_then(|v| v.trim().parse::<u64>().ok()),
    ) {
        if expires > crate::types::now_ms().max(0) as u64 {
            daemon.seed_handoff_ticket(ticket, expires);
        }
    }
    daemon.start_listener();
    let mut guard = lock(&PERSISTENT_DAEMON);
    if guard.is_none() {
        *guard = Some(Arc::clone(&daemon));
    }
    guard.clone()
}

// ---------------------------------------------------------------------------
// Detached daemon process (R25-2): the server spawns this same binary
// as `__pty-daemon <root>`; that process owns every terminal, so
// terminals and replay survive server death. A replacement server
// adopts the live daemon via `service.json` + the protocol-9 socket
// (ping/list/get/snapshot/subscribe) without rewriting `pid` — the
// file keeps naming the (still living) daemon.
//
// Detachment without unsafe: the crate forbids `unsafe_code`, so
// `pre_exec(setsid)` is unavailable. Instead the spawner uses
// `CommandExt::process_group(0)` (safe, stable since Rust 1.64; this
// crate's MSRV is 1.91 — verified by compilation), null stdio, and a
// `/bin/sh -c 'trap "" HUP; exec "$@"'` wrapper so SIGHUP is *ignored*
// (ignored dispositions survive exec) in the exec'd daemon. The
// daemon joins no controlling terminal in harness/shim spawns and is
// its own process-group leader, so a server SIGKILL cannot reach it.
// Full `setsid` remains the upstream shape; only signal/session
// membership differs, not ownership/survival.

/// Hidden daemon mode argument (`argv[1]`).
pub const PTY_DAEMON_ARG: &str = "__pty-daemon";

/// Whether `argv` selects the hidden PTY daemon mode.
#[must_use]
pub fn is_pty_daemon_mode(args: &[String]) -> bool {
    args.get(1).map(String::as_str) == Some(PTY_DAEMON_ARG)
}

/// The `<root>` argument of [`is_pty_daemon_mode`], if present and
/// non-empty.
#[must_use]
pub fn pty_daemon_root(args: &[String]) -> Option<PathBuf> {
    if !is_pty_daemon_mode(args) {
        return None;
    }
    args.get(2).filter(|v| !v.trim().is_empty()).map(PathBuf::from)
}

/// Scan `<root>/*/service.json` (sorted by directory name) for
/// registrations. Never creates anything.
#[must_use]
pub fn scan_daemon_registrations(root: &Path) -> Vec<(PathBuf, PersistentDaemonRegistration)> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    dirs.into_iter()
        .filter_map(|dir| PersistentDaemonRegistration::read_from(&dir).map(|reg| (dir, reg)))
        .filter(|(_, reg)| reg.protocol == PERSISTENT_DAEMON_PROTOCOL_VERSION)
        .collect()
}

/// Whether a scanned registration may be adopted by this process:
/// its own registrations always; otherwise only daemons whose
/// parent is init (orphaned by a dead server — restart adoption
/// without an explicit handoff) or unreadable on non-Linux systems.
/// A daemon still parented by a *live foreign* server belongs to
/// that server: a second server sharing the root must not adopt it
/// (upstream isolation between independent servers).
fn daemon_registration_adoptable(registration: &PersistentDaemonRegistration) -> bool {
    if registration.pid == std::process::id() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", registration.pid)) else {
            return true;
        };
        let Some(close) = stat.rfind(')') else { return true };
        let mut fields = stat[close + 1..].split_whitespace();
        let _state = fields.next();
        match fields.next().and_then(|v| v.parse::<u32>().ok()) {
            Some(ppid) => ppid <= 1 || ppid == std::process::id(),
            None => true,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// Claim an inherited handoff daemon once per process: send the
/// ticket-bearing `own` so the daemon consumes the ticket and
/// records this process as its spawner (upstream replacement claims
/// ownership at boot, before serving). No-op without a handoff
/// directory configured.
fn claim_inherited_handoff(registration: &PersistentDaemonRegistration) {
    static HANDOFF_CLAIMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if persistent_handoff_directory_from_env().is_none() {
        return;
    }
    if HANDOFF_CLAIMED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let ticket = env_nonempty(PTY_HANDOFF_TICKET_ENV).unwrap_or_default();
    let _ = daemon_request_once(
        registration,
        &serde_json::json!({
            "op": "own",
            "instance_id": registration.instance_id,
            "ticket": ticket,
            "pid": std::process::id(),
        }),
    );
}

/// The registration a server should talk to, if any: an inherited
/// handoff directory first (when its registration parses at protocol
/// 9), else the first adoptable registration under
/// `OPENCODE_RUST_PTY_ROOT` (see [`daemon_registration_adoptable`]).
/// Never creates files and never spawns.
#[must_use]
pub fn daemon_registration_from_env() -> Option<(PathBuf, PersistentDaemonRegistration)> {
    if let Some(dir) = persistent_handoff_directory_from_env() {
        if let Some(reg) = PersistentDaemonRegistration::read_from(&dir) {
            if reg.protocol == PERSISTENT_DAEMON_PROTOCOL_VERSION {
                claim_inherited_handoff(&reg);
                return Some((dir, reg));
            }
        }
    }
    let root = persistent_pty_root_from_env()?;
    scan_daemon_registrations(&root)
        .into_iter()
        .find(|(_, reg)| daemon_registration_adoptable(reg))
}

#[cfg(unix)]
fn daemon_connect(registration: &PersistentDaemonRegistration, timeout: Duration) -> io::Result<std::os::unix::net::UnixStream> {
    let stream = std::os::unix::net::UnixStream::connect(&registration.socket)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

/// One framed protocol-9 request/response on a fresh connection.
/// `None` on any transport/parse failure (daemon down/stale).
#[must_use]
pub fn daemon_request_once(registration: &PersistentDaemonRegistration, request: &serde_json::Value) -> Option<serde_json::Value> {
    #[cfg(unix)]
    {
        let mut stream = daemon_connect(registration, Duration::from_secs(5)).ok()?;
        let envelope = serde_json::json!({"token": registration.token, "request": request});
        write_daemon_frame(&mut stream, &envelope).ok()?;
        let payload = read_daemon_frame(&mut stream).ok()?;
        serde_json::from_slice(&payload).ok()
    }
    #[cfg(not(unix))]
    {
        let _ = registration;
        let _ = request;
        None
    }
}

/// Whether the registration names a live protocol-9 daemon (`ping`).
#[must_use]
pub fn daemon_ping_ok(registration: &PersistentDaemonRegistration) -> bool {
    match daemon_request_once(registration, &serde_json::json!({"op": "ping"})) {
        Some(pong) => {
            pong.get("type").and_then(|v| v.as_str()) == Some("pong")
                && pong.get("protocol").and_then(|v| v.as_u64()) == Some(u64::from(PERSISTENT_DAEMON_PROTOCOL_VERSION))
        }
        None => false,
    }
}

/// Spawn the detached daemon child for `root` (see detachment notes
/// above). Returns the spawned child (reparented on server exit).
fn spawn_detached_pty_daemon(root: &Path) -> io::Result<Child> {
    let exe = std::env::current_exe()?;
    let root_string = root.display().to_string();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Preferred: sh trap wrapper — SIGHUP ignored across exec,
        // same pid after exec, own process group.
        let mut wrapped = Command::new("/bin/sh");
        wrapped
            .args(["-c", "trap '' HUP; exec \"$@\"", "opencode-pty-daemon"])
            .arg(&exe)
            .arg(PTY_DAEMON_ARG)
            .arg(&root_string)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        match wrapped.spawn() {
            Ok(child) => return Ok(child),
            Err(_) => {}
        }
        let mut direct = Command::new(&exe);
        direct
            .arg(PTY_DAEMON_ARG)
            .arg(&root_string)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        direct.spawn()
    }
    #[cfg(not(unix))]
    {
        Command::new(exe)
            .arg(PTY_DAEMON_ARG)
            .arg(root_string)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    }
}

/// Ensure a live detached daemon exists for `OPENCODE_RUST_PTY_ROOT`:
/// adopt the registration from the env (handoff directory or root
/// scan) when it answers `ping`; otherwise spawn `__pty-daemon` and
/// poll (bounded 5 s) until it answers. `None` when no root is
/// configured or the daemon never came up.
#[must_use]
pub fn ensure_external_daemon() -> Option<(PathBuf, PersistentDaemonRegistration)> {
    if let Some(found) = daemon_registration_from_env() {
        if daemon_ping_ok(&found.1) {
            return Some(found);
        }
    }
    let root = persistent_pty_root_from_env()?;
    spawn_detached_pty_daemon(&root).ok()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(found) = scan_daemon_registrations(&root)
            .into_iter()
            .find(|(_, reg)| daemon_registration_adoptable(reg) && daemon_ping_ok(reg))
        {
            return Some(found);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Prepare a handoff ticket on the live external daemon via an owner
/// connection (`own` -> `owned`, then `prepare_handoff`). Returns the
/// upstream `PersistentPty.Handoff` value. Never spawns a daemon.
#[must_use]
pub fn daemon_prepare_handoff(directory: &Path, registration: &PersistentDaemonRegistration) -> Option<serde_json::Value> {
    #[cfg(unix)]
    {
        let mut stream = daemon_connect(registration, Duration::from_secs(5)).ok()?;
        let own = serde_json::json!({
            "token": registration.token,
            "request": {"op": "own", "instance_id": registration.instance_id, "ticket": serde_json::Value::Null},
        });
        write_daemon_frame(&mut stream, &own).ok()?;
        let payload = read_daemon_frame(&mut stream).ok()?;
        let owned: serde_json::Value = serde_json::from_slice(&payload).ok()?;
        if owned.get("type").and_then(|v| v.as_str()) != Some("owned") {
            return None;
        }
        let prepare = serde_json::json!({"token": registration.token, "request": {"op": "prepare_handoff"}});
        write_daemon_frame(&mut stream, &prepare).ok()?;
        let payload = read_daemon_frame(&mut stream).ok()?;
        let handoff: serde_json::Value = serde_json::from_slice(&payload).ok()?;
        let ticket = handoff.get("ticket")?.as_str()?.to_owned();
        let expires_at = handoff.get("expires_at")?.as_u64()?;
        Some(serde_json::json!({
            "directory": directory.display().to_string(),
            "instanceID": registration.instance_id,
            "ticket": ticket,
            "expiresAt": expires_at,
        }))
    }
    #[cfg(not(unix))]
    {
        let _ = (directory, registration);
        None
    }
}

/// Handoff value for `POST …/handoff` in upstream-exact mode:
/// the in-process daemon when this process created one, else a live
/// external daemon's prepared ticket. `None` = upstream `{handoff:
/// null}`. Never creates a daemon directory or spawns.
#[must_use]
pub fn persistent_handoff_value() -> Option<serde_json::Value> {
    if let Some(daemon) = persistent_daemon_if_created() {
        if daemon.is_running() {
            return Some(daemon.handoff_value());
        }
    }
    let (directory, registration) = daemon_registration_from_env()?;
    if !daemon_ping_ok(&registration) {
        return None;
    }
    daemon_prepare_handoff(&directory, &registration)
}

/// Run the detached daemon for `root` until its `shutdown` op (or a
/// fatal bind failure). Adopts a stale registration directory already
/// under `root` (same instance/token, `pid` rewritten to this
/// process by `start_listener`); otherwise creates the fresh
/// `<root>/<uuid>/service.json` layout naming this process. Exits 1
/// when another live daemon already owns the directory/socket.
pub fn run_pty_daemon(root: PathBuf) -> i32 {
    #[cfg(not(unix))]
    {
        let _ = root;
        eprintln!("pty-daemon: unix sockets required");
        1
    }
    #[cfg(unix)]
    {
        let stale = scan_daemon_registrations(&root)
            .into_iter()
            .find(|(_, reg)| std::os::unix::net::UnixStream::connect(&reg.socket).is_err());
        let (directory, registration) = match stale {
            Some((dir, reg)) => (
                dir,
                PersistentDaemonRegistration {
                    pid: std::process::id(),
                    ..reg
                },
            ),
            None => {
                // A live registration without a connectable socket is
                // not adoptable here; a connectable one means another
                // daemon owns the root — start_listener refuses below.
                match init_persistent_daemon_layout(&root) {
                    Ok(found) => found,
                    Err(err) => {
                        eprintln!("pty-daemon: init layout under {}: {err}", root.display());
                        return 1;
                    }
                }
            }
        };
        let daemon = Arc::new(PersistentDaemon::new(directory, registration));
        daemon.start_listener();
        if !daemon.is_running() {
            eprintln!("pty-daemon: socket already owned or bind failed");
            return 1;
        }
        // Resident: park until the shutdown op flips `running`, or
        // the spawner/owner server exits with no valid handoff
        // ticket outstanding (upstream owner-disconnect lifetime:
        // a predecessor's prepared ticket protects the daemon until
        // a successor claims it or it expires).
        while daemon.is_running() {
            // Death-exit only once the upstream ownership lifecycle
            // is active (a handoff was prepared or claimed): a daemon
            // whose spawner simply died unclaimed keeps serving for
            // root-scan adoption, per the pre-existing Rust semantics.
            let lifecycle_active = daemon.owner_claimed.load(std::sync::atomic::Ordering::Acquire)
                || daemon.handoff_prepared.load(std::sync::atomic::Ordering::Acquire);
            if lifecycle_active && daemon.spawner_exited() && !daemon.handoff_ticket_valid() {
                daemon.shutdown();
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        0
    }
}

/// Project a daemon `ProcessInfo` value to the upstream
/// `PersistentPty.Info` shape used in the WS `attached` frame
/// (mirrors routes_misc `daemon_process_to_info`).
fn process_info_to_ws_info(process: &serde_json::Value) -> serde_json::Value {
    let num = process.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
    let command_items: Vec<String> = process
        .get("command")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let (command, args) = match command_items.split_first() {
        Some((first, rest)) => (first.clone(), rest.to_vec()),
        None => (DEFAULT_SHELL.to_owned(), Vec::new()),
    };
    let pty = process.get("pty").cloned().unwrap_or(serde_json::json!({}));
    let user_title = pty.get("user_title").cloned().unwrap_or(serde_json::Value::Null);
    let title = match &user_title {
        serde_json::Value::String(t) if !t.is_empty() => t.clone(),
        _ => pty.get("title").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
    };
    let status = process
        .pointer("/lifecycle/status")
        .and_then(|v| v.as_str())
        .unwrap_or("exited")
        .to_owned();
    serde_json::json!({
        "id": format!("pty_persistent_{num}"),
        "title": title,
        "command": command,
        "args": args,
        "cwd": process.get("cwd").and_then(|v| v.as_str()).unwrap_or(""),
        "status": status,
        "pid": process.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
        "sessionID": process.get("group_id").and_then(|v| v.as_str()).unwrap_or(""),
        "userTitle": user_title,
        "foregroundProcess": pty.get("foreground_process").cloned().unwrap_or(serde_json::Value::Null),
        "size": {
            "cols": pty.get("cols").and_then(|v| v.as_u64()).unwrap_or(80),
            "rows": pty.get("rows").and_then(|v| v.as_u64()).unwrap_or(24),
        },
        "output": {
            "head": process.get("output_head").and_then(|v| v.as_u64()).unwrap_or(0),
            "tail": process.get("output_tail").and_then(|v| v.as_u64()).unwrap_or(0),
        },
    })
}

/// Attach one WebSocket to a daemon-owned terminal (root mode),
/// speaking the upstream connect protocol end to end: the bridge
/// subscribes with `offset`/`attachment_id`/`role`/`takeover`,
/// turns the daemon `attached` frame into the WS `attached` JSON
/// frame (Info projected from the daemon `ProcessInfo`), forwards
/// the replay as one binary frame plus `replay_complete`, then
/// streams live `output` as binary frames and daemon events as
/// WS-shaped JSON text frames. Framed input (protocol 1) maps to
/// daemon `control`/`input` ops; unframed input maps to `input` at
/// the attach-time size (upstream core `pty.input`). Disconnect
/// detaches only — the daemon child and ring survive. A daemon
/// refusal before `attached` closes 4404 `terminal unavailable`.
/// Outcome of one pre-phase daemon-bridge send raced against client close,
/// registry close, and the blocking socket send (r86).
enum DaemonPreSend {
    Sent,
    WriteFailed,
    ClientClosed,
    RegistryClosed(Option<u16>),
}

async fn daemon_pre_send<S, T, E>(
    sink: &mut S,
    stream: &mut T,
    close_rx: &mut mpsc::UnboundedReceiver<u16>,
    queued: &mut Vec<Message>,
    message: Message,
) -> DaemonPreSend
where
    S: futures_util::Sink<Message, Error = E> + Unpin,
    T: futures_util::Stream<Item = Result<Message, E>> + Unpin,
{
    let send = sink.send(message);
    tokio::pin!(send);
    loop {
        tokio::select! {
            biased;
            code = close_rx.recv() => return DaemonPreSend::RegistryClosed(code),
            message = stream.next() => match message {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return DaemonPreSend::ClientClosed,
                Some(Ok(other)) => {
                    // Preserve post-attach input frames read while a
                    // pre-phase send was pending; bound the queue.
                    if queued.len() < 64 {
                        queued.push(other);
                    }
                }
            },
            result = &mut send => {
                return match result {
                    Ok(()) => DaemonPreSend::Sent,
                    Err(_) => DaemonPreSend::WriteFailed,
                };
            }
        }
    }
}

pub async fn ws_handler_daemon(
    mut ws: WebSocket,
    registration: PersistentDaemonRegistration,
    daemon_id: u64,
    params: PersistentAttachParams,
) {
    let (close_tx, mut close_rx) = mpsc::unbounded_channel::<u16>();
    let socket_id = register_pty_socket(close_tx);
    #[cfg(not(unix))]
    {
        let _ = (registration, daemon_id, params);
        let _ = ws.send(Message::Close(None)).await;
        unregister_pty_socket(socket_id);
    }
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        enum BridgeMsg {
            Attached {
                info: serde_json::Value,
                controller: bool,
                generation: u64,
                requested: u64,
                available: u64,
                end: u64,
                truncated: bool,
                replay: Vec<u8>,
            },
            Output(Vec<u8>),
            Event(serde_json::Value),
            Failed,
        }
        let mut stream = match UnixStream::connect(&registration.socket) {
            Ok(s) => s,
            Err(_) => {
                let _ = ws.send(terminal_unavailable_close()).await;
                unregister_pty_socket(socket_id);
                return;
            }
        };
        // Short read timeout + retry (see read_daemon_frame_retry):
        // idle terminals never time the subscribe stream out, and
        // the reader wakes promptly when the writer side stops.
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        let subscribe = serde_json::json!({
            "token": registration.token,
            "request": {
                "op": "subscribe",
                "id": daemon_id,
                "offset": params.cursor,
                "attachment_id": params.attachment_id,
                "role": if params.role_controller { "controller" } else { "observer" },
                "takeover": params.takeover,
            },
        });
        if write_daemon_frame(&mut stream, &subscribe).is_err() {
            let _ = ws.send(terminal_unavailable_close()).await;
            unregister_pty_socket(socket_id);
            return;
        }
        let (bridge_tx, mut bridge_rx) = mpsc::channel::<BridgeMsg>(OUTPUT_CHANNEL_CAPACITY);
        let (input_tx, mut input_rx) = mpsc::channel::<serde_json::Value>(INPUT_CHANNEL_CAPACITY);
        // Reader thread: daemon frames -> bridge messages.
        let mut reader = match stream.try_clone() {
            Ok(s) => s,
            Err(_) => {
                let _ = ws.send(terminal_unavailable_close()).await;
                unregister_pty_socket(socket_id);
                return;
            }
        };
        let reader_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_stop_thread = Arc::clone(&reader_stop);
        let reader_requested_controller = params.role_controller;
        std::thread::spawn(move || {
            loop {
                let Ok(payload) = read_daemon_frame_retry(&mut reader, &reader_stop_thread) else {
                    break;
                };
                let Ok(frame) = serde_json::from_slice::<serde_json::Value>(&payload) else {
                    break;
                };
                let ty = frame.get("type").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                let msg = match ty.as_str() {
                    "attached" => {
                        let process = frame.get("process").cloned().unwrap_or(serde_json::json!({}));
                        BridgeMsg::Attached {
                            info: process_info_to_ws_info(&process),
                            controller: frame.get("role").and_then(|v| v.as_str()) == Some("controller"),
                            generation: frame.get("generation").and_then(|v| v.as_u64()).unwrap_or(0),
                            requested: frame.get("requested_offset").and_then(|v| v.as_u64()).unwrap_or(0),
                            available: frame.get("available_offset").and_then(|v| v.as_u64()).unwrap_or(0),
                            end: frame.get("end_offset").and_then(|v| v.as_u64()).unwrap_or(0),
                            truncated: frame.get("truncated").and_then(|v| v.as_bool()).unwrap_or(false),
                            replay: frame
                                .get("replay_base64")
                                .and_then(|v| v.as_str())
                                .and_then(base64_decode)
                                .unwrap_or_default(),
                        }
                    }
                    "subscribed" => {
                        // Legacy internal daemon shape.
                        let process = frame.get("process").cloned().unwrap_or(serde_json::json!({}));
                        BridgeMsg::Attached {
                            info: process_info_to_ws_info(&process),
                            controller: reader_requested_controller,
                            generation: 0,
                            requested: 0,
                            available: frame.get("cursor").and_then(|v| v.as_u64()).unwrap_or(0),
                            end: frame.get("end_offset").and_then(|v| v.as_u64()).unwrap_or(0),
                            truncated: frame.get("truncated").and_then(|v| v.as_bool()).unwrap_or(false),
                            replay: frame
                                .get("data_base64")
                                .and_then(|v| v.as_str())
                                .and_then(base64_decode)
                                .unwrap_or_default(),
                        }
                    }
                    "output" => {
                        let decoded = frame
                            .get("data_base64")
                            .and_then(|v| v.as_str())
                            .and_then(base64_decode)
                            .unwrap_or_default();
                        if decoded.is_empty() {
                            continue;
                        }
                        BridgeMsg::Output(decoded)
                    }
                    "resized" | "controller_changed" | "title_changed" | "foreground_process_changed" => BridgeMsg::Event(frame),
                    "exited" => BridgeMsg::Event(frame),
                    "error" => BridgeMsg::Failed,
                    _ => continue,
                };
                let done = matches!(msg, BridgeMsg::Failed)
                    || matches!(&msg, BridgeMsg::Event(f) if f.get("type").and_then(|v| v.as_str()) == Some("exited"));
                if bridge_tx.blocking_send(msg).is_err() {
                    break;
                }
                if done {
                    break;
                }
            }
        });
        // Input writer thread: request values -> framed envelopes.
        // On channel close it stops the reader thread and half-closes
        // the socket so the daemon's subscribe loop unwinds too.
        let mut writer = stream;
        let token = registration.token.clone();
        let writer_stop = Arc::clone(&reader_stop);
        std::thread::spawn(move || {
            while let Some(request) = input_rx.blocking_recv() {
                let envelope = serde_json::json!({"token": token, "request": request});
                if write_daemon_frame(&mut writer, &envelope).is_err() {
                    break;
                }
            }
            writer_stop.store(true, std::sync::atomic::Ordering::Release);
            let _ = writer.shutdown(std::net::Shutdown::Write);
        });

        let pty_id = format!("pty_persistent_{daemon_id}");
        let mut fallback_cols = params
            .info
            .pointer("/size/cols")
            .and_then(|v| v.as_u64())
            .and_then(|n| u16::try_from(n).ok())
            .unwrap_or(80);
        let mut fallback_rows = params
            .info
            .pointer("/size/rows")
            .and_then(|v| v.as_u64())
            .and_then(|n| u16::try_from(n).ok())
            .unwrap_or(24);
        let mut pending_outputs: Vec<Vec<u8>> = Vec::new();
        let mut pending_events: Vec<serde_json::Value> = Vec::new();
        let mut sent_close_frame = false;
        let mut exited_sent = false;
        let mut client_close_received = false;
        // Split before the pre-phase so handshake/replay/pending sends can
        // watch the read half for a client Close and race registry closes
        // (r86: closes the r59 documented pre-phase blocked-send residual).
        let (mut pre_sink, mut pre_stream) = ws.split();
        let mut pre_queued: Vec<Message> = Vec::new();

        // Pre-phase (supervisor, split socket): collect output/events
        // arriving before the daemon `attached` frame, mirroring the
        // former single-loop pending handling. Input arriving before
        // the attach is dropped (upstream drops pre-attach input).
        // Every exit path falls into the shared cleanup below with the
        // former flags.
        let mut proceed = false;
        'pre: loop {
            tokio::select! {
                biased;
                close_code = close_rx.recv() => {
                    if let Some(code) = close_code {
                        let _ = tokio::time::timeout(Duration::from_millis(500), pre_sink.send(pty_close_frame(code))).await;
                        sent_close_frame = true;
                    }
                    break 'pre;
                }
                message = pre_stream.next() => {
                    match message {
                        Some(Ok(Message::Close(_))) => {
                            client_close_received = true;
                            break 'pre;
                        }
                        Some(Ok(_)) => {}
                        None | Some(Err(_)) => break 'pre,
                    }
                }
                bridge = bridge_rx.recv() => {
                    match bridge {
                        None | Some(BridgeMsg::Failed) => {
                            let _ = tokio::time::timeout(Duration::from_millis(500), pre_sink.send(terminal_unavailable_close())).await;
                            sent_close_frame = true;
                            break 'pre;
                        }
                        Some(BridgeMsg::Output(bytes)) => pending_outputs.push(bytes),
                        Some(BridgeMsg::Event(event)) => pending_events.push(event),
                        Some(BridgeMsg::Attached { info, controller, generation, requested, available, end, truncated, replay }) => {
                            fallback_cols = info.pointer("/size/cols").and_then(|v| v.as_u64()).and_then(|n| u16::try_from(n).ok()).unwrap_or(fallback_cols);
                            fallback_rows = info.pointer("/size/rows").and_then(|v| v.as_u64()).and_then(|n| u16::try_from(n).ok()).unwrap_or(fallback_rows);
                            let session = if !params.session_id.is_empty() {
                                params.session_id.clone()
                            } else {
                                info.get("sessionID").and_then(|v| v.as_str()).unwrap_or("").to_owned()
                            };
                            if controller {
                                persistent_select(&session, &pty_id);
                            }
                            let frame = serde_json::json!({
                                "type": "attached",
                                "attachmentID": params.attachment_id,
                                "inputProtocol": if params.framed_input { 1 } else { 0 },
                                "info": info,
                                "role": if controller { "controller" } else { "observer" },
                                "generation": generation,
                                "replay": {
                                    "requestedOffset": requested,
                                    "availableOffset": available,
                                    "endOffset": end,
                                    "truncated": truncated,
                                },
                            });
                            // Drain input buffered before the attach
                            // completed (upstream `onMessage` drops
                            // pre-attach input): zero-timeout poll
                            // consumes only frames already buffered.
                            let mut drain_closed = false;
                            loop {
                                match tokio::time::timeout(Duration::ZERO, pre_stream.next()).await {
                                    Ok(Some(Ok(Message::Close(_)))) => {
                                        drain_closed = true;
                                        break;
                                    }
                                    Ok(Some(Ok(_))) => continue,
                                    Ok(Some(Err(_))) | Ok(None) => {
                                        drain_closed = true;
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if drain_closed {
                                client_close_received = true;
                                break 'pre;
                            }
                            let mut outbound: Vec<(Message, bool)> = Vec::new();
                            outbound.push((ws_text_json(&frame), false));
                            if !replay.is_empty() {
                                outbound.push((Message::Binary(replay.into()), false));
                            }
                            let complete = serde_json::json!({"type": "replay_complete", "endOffset": end});
                            outbound.push((ws_text_json(&complete), false));
                            for bytes in pending_outputs.drain(..) {
                                outbound.push((Message::Binary(bytes.into()), false));
                            }
                            for event in pending_events.drain(..) {
                                let is_exited = event.get("type").and_then(|v| v.as_str()) == Some("exited");
                                outbound.push((ws_text_json(&daemon_event_to_ws(&event)), is_exited));
                            }
                            let mut stop = false;
                            for (message, is_exited) in outbound {
                                match daemon_pre_send(&mut pre_sink, &mut pre_stream, &mut close_rx, &mut pre_queued, message).await {
                                    DaemonPreSend::Sent => {
                                        if is_exited {
                                            exited_sent = true;
                                            stop = true;
                                            break;
                                        }
                                    }
                                    DaemonPreSend::WriteFailed => {
                                        stop = true;
                                        break;
                                    }
                                    DaemonPreSend::ClientClosed => {
                                        client_close_received = true;
                                        stop = true;
                                        break;
                                    }
                                    DaemonPreSend::RegistryClosed(Some(code)) => {
                                        let _ = tokio::time::timeout(Duration::from_millis(500), pre_sink.send(pty_close_frame(code))).await;
                                        sent_close_frame = true;
                                        stop = true;
                                        break;
                                    }
                                    DaemonPreSend::RegistryClosed(None) => {
                                        stop = true;
                                        break;
                                    }
                                }
                            }
                            if stop {
                                break 'pre;
                            }
                            proceed = true;
                            break 'pre;
                        }
                    }
                }
            }
        }
        if !proceed {
            unregister_pty_socket(socket_id);
            if exited_sent {
                // Normal closure after the `exited` frame (upstream
                // queues `CloseEvent(1000)` on end).
                let _ = tokio::time::timeout(Duration::from_millis(500), pre_sink.send(normal_close_frame())).await;
            } else if client_close_received {
                // Drive tungstenite's queued close echo (exact peer
                // payload) onto the wire; a `send(Close)` here would
                // be refused as send-after-closing. See
                // `ws_handler_attached`.
                let _ = tokio::time::timeout(Duration::from_millis(500), pre_sink.flush()).await;
            } else if !sent_close_frame {
                let _ = tokio::time::timeout(Duration::from_millis(500), pre_sink.send(Message::Close(None))).await;
            }
            drop(input_tx);
            return;
        }

        // Live phase (r59): two-task pump over the split halves.
        // The output task owns the sink half and the bridge
        // receiver (sequential sends); the input task owns the
        // stream half and forwards converted ops serially. The
        // fallback size is now immutable, so no shared watch is
        // needed.
        let mut write_half = pre_sink;
        let read_half = futures_util::stream::iter(pre_queued.into_iter().map(Ok::<Message, axum::Error>)).chain(pre_stream);
        let terminal = Arc::new(PumpTerminal::new());

        let out_terminal = Arc::clone(&terminal);
        let out_registration = registration.clone();
        let mut out_task = tokio::spawn(async move {
            let mut bridge_rx = bridge_rx;
            let mut stopped = out_terminal.subscribe();
            let mut last_write = Instant::now();
            let mut keepalive = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(PERSISTENT_PTY_KEEPALIVE_SECONDS),
                Duration::from_secs(PERSISTENT_PTY_KEEPALIVE_SECONDS),
            );
            keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let outcome = loop {
                if stopped.borrow().is_some() {
                    break stopped_outcome(&stopped, PumpOutcome::OutputEnded);
                }
                tokio::select! {
                    biased;
                    _ = stopped.changed() => {
                        break stopped_outcome(&stopped, PumpOutcome::OutputEnded);
                    }
                    _ = keepalive.tick() => {
                        if !keepalive_due(last_write.elapsed()) {
                            keepalive.reset();
                            continue;
                        }
                        match send_unless_stopped(&mut write_half, keepalive_message(), &mut stopped).await {
                            PumpSend::Sent => {
                                last_write = Instant::now();
                                keepalive.reset();
                            }
                            PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::OutputEnded),
                            PumpSend::WriteFailed => {
                                out_terminal.trigger(PumpOutcome::WriteFailed);
                                break PumpOutcome::WriteFailed;
                            }
                        }
                    }
                    bridge = bridge_rx.recv() => {
                        match bridge {
                            None | Some(BridgeMsg::Failed) => {
                                out_terminal.trigger(PumpOutcome::OutputEnded);
                                break PumpOutcome::OutputEnded;
                            }
                            // Duplicate attached frames cannot occur
                            // on one subscribe stream (the reader
                            // thread emits exactly one); drop
                            // defensively.
                            Some(BridgeMsg::Attached { .. }) => {}
                            Some(BridgeMsg::Output(bytes)) => {
                                match send_unless_stopped(&mut write_half, Message::Binary(bytes.into()), &mut stopped).await {
                                    PumpSend::Sent => {
                                        last_write = Instant::now();
                                        keepalive.reset();
                                    }
                                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::OutputEnded),
                                    PumpSend::WriteFailed => {
                                        out_terminal.trigger(PumpOutcome::WriteFailed);
                                        break PumpOutcome::WriteFailed;
                                    }
                                }
                            }
                            Some(BridgeMsg::Event(event)) => {
                                let is_exited = event.get("type").and_then(|v| v.as_str()) == Some("exited");
                                match send_unless_stopped(&mut write_half, ws_text_json(&daemon_event_to_ws(&event)), &mut stopped).await {
                                    PumpSend::Sent => {
                                        last_write = Instant::now();
                                        keepalive.reset();
                                    }
                                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::OutputEnded),
                                    PumpSend::WriteFailed => {
                                        out_terminal.trigger(PumpOutcome::WriteFailed);
                                        break PumpOutcome::WriteFailed;
                                    }
                                }
                                if is_exited {
                                    // Visible exit: upstream core
                                    // removes the terminal (daemon
                                    // terminate + local meta).
                                    let _ = daemon_request_once(&out_registration, &serde_json::json!({"op": "terminate", "id": daemon_id}));
                                    let _ = crate::routes_misc::persistent_daemon_terminate(daemon_id);
                                    out_terminal.trigger(PumpOutcome::ProcessExited);
                                    break PumpOutcome::ProcessExited;
                                }
                            }
                        }
                    }
                }
            };
            // Tail sends (verbatim former post-loop close behavior).
            match outcome {
                PumpOutcome::RegistryClose(code) => {
                    let _ = write_half.send(pty_close_frame(code)).await;
                }
                PumpOutcome::ProcessExited => {
                    let _ = write_half.send(normal_close_frame()).await;
                }
                PumpOutcome::ClientClose => {
                    let _ = tokio::time::timeout(Duration::from_millis(500), write_half.flush()).await;
                }
                PumpOutcome::OutputEnded
                | PumpOutcome::ReadEnded
                | PumpOutcome::InputClosed
                | PumpOutcome::WriteFailed
                | PumpOutcome::RegistryGone => {
                    let _ = write_half.send(Message::Close(None)).await;
                }
            }
            outcome
        });

        let in_terminal = Arc::clone(&terminal);
        let in_tx = input_tx.clone();
        let in_session_id = params.session_id.clone();
        let in_attachment_id = params.attachment_id.clone();
        let in_framed = params.framed_input;
        let in_pty_id = pty_id.clone();
        let in_fallback_cols = fallback_cols;
        let in_fallback_rows = fallback_rows;
        let mut in_task = tokio::spawn(async move {
            let mut read_half = read_half;
            let mut stopped = in_terminal.subscribe();
            let outcome = loop {
                if let Some(done) = *stopped.borrow() {
                    break done;
                }
                tokio::select! {
                    biased;
                    _ = stopped.changed() => {
                        break stopped_outcome(&stopped, PumpOutcome::ReadEnded);
                    }
                    message = read_half.next() => {
                        match message {
                            Some(Ok(Message::Text(text))) => {
                                let text = text.to_string();
                                let converted: Option<serde_json::Value> = if in_framed {
                                    let bytes = text.into_bytes();
                                    parse_framed_input(&bytes).map(|(ty, cols, rows)| {
                                        if ty == 0 {
                                            serde_json::json!({"op": "control", "id": daemon_id, "attachment_id": in_attachment_id, "cols": cols, "rows": rows})
                                        } else {
                                            serde_json::json!({"op": "input", "id": daemon_id, "attachment_id": in_attachment_id, "cols": cols, "rows": rows, "data_base64": base64_encode(&bytes[5..])})
                                        }
                                    })
                                } else if let Some(size) = parse_resize(&text) {
                                    Some(serde_json::json!({"op": "resize", "id": daemon_id, "attachment_id": in_attachment_id, "cols": size.cols, "rows": size.rows}))
                                } else {
                                    Some(serde_json::json!({"op": "input", "id": daemon_id, "attachment_id": in_attachment_id, "cols": in_fallback_cols, "rows": in_fallback_rows, "data_base64": base64_encode(text.as_bytes())}))
                                };
                                let Some(req) = converted else { continue };
                                persistent_select(&in_session_id, &in_pty_id);
                                match send_input_unless_stopped(&in_tx, req, &mut stopped).await {
                                    PumpSend::Sent => {}
                                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::InputClosed),
                                    PumpSend::WriteFailed => {
                                        in_terminal.trigger(PumpOutcome::InputClosed);
                                        break PumpOutcome::InputClosed;
                                    }
                                }
                            }
                            Some(Ok(Message::Binary(bytes))) => {
                                let bytes = bytes.to_vec();
                                let converted: Option<serde_json::Value> = if in_framed {
                                    parse_framed_input(&bytes).map(|(ty, cols, rows)| {
                                        if ty == 0 {
                                            serde_json::json!({"op": "control", "id": daemon_id, "attachment_id": in_attachment_id, "cols": cols, "rows": rows})
                                        } else {
                                            serde_json::json!({"op": "input", "id": daemon_id, "attachment_id": in_attachment_id, "cols": cols, "rows": rows, "data_base64": base64_encode(&bytes[5..])})
                                        }
                                    })
                                } else {
                                    Some(serde_json::json!({"op": "input", "id": daemon_id, "attachment_id": in_attachment_id, "cols": in_fallback_cols, "rows": in_fallback_rows, "data_base64": base64_encode(&bytes)}))
                                };
                                let Some(req) = converted else { continue };
                                persistent_select(&in_session_id, &in_pty_id);
                                match send_input_unless_stopped(&in_tx, req, &mut stopped).await {
                                    PumpSend::Sent => {}
                                    PumpSend::Stopped => break stopped_outcome(&stopped, PumpOutcome::InputClosed),
                                    PumpSend::WriteFailed => {
                                        in_terminal.trigger(PumpOutcome::InputClosed);
                                        break PumpOutcome::InputClosed;
                                    }
                                }
                            }
                            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                            Some(Ok(Message::Close(_))) => {
                                in_terminal.trigger(PumpOutcome::ClientClose);
                                break PumpOutcome::ClientClose;
                            }
                            None => {
                                in_terminal.trigger(PumpOutcome::ReadEnded);
                                break PumpOutcome::ReadEnded;
                            }
                            Some(Err(_)) => {
                                in_terminal.trigger(PumpOutcome::ReadEnded);
                                break PumpOutcome::ReadEnded;
                            }
                        }
                    }
                }
            };
            outcome
        });

        tokio::select! {
            biased;
            close_code = close_rx.recv() => {
                terminal.trigger(match close_code {
                    Some(code) => PumpOutcome::RegistryClose(code),
                    None => PumpOutcome::RegistryGone,
                });
            }
            _ = &mut out_task => {}
            _ = &mut in_task => {}
        }
        // First terminal wins: give both pumps a bounded grace to
        // run their tails, then abort as backstop.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !(out_task.is_finished() && in_task.is_finished()) {
            if Instant::now() >= deadline {
                out_task.abort();
                in_task.abort();
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Handles dropped here: tasks are finished (or aborted);
        // awaiting a JoinHandle already polled to Ready in the
        // supervisor select would hang.
        unregister_pty_socket(socket_id);
        drop(input_tx);
    }
}

#[cfg(test)]
mod daemon_layout_tests {
    use super::*;

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "opencode-rust-daemon-test-{tag}-{}-{}",
            std::process::id(),
            daemon_random_hex(4)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    struct TestSink {
        started: Option<tokio::sync::oneshot::Sender<()>>,
        block_flush: bool,
    }

    impl futures_util::Sink<Message> for TestSink {
        type Error = &'static str;
        fn poll_ready(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn start_send(self: std::pin::Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            if let Some(tx) = self.get_mut().started.take() {
                let _ = tx.send(());
            }
            Ok(())
        }
        fn poll_flush(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            if self.block_flush {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(Ok(()))
            }
        }
        fn poll_close(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    struct TestStream {
        rx: tokio::sync::mpsc::UnboundedReceiver<Result<Message, &'static str>>,
    }

    impl futures_util::Stream for TestStream {
        type Item = Result<Message, &'static str>;
        fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
            self.rx.poll_recv(cx)
        }
    }

    #[tokio::test]
    async fn daemon_pre_send_interrupts_blocked_send_on_client_close() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let mut sink = TestSink {
            started: Some(started_tx),
            block_flush: true,
        };
        let (stream_tx, stream_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut stream = TestStream { rx: stream_rx };
        let (_close_tx, mut close_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut queued = Vec::new();
        let (outcome, ()) = tokio::join!(
            daemon_pre_send(
                &mut sink,
                &mut stream,
                &mut close_rx,
                &mut queued,
                Message::Binary(vec![1u8; 1024].into())
            ),
            async {
                let _ = started_rx.await;
                stream_tx.send(Ok(Message::Close(None))).expect("deliver close");
            }
        );
        assert!(
            matches!(outcome, DaemonPreSend::ClientClosed),
            "blocked send interrupted by client close"
        );
    }

    #[tokio::test]
    async fn daemon_pre_send_interrupts_blocked_send_on_registry_close() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let mut sink = TestSink {
            started: Some(started_tx),
            block_flush: true,
        };
        let (_stream_tx, stream_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut stream = TestStream { rx: stream_rx };
        let (close_tx, mut close_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut queued = Vec::new();
        let (outcome, ()) = tokio::join!(
            daemon_pre_send(
                &mut sink,
                &mut stream,
                &mut close_rx,
                &mut queued,
                Message::Binary(vec![2u8; 1024].into())
            ),
            async {
                let _ = started_rx.await;
                close_tx.send(1012).expect("deliver registry close");
            }
        );
        assert!(
            matches!(outcome, DaemonPreSend::RegistryClosed(Some(1012))),
            "blocked send interrupted by registry close"
        );
    }

    #[tokio::test]
    async fn daemon_pre_send_preserves_input_frames_read_while_sending() {
        let mut sink = TestSink {
            started: None,
            block_flush: false,
        };
        let (stream_tx, stream_rx) = tokio::sync::mpsc::unbounded_channel();
        stream_tx.send(Ok(Message::Text("pre-attach-input".into()))).expect("queue input");
        let mut stream = TestStream { rx: stream_rx };
        let (_close_tx, mut close_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut queued = Vec::new();
        let outcome = daemon_pre_send(&mut sink, &mut stream, &mut close_rx, &mut queued, Message::Text("attached".into())).await;
        assert!(matches!(outcome, DaemonPreSend::Sent));
        assert_eq!(queued.len(), 1, "input frame read during send is preserved for live phase");
    }

    #[test]
    fn service_json_layout_matches_upstream_registration() {
        let root = test_dir("layout");
        let (directory, registration) = init_persistent_daemon_layout(&root).expect("init layout");
        // <root>/<uuid36>/service.json, one directory only.
        assert_eq!(directory.parent(), Some(root.as_path()));
        let name = directory.file_name().expect("dir name").to_string_lossy().into_owned();
        assert_eq!(name.len(), 36, "uuid dir name: {name}");
        assert!(
            name.chars().all(|c| c.is_ascii_hexdigit() || c == '-'),
            "uuid dir name charset: {name}"
        );
        let entries: Vec<_> = std::fs::read_dir(&root).expect("root entries").collect();
        assert_eq!(entries.len(), 1);

        let raw = std::fs::read(directory.join("service.json")).expect("service.json exists");
        let value: serde_json::Value = serde_json::from_slice(&raw).expect("service.json parses");
        let object = value.as_object().expect("registration object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["features", "instance_id", "pid", "protocol", "socket", "token"],
            "exact upstream registration fields"
        );
        assert_eq!(value["protocol"], PERSISTENT_DAEMON_PROTOCOL_VERSION);
        assert_eq!(value["pid"], std::process::id(), "pid is our (server) pid");
        assert_eq!(value["features"], serde_json::json!([]));
        assert_eq!(value["instance_id"], registration.instance_id);
        assert!(!value["token"].as_str().expect("token string").is_empty());
        let socket = value["socket"].as_str().expect("socket string");
        assert!(socket.ends_with(".sock"), "socket path: {socket}");
        assert!(socket.len() < 108, "socket path fits sun_path: {socket}");
        assert_eq!(PersistentDaemonRegistration::read_from(&directory), Some(registration.clone()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(directory.join("service.json"))
                .expect("service.json metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "service.json is private");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn daemon_socket_path_is_short_and_deterministic() {
        let dir = test_dir("sockpath");
        let first = persistent_daemon_socket_path(&dir).expect("socket path");
        let second = persistent_daemon_socket_path(&dir).expect("socket path again");
        assert_eq!(first, second, "same directory hashes to same socket");
        assert!(first.as_os_str().len() < 108, "fits sun_path: {}", first.display());
        let parent = first.parent().expect("socket parent");
        assert!(
            parent
                .file_name()
                .expect("parent name")
                .to_string_lossy()
                .starts_with("opencode-pty-"),
            "socket root naming: {}",
            parent.display()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_encode(&[0xff]), "/w==");
        assert_eq!(base64_encode(&[0xff, 0xff]), "//8=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn daemon_frame_round_trip() {
        let mut buf: Vec<u8> = Vec::new();
        let value = serde_json::json!({"token": "t", "request": {"op": "ping"}});
        write_daemon_frame(&mut buf, &value).expect("write frame");
        let decoded: serde_json::Value =
            serde_json::from_slice(&read_daemon_frame(&mut buf.as_slice()).expect("read frame")).expect("frame json");
        assert_eq!(decoded, value);
    }

    #[test]
    fn protocol9_minimum_handshake_ping_own_prepare() {
        let root = test_dir("handshake");
        let (directory, registration) = init_persistent_daemon_layout(&root).expect("init layout");
        let daemon = PersistentDaemon::new(directory.clone(), registration.clone());
        let mut owner = false;

        // Bad token: upstream answers "authentication failed" and closes.
        let (resp, close) = daemon.handle_request("wrong", &serde_json::json!({"op": "ping"}), &mut owner);
        assert_eq!(resp, serde_json::json!({"type": "error", "message": "authentication failed"}));
        assert!(close);

        // Ping: exact pong shape the TS discover() checks.
        let (resp, _) = daemon.handle_request(&registration.token, &serde_json::json!({"op": "ping"}), &mut owner);
        assert_eq!(
            resp,
            serde_json::json!({
                "type": "pong",
                "instance_id": registration.instance_id,
                "pid": std::process::id(),
                "protocol": 9,
                "features": [],
            })
        );

        // prepare_handoff requires the owner connection.
        let (resp, _) = daemon.handle_request(&registration.token, &serde_json::json!({"op": "prepare_handoff"}), &mut owner);
        assert_eq!(resp["message"], "handoff requires the owner connection");

        // Own with wrong instance fails; right instance owns.
        let (resp, _) = daemon.handle_request(
            &registration.token,
            &serde_json::json!({"op": "own", "instance_id": "nope", "ticket": null}),
            &mut owner,
        );
        assert_eq!(resp["message"], "daemon instance_id mismatch");
        assert!(!owner);
        let (resp, close) = daemon.handle_request(
            &registration.token,
            &serde_json::json!({"op": "own", "instance_id": registration.instance_id, "ticket": null}),
            &mut owner,
        );
        assert_eq!(resp, serde_json::json!({"type": "owned"}));
        assert!(!close && owner, "owner connection stays open");

        // Owner prepare_handoff: ticket + expiry ~120s out, cached.
        let (resp, _) = daemon.handle_request(&registration.token, &serde_json::json!({"op": "prepare_handoff"}), &mut owner);
        assert_eq!(resp["type"], "handoff");
        let ticket = resp["ticket"].as_str().expect("ticket").to_owned();
        assert!(!ticket.is_empty());
        let expires = resp["expires_at"].as_u64().expect("expires_at");
        let now = crate::types::now_ms().max(0) as u64;
        assert!(expires > now && expires <= now + PERSISTENT_DAEMON_HANDOFF_TTL_MS, "expiry sane");
        assert!(daemon.claim_ticket_valid(&ticket));
        assert!(!daemon.claim_ticket_valid("bogus"));

        // Unknown op (non-owner path is covered by owner gate here):
        // owner connection rejects everything but prepare/shutdown.
        let (resp, _) = daemon.handle_request(&registration.token, &serde_json::json!({"op": "list", "mode": "pty"}), &mut owner);
        assert_eq!(resp["message"], "owner connection only accepts prepare_handoff or shutdown");

        // Fresh connection: subscribe to an unknown terminal fails
        // cleanly (R25-2: known ids stream via serve_subscribe).
        let mut guest = false;
        let (resp, _) = daemon.handle_request(&registration.token, &serde_json::json!({"op": "subscribe", "id": 1}), &mut guest);
        assert_eq!(resp["message"], "terminal 1 not found");
        let (resp, _) = daemon.handle_request(&registration.token, &serde_json::json!({"op": "get", "id": 424242}), &mut guest);
        assert_eq!(resp["type"], "error", "unknown terminal: {resp}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// R25-2 daemon-owned ops over `handle_request`: `create_pty`
    /// spawns under the daemon hub, `write` feeds the child,
    /// `snapshot`/`subscribe` replay the ring, `resize` records,
    /// `list`/`get` project the same ProcessInfo, `terminate` kills.
    #[test]
    fn daemon_owned_create_write_subscribe_resize_terminate() {
        let root = test_dir("ops");
        let (directory, registration) = init_persistent_daemon_layout(&root).expect("init layout");
        let daemon = PersistentDaemon::new(directory, registration.clone());
        let token = registration.token.clone();
        let guest = &mut false;

        // create_pty: /bin/cat echoes its stdin back through the hub.
        let (resp, _) = daemon.handle_request(
            &token,
            &serde_json::json!({
                "op": "create_pty",
                "command": ["/bin/cat"],
                "cwd": std::env::temp_dir().display().to_string(),
                "cols": 100,
                "rows": 30,
                "title": "ops-cat",
                "group_id": "ses_ops",
            }),
            guest,
        );
        assert_eq!(resp["type"], "process", "create_pty process: {resp}");
        let process = resp["process"].clone();
        let term_id = process["id"].as_u64().expect("daemon id");
        assert!(term_id != 0, "daemon id is a nonzero random value: {process}");
        assert!(process["pid"].as_u64().expect("pid") > 0, "child pid: {process}");
        assert_eq!(process["lifecycle"]["status"], "running");
        assert_eq!(process["pty"]["cols"], 100);
        assert_eq!(process["group_id"], "ses_ops");

        // write op feeds cat; poll snapshot until the echo lands.
        let (resp, _) = daemon.handle_request(
            &token,
            &serde_json::json!({"op": "write", "id": term_id, "data": "hello-daemon-ops\n"}),
            guest,
        );
        assert_eq!(resp, serde_json::json!({"type": "ok"}), "write ok: {resp}");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut text = String::new();
        loop {
            let (snap, _) = daemon.handle_request(&token, &serde_json::json!({"op": "snapshot", "id": term_id}), guest);
            text = snap["text"].as_str().unwrap_or("").to_owned();
            if text.contains("hello-daemon-ops") || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(text.contains("hello-daemon-ops"), "snapshot shows written echo: {text:?}");

        // subscribe (single-frame form): upstream `Attached` shape,
        // replay from cursor 0.
        let (resp, _) = daemon.handle_request(&token, &serde_json::json!({"op": "subscribe", "id": term_id, "cursor": 0}), guest);
        assert_eq!(resp["type"], "attached", "subscribe frame: {resp}");
        assert_eq!(resp["role"], "observer", "one-shot subscribe role: {resp}");
        assert_eq!(resp["requested_offset"], 0, "subscribe requested offset: {resp}");
        let replay = base64_decode(resp["replay_base64"].as_str().expect("replay_base64")).expect("base64 replay");
        assert!(
            String::from_utf8_lossy(&replay).contains("hello-daemon-ops"),
            "subscribe replay carries echo: {replay:?}"
        );
        // Cursor past the tail is an error, not a replay.
        let (resp, _) = daemon.handle_request(
            &token,
            &serde_json::json!({"op": "subscribe", "id": term_id, "cursor": 999_999}),
            guest,
        );
        assert_eq!(resp["type"], "error", "past-tail cursor: {resp}");

        // resize records on the process projection.
        let (resp, _) = daemon.handle_request(
            &token,
            &serde_json::json!({"op": "resize", "id": term_id, "cols": 120, "rows": 40}),
            guest,
        );
        assert_eq!(resp, serde_json::json!({"type": "ok"}));
        let (resp, _) = daemon.handle_request(&token, &serde_json::json!({"op": "get", "id": term_id}), guest);
        assert_eq!(resp["process"]["pty"]["cols"], 120, "resized cols: {resp}");
        assert_eq!(resp["process"]["pty"]["rows"], 40);

        // list contains the owned terminal; input alias also writes.
        let (resp, _) = daemon.handle_request(
            &token,
            &serde_json::json!({"op": "input", "id": term_id, "data": "via-input-op\n"}),
            guest,
        );
        assert_eq!(resp, serde_json::json!({"type": "ok"}));
        let (resp, _) = daemon.handle_request(&token, &serde_json::json!({"op": "list", "mode": "pty"}), guest);
        let processes = resp["processes"].as_array().expect("processes");
        assert!(processes.iter().any(|p| p["id"] == term_id), "list contains owned: {resp}");

        // read_rows projects screen lines including both echoes.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (rows, _) = daemon.handle_request(&token, &serde_json::json!({"op": "read_rows", "id": term_id}), guest);
            let lines = rows["lines"].as_array().cloned().unwrap_or_default();
            let joined: Vec<String> = lines.iter().filter_map(|l| l.as_str().map(str::to_owned)).collect();
            if joined.iter().any(|l| l.contains("via-input-op")) || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        // terminate kills + forgets; get then 404s at protocol level.
        let (resp, _) = daemon.handle_request(&token, &serde_json::json!({"op": "terminate", "id": term_id}), guest);
        assert_eq!(resp, serde_json::json!({"type": "ok"}));
        let (resp, _) = daemon.handle_request(&token, &serde_json::json!({"op": "get", "id": term_id}), guest);
        assert_eq!(resp["type"], "error", "terminated get: {resp}");

        // Unsupported ops still fail upstream-style.
        let (resp, _) = daemon.handle_request(&token, &serde_json::json!({"op": "create_pipe", "command": ["/bin/cat"]}), guest);
        assert_eq!(resp["message"], "unsupported request: create_pipe");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn base64_decode_round_trip_and_rejects_garbage() {
        assert_eq!(base64_decode(""), Some(Vec::new()));
        assert_eq!(base64_decode("aGVsbG8="), Some(b"hello".to_vec()));
        assert_eq!(base64_decode(&base64_encode(&[0xff, 0x00, 0x61])), Some(vec![0xff, 0x00, 0x61]));
        assert_eq!(base64_decode("!!!"), None);
        assert_eq!(base64_decode("aGVsbG8"), None, "unpadded length not multiple of 4");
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
        // No stored checkpoint: segment-equivalent VT repaint from the
        // emulator (r42 doc §6), NOT base64(snapshot_text).
        let checkpoint_bytes = base64_decode(snapshot["checkpoint"].as_str().expect("checkpoint")).expect("checkpoint is base64");
        assert!(
            checkpoint_bytes.starts_with(b"\x1b[0m\x1b[2J"),
            "checkpoint decodes to VT repaint: {checkpoint_bytes:?}"
        );
        assert!(
            checkpoint_bytes.windows(5).any(|w| w == b"hello"),
            "checkpoint repaint contains screen text: {checkpoint_bytes:?}"
        );
        assert_eq!(snapshot["cursor"], serde_json::json!({ "x": 13, "y": 0 }));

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
// - Post-spawn resize on this path has no retained master to
//   `TIOCSWINSZ` (this process holds only pipes to `script`), so it
//   uses the slave-`stty` relay ([`script_fallback_resize`], Linux):
//   discover the slave from a descendant's std fd, open it
//   `O_NOCTTY`, and let external `stty` resize the pair. The direct
//   master ioctl on [`spawn_terminal_master`] remains preferred
//   (hub and classic spawns try it first); this `script` path is
//   their fallback, and the relay degrades to record-only when the
//   slave/`stty` cannot be found.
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
// child, direct `script` as before). Sized persistent hub children
// (`PtyHub::create_with_id_env_size`, threaded from the persistent
// and daemon-owned creates) use [`spawn_terminal_clean`] instead:
// a one-shot python3/perl wrapper enumerates `/proc/self/fd`,
// closes every fd >2 (collect-then-close), then `execv`s `script`
// (same pid; the wrapper image is gone). That fd hygiene is the
// point — a bare `script` hub child orphaned by server death never
// sees stdin EOF on its pty master and would inherit ancestor fds
// such as a harness flock indefinitely (observed deadlocking later
// flock-wrapped cargo runs); the wrapped child receives no such
// copy, so an orphan terminal can leak compute but can never block
// a flock. When `script` or both wrappers are absent the behaviour
// is exactly the existing stdio fallback ([`spawn_child_env`] with
// captured output): separate piped stdout/stderr, `isatty() ==
// false`, no line discipline, and cols/rows recorded on the handle
// only. Post-spawn resize is real on the master path (retained
// `TIOCSWINSZ`) and on the `script` path via the slave-`stty` relay
// (Linux, best-effort), and record-only on the stdio path; sized hub
// spawns and the classic handler prefer the master-backed
// [`spawn_terminal_master`] above.

/// A child spawned by the terminal spawn helpers: the direct child
/// behind the `portable-pty` [`portable_pty::Child`] trait (the
/// `script` process on the `script` path, the command itself on the
/// master and stdio paths) plus its stdin/stdout/stderr streams as
/// trait objects and, on the master path, the opened PTY master.
/// Stdio is piped on the fallback paths, so the caller drains
/// `stdout`/`stderr` (the merged terminal stream on the PTY paths)
/// and writes `stdin` exactly as with `spawn_child`.
pub struct TerminalChild {
    /// Direct child process (see the type docs for which process
    /// that is per path).
    pub child: Box<dyn portable_pty::Child + Send + Sync>,
    /// Child stdin writer: the master writer on the master path
    /// (dropping it sends the slave an EOF sequence), the stdin pipe
    /// otherwise.
    pub stdin: Option<Box<dyn Write + Send>>,
    /// Child stdout reader: the merged terminal stream on PTY paths,
    /// the stdout pipe on the stdio fallback.
    pub stdout: Option<Box<dyn Read + Send>>,
    /// Child stderr reader (stdio fallback only; `None` on PTY
    /// paths, where stderr merges into the terminal stream).
    pub stderr: Option<Box<dyn Read + Send>>,
    /// Opened PTY master on the master path — retained so callers
    /// can perform post-spawn winsize changes; `None` otherwise.
    pub master: Option<MasterPtyHandle>,
    /// `true` when the command runs on a real PTY slave (master path
    /// or util-linux `script`); `false` for the stdio-pipe fallback.
    #[allow(dead_code)]
    pub is_real_pty: bool,
}

impl std::fmt::Debug for TerminalChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalChild")
            .field("child", &self.child)
            .field("has_master", &self.master.is_some())
            .field("is_real_pty", &self.is_real_pty)
            .finish_non_exhaustive()
    }
}

/// Box a plain `std` child (from the `script`/stdio spawns) into a
/// [`TerminalChild`], taking its piped streams as trait objects.
fn terminal_child_from_std(mut child: Child, is_real_pty: bool) -> TerminalChild {
    TerminalChild {
        stdin: child.stdin.take().map(|stdin| Box::new(stdin) as Box<dyn Write + Send>),
        stdout: child.stdout.take().map(|stdout| Box::new(stdout) as Box<dyn Read + Send>),
        stderr: child.stderr.take().map(|stderr| Box::new(stderr) as Box<dyn Read + Send>),
        child: Box::new(child),
        master: None,
        is_real_pty,
    }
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
                return Ok(terminal_child_from_std(child, true));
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
        Ok(child) => Ok(terminal_child_from_std(child, false)),
        Err(err) => Err(format!("spawn_terminal: failed to spawn {cmd:?} in {}: {err}", cwd.display())),
    }
}

/// Spawn `cmd` (empty = [`DEFAULT_SHELL`]) in `cwd` on a directly
/// opened PTY pair, via the `portable-pty` dependency (the upstream
/// process-daemon's mechanism, `master.resize`): `openpty` creates
/// master/slave at the requested initial winsize, the slave becomes
/// the child's stdio and controlling terminal (the dependency's
/// `pre_exec` does `setsid` + `TIOCSCTTY` and closes every inherited
/// fd >2 via its `/dev/fd` scan — the fd hygiene safe std cannot do
/// in this crate, contained in the dependency's `unsafe`), and the
/// returned [`TerminalChild`] retains the master so post-spawn
/// resize is a real `TIOCSWINSZ`. `env` entries override the
/// inherited environment, exactly as [`spawn_child_env`].
///
/// Unix-only in effect: the non-unix stub returns
/// `ErrorKind::Unsupported` so callers fall back to
/// [`spawn_terminal`]. Errors are `io::Error` (dependency errors
/// stringified); on failure after the child spawned it is killed
/// and reaped before returning, so no orphan leaks.
#[cfg(unix)]
pub(crate) fn spawn_terminal_master(
    cmd: &[String],
    cwd: &Path,
    cols: u16,
    rows: u16,
    env: &[(String, String)],
) -> io::Result<TerminalChild> {
    let (program, args) = command_parts(cmd);
    let size = effective_size(TerminalSize::new(cols, rows));
    let pair = portable_pty::native_pty_system()
        .openpty(pty_size(size))
        .map_err(|err| io::Error::other(format!("openpty: {err}")))?;
    let mut builder = portable_pty::CommandBuilder::new(&program);
    builder.args(&args);
    builder.cwd(cwd);
    for (key, value) in env {
        builder.env(key, value);
    }
    let mut child = pair
        .slave
        .spawn_command(builder)
        .map_err(|err| io::Error::other(format!("spawn_command {program:?}: {err}")))?;
    let stdout = match pair.master.try_clone_reader() {
        Ok(reader) => reader,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other(format!("master try_clone_reader: {err}")));
        }
    };
    let stdin = match pair.master.take_writer() {
        Ok(writer) => writer,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other(format!("master take_writer: {err}")));
        }
    };
    Ok(TerminalChild {
        child,
        stdin: Some(stdin),
        stdout: Some(stdout),
        stderr: None,
        master: Some(Arc::new(Mutex::new(pair.master))),
        is_real_pty: true,
    })
}

/// Non-unix stub for [`spawn_terminal_master`] (see its docs).
#[cfg(not(unix))]
pub(crate) fn spawn_terminal_master(
    _cmd: &[String],
    _cwd: &Path,
    _cols: u16,
    _rows: u16,
    _env: &[(String, String)],
) -> io::Result<TerminalChild> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "master pty spawn is unix-only"))
}

// ---------------------------------------------------------------------------
// Fd-scrubbing wrapper spawn for long-lived hub children (R29-4, option
// b1 in `docs/r29-winsize.md` §6/§10): safe std cannot close unknown
// inherited fds (`pre_exec`/`from_raw_fd` are `unsafe`, forbidden by
// `#![forbid(unsafe_code)]`), so a one-shot external interpreter does
// it instead — enumerate `/proc/self/fd`, close every fd >2
// (collect-then-close, so the enumeration itself is not invalidated),
// then `execv` `script` with the unchanged `stty cols/rows; exec …`
// inner command. The wrapper execs into `script` (same pid, wrapper
// image gone, no proxy process, no per-byte cost); stdio pipes stay
// on fds 0/1/2. Chain per spawn: python3 (`-I` isolated mode ignores
// `PYTHONPATH`/`PYTHON*` env a caller controls; `PYTHONWARNINGS` is
// also removed) -> perl (core `POSIX` only; `PERL5OPT`/`PERLLIB`/
// `PERL5LIB` removed, since `PERL5OPT` injection would otherwise run
// caller code in the wrapper) -> stdio fallback.

/// Python3 fd-closing wrapper source (`python3 -I -c SRC <script> …`;
/// with `-c`, `sys.argv[1:]` is `[script, -qec, inner, /dev/null]`).
const PYTHON_FD_CLOSE_WRAPPER: &str = r#"import os, sys
if len(sys.argv) < 2:
    sys.exit(127)
try:
    fds = [int(x) for x in os.listdir("/proc/self/fd")]
except OSError:
    try:
        fds = [int(x) for x in os.listdir("/dev/fd")]
    except OSError:
        fds = range(3, min(os.sysconf("SC_OPEN_MAX"), 65536))
for fd in fds:
    if fd > 2:
        try:
            os.close(fd)
        except OSError:
            pass
os.execv(sys.argv[1], sys.argv[1:])
"#;

/// Perl fd-closing wrapper source (`perl -e SRC <script> …`; `@ARGV`
/// is `[script, -qec, inner, /dev/null]`, core modules only).
const PERL_FD_CLOSE_WRAPPER: &str = r#"use POSIX ();
my @fds;
for my $d ("/proc/self/fd", "/dev/fd") {
  if (opendir(my $dh, $d)) {
    @fds = map { /^(\d+)$/ ? $1 : () } readdir($dh);
    closedir $dh;
    last if @fds;
  }
}
if (!@fds) { @fds = 3 .. 1023; }
for my $fd (@fds) { POSIX::close($fd) if $fd > 2; }
my $script = shift @ARGV;
exec { $script } $script, @ARGV;
exit 127;
"#;

/// One fd-closing wrapper candidate: interpreter path, full argv
/// (starting with the script arguments), and env vars to remove from
/// the wrapper (and thus the exec'd child) after applying the
/// caller's env entries.
struct WrapperSpec {
    program: PathBuf,
    args: Vec<String>,
    remove_env: &'static [&'static str],
}

/// Wrapper candidates for `script …`, in preference order: python3
/// (`-I -c`), then perl (`-e`). Empty when neither interpreter is on
/// `PATH` (the caller then takes the stdio fallback).
fn fd_wrapper_specs(script: &Path, inner: &str) -> Vec<WrapperSpec> {
    let script_arg = script.to_string_lossy().into_owned();
    let mut specs = Vec::new();
    if let Some(python3) = find_on_path("python3") {
        specs.push(WrapperSpec {
            program: python3,
            args: vec![
                "-I".to_owned(),
                "-c".to_owned(),
                PYTHON_FD_CLOSE_WRAPPER.to_owned(),
                script_arg.clone(),
                "-qec".to_owned(),
                inner.to_owned(),
                "/dev/null".to_owned(),
            ],
            remove_env: &["PYTHONWARNINGS"],
        });
    }
    if let Some(perl) = find_on_path("perl") {
        specs.push(WrapperSpec {
            program: perl,
            args: vec![
                "-e".to_owned(),
                PERL_FD_CLOSE_WRAPPER.to_owned(),
                script_arg,
                "-qec".to_owned(),
                inner.to_owned(),
                "/dev/null".to_owned(),
            ],
            remove_env: &["PERL5OPT", "PERLLIB", "PERL5LIB"],
        });
    }
    specs
}

/// Build the piped-stdio `Command` for one wrapper spec in `cwd`:
/// caller env entries first, then the spec's removals (so caller env
/// cannot reintroduce wrapper-affecting variables).
fn build_wrapper_command(spec: &WrapperSpec, cwd: &Path, env: &[(String, String)]) -> Command {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    for key in spec.remove_env {
        command.env_remove(key);
    }
    command
}

/// Preflight mirroring what the stdio spawn would report for a
/// missing/non-executable program: the `script` path otherwise masks
/// it as the inner shell's exit-127 output (the hub spawn-failure
/// contract — missing program/cwd -> `Err`, nothing inserted —
/// must be preserved on the sized path). `PATH` search honours a
/// caller-env `PATH` override, exactly as the child's exec would.
/// `None` when the program resolves to an executable file.
fn program_spawn_error(program: &str, env: &[(String, String)]) -> Option<io::Error> {
    if program.contains('/') {
        let path = Path::new(program);
        if is_executable_file(path) {
            return None;
        }
        return Some(io::Error::new(
            if path.exists() {
                io::ErrorKind::PermissionDenied
            } else {
                io::ErrorKind::NotFound
            },
            format!("failed to execute program {program:?}"),
        ));
    }
    let path_var: Option<std::ffi::OsString> = env
        .iter()
        .rev()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| std::ffi::OsString::from(value))
        .or_else(|| std::env::var_os("PATH"));
    if find_on_path_in(program, path_var.as_deref()).is_none() {
        return Some(io::Error::new(
            io::ErrorKind::NotFound,
            format!("failed to execute program {program:?}: No such file or directory"),
        ));
    }
    None
}

/// Spawn `cmd` (empty = [`DEFAULT_SHELL`]) in `cwd` for a long-lived
/// hub terminal, with `env` entries applied to the child.
///
/// Preferred path (unix): a directly opened PTY pair via
/// [`spawn_terminal_master`] — the command runs on a real PTY slave
/// at the requested initial winsize, the returned direct child is
/// the command itself, the master is retained for real post-spawn
/// resize, and the dependency's `pre_exec` closes every inherited
/// fd >2 (notably any ancestor flock copy, which safe std cannot
/// close in this crate).
///
/// Clean chain (fallback when the master spawn is unavailable):
/// when util-linux `script` and an fd-closing wrapper
/// (python3, else perl — see [`fd_wrapper_specs`]) are on `PATH`,
/// spawn the wrapper with piped stdio; it closes every inherited
/// fd >2 and execs `script -qec <inner> /dev/null`, where `<inner>`
/// is `stty cols <cols> rows <rows>; exec <joined cmd>` (see
/// `script_command`). The command runs on a real PTY slave at the
/// requested initial winsize; the returned direct child is `script`
/// (same pid through the wrapper exec) and `is_real_pty` is `true`.
/// Post-spawn resize on this path uses the slave-`stty` relay (no
/// master held; Linux, best-effort — see [`script_fallback_resize`]).
///
/// Fallback: with no `script`, no wrapper, or every wrapper spawn
/// failing, spawn the command directly with piped stdio — exactly
/// `spawn_child_env` with captured output — and report
/// `is_real_pty == false`; cols/rows then have no effect on the
/// child (callers record them). A missing program is an `Err` on
/// every path (preflighted before the `script` chain can mask it
/// as exit-127 output).
pub(crate) fn spawn_terminal_clean(
    cmd: &[String],
    cwd: &Path,
    cols: u16,
    rows: u16,
    env: &[(String, String)],
) -> io::Result<TerminalChild> {
    let (program, args) = command_parts(cmd);
    // Master-backed spawn first (unix): preflight preserves the
    // missing-program `Err` contract exactly, and any master failure
    // falls through to the script/stdio chain below.
    #[cfg(unix)]
    {
        if let Some(err) = program_spawn_error(&program, env) {
            return Err(err);
        }
        match spawn_terminal_master(cmd, cwd, cols, rows, env) {
            Ok(term) => return Ok(term),
            Err(err) => {
                tracing::warn!(
                    "pty_ws: failed to spawn master pty for {cmd:?} in {}: {err}; falling back to script/stdio chain",
                    cwd.display()
                );
            }
        }
    }
    if let Some(script) = find_on_path("script") {
        let inner = script_command(&program, &args, cols, rows);
        let specs = fd_wrapper_specs(&script, &inner);
        if !specs.is_empty() {
            if let Some(err) = program_spawn_error(&program, env) {
                return Err(err);
            }
            for spec in &specs {
                match build_wrapper_command(spec, cwd, env).spawn() {
                    Ok(child) => return Ok(terminal_child_from_std(child, true)),
                    Err(err) => {
                        tracing::warn!(
                            "pty_ws: failed to spawn fd-closing wrapper {} for {cmd:?} in {}: {err}; trying next fallback",
                            spec.program.display(),
                            cwd.display()
                        );
                    }
                }
            }
        }
    }
    match spawn_child_env(cmd, cwd, true, env) {
        Ok(child) => Ok(terminal_child_from_std(child, false)),
        Err(err) => Err(err),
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
        drop(term.stdin.take());
        let mut stdout = term.stdout.take().expect("stdout is piped");
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).expect("read child stdout");
        let status = term.child.wait().expect("wait for child");
        assert!(status.success(), "child exited with {status}");
        (term.is_real_pty, String::from_utf8_lossy(&out).into_owned())
    }

    /// Accumulate reader-thread chunks into `acc` until `needle`
    /// appears or the 5s deadline passes; returns whether it appeared.
    fn recv_until_contains(rx: &std::sync::mpsc::Receiver<Vec<u8>>, acc: &mut String, needle: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !acc.contains(needle) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match rx.recv_timeout(remaining) {
                Ok(bytes) => acc.push_str(&String::from_utf8_lossy(&bytes)),
                Err(_) => break,
            }
        }
        acc.contains(needle)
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
        drop(term.stdin.take());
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

    /// Whether the clean chain (`script` + at least one wrapper) is
    /// available on this host right now.
    fn clean_chain_available() -> bool {
        find_on_path("script").is_some_and(|script| !fd_wrapper_specs(&script, "true").is_empty())
    }

    #[test]
    fn spawn_terminal_clean_sets_winsize_before_exec() {
        if !clean_chain_available() {
            return;
        }
        let term = spawn_terminal_clean(&["stty".to_owned(), "size".to_owned()], &terminal_cwd(), 123, 37, &[]).expect("spawn stty size");
        let (is_real_pty, output) = collect_output(term);
        assert!(is_real_pty, "clean chain must report a real PTY");
        assert!(
            output.contains("37 123"),
            "stty size reports <rows> <cols> set by the stty prefix: {output:?}"
        );
    }

    /// Fd hygiene of the wrapper chain: the command lists its own
    /// `/proc/self/fd`; only the standard streams plus `ls`'s own
    /// directory fd (the lowest free number, 3) may appear. Any
    /// inherited ancestor fd (e.g. a test-harness flock copy opened
    /// in this process's ancestry) would show up here if the wrapper
    /// failed to close it.
    #[test]
    fn spawn_terminal_clean_closes_inherited_fds() {
        #[cfg(not(target_os = "linux"))]
        return;
        #[cfg(target_os = "linux")]
        {
            let chain = clean_chain_available();
            let cmd = vec!["/bin/sh".to_owned(), "-c".to_owned(), "ls -1 /proc/self/fd".to_owned()];
            let term = spawn_terminal_clean(&cmd, &terminal_cwd(), 80, 24, &[]).expect("spawn fd lister");
            let (is_real_pty, output) = collect_output(term);
            assert_eq!(is_real_pty, chain, "is_real_pty matches clean-chain presence");
            let fds: Vec<u32> = output.split_whitespace().filter_map(|token| token.parse().ok()).collect();
            assert!(!fds.is_empty(), "fd lister produced fd numbers: {output:?}");
            assert!(
                fds.iter().all(|fd| *fd <= 3),
                "only stdio + ls's own dir fd may remain (got {fds:?} from {output:?})"
            );
        }
    }

    /// The perl fallback spec (last in the chain) must close fds and
    /// exec `script` exactly like the python3 primary.
    #[test]
    fn perl_fd_wrapper_sets_winsize_and_closes_fds() {
        #[cfg(not(target_os = "linux"))]
        return;
        #[cfg(target_os = "linux")]
        {
            let Some(script) = find_on_path("script") else { return };
            let inner = script_command("/bin/sh", &["-c".to_owned(), "stty size; ls -1 /proc/self/fd".to_owned()], 111, 33);
            let specs = fd_wrapper_specs(&script, &inner);
            let Some(perl_spec) = specs
                .iter()
                .find(|spec| spec.program.file_name().and_then(|name| name.to_str()) == Some("perl"))
            else {
                return;
            };
            assert_eq!(perl_spec.remove_env, &["PERL5OPT", "PERLLIB", "PERL5LIB"], "perl env scrub list");
            let child = build_wrapper_command(perl_spec, &terminal_cwd(), &[])
                .spawn()
                .expect("spawn perl wrapper");
            let (_, output) = collect_output(terminal_child_from_std(child, true));
            assert!(output.contains("33 111"), "perl wrapper path sets winsize: {output:?}");
            // First line is the stty size; fd numbers follow it.
            let fds: Vec<u32> = output.lines().skip(1).filter_map(|line| line.trim().parse().ok()).collect();
            assert!(
                fds.iter().all(|fd| *fd <= 3),
                "perl wrapper closed inherited fds (got {fds:?} from {output:?})"
            );
        }
    }

    #[test]
    fn spawn_terminal_clean_missing_program_is_not_found() {
        // Preflight (clean path) and stdio spawn (fallback path) must
        // both keep the spawn-failure contract: `Err(NotFound)`, so
        // hub callers insert nothing — never a masked exit-127 entry.
        let err = spawn_terminal_clean(&["/nonexistent/pty-ws-no-such-program".to_owned()], &terminal_cwd(), 80, 24, &[])
            .expect_err("missing program must fail to spawn");
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "missing program kind: {err:?}");
        let err = spawn_terminal_clean(&["opencode-rust-no-such-program-pty-ws".to_owned()], &terminal_cwd(), 80, 24, &[])
            .expect_err("missing bare program must fail to spawn");
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "missing bare program kind: {err:?}");
    }

    /// Sized hub creates record the create size and (clean chain
    /// present) the child's `stty size` output lands in the ring.
    #[test]
    fn hub_sized_create_records_size_and_real_winsize() {
        let hub = PtyHub::new();
        let id = hub
            .create_with_id_size(
                "pty_sized".to_owned(),
                vec!["stty".to_owned(), "size".to_owned()],
                terminal_cwd(),
                TerminalSize::new(123, 37),
            )
            .expect("sized create");
        let handle = hub.get(&id).expect("registered");
        assert_eq!(handle.size(), TerminalSize::new(123, 37), "create size recorded on handle");
        if clean_chain_available() {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let retained = String::from_utf8_lossy(&handle.retained_output()).into_owned();
                if retained.contains("37 123") {
                    break;
                }
                assert!(Instant::now() < deadline, "hub child never reported winsize 37 123: {retained:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(hub.kill(&id));
    }

    /// Post-spawn resize is real on the master path: the child loop
    /// prints `stty size` per input line; after a master resize to
    /// 93x31 it must report `31 93` (the upstream pty-transport leg
    /// shape) where the initial line reported `24 80`.
    #[test]
    fn spawn_terminal_master_resize_is_observed_by_child() {
        #[cfg(not(unix))]
        return;
        #[cfg(unix)]
        {
            let cmd = vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "while IFS= read -r l; do stty size; done".to_owned(),
            ];
            let mut term = match spawn_terminal_master(&cmd, &terminal_cwd(), 80, 24, &[]) {
                Ok(term) => term,
                Err(err) => {
                    eprintln!("master spawn unavailable in this environment: {err}");
                    return;
                }
            };
            assert!(term.is_real_pty, "master path must report a real PTY");
            let master = term.master.clone().expect("master retained for resize");
            let mut stdin = term.stdin.take().expect("master writer");
            let mut stdout = term.stdout.take().expect("master reader");
            let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
            std::thread::spawn(move || {
                let mut buffer = [0u8; 1024];
                loop {
                    match stdout.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.send(buffer[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            let mut received = String::new();
            stdin.write_all(b"x\n").expect("write line");
            stdin.flush().expect("flush line");
            assert!(
                recv_until_contains(&rx, &mut received, "24 80"),
                "initial winsize observed: {received:?}"
            );
            master_resize(&master, TerminalSize::new(93, 31));
            stdin.write_all(b"y\n").expect("write line after resize");
            stdin.flush().expect("flush line after resize");
            assert!(
                recv_until_contains(&rx, &mut received, "31 93"),
                "post-spawn winsize observed after master resize: {received:?}"
            );
            drop(stdin);
            let _ = term.child.kill();
            let _ = term.child.wait();
        }
    }

    /// Hub form of the same leg: a sized create's `set_size` (the
    /// path HTTP persistent `pty.update` → `PtyHub::resize` takes)
    /// reaches the running child when the master spawn succeeded.
    #[test]
    fn hub_set_size_resize_is_observed_by_child() {
        #[cfg(not(unix))]
        return;
        #[cfg(unix)]
        {
            let hub = PtyHub::new();
            let cmd = vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "while IFS= read -r l; do stty size; done".to_owned(),
            ];
            let id = match hub.create_with_id_size("pty_resize_live".to_owned(), cmd, terminal_cwd(), TerminalSize::new(80, 24)) {
                Ok(id) => id,
                Err(err) => {
                    eprintln!("sized hub create unavailable in this environment: {err}");
                    return;
                }
            };
            let handle = hub.get(&id).expect("registered");
            if handle.master.is_none() {
                // Fallback env without a master spawn: the dedicated
                // script/stdio fallback tests below pin those paths
                // (slave-`stty` relay / record-only) deterministically.
                assert!(hub.kill(&id));
                return;
            }
            let wait_contains = |needle: &str| {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let retained = String::from_utf8_lossy(&handle.retained_output()).into_owned();
                    if retained.contains(needle) {
                        return retained;
                    }
                    assert!(Instant::now() < deadline, "hub child never reported {needle:?}: {retained:?}");
                    std::thread::sleep(Duration::from_millis(20));
                }
            };
            handle.write_input(b"x\n").expect("write line to hub child");
            assert!(wait_contains("24 80").contains("24 80"), "initial winsize in ring");
            handle.set_size(TerminalSize::new(93, 31));
            handle.write_input(b"y\n").expect("write line after resize");
            assert!(
                wait_contains("31 93").contains("31 93"),
                "post-spawn winsize in ring after set_size"
            );
            assert!(hub.kill(&id));
        }
    }

    /// Script-fallback resize leg (R42, r36 gap 5): a direct
    /// `script` spawn ([`spawn_terminal`] never tries the master, so
    /// this deterministically exercises the fallback the hub prefers
    /// to avoid) behind a [`PtyHandle`] must observe a post-spawn
    /// `set_size` for real via the slave-`stty` relay — the child
    /// loop prints `24 80`, then after `set_size(93, 31)` + a line it
    /// prints `31 93`. Linux-only (discovery is `/proc`-based).
    #[test]
    fn script_fallback_set_size_resize_is_observed_by_child() {
        #[cfg(not(target_os = "linux"))]
        return;
        #[cfg(target_os = "linux")]
        {
            if find_on_path("script").is_none() || find_on_path("stty").is_none() {
                return;
            }
            let cmd = vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "while IFS= read -r l; do stty size; done".to_owned(),
            ];
            let term = spawn_terminal(&cmd, &terminal_cwd(), 80, 24).expect("spawn script stty loop");
            if !term.is_real_pty {
                // `script` spawn failed and this fell back to stdio;
                // the stdio leg below pins that path.
                return;
            }
            assert!(term.master.is_none(), "direct script spawn retains no master: relay path");
            let handle = PtyHandle::new_with_terminal(
                "pty_script_fallback".to_owned(),
                cmd,
                terminal_cwd(),
                term,
                TerminalSize::new(80, 24),
            );
            assert!(handle.script_fallback, "handle must classify the script fallback");
            let wait_contains = |needle: &str| {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let retained = String::from_utf8_lossy(&handle.retained_output()).into_owned();
                    if retained.contains(needle) {
                        return retained;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "script-fallback child never reported {needle:?}: {retained:?}"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            };
            handle.write_input(b"x\n").expect("write line to script child");
            assert!(wait_contains("24 80").contains("24 80"), "initial winsize is real on script path");
            handle.set_size(TerminalSize::new(93, 31));
            assert_eq!(handle.size(), TerminalSize::new(93, 31), "resize recorded on handle");
            handle.write_input(b"y\n").expect("write line after resize");
            assert!(
                wait_contains("31 93").contains("31 93"),
                "post-spawn winsize observed by child after script-fallback set_size (slave-stty relay)"
            );
            let _ = handle.kill();
        }
    }

    /// Stdio-fallback resize leg (R42): with pipes there is no tty,
    /// so `stty size` in the child fails (`Inappropriate ioctl`)
    /// before *and* after `set_size`, no winsize is ever observed,
    /// and only the recorded size changes. Pins record-only there.
    #[test]
    fn stdio_fallback_set_size_is_record_only() {
        #[cfg(not(unix))]
        return;
        #[cfg(unix)]
        {
            let cmd = vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "while IFS= read -r l; do stty size; done".to_owned(),
            ];
            let child = spawn_child(&cmd, &terminal_cwd(), true).expect("spawn stdio stty loop");
            let handle = PtyHandle::new_with_size(
                "pty_stdio_fallback".to_owned(),
                cmd,
                terminal_cwd(),
                child,
                TerminalSize::new(80, 24),
            );
            assert!(
                !handle.script_fallback && handle.master.is_none(),
                "stdio handle carries neither master nor script fallback"
            );
            let wait_error_count = |at_least: usize| {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let retained = String::from_utf8_lossy(&handle.retained_output()).into_owned();
                    if retained.matches("Inappropriate ioctl").count() >= at_least {
                        return retained;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "stdio child never reported ioctl error x{at_least}: {retained:?}"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            };
            handle.write_input(b"x\n").expect("write line to stdio child");
            let _ = wait_error_count(1);
            handle.set_size(TerminalSize::new(93, 31));
            assert_eq!(handle.size(), TerminalSize::new(93, 31), "stdio resize is still recorded");
            handle.write_input(b"y\n").expect("write line after resize");
            let retained = wait_error_count(2);
            assert!(
                !retained.contains("24 80") && !retained.contains("31 93"),
                "stdio child observes no winsize before or after resize: {retained:?}"
            );
            let _ = handle.kill();
        }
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
/// [`ansi_strip`], then carriage-return handling. One stdio-transport
/// artifact is also projected away: hub children run on pipes, so a
/// child's `stty` invocation fails with `stty: 'standard input':
/// Inappropriate ioctl for device` on stderr; on the real PTY this
/// server emulates, `stty` succeeds silently and no such line reaches
/// the screen.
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
    lines
        .into_iter()
        .filter(|line| line != "stty: 'standard input': Inappropriate ioctl for device")
        .collect::<Vec<String>>()
        .join("\n")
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

#[cfg(test)]
mod vt_checkpoint_tests {
    use super::*;
    use alacritty_terminal::index::{Column as VtColumn, Line as VtLine};
    use alacritty_terminal::term::Term as VtTerm;
    use alacritty_terminal::vte::ansi::{Color as VtColor, NamedColor as VtNamed};

    /// Probe plain projection (r42 §4): top row first, trailing blanks
    /// trimmed per row and trailing empty rows dropped.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    fn vt_plain<L: EventListener>(term: &VtTerm<L>) -> String {
        let cols = term.columns();
        let rows = term.screen_lines();
        let mut lines: Vec<String> = Vec::new();
        for r in 0..rows {
            let line = VtLine(r as i32);
            let mut s = String::new();
            for c in 0..cols {
                let cell = &term.grid()[line][VtColumn(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                s.push(if cell.c == '\0' { ' ' } else { cell.c });
            }
            while s.ends_with(' ') {
                s.pop();
            }
            lines.push(s);
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    fn vt_cell<L: EventListener>(term: &VtTerm<L>, row: usize, col: usize) -> Cell {
        term.grid()[VtLine(row as i32)][VtColumn(col)].clone()
    }

    fn vt_cursor_of(feed: &VtFeed) -> (i32, i32) {
        let point = feed.term.grid().cursor.point;
        (point.column.0 as i32, point.line.0)
    }

    #[test]
    fn vt_query_replies_collect_drain_and_bound_across_chunks() {
        let mut feed = VtFeed::new(TerminalSize::default());
        feed.feed(b"\x1b[c");
        assert_eq!(feed.take_replies(), b"\x1b[?6c", "primary DA reply");
        assert!(feed.take_replies().is_empty(), "drain clears replies");

        // Split DSR across chunks after positioning the cursor (3;4 -> row 3, col 4).
        feed.feed(b"\x1b[3;4H\x1b[6");
        assert!(feed.take_replies().is_empty(), "incomplete DSR emits nothing yet");
        feed.feed(b"n");
        assert_eq!(feed.take_replies(), b"\x1b[3;4R", "cursor position report");

        // OutputBuffer exposes the same drain through its VT feed.
        let mut buffer = OutputBuffer::with_capacity(16);
        buffer.append(b"\x1b[5n");
        assert_eq!(buffer.take_replies(), b"\x1b[0n", "device status reply");
        assert!(buffer.take_replies().is_empty());

        // Repeated queries are capped instead of growing without bound.
        let mut spam = VtFeed::new(TerminalSize::default());
        for _ in 0..((VT_REPLY_BUFFER_CAP / 5) + 50) {
            spam.feed(b"\x1b[c");
        }
        let replies = spam.take_replies();
        assert_eq!(replies.len(), VT_REPLY_BUFFER_CAP, "reply queue capped");
    }

    /// Feed `input` into a fresh store session at `cols`x`rows`, mint
    /// via `snapshot`, decode, restore into a fresh emulator; return
    /// `(source_plain, restored_plain, source_cursor, restored_cursor,
    /// restored_feed, checkpoint_bytes)`.
    fn roundtrip(cols: u16, rows: u16, input: &[u8]) -> (String, String, (i32, i32), (i32, i32), VtFeed, Vec<u8>) {
        let hub = PersistentPtyHub::new();
        let info = hub.create(
            vec!["/bin/bash".to_owned(), "-c".to_owned(), "echo hi".to_owned()],
            std::env::temp_dir(),
            "vt roundtrip".to_owned(),
        );
        let id = info["id"].as_str().expect("info id").to_owned();
        assert!(hub.resize(&id, TerminalSize::new(cols, rows)));
        // `text` projection must stay the retained-ring snapshot_text.
        assert_eq!(hub.append_output(&id, input), Some(input.len() as u64));
        let snapshot = hub.snapshot(&id).expect("known id");
        assert_eq!(snapshot["text"], snapshot_text(input), "text field unchanged");
        let checkpoint_b64 = snapshot["checkpoint"].as_str().expect("checkpoint string").to_owned();
        let bytes = base64_decode(&checkpoint_b64).expect("checkpoint is base64");
        assert!(bytes.starts_with(b"\x1b[0m\x1b[2J"), "VT repaint prefix: {bytes:?}");
        let source_cursor = {
            let sessions = lock(&hub.sessions);
            vt_cursor_of(&lock(&sessions.get(&id).expect("session").vt.0))
        };
        let mut restored = VtFeed::new(TerminalSize::new(cols, rows));
        restored.feed(&bytes);
        let restored_cursor = vt_cursor_of(&restored);
        // Rebuild source plain from a fresh feed of the same input (the
        // hub's live emulator is behind its lock; feed is deterministic).
        let mut source = VtFeed::new(TerminalSize::new(cols, rows));
        source.feed(input);
        (
            vt_plain(&source.term),
            vt_plain(&restored.term),
            source_cursor,
            restored_cursor,
            restored,
            bytes,
        )
    }

    #[test]
    fn vt_roundtrip_plain_and_cursor() {
        let (src, restored, src_cur, rest_cur, _, _) = roundtrip(20, 5, b"hello world\r\nsecond line\r\n");
        assert_eq!(src, "hello world\nsecond line");
        assert_eq!(restored, src);
        assert_eq!(rest_cur, src_cur);
        assert_eq!(src_cur, (0, 2));
    }

    #[test]
    fn vt_roundtrip_colors_named_256_rgb_and_bold() {
        let input = b"\x1b[31mred\x1b[0m plain \x1b[1;32mBoldGreen\x1b[0m\r\n\x1b[38;5;200mIdx\x1b[48;2;10;20;30mRGB\x1b[0m";
        let (src, restored, src_cur, rest_cur, restored_feed, _) = roundtrip(20, 5, input);
        assert_eq!(src, "red plain BoldGreen\nIdxRGB");
        assert_eq!(restored, src);
        assert_eq!(rest_cur, src_cur);
        // Spot SGR cells on the restored screen.
        let red = vt_cell(&restored_feed.term, 0, 0);
        assert_eq!(red.c, 'r');
        assert_eq!(red.fg, VtColor::Named(VtNamed::Red));
        let bold = vt_cell(&restored_feed.term, 0, 10);
        assert_eq!(bold.c, 'B');
        assert_eq!(bold.fg, VtColor::Named(VtNamed::Green));
        assert!(bold.flags.contains(Flags::BOLD), "bold survives: {:?}", bold.flags);
        let idx = vt_cell(&restored_feed.term, 1, 0);
        assert_eq!(idx.fg, VtColor::Indexed(200));
        let rgb = vt_cell(&restored_feed.term, 1, 3);
        assert_eq!(rgb.bg, VtColor::Spec(alacritty_terminal::vte::ansi::Rgb { r: 10, g: 20, b: 30 }));
    }

    #[test]
    fn vt_roundtrip_cursor_positioning() {
        let (src, restored, src_cur, rest_cur, _, bytes) = roundtrip(20, 5, b"abc\x1b[2;5HXY\x1b[1A\x1b[3GZ");
        assert_eq!(src, "abZ\n    XY");
        assert_eq!(restored, src);
        assert_eq!(rest_cur, src_cur);
        assert_eq!(src_cur, (3, 0));
        assert!(
            bytes.windows(6).any(|w| w == b"\x1b[1;4H"),
            "trailing CUP mirrors cursor: {bytes:?}"
        );
    }

    #[test]
    fn vt_snapshot_cursor_field_tracks_emulator() {
        let hub = PersistentPtyHub::new();
        let info = hub.create(vec!["/bin/bash".to_owned()], std::env::temp_dir(), "vt cursor".to_owned());
        let id = info["id"].as_str().expect("info id").to_owned();
        assert!(hub.resize(&id, TerminalSize::new(20, 5)));
        hub.append_output(&id, b"abc\x1b[2;5HXY");
        let snapshot = hub.snapshot(&id).expect("known id");
        // ESC[2;5H -> row 2 (y=1), col 5 (x=4); XY advances to x=6.
        assert_eq!(snapshot["cursor"], serde_json::json!({ "x": 6, "y": 1 }));
    }

    #[test]
    fn vt_roundtrip_wide_chars() {
        let (src, restored, src_cur, rest_cur, _, _) = roundtrip(20, 5, "a\u{4e16}\u{754c}b\r\n".as_bytes());
        assert_eq!(src, "a\u{4e16}\u{754c}b");
        assert_eq!(restored, src);
        assert_eq!(rest_cur, src_cur);
    }

    #[test]
    fn vt_roundtrip_alt_screen_active_and_exited() {
        let (src, restored, _, _, restored_feed, bytes) = roundtrip(20, 5, b"primary\r\n\x1b[?1049hALTSCREEN");
        assert_eq!(restored, src);
        assert!(restored_feed.term.mode().contains(TermMode::ALT_SCREEN), "alt-screen restored");
        assert!(
            bytes.windows(8).any(|w| w == b"\x1b[?1049h"),
            "formatter emits alt-screen entry: {bytes:?}"
        );

        let (src2, restored2, _, _, restored_feed2, _) = roundtrip(20, 5, b"primary\r\n\x1b[?1049hALT\x1b[?1049lback\r\n");
        assert_eq!(src2, "primary\nback");
        assert_eq!(restored2, src2);
        assert!(
            !restored_feed2.term.mode().contains(TermMode::ALT_SCREEN),
            "exited alt-screen stays off"
        );
    }

    #[test]
    fn vt_empty_screen_mints_nonempty_checkpoint() {
        let (src, restored, src_cur, rest_cur, _, bytes) = roundtrip(20, 5, b"");
        assert_eq!(src, "");
        assert_eq!(restored, "");
        assert_eq!(rest_cur, src_cur);
        assert!(!bytes.is_empty(), "empty -> non-empty VT (clear/home/CUP)");
        assert!(bytes.starts_with(b"\x1b[0m\x1b[2J\x1b[H"), "empty checkpoint prefix: {bytes:?}");
    }

    #[test]
    fn vt_chunk_boundary_byte_by_byte_matches_whole_chunk() {
        let input: &[u8] = b"\x1b[31mred\x1b[0m \x1b[38;5;200mIdx\x1b[48;2;10;20;30mRGB\x1b[0m a\xe4\xb8\x96\xe7\x95\x8cb\x1b[2;5HXY";
        let whole = roundtrip(20, 5, input);
        // Byte-by-byte through a second store hub: partial CSI/OSC and
        // split UTF-8 must not lose sequences (stateful Processor).
        let hub = PersistentPtyHub::new();
        let info = hub.create(vec!["/bin/bash".to_owned()], std::env::temp_dir(), "vt chunks".to_owned());
        let id = info["id"].as_str().expect("info id").to_owned();
        assert!(hub.resize(&id, TerminalSize::new(20, 5)));
        for byte in input {
            hub.append_output(&id, &[*byte]);
        }
        let chunked_b64 = hub.snapshot(&id).expect("known id")["checkpoint"]
            .as_str()
            .expect("checkpoint")
            .to_owned();
        assert_eq!(
            chunked_b64,
            base64_encode(&whole.5),
            "byte-by-byte checkpoint identical to whole-chunk"
        );
        assert_eq!(hub.snapshot(&id).expect("known id")["text"], snapshot_text(input));
    }

    #[test]
    fn vt_resize_grow_reflows_then_formats() {
        let hub = PersistentPtyHub::new();
        let info = hub.create(vec!["/bin/bash".to_owned()], std::env::temp_dir(), "vt grow".to_owned());
        let id = info["id"].as_str().expect("info id").to_owned();
        assert!(hub.resize(&id, TerminalSize::new(4, 3)));
        hub.append_output(&id, b"abcdefghij");
        assert!(hub.resize(&id, TerminalSize::new(6, 4)));
        let snapshot = hub.snapshot(&id).expect("known id");
        let bytes = base64_decode(snapshot["checkpoint"].as_str().expect("checkpoint")).expect("base64");
        let mut restored = VtFeed::new(TerminalSize::new(6, 4));
        restored.feed(&bytes);
        assert_eq!(vt_plain(&restored.term), "abcdef\nghij", "grow reflow (upstream leg)");
    }

    #[test]
    fn vt_resize_shrink_anomaly_pinned_known_divergence() {
        // Known divergence (r42 doc §4): shrink after an unwrapped
        // write loses the first wrapped segment in alacritty_terminal
        // (`ghij` only). Pinned as observed; do NOT claim ghostty
        // shrink parity. Roundtrip is still self-consistent.
        let hub = PersistentPtyHub::new();
        let info = hub.create(vec!["/bin/bash".to_owned()], std::env::temp_dir(), "vt shrink".to_owned());
        let id = info["id"].as_str().expect("info id").to_owned();
        assert!(hub.resize(&id, TerminalSize::new(20, 5)));
        hub.append_output(&id, b"abcdefghij");
        assert!(hub.resize(&id, TerminalSize::new(6, 3)));
        let snapshot = hub.snapshot(&id).expect("known id");
        let bytes = base64_decode(snapshot["checkpoint"].as_str().expect("checkpoint")).expect("base64");
        let mut restored = VtFeed::new(TerminalSize::new(6, 3));
        restored.feed(&bytes);
        assert_eq!(vt_plain(&restored.term), "ghij", "pinned shrink anomaly");
    }

    #[test]
    fn vt_extras_loss_pinned_tabstops_and_scroll_region() {
        // Documented loss (r42 doc §5): custom tabstops/scroll region
        // are not restored; tab re-expands at default stops. Cursor
        // still matches. A future formatter upgrade must flip this pin.
        let input = b"\x1b[3g\x1b[5G\x1bH\x1b[2;4r\x1b[?2004h\x1b[4hhi\tX";
        let (src, restored, src_cur, rest_cur, _, _) = roundtrip(20, 5, input);
        assert_eq!(src, "hi\t X");
        assert_eq!(restored, "hi\t      X", "tabstop loss pinned");
        assert_ne!(restored, src);
        assert_eq!(rest_cur, src_cur);
    }

    #[test]
    fn vt_scrolling_history_zero_config() {
        let mut feed = VtFeed::new(TerminalSize::new(4, 2));
        for line in 0..20 {
            feed.feed(format!("line{line}\r\n").as_bytes());
        }
        assert_eq!(
            feed.term.total_lines(),
            feed.term.screen_lines(),
            "history=0 retains no scrollback rows"
        );
        assert_eq!(feed.term.screen_lines(), 2);
    }

    #[test]
    fn vt_stored_checkpoint_precedence_over_emulator() {
        let hub = PersistentPtyHub::new();
        let info = hub.create(vec!["/bin/bash".to_owned()], std::env::temp_dir(), "vt stored".to_owned());
        let id = info["id"].as_str().expect("info id").to_owned();
        hub.append_output(&id, b"hello");
        assert!(hub.set_checkpoint(&id, "stored-ckpt".to_owned()));
        assert_eq!(hub.snapshot(&id).expect("known id")["checkpoint"], "stored-ckpt");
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
            let imported_cols = row.get("cols").and_then(json_dim).unwrap_or(default_size.cols);
            let imported_rows = row.get("rows").and_then(json_dim).unwrap_or(default_size.rows);
            let vt = SharedVtFeed::new(TerminalSize::new(imported_cols, imported_rows));
            vt.feed(&buffer.iter().copied().collect::<Vec<u8>>());
            let session = PersistentSession {
                id: id.to_owned(),
                pid: row.get("pid").and_then(|v| v.as_u64()).and_then(|pid| u32::try_from(pid).ok()),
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
                vt,
            };
            sessions.insert(id.to_owned(), session);
            imported += 1;
        }
        imported
    }
}

/// Protocol version offered in the server-initiated `initialize`
/// request this peer sends to an attached client-MCP host. Mirrors
/// upstream's MCP client: attached clients run the legacy handshake
/// (`packages/core/src/mcp/client.ts` `Attached` defaults to
/// `protocol: "legacy"`), and the SDK's legacy handshake offers
/// `legacyProtocolVersions(...)[0]`, i.e.
/// `LATEST_PROTOCOL_VERSION` from `@modelcontextprotocol/core`
/// constants (`"2025-11-25"`). The attached host echoes its choice in
/// the `initialize` result; only versions in
/// [`CLIENT_MCP_SUPPORTED_PROTOCOL_VERSIONS`] are accepted.
pub const CLIENT_MCP_PROTOCOL_VERSION: &str = "2025-11-25";

/// Legacy protocol versions upstream's SDK accepts in an `initialize`
/// result (its `SUPPORTED_PROTOCOL_VERSIONS` filtered to pre-2026-07-28,
/// in offer order).
const CLIENT_MCP_SUPPORTED_PROTOCOL_VERSIONS: [&str; 5] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];

/// `clientInfo.name` sent in the server-initiated `initialize`
/// request. Upstream core passes `options.clientInfo` through from
/// the MCP service, which is unset on the server attach path, so the
/// SDK client defaults to `{name: "opencode", version: "unknown"}`
/// (`packages/core/src/mcp/client.ts` `Client` construction in
/// `initialize`).
pub const CLIENT_MCP_CLIENT_NAME: &str = "opencode";

/// `clientInfo.version` sent in the server-initiated `initialize`
/// request (see [`CLIENT_MCP_CLIENT_NAME`]).
pub const CLIENT_MCP_CLIENT_VERSION: &str = "unknown";

/// Startup (`initialize`) timeout, mirroring upstream core's
/// `DEFAULT_STARTUP_TIMEOUT` (30s): the SDK `client.connect` call for
/// an attached transport uses it as the handshake deadline.
const CLIENT_MCP_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Catalog (`tools/list`) timeout, mirroring upstream core's
/// `DEFAULT_CATALOG_TIMEOUT` (30s).
const CLIENT_MCP_CATALOG_TIMEOUT: Duration = Duration::from_secs(30);

/// Tool execution timeout for attached clients, mirroring upstream
/// core's `ATTACHED_EXECUTION_TIMEOUT` (10 minutes). Configured
/// (stdio/remote) servers use their configured timeout instead; that
/// path does not route through this relay yet.
const CLIENT_MCP_ATTACHED_EXECUTION_TIMEOUT: Duration = Duration::from_secs(600);

/// `_meta` key carrying the calling session id on `tools/call`,
/// mirroring upstream core (`client.ts` `callTool` stamps
/// `_meta: {"ai.opencode/sessionID": sessionID}` when one is given)
/// and the client-side host mirror (`packages/client/src/mcp.ts`).
#[allow(dead_code)]
const CLIENT_MCP_SESSION_ID_META_KEY: &str = "ai.opencode/sessionID";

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

/// Session state negotiated by the server-initiated `initialize`
/// handshake with an attached client-MCP host: the host's chosen
/// `protocolVersion`, its advertised `capabilities` and `serverInfo`,
/// and its optional `instructions`, stored verbatim from the result.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClientMcpNegotiated {
    pub(crate) protocol_version: String,
    pub(crate) capabilities: serde_json::Value,
    pub(crate) server_info: serde_json::Value,
    pub(crate) instructions: Option<String>,
}

/// One attached client-MCP host session: this peer is the MCP
/// *client*, the attached app is the MCP *server* (upstream
/// `McpSocketClient`: "only the connection direction is inverted").
///
/// The session owns the JSON-RPC machinery for one socket:
/// server-initiated requests (`initialize`, `tools/list`,
/// `tools/call`) are written to the outbound channel the WebSocket
/// handler drains, incrementing ids are correlated against the
/// `pending` map, and inbound frames are fed back through
/// [`ClientMcpAttach::deliver`]. Splitting the session from the
/// socket is what lets unit tests drive a full fake-host round-trip
/// over channel pairs instead of a live WebSocket.
///
/// Seam (documented, deliberately not wired further): there is no
/// prompt-loop MCP caller in Rust yet (upstream originates
/// `tools/call` from the agent loop via the core `Mcp` service's
/// `callTool`, which resolves attached-vs-configured precedence,
/// maps the SDK result to its `CallToolResult` shape, and surfaces
/// tools to the model). [`client_mcp_call_tool`] is the relay such a
/// caller will use; it returns the host's raw `tools/call` result.
pub(crate) struct ClientMcpAttach {
    /// Socket-registry id, shared with `CLIENT_MCP_SOCKETS`.
    #[allow(dead_code)]
    id: u64,
    name: String,
    directory: String,
    outbound: mpsc::UnboundedSender<String>,
    pending: Mutex<HashMap<String, tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>>>,
    next_id: std::sync::atomic::AtomicU64,
    closed: std::sync::atomic::AtomicBool,
    negotiated: Mutex<Option<ClientMcpNegotiated>>,
    tools: Mutex<Vec<serde_json::Value>>,
    startup_timeout: Duration,
    catalog_timeout: Duration,
    // Read only by the relay seam below until a prompt-loop caller exists.
    #[allow(dead_code)]
    execution_timeout: Duration,
}

impl ClientMcpAttach {
    fn new(id: u64, name: String, directory: String, outbound: mpsc::UnboundedSender<String>) -> Self {
        Self {
            id,
            name,
            directory,
            outbound,
            pending: Mutex::new(HashMap::new()),
            next_id: std::sync::atomic::AtomicU64::new(1),
            closed: std::sync::atomic::AtomicBool::new(false),
            negotiated: Mutex::new(None),
            tools: Mutex::new(Vec::new()),
            startup_timeout: CLIENT_MCP_STARTUP_TIMEOUT,
            catalog_timeout: CLIENT_MCP_CATALOG_TIMEOUT,
            execution_timeout: CLIENT_MCP_ATTACHED_EXECUTION_TIMEOUT,
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Negotiated session state, `None` until `initialize` succeeds.
    #[allow(dead_code)]
    pub(crate) fn negotiated(&self) -> Option<ClientMcpNegotiated> {
        lock(&self.negotiated).clone()
    }

    /// Cached remote tool definitions from the latest `tools/list`
    /// (raw tool objects that passed upstream's minimal validation:
    /// object with a non-empty string `name` and an object
    /// `inputSchema`).
    #[allow(dead_code)]
    pub(crate) fn tools_snapshot(&self) -> Vec<serde_json::Value> {
        lock(&self.tools).clone()
    }

    fn send_value(&self, value: &serde_json::Value) -> bool {
        !self.is_closed() && self.outbound.send(value.to_string()).is_ok()
    }

    fn notify(&self, method: &str, params: Option<serde_json::Value>) {
        let mut frame = serde_json::json!({"jsonrpc": "2.0", "method": method});
        if let Some(params) = params {
            frame["params"] = params;
        }
        let _ = self.send_value(&frame);
    }

    /// Send one server-initiated JSON-RPC request and await its
    /// correlated result (`Err` on a JSON-RPC error reply, timeout,
    /// or disconnect). Ids are numbers allocated from 1 per attach,
    /// so `initialize` is id 1 and the first `tools/list` id 2.
    async fn request_with_timeout(&self, method: &str, params: serde_json::Value, timeout: Duration) -> Result<serde_json::Value, String> {
        if self.is_closed() {
            return Err("client MCP connection closed".to_string());
        }
        let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        lock(&self.pending).insert(id.to_string(), tx);
        let request = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if !self.send_value(&request) {
            lock(&self.pending).remove(&id.to_string());
            return Err("client MCP connection closed".to_string());
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                lock(&self.pending).remove(&id.to_string());
                Err("client MCP connection closed".to_string())
            }
            Err(_) => {
                lock(&self.pending).remove(&id.to_string());
                Err(format!("timed out after {timeout:?} awaiting client MCP {method} response"))
            }
        }
    }

    /// Legacy handshake, mirroring upstream core's MCP client for an
    /// attached transport: send `initialize`
    /// (`protocolVersion` [`CLIENT_MCP_PROTOCOL_VERSION`],
    /// capabilities `{elicitation: {form, url}, roots}` — the
    /// elicitation handler is always passed for attached clients in
    /// upstream's service, and roots are declared unless disabled,
    /// which attach never does — and `clientInfo`
    /// [`CLIENT_MCP_CLIENT_NAME`]/[`CLIENT_MCP_CLIENT_VERSION`]),
    /// require the host's chosen version to be a supported legacy
    /// version, store the negotiated session, send
    /// `notifications/initialized`, then `tools/list` (paginated)
    /// and cache the definitions.
    pub(crate) async fn handshake(&self) -> Result<(), String> {
        let result = self
            .request_with_timeout(
                "initialize",
                serde_json::json!({
                    "protocolVersion": CLIENT_MCP_PROTOCOL_VERSION,
                    "capabilities": {"elicitation": {"form": {}, "url": {}}, "roots": {}},
                    "clientInfo": {"name": CLIENT_MCP_CLIENT_NAME, "version": CLIENT_MCP_CLIENT_VERSION},
                }),
                self.startup_timeout,
            )
            .await?;
        let protocol_version = result
            .get("protocolVersion")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !CLIENT_MCP_SUPPORTED_PROTOCOL_VERSIONS.contains(&protocol_version.as_str()) {
            return Err(format!("Server's protocol version is not supported: {protocol_version}"));
        }
        *lock(&self.negotiated) = Some(ClientMcpNegotiated {
            protocol_version,
            capabilities: result.get("capabilities").cloned().unwrap_or_else(|| serde_json::json!({})),
            server_info: result.get("serverInfo").cloned().unwrap_or_else(|| serde_json::json!({})),
            instructions: result.get("instructions").and_then(serde_json::Value::as_str).map(str::to_string),
        });
        self.notify("notifications/initialized", None);
        self.list_tools().await?;
        Ok(())
    }

    /// `tools/list` with `nextCursor` pagination (the SDK follows
    /// cursors the same way). Malformed tool entries are dropped
    /// like upstream's connection layer (non-object, missing/empty
    /// `name`, or non-object `inputSchema`); the survivors replace
    /// the cached definitions.
    async fn list_tools(&self) -> Result<Vec<serde_json::Value>, String> {
        let mut tools: Vec<serde_json::Value> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..100 {
            let params = match &cursor {
                Some(cursor) => serde_json::json!({"cursor": cursor}),
                None => serde_json::json!({}),
            };
            let result = self.request_with_timeout("tools/list", params, self.catalog_timeout).await?;
            let Some(page) = result.get("tools").and_then(serde_json::Value::as_array) else {
                return Err("client MCP tools/list result missing tools array".to_string());
            };
            for tool in page {
                let valid = tool.is_object()
                    && tool
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|name| !name.is_empty())
                    && tool.get("inputSchema").is_some_and(serde_json::Value::is_object);
                if valid {
                    tools.push(tool.clone());
                }
            }
            cursor = result
                .get("nextCursor")
                .and_then(serde_json::Value::as_str)
                .filter(|next| !next.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                let mut cached = lock(&self.tools);
                *cached = tools.clone();
                return Ok(tools);
            }
        }
        Err("client MCP tools/list pagination exceeded 100 pages".to_string())
    }

    /// Bounded `tools/list` refresh used when an attach is promoted
    /// from below the stack (it may have changed tools while hidden).
    async fn refresh_tools_bounded(&self) -> Result<Vec<serde_json::Value>, String> {
        match tokio::time::timeout(self.catalog_timeout, self.list_tools()).await {
            Ok(result) => result,
            Err(_) => Err(format!("timed out after {:?} refreshing client MCP tools", self.catalog_timeout)),
        }
    }

    /// Relay one `tools/call` to this attached host and return its
    /// raw result. `params` is `{name, arguments}` plus, only when a
    /// session id is given, `_meta: {"ai.opencode/sessionID": ...}`
    /// (upstream `callTool` stamps it conditionally the same way).
    /// Like upstream's per-connection `callTool`, this sends
    /// unconditionally: deciding whether an attached host owns a
    /// tool name (its listing vs a configured server) is the future
    /// `Mcp.callTool` caller's precedence logic, not this relay's.
    /// An unlisted tool therefore surfaces as the host's own
    /// JSON-RPC error (the client host mirror answers `-32602`).
    #[allow(dead_code)]
    pub(crate) async fn call_tool(
        &self,
        tool: &str,
        args: &serde_json::Value,
        session_id: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let mut params = serde_json::json!({"name": tool, "arguments": args});
        if let Some(session_id) = session_id {
            params["_meta"] = serde_json::json!({CLIENT_MCP_SESSION_ID_META_KEY: session_id});
        }
        self.request_with_timeout("tools/call", params, self.execution_timeout).await
    }

    /// Feed one inbound frame's JSON value into the session:
    /// responses resolve their pending request (a JSON-RPC `error`
    /// becomes that request's `Err`), requests *from* the host are
    /// answered (`roots/list` with this attach's directory as a
    /// `file://` root, `ping` with `{}`, anything else `-32601` —
    /// there is no elicitation UI seam in Rust yet, so
    /// `elicitation/create` takes the unknown-method path), and
    /// `notifications/tools/list_changed` triggers a re-list. All
    /// other notifications are ignored; non-objects are ignored
    /// (upstream's socket transport likewise keeps the connection
    /// open on an unparseable frame).
    pub(crate) fn deliver(self: &Arc<Self>, value: serde_json::Value) {
        let Some(obj) = value.as_object() else {
            return;
        };
        if let Some(method) = obj.get("method").and_then(serde_json::Value::as_str) {
            if let Some(id) = obj.get("id") {
                let frame = match method {
                    "roots/list" => serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {"roots": [{"uri": client_mcp_file_uri(&self.directory)}]},
                    }),
                    "ping" => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                    _ => serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": {"code": -32601, "message": format!("Method not found: {method}")},
                    }),
                };
                let _ = self.send_value(&frame);
            } else if method == "notifications/tools/list_changed" {
                let attach = self.clone();
                tokio::spawn(async move {
                    let _ = attach.list_tools().await;
                });
            }
            return;
        }
        let Some(id) = obj.get("id") else {
            return;
        };
        let Some(tx) = lock(&self.pending).remove(&id.to_string()) else {
            return;
        };
        let result = match obj.get("error") {
            Some(error) => Err(client_mcp_rpc_error(error)),
            None => Ok(obj.get("result").cloned().unwrap_or(serde_json::Value::Null)),
        };
        let _ = tx.send(result);
    }

    /// Mark the session closed and fail every pending request with
    /// `reason` (disconnect path). Later requests fail immediately.
    pub(crate) fn fail_all(&self, reason: &str) {
        self.closed.store(true, std::sync::atomic::Ordering::Relaxed);
        let pending = std::mem::take(&mut *lock(&self.pending));
        for (_, tx) in pending {
            let _ = tx.send(Err(reason.to_string()));
        }
    }
}

fn client_mcp_rpc_error(error: &serde_json::Value) -> String {
    match (error.get("code"), error.get("message").and_then(serde_json::Value::as_str)) {
        (Some(code), Some(message)) => format!("client MCP error {code}: {message}"),
        (Some(code), None) => format!("client MCP error {code}"),
        _ => "client MCP error response".to_string(),
    }
}

/// `file://` URI for a directory, mirroring upstream's
/// `pathToFileURL(directory).href` root answer. Percent-encodes the
/// characters that cannot appear raw in a URI path; an empty
/// directory yields `file:///`.
fn client_mcp_file_uri(directory: &str) -> String {
    let mut uri = String::from("file://");
    if !directory.starts_with('/') {
        uri.push('/');
    }
    for ch in directory.chars() {
        match ch {
            ' ' | '"' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}' | '?' | '#' => {
                uri.push_str(&format!("%{:02X}", ch as u32));
            }
            ch if (ch as u32) < 0x20 || (ch as u32) == 0x7f => {
                uri.push_str(&format!("%{:02X}", ch as u32));
            }
            ch => uri.push(ch),
        }
    }
    uri
}

/// Live attached hosts stacked per `(directory, name)` — the attach
/// registry behind [`client_mcp_attach_tools`] and
/// [`client_mcp_call_tool`]. An attach registers only after its
/// handshake + `tools/list` succeed (upstream registers the entry
/// the same way, after `connect` + `tools()`), and deregisters on
/// socket end. A second attach under the same key is pushed on top
/// and serves tools (latest wins); closing it falls back to the
/// previous live attach, which is refreshed so changes hidden behind
/// the top attach become visible.
static CLIENT_MCP_ATTACHES: std::sync::LazyLock<Mutex<HashMap<(String, String), Vec<Arc<ClientMcpAttach>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn register_client_mcp_attach(attach: Arc<ClientMcpAttach>) {
    let mut registry = lock(&*CLIENT_MCP_ATTACHES);
    // A disconnect may have won the race while the handshake was in
    // flight; never resurrect a closed session into the registry.
    if attach.is_closed() {
        return;
    }
    let stack = registry.entry((attach.directory.clone(), attach.name.clone())).or_default();
    stack.retain(|existing| !existing.is_closed());
    stack.push(attach);
}

fn schedule_client_mcp_attach_refresh(attach: Arc<ClientMcpAttach>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        let _ = attach.refresh_tools_bounded().await;
    });
}

fn unregister_client_mcp_attach(attach: &Arc<ClientMcpAttach>) {
    let promoted = {
        let mut registry = lock(&*CLIENT_MCP_ATTACHES);
        let key = (attach.directory.clone(), attach.name.clone());
        let mut promoted = None;
        if let Some(stack) = registry.get_mut(&key) {
            let was_top = stack.last().is_some_and(|current| Arc::ptr_eq(current, attach));
            stack.retain(|existing| !Arc::ptr_eq(existing, attach) && !existing.is_closed());
            if was_top {
                promoted = stack.last().cloned();
            }
            if stack.is_empty() {
                registry.remove(&key);
            }
        }
        promoted
    };
    if let Some(attach) = promoted {
        schedule_client_mcp_attach_refresh(attach);
    }
}

/// The top live attach registered for `(directory, name)`, if any.
#[must_use]
#[allow(dead_code)]
pub(crate) fn client_mcp_attach_for(directory: &str, name: &str) -> Option<Arc<ClientMcpAttach>> {
    lock(&*CLIENT_MCP_ATTACHES)
        .get(&(directory.to_string(), name.to_string()))
        .and_then(|stack| stack.iter().rev().find(|attach| !attach.is_closed()).cloned())
}

/// Cached tool definitions of the attach registered for
/// `(directory, name)`; `None` when no host is attached there.
#[must_use]
#[allow(dead_code)]
pub(crate) fn client_mcp_attach_tools(directory: &str, name: &str) -> Option<Vec<serde_json::Value>> {
    client_mcp_attach_for(directory, name).map(|attach| attach.tools_snapshot())
}

/// Registered attach names for `directory`, sorted. Registry
/// membership is the fully-handshaken proof: an attach registers
/// only after `initialize` + `tools/list` succeed (see
/// `CLIENT_MCP_ATTACHES`) and deregisters on socket end; closed
/// sessions still awaiting deregistration are excluded.
#[must_use]
pub(crate) fn client_mcp_attaches(directory: &str) -> Vec<String> {
    let registry = lock(&*CLIENT_MCP_ATTACHES);
    let mut names: Vec<String> = registry
        .iter()
        .filter(|((dir, _), stack)| dir == directory && stack.iter().any(|attach| !attach.is_closed()))
        .map(|((_, name), _)| name.clone())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Relay seam for a future internal MCP caller (prompt loop /
/// `Mcp.callTool` equivalent): send `tools/call` for `tool` to the
/// host attached as `name` in `directory` and return its raw
/// `tools/call` result. Upstream precedence — an attached client's
/// tools shadow a configured server of the same name, and an
/// attached client owns its name outright — belongs to that future
/// caller, which decides whether to call this at all; this fn only
/// resolves the attached host and fails if it is not attached.
#[allow(dead_code)]
pub(crate) async fn client_mcp_call_tool(
    directory: &str,
    name: &str,
    tool: &str,
    args: Option<&serde_json::Value>,
    session_id: Option<&str>,
) -> Result<serde_json::Value, String> {
    let attach = client_mcp_attach_for(directory, name).ok_or_else(|| format!("client MCP '{name}' is not attached in {directory}"))?;
    let empty = serde_json::json!({});
    attach.call_tool(tool, args.unwrap_or(&empty), session_id).await
}

/// Run one attached client-MCP host over an established WebSocket
/// until either side ends: this peer is the MCP client and speaks
/// first. On connect the session sends `initialize`, awaits the
/// host's result (error, unsupported version, or timeout is an
/// attach failure: the socket closes 1011, upstream's
/// `CloseEvent(1011, "attach failed")`), sends
/// `notifications/initialized`, then `tools/list`; on success the
/// attach registers in the `(directory, name)` tool registry. The
/// socket stays registered in the live-socket close registry for
/// its whole lifetime, so a reload close (1012) lands even
/// mid-handshake. Inbound text/binary frames are parsed as one
/// JSON-RPC value each and fed to the session (invalid JSON is
/// ignored, connection stays open); outbound session frames are
/// sent as text. On exit the session fails all pending requests
/// and deregisters its tools.
pub async fn client_mcp_ws_handler_named(mut ws: WebSocket, name: String, directory: String) {
    let (close_tx, mut close_rx) = mpsc::unbounded_channel::<u16>();
    let socket_id = register_client_mcp_socket(close_tx.clone());
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
    let attach = Arc::new(ClientMcpAttach::new(socket_id, name, directory, outbound_tx));
    // The handshake runs concurrently with the frame loop below:
    // `request_with_timeout` awaits the correlated reply while this
    // loop feeds inbound frames into the session.
    {
        let attach = attach.clone();
        tokio::spawn(async move {
            match attach.handshake().await {
                Ok(()) => register_client_mcp_attach(attach),
                Err(error) => {
                    tracing::warn!("client MCP attach failed for {}: {error}", attach.name);
                    attach.fail_all("client MCP attach failed");
                    let _ = close_tx.send(CLIENT_MCP_CLOSE_ATTACH_FAILED);
                }
            }
        });
    }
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
            outbound = outbound_rx.recv() => {
                let Some(outbound) = outbound else { break };
                if ws.send(Message::Text(outbound.into())).await.is_err() {
                    break;
                }
            }
            message = ws.next() => {
                let Some(message) = message else { break };
                let Ok(message) = message else { break };
                match message {
                    Message::Text(text) => {
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                            attach.deliver(value);
                        }
                    }
                    Message::Binary(bytes) => {
                        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                            attach.deliver(value);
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
    attach.fail_all("client MCP connection closed");
    unregister_client_mcp_attach(&attach);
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
}

#[cfg(test)]
mod client_mcp_lifecycle_tests {
    use super::*;

    fn fake_attach(name: &str, directory: &str, startup_timeout: Duration) -> (Arc<ClientMcpAttach>, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let mut attach = ClientMcpAttach::new(0, name.to_string(), directory.to_string(), tx);
        attach.startup_timeout = startup_timeout;
        attach.catalog_timeout = Duration::from_secs(2);
        attach.execution_timeout = Duration::from_secs(2);
        (Arc::new(attach), rx)
    }

    async fn recv_frame(rx: &mut mpsc::UnboundedReceiver<String>) -> serde_json::Value {
        let text = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("outbound frame within timeout")
            .expect("outbound channel open");
        serde_json::from_str(&text).expect("outbound frame is JSON")
    }

    fn reply_result(attach: &Arc<ClientMcpAttach>, id: &serde_json::Value, result: serde_json::Value) {
        attach.deliver(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    /// Drive one server-initiated handshake as the fake host:
    /// `initialize` (id 1) -> result -> `notifications/initialized`
    /// -> `tools/list` (id 2) -> result. Mirrors upstream's
    /// `connectClient` recording host.
    async fn drive_handshake(attach: &Arc<ClientMcpAttach>, rx: &mut mpsc::UnboundedReceiver<String>, tools: serde_json::Value) {
        let hs_attach = attach.clone();
        let hs = tokio::spawn(async move { hs_attach.handshake().await });

        let init = recv_frame(rx).await;
        assert_eq!(init["method"], "initialize", "server speaks first: {init}");
        assert_eq!(init["id"], 1);
        assert_eq!(init["params"]["protocolVersion"], "2025-11-25");
        assert_eq!(
            init["params"]["clientInfo"],
            serde_json::json!({"name": "opencode", "version": "unknown"})
        );
        assert_eq!(init["params"]["capabilities"]["roots"], serde_json::json!({}));
        assert!(init["params"]["capabilities"]["elicitation"].is_object());
        reply_result(
            attach,
            &init["id"],
            serde_json::json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "test-client", "version": "1.0.0"},
            }),
        );

        let initialized = recv_frame(rx).await;
        assert_eq!(initialized["method"], "notifications/initialized", "{initialized}");
        assert!(initialized.get("id").is_none(), "notification carries no id: {initialized}");

        let list = recv_frame(rx).await;
        assert_eq!(list["method"], "tools/list", "{list}");
        assert_eq!(list["id"], 2);
        reply_result(attach, &list["id"], serde_json::json!({"tools": tools}));

        let result = tokio::time::timeout(Duration::from_secs(3), hs)
            .await
            .expect("handshake task finishes")
            .expect("handshake task ok");
        assert_eq!(result, Ok(()));
    }

    async fn handshaken_attach(
        name: &str,
        directory: &str,
        tools: serde_json::Value,
    ) -> (Arc<ClientMcpAttach>, mpsc::UnboundedReceiver<String>) {
        let (attach, mut rx) = fake_attach(name, directory, Duration::from_secs(2));
        drive_handshake(&attach, &mut rx, tools).await;
        register_client_mcp_attach(attach.clone());
        (attach, rx)
    }

    fn tool_names(attach: &Arc<ClientMcpAttach>) -> Vec<String> {
        attach
            .tools_snapshot()
            .iter()
            .filter_map(|tool| tool.get("name").and_then(serde_json::Value::as_str).map(str::to_string))
            .collect()
    }

    async fn wait_for_tool_names(attach: &Arc<ClientMcpAttach>, expected: &[&str]) {
        let expected: Vec<String> = expected.iter().map(|name| (*name).to_string()).collect();
        for _ in 0..200 {
            if tool_names(attach) == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("tools did not refresh to {expected:?}, got {:?}", tool_names(attach));
    }

    #[tokio::test]
    async fn server_initiated_handshake_lists_tools_call_relays_and_disconnect_deregisters() {
        let directory = "/tmp/opencode-client-mcp-unit-1";
        let name = "unithost1";
        let (attach, mut rx) = fake_attach(name, directory, Duration::from_secs(2));
        assert!(client_mcp_attach_tools(directory, name).is_none(), "nothing attached yet");

        drive_handshake(
            &attach,
            &mut rx,
            serde_json::json!([
                {"name": "open_terminal", "description": "Open a terminal", "inputSchema": {"type": "object"}},
                {"name": "", "inputSchema": {"type": "object"}},
                {"name": "broken"},
            ]),
        )
        .await;

        // Negotiated session stored from the initialize result.
        let negotiated = attach.negotiated().expect("handshake negotiated a session");
        assert_eq!(negotiated.protocol_version, "2025-11-25");
        assert_eq!(negotiated.server_info["name"], "test-client");

        // Handler-equivalent registration after a successful handshake.
        register_client_mcp_attach(attach.clone());
        let cached = client_mcp_attach_tools(directory, name).expect("registry populated after handshake");
        assert_eq!(
            cached,
            vec![serde_json::json!({"name": "open_terminal", "description": "Open a terminal", "inputSchema": {"type": "object"}})],
            "malformed tool entries dropped, valid def cached verbatim"
        );

        // Host-initiated requests: roots/list and ping answered,
        // unknown methods take -32601.
        attach.deliver(serde_json::json!({"jsonrpc": "2.0", "id": 99, "method": "roots/list"}));
        let roots = recv_frame(&mut rx).await;
        assert_eq!(roots["id"], 99);
        assert_eq!(roots["result"]["roots"][0]["uri"], "file:///tmp/opencode-client-mcp-unit-1");
        attach.deliver(serde_json::json!({"jsonrpc": "2.0", "id": 100, "method": "ping"}));
        let ping = recv_frame(&mut rx).await;
        assert_eq!(ping["result"], serde_json::json!({}));
        attach.deliver(serde_json::json!({"jsonrpc": "2.0", "id": 101, "method": "frobnicate"}));
        let unknown = recv_frame(&mut rx).await;
        assert_eq!(unknown["error"]["code"], -32601);

        // tools/call relay through the registry seam: the host sees
        // params.name/arguments and `_meta` session id, and its raw
        // result comes back to the caller.
        let call_args = serde_json::json!({"screen": "main"});
        let call =
            tokio::spawn(
                async move { client_mcp_call_tool(directory, name, "open_terminal", Some(&call_args), Some("ses_client_mcp")).await },
            );
        let call_frame = recv_frame(&mut rx).await;
        assert_eq!(call_frame["method"], "tools/call", "{call_frame}");
        assert_eq!(call_frame["id"], 3);
        assert_eq!(call_frame["params"]["name"], "open_terminal");
        assert_eq!(call_frame["params"]["arguments"], serde_json::json!({"screen": "main"}));
        assert_eq!(call_frame["params"]["_meta"]["ai.opencode/sessionID"], "ses_client_mcp");
        reply_result(
            &attach,
            &call_frame["id"],
            serde_json::json!({"content": [{"type": "text", "text": "opened"}]}),
        );
        let relayed = tokio::time::timeout(Duration::from_secs(3), call)
            .await
            .expect("relay task finishes")
            .expect("relay task ok");
        assert_eq!(relayed, Ok(serde_json::json!({"content": [{"type": "text", "text": "opened"}]})));

        // An unlisted tool is still sent (precedence is the future
        // caller's logic, upstream Connection.callTool parity) and
        // the host's -32602 Unknown tool error surfaces verbatim.
        // No session id given, so no `_meta` is stamped.
        let unknown_call = tokio::spawn(client_mcp_call_tool(directory, name, "nope", None, None));
        let unknown_frame = recv_frame(&mut rx).await;
        assert_eq!(unknown_frame["method"], "tools/call", "{unknown_frame}");
        assert_eq!(unknown_frame["id"], 4);
        assert_eq!(unknown_frame["params"]["name"], "nope");
        assert_eq!(unknown_frame["params"]["arguments"], serde_json::json!({}));
        assert!(
            unknown_frame["params"].get("_meta").is_none(),
            "no session id -> no _meta: {unknown_frame}"
        );
        attach.deliver(
            serde_json::json!({"jsonrpc": "2.0", "id": unknown_frame["id"], "error": {"code": -32602, "message": "Unknown tool: nope"}}),
        );
        let unknown_tool = tokio::time::timeout(Duration::from_secs(3), unknown_call)
            .await
            .expect("unknown-tool relay settles")
            .expect("unknown-tool relay task ok");
        assert!(
            unknown_tool
                .as_ref()
                .is_err_and(|err| err.contains("-32602") && err.contains("Unknown tool: nope")),
            "host -32602 must surface to the caller, got {unknown_tool:?}"
        );

        // notifications/tools/list_changed triggers a re-list and
        // replaces the cached definitions.
        attach.deliver(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
        let relist = recv_frame(&mut rx).await;
        assert_eq!(relist["method"], "tools/list", "{relist}");
        reply_result(
            &attach,
            &relist["id"],
            serde_json::json!({"tools": [
                {"name": "open_terminal", "description": "Open v2", "inputSchema": {"type": "object"}},
                {"name": "close_terminal", "inputSchema": {"type": "object"}},
            ]}),
        );
        let mut refreshed = false;
        for _ in 0..200 {
            let names: Vec<String> = attach
                .tools_snapshot()
                .iter()
                .filter_map(|tool| tool.get("name").and_then(serde_json::Value::as_str).map(str::to_string))
                .collect();
            if names == ["open_terminal", "close_terminal"] {
                refreshed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(refreshed, "list_changed must refresh the cached tools");

        // Disconnect: a pending relay fails, the registry entry is
        // dropped, and later calls fail immediately.
        let pending = tokio::spawn(client_mcp_call_tool(directory, name, "close_terminal", None, None));
        let pending_frame = recv_frame(&mut rx).await;
        assert_eq!(pending_frame["method"], "tools/call", "{pending_frame}");
        attach.fail_all("client MCP connection closed");
        unregister_client_mcp_attach(&attach);
        let pending_result = tokio::time::timeout(Duration::from_secs(3), pending)
            .await
            .expect("pending relay settles")
            .expect("pending relay task ok");
        assert_eq!(pending_result, Err("client MCP connection closed".to_string()));
        assert!(client_mcp_attach_tools(directory, name).is_none(), "disconnect deregisters tools");
        let after_close = client_mcp_call_tool(directory, name, "open_terminal", None, None).await;
        assert!(
            after_close.as_ref().is_err_and(|err| err.contains("is not attached")),
            "got {after_close:?}"
        );
    }

    #[tokio::test]
    async fn initialize_rejected_by_host_fails_handshake() {
        // Upstream client-mcp.test.ts:286-314 shape: the host answers
        // the server's initialize with JSON-RPC error -32603; the
        // handshake fails (the handler maps this to close 1011).
        let (attach, mut rx) = fake_attach("unithost2", "/tmp/opencode-client-mcp-unit-2", Duration::from_secs(2));
        let hs_attach = attach.clone();
        let hs = tokio::spawn(async move { hs_attach.handshake().await });
        let init = recv_frame(&mut rx).await;
        assert_eq!(init["method"], "initialize");
        attach.deliver(serde_json::json!({"jsonrpc": "2.0", "id": init["id"], "error": {"code": -32603, "message": "not today"}}));
        let result = tokio::time::timeout(Duration::from_secs(3), hs)
            .await
            .expect("handshake task finishes")
            .expect("handshake task ok");
        assert!(
            result
                .as_ref()
                .is_err_and(|err| err.contains("-32603") && err.contains("not today")),
            "host rejection must fail the handshake, got {result:?}"
        );
        assert!(attach.negotiated().is_none(), "rejected initialize stores no session");
        assert_eq!(CLIENT_MCP_CLOSE_ATTACH_FAILED, 1011);
    }

    #[tokio::test]
    async fn initialize_unsupported_protocol_version_fails_handshake() {
        let (attach, mut rx) = fake_attach("unithost3", "/tmp/opencode-client-mcp-unit-3", Duration::from_secs(2));
        let hs_attach = attach.clone();
        let hs = tokio::spawn(async move { hs_attach.handshake().await });
        let init = recv_frame(&mut rx).await;
        reply_result(
            &attach,
            &init["id"],
            serde_json::json!({
                "protocolVersion": "1999-01-01",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "test-client", "version": "1.0.0"},
            }),
        );
        let result = tokio::time::timeout(Duration::from_secs(3), hs)
            .await
            .expect("handshake task finishes")
            .expect("handshake task ok");
        assert!(
            result
                .as_ref()
                .is_err_and(|err| err.contains("protocol version is not supported: 1999-01-01")),
            "unsupported version must fail, got {result:?}"
        );
        assert!(attach.negotiated().is_none());
    }

    #[tokio::test]
    async fn initialize_timeout_fails_handshake() {
        let (attach, _rx) = fake_attach("unithost4", "/tmp/opencode-client-mcp-unit-4", Duration::from_millis(100));
        let result = tokio::time::timeout(Duration::from_secs(3), attach.handshake())
            .await
            .expect("handshake settles on timeout");
        assert!(
            result.as_ref().is_err_and(|err| err.contains("timed out")),
            "silent host must fail on the startup timeout, got {result:?}"
        );
        assert_eq!(CLIENT_MCP_CLOSE_ATTACH_FAILED, 1011);
    }

    #[test]
    fn client_mcp_attaches_lists_names_scoped_to_directory() {
        let dir_a = "/tmp/opencode-client-mcp-enum-a";
        let dir_b = "/tmp/opencode-client-mcp-enum-b";
        let (alpha, _rx_a) = fake_attach("enumhost-alpha", dir_a, Duration::from_secs(2));
        let (beta, _rx_b) = fake_attach("enumhost-beta", dir_a, Duration::from_secs(2));
        let (gamma, _rx_g) = fake_attach("enumhost-gamma", dir_b, Duration::from_secs(2));

        // Not registered (no completed handshake) -> not listed.
        assert_eq!(client_mcp_attaches(dir_a), Vec::<String>::new());

        register_client_mcp_attach(alpha.clone());
        register_client_mcp_attach(beta.clone());
        register_client_mcp_attach(gamma.clone());

        assert_eq!(
            client_mcp_attaches(dir_a),
            vec!["enumhost-alpha".to_string(), "enumhost-beta".to_string()],
            "only dir_a attaches, sorted"
        );
        assert_eq!(client_mcp_attaches(dir_b), vec!["enumhost-gamma".to_string()]);
        assert_eq!(client_mcp_attaches("/tmp/opencode-client-mcp-enum-unused"), Vec::<String>::new());

        // Closed sessions are excluded even before deregistration.
        beta.fail_all("client MCP connection closed");
        assert_eq!(client_mcp_attaches(dir_a), vec!["enumhost-alpha".to_string()]);

        unregister_client_mcp_attach(&alpha);
        unregister_client_mcp_attach(&beta);
        unregister_client_mcp_attach(&gamma);
        assert_eq!(client_mcp_attaches(dir_a), Vec::<String>::new());
        assert_eq!(client_mcp_attaches(dir_b), Vec::<String>::new());
    }

    #[tokio::test]
    async fn stacked_attaches_latest_wins() {
        let directory = "/tmp/opencode-client-mcp-stack-latest";
        let name = "stacklatest";
        let (first, _rx_first) = handshaken_attach(
            name,
            directory,
            serde_json::json!([{"name": "first", "inputSchema": {"type": "object"}}]),
        )
        .await;
        let (second, _rx_second) = handshaken_attach(
            name,
            directory,
            serde_json::json!([{"name": "second", "inputSchema": {"type": "object"}}]),
        )
        .await;

        let top = client_mcp_attach_for(directory, name).expect("top attach registered");
        assert!(Arc::ptr_eq(&top, &second), "latest attach wins");
        assert_eq!(tool_names(&second), vec!["second".to_string()]);
        assert_eq!(client_mcp_attaches(directory), vec![name.to_string()]);

        // Remove the lower entry before the top so no promotion refresh is left pending.
        unregister_client_mcp_attach(&first);
        let top = client_mcp_attach_for(directory, name).expect("top remains");
        assert!(Arc::ptr_eq(&top, &second), "closing a lower attach leaves top serving");
        unregister_client_mcp_attach(&second);
        assert!(client_mcp_attach_for(directory, name).is_none());
        assert!(client_mcp_attaches(directory).is_empty());
    }

    #[tokio::test]
    async fn closing_top_falls_back_and_refreshes_promoted_attach() {
        let directory = "/tmp/opencode-client-mcp-stack-fallback";
        let name = "stackfallback";
        let (first, mut rx_first) = handshaken_attach(
            name,
            directory,
            serde_json::json!([{"name": "first-old", "inputSchema": {"type": "object"}}]),
        )
        .await;
        let (second, _rx_second) = handshaken_attach(
            name,
            directory,
            serde_json::json!([{"name": "second", "inputSchema": {"type": "object"}}]),
        )
        .await;

        // A hidden attach's list_changed may relist its own cache, but the
        // served top attach and its tools stay unchanged.
        first.deliver(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
        let hidden_relist = recv_frame(&mut rx_first).await;
        assert_eq!(hidden_relist["method"], "tools/list", "{hidden_relist}");
        assert_eq!(hidden_relist["id"], 3);
        reply_result(
            &first,
            &hidden_relist["id"],
            serde_json::json!({"tools": [{"name": "first-hidden", "inputSchema": {"type": "object"}}]}),
        );
        wait_for_tool_names(&first, &["first-hidden"]).await;
        assert_eq!(tool_names(&second), vec!["second".to_string()]);
        assert_eq!(
            client_mcp_attach_tools(directory, name).expect("top tools"),
            second.tools_snapshot(),
            "hidden relist must not change served tools"
        );

        // Closing the top promotes the lower live attach and triggers a
        // bounded tools/list refresh that reflects changes made while hidden.
        second.fail_all("client MCP connection closed");
        unregister_client_mcp_attach(&second);
        let promoted = client_mcp_attach_for(directory, name).expect("fallback attach");
        assert!(Arc::ptr_eq(&promoted, &first), "previous attach takes over");

        let refresh = recv_frame(&mut rx_first).await;
        assert_eq!(refresh["method"], "tools/list", "{refresh}");
        assert_eq!(refresh["id"], 4);
        reply_result(
            &first,
            &refresh["id"],
            serde_json::json!({"tools": [{"name": "first-promoted", "inputSchema": {"type": "object"}}]}),
        );
        wait_for_tool_names(&first, &["first-promoted"]).await;
        assert_eq!(tool_names(&promoted), vec!["first-promoted".to_string()]);
        assert_eq!(client_mcp_attaches(directory), vec![name.to_string()]);

        unregister_client_mcp_attach(&first);
        assert!(client_mcp_attach_for(directory, name).is_none());
    }

    #[tokio::test]
    async fn closing_lower_attach_leaves_top_unchanged() {
        let directory = "/tmp/opencode-client-mcp-stack-lower";
        let name = "stacklower";
        let (first, _rx_first) = handshaken_attach(
            name,
            directory,
            serde_json::json!([{"name": "lower", "inputSchema": {"type": "object"}}]),
        )
        .await;
        let (second, mut rx_second) = handshaken_attach(
            name,
            directory,
            serde_json::json!([{"name": "top", "inputSchema": {"type": "object"}}]),
        )
        .await;

        first.fail_all("client MCP connection closed");
        unregister_client_mcp_attach(&first);
        tokio::time::sleep(Duration::from_millis(25)).await;

        let top = client_mcp_attach_for(directory, name).expect("top remains");
        assert!(Arc::ptr_eq(&top, &second));
        assert_eq!(tool_names(&top), vec!["top".to_string()]);
        assert_eq!(client_mcp_attach_tools(directory, name), Some(second.tools_snapshot()));
        assert!(rx_second.try_recv().is_err(), "removing a lower attach must not refresh the top");
        assert_eq!(client_mcp_attaches(directory), vec![name.to_string()]);

        unregister_client_mcp_attach(&second);
        assert!(client_mcp_attach_for(directory, name).is_none());
    }

    #[test]
    fn attach_stack_prunes_closed_entries_and_skips_closed_registration() {
        let directory = "/tmp/opencode-client-mcp-stack-prune";
        let name = "stackprune";
        let key = (directory.to_string(), name.to_string());

        let (closed, _rx_closed) = fake_attach(name, directory, Duration::from_secs(2));
        closed.fail_all("closed before register");
        register_client_mcp_attach(closed);
        assert!(client_mcp_attach_for(directory, name).is_none());
        assert!(
            lock(&*CLIENT_MCP_ATTACHES).get(&key).is_none(),
            "closed attach must never be registered"
        );

        let (below, _rx_below) = fake_attach(name, directory, Duration::from_secs(2));
        register_client_mcp_attach(below.clone());
        let (dead_middle, _rx_dead_middle) = fake_attach(name, directory, Duration::from_secs(2));
        register_client_mcp_attach(dead_middle.clone());
        dead_middle.fail_all("closed while below top");
        let (top, _rx_top) = fake_attach(name, directory, Duration::from_secs(2));
        register_client_mcp_attach(top.clone());
        {
            let registry = lock(&*CLIENT_MCP_ATTACHES);
            let stack = registry.get(&key).expect("stack present");
            assert_eq!(stack.len(), 2, "closed middle entry pruned on register");
            assert!(Arc::ptr_eq(&stack[0], &below));
            assert!(Arc::ptr_eq(&stack[1], &top));
        }
        assert!(Arc::ptr_eq(&client_mcp_attach_for(directory, name).expect("top live"), &top));

        // A closed attach registered later leaves the live stack untouched.
        let (late_closed, _rx_late_closed) = fake_attach(name, directory, Duration::from_secs(2));
        late_closed.fail_all("closed before late register");
        register_client_mcp_attach(late_closed);
        assert_eq!(lock(&*CLIENT_MCP_ATTACHES).get(&key).expect("stack present").len(), 2);

        // Removing the top without a runtime falls back without panicking.
        unregister_client_mcp_attach(&top);
        assert!(Arc::ptr_eq(&client_mcp_attach_for(directory, name).expect("fallback live"), &below));

        // unregister removes by pointer identity anywhere in the stack and
        // prunes closed entries even when removing a non-top entry.
        let (middle, _rx_middle) = fake_attach(name, directory, Duration::from_secs(2));
        let (top2, _rx_top2) = fake_attach(name, directory, Duration::from_secs(2));
        register_client_mcp_attach(middle);
        register_client_mcp_attach(top2.clone());
        below.fail_all("closed lower");
        let middle = {
            let registry = lock(&*CLIENT_MCP_ATTACHES);
            let stack = registry.get(&key).expect("stack present");
            assert_eq!(stack.len(), 3);
            stack[1].clone()
        };
        unregister_client_mcp_attach(&middle);
        {
            let registry = lock(&*CLIENT_MCP_ATTACHES);
            let stack = registry.get(&key).expect("stack present");
            assert_eq!(stack.len(), 1, "removed middle and pruned closed lower entry");
            assert!(Arc::ptr_eq(&stack[0], &top2));
        }
        assert!(Arc::ptr_eq(&client_mcp_attach_for(directory, name).expect("top2 live"), &top2));

        top2.fail_all("closed top");
        unregister_client_mcp_attach(&top2);
        assert!(lock(&*CLIENT_MCP_ATTACHES).get(&key).is_none(), "empty stack key removed");
        assert!(client_mcp_attach_for(directory, name).is_none());
        assert!(client_mcp_attaches(directory).is_empty());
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
        let _serial = lock(&PTY_REGISTRY_TEST_SERIAL);
        // Serialized against the classic-handler socket test, so
        // exact counts hold against the global registry baseline.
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

#[cfg(test)]
mod classic_handler_tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;

    fn ws_send_frame(stream: &mut TcpStream, first: u8, payload: &[u8]) {
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        let mut frame = vec![first];
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        stream.write_all(&frame).expect("write frame");
        stream.flush().expect("flush frame");
    }

    fn ws_recv_frame(stream: &mut TcpStream, timeout: Duration) -> Option<(u8, Vec<u8>)> {
        stream.set_read_timeout(Some(timeout)).ok()?;
        let mut head = [0u8; 2];
        stream.read_exact(&mut head).ok()?;
        let opcode = head[0] & 0x0f;
        let masked = head[1] & 0x80 != 0;
        let len = match head[1] & 0x7f {
            126 => {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext).ok()?;
                u64::from(u16::from_be_bytes(ext))
            }
            127 => {
                let mut ext = [0u8; 8];
                stream.read_exact(&mut ext).ok()?;
                u64::from_be_bytes(ext)
            }
            low => u64::from(low),
        };
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).ok()?;
        }
        let mut payload = vec![0u8; len as usize];
        stream.read_exact(&mut payload).ok()?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        Some((opcode, payload))
    }

    fn recv_until(stream: &mut TcpStream, needle: &[u8], timeout: Duration) -> Vec<u8> {
        let mut received: Vec<u8> = Vec::new();
        let deadline = Instant::now() + timeout;
        while !received.windows(needle.len()).any(|w| w == needle) && Instant::now() < deadline {
            match ws_recv_frame(stream, Duration::from_secs(1)) {
                Some((_op, payload)) => received.extend_from_slice(&payload),
                None => break,
            }
        }
        received
    }

    /// R60: the classic handler has no route caller, so drive it
    /// directly over a loopback socket: text echo, ungated binary
    /// echo (classic forwards raw binary, unlike the ordinary
    /// handler), resize acceptance, then client-close cleanup
    /// (connection ends, socket unregistered).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn classic_handler_echoes_and_cleans_up() {
        let _serial = lock(&PTY_REGISTRY_TEST_SERIAL);
        let before = pty_socket_count();
        let cwd = std::env::temp_dir();
        let app = axum::Router::new().route(
            "/classic",
            axum::routing::get(|ws: axum::extract::ws::WebSocketUpgrade| async move {
                let cwd = cwd.clone();
                ws.on_upgrade(move |socket| {
                    ws_handler(
                        socket,
                        vec!["/bin/sh".to_string(), "-c".to_string(), "stty -echo; exec cat".to_string()],
                        cwd,
                    )
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream.set_read_timeout(Some(Duration::from_secs(5))).expect("read timeout");
        write!(
            stream,
            "GET /classic HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        .expect("handshake write");
        let mut raw: Vec<u8> = Vec::new();
        let mut byte = [0u8; 1];
        while !raw.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(0) => panic!("handshake EOF: {}", String::from_utf8_lossy(&raw)),
                Ok(_) => raw.push(byte[0]),
                Err(e) => panic!("handshake read: {e}; got: {}", String::from_utf8_lossy(&raw)),
            }
        }
        assert!(
            String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 101"),
            "101 upgrade expected: {}",
            String::from_utf8_lossy(&raw)
        );

        ws_send_frame(&mut stream, 0x81, b"classic-mark\n");
        let received = recv_until(&mut stream, b"classic-mark", Duration::from_secs(5));
        assert!(
            received.windows(12).any(|w| w == b"classic-mark"),
            "classic text echo: {received:?}"
        );

        // Resize frame is accepted (recorded/applied, not echoed as
        // input): the following echo still arrives intact.
        ws_send_frame(&mut stream, 0x81, br#"{"type":"resize","cols":100,"rows":30}"#);
        ws_send_frame(&mut stream, 0x81, b"after-resize\n");
        let received = recv_until(&mut stream, b"after-resize", Duration::from_secs(5));
        assert!(
            received.windows(12).any(|w| w == b"after-resize"),
            "echo survives resize frame: {received:?}"
        );

        ws_send_frame(&mut stream, 0x82, &[0xff, 0xfe, b'\n']);
        let received = recv_until(&mut stream, &[0xff, 0xfe], Duration::from_secs(5));
        assert!(
            received.windows(2).any(|w| w == [0xff, 0xfe]),
            "classic forwards invalid-utf8 binary ungated: {received:?}"
        );

        assert_eq!(pty_socket_count(), before + 1, "classic socket registered");

        ws_send_frame(&mut stream, 0x88, &1000u16.to_be_bytes());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ended = false;
        while Instant::now() < deadline {
            match ws_recv_frame(&mut stream, deadline.saturating_duration_since(Instant::now())) {
                Some((8, _)) => {
                    ended = true;
                    break;
                }
                Some(_) => {}
                None => {
                    ended = Instant::now() < deadline;
                    break;
                }
            }
        }
        assert!(ended, "server ends classic connection after client close");
        drop(stream);

        let deadline = Instant::now() + Duration::from_secs(5);
        while pty_socket_count() != before && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(pty_socket_count(), before, "classic socket unregistered after close");
        server.abort();
    }
}
