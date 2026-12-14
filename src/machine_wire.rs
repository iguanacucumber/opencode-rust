//! Worker-protocol wire types for the files leg (round42 F-leg,
//! `docs/r42-worker-protocol.md` §1.3/§1.5/§4.3).
//!
//! Exact JSON shapes are upstream `packages/core/src/machine/wire.ts`:
//! one `fs` envelope per call (`{type:"fs", req, call, ...}`), answered
//! by `{type:"fs", req, ok:true, result}` / `{type:"fs", req, ok:false,
//! error}`; `Bytes` fields are standard base64 strings (`wire.ts:9-26`).
//! The spawn leg (`start`/`started`/`output`/`stdin`/`attach`/`kill`/
//! `release`/`exit`, round43 Leg S) is typed below: home→worker builders
//! return raw JSON values and worker→home messages parse through
//! [`parse_process_reply`]. The peer leg (round44 P1, `docs/r44-peer.md`
//! §6) types the 8 home→worker `peer-*` calls ([`PeerCall`], builders
//! [`PeerCall::to_wire`]/[`peer_request`]) and their worker→home answers
//! ([`PeerReply`] via [`parse_peer_reply`], unsolicited [`PeerClosed`] via
//! [`parse_peer_closed`]). Correlation is by the embedded `req`
//! (per-machine counter, `machine_driver`) for RPCs and by the
//! home-minted process `id` for process messages, never by order.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

/// `Frames.MAX_MESSAGE` (`frames.ts:30`): one application JSON message
/// may not exceed 160 MiB; the driver refuses an fs call whose encoded
/// request would exceed it before sending (`driver.ts:911-918`).
pub const MAX_MESSAGE: usize = 160 * 1024 * 1024;

/// `FileType` (`schema/environment.ts:23`, re-exported by `wire.ts:4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileType {
    File,
    Directory,
    Symlink,
    Other,
}

impl FileType {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
            Self::Symlink => "symlink",
            Self::Other => "other",
        }
    }
}

/// `FileInfo` (`wire.ts:48`): what `stat` answers and `read` reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileInfo {
    #[serde(rename = "type")]
    pub file_type: FileType,
    pub size: u64,
    #[serde(rename = "mtimeMs")]
    pub mtime_ms: f64,
}

/// One `list` answer entry (`wire.ts:52`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntry {
    pub name: String,
    #[serde(rename = "type")]
    pub file_type: FileType,
}

/// `read` range (`wire.ts:29,182` in the `optional` struct at `:182`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRange {
    pub offset: u64,
    pub length: u64,
}

impl ReadRange {
    /// `isValidReadRange` (`environment/files.ts:14-15`): both fields
    /// non-negative safe integers (`Number.isSafeInteger`, i.e.
    /// `<= 2^53 - 1`); serde `u64` already excludes negatives.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.offset <= (1u64 << 53) - 1 && self.length <= (1u64 << 53) - 1
    }
}

/// What a `read` call answers (`wire.ts:54`): `{info, bytes: Bytes}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadResult {
    pub info: FileInfo,
    /// Standard-base64 `Bytes` (`wire.ts:9-26`).
    #[serde(with = "bytes_base64")]
    pub bytes: Vec<u8>,
}

/// Worker fs error union (`wire.ts:148-151`), internally tagged by
/// `kind` exactly as on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum FsError {
    #[serde(rename = "not_found")]
    NotFound { message: String },
    #[serde(rename = "failed")]
    Failed { message: String },
    #[serde(rename = "wrong_kind")]
    WrongKind { message: String, actual: FileType },
}

impl FsError {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::NotFound { .. } => "not_found",
            Self::Failed { .. } => "failed",
            Self::WrongKind { .. } => "wrong_kind",
        }
    }

    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::NotFound { message } | Self::Failed { message } | Self::WrongKind { message, .. } => message,
        }
    }
}

/// One reply to an `fs` call (`wire.ts:140-152`), typed at mapping:
/// `result` stays raw JSON so the driver can apply `matchesReply`
/// per call (`driver.ts:292-307`) — a `stat` answered with a list
/// result (a valid union member, wrong for the call) is the driver's
/// "unexpected result" failure, not a decode failure here.
#[derive(Debug, Clone, PartialEq)]
pub struct FsReply {
    pub req: u64,
    pub ok: bool,
    /// Present iff `ok` (JSON `null` for write-class successes).
    pub result: Option<Value>,
    /// Present iff not `ok`.
    pub error: Option<FsError>,
}

/// Parse a worker→home message as an `fs` reply; `None` when it is
/// not one (other `type`, missing/invalid `req`/`ok`) — the caller
/// drops unmatched replies (`driver.ts:530-558`) and never echoes
/// `fs` traffic.
#[must_use]
pub fn parse_fs_reply(value: &Value) -> Option<FsReply> {
    if value.get("type").and_then(Value::as_str) != Some("fs") {
        return None;
    }
    let req = value.get("req").and_then(Value::as_u64)?;
    let ok = value.get("ok").and_then(Value::as_bool)?;
    if ok {
        let result = value.get("result")?.clone();
        Some(FsReply {
            req,
            ok,
            result: Some(result),
            error: None,
        })
    } else {
        let error = serde_json::from_value(value.get("error")?.clone()).ok()?;
        Some(FsReply {
            req,
            ok,
            result: None,
            error: Some(error),
        })
    }
}

/// A file call as the files ask for it, before it is given a `req`
/// (`driver.ts:288-289` `Call`): the 8 `FileCall`s of `wire.ts:176-187`
/// (the upstream name for `move` is `move`, not rename/copy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileCall {
    Stat { path: String },
    List { path: String },
    Remove { path: String },
    Mkdir { path: String },
    Read { path: String, range: Option<ReadRange> },
    Write { path: String, bytes: Vec<u8> },
    Append { path: String, bytes: Vec<u8> },
    Move { from: String, to: String },
}

impl FileCall {
    /// The `call` literal (`wire.ts:177-185`).
    #[must_use]
    pub const fn call_name(&self) -> &'static str {
        match self {
            Self::Stat { .. } => "stat",
            Self::List { .. } => "list",
            Self::Remove { .. } => "remove",
            Self::Mkdir { .. } => "mkdir",
            Self::Read { .. } => "read",
            Self::Write { .. } => "write",
            Self::Append { .. } => "append",
            Self::Move { .. } => "move",
        }
    }

    /// The path `Failed`/`NotFound`/`WrongKind` report (`driver.ts`
    /// `call(path, ...)`; `move` reports its `from`, `:1047`).
    #[must_use]
    pub fn path(&self) -> &str {
        match self {
            Self::Stat { path }
            | Self::List { path }
            | Self::Remove { path }
            | Self::Mkdir { path }
            | Self::Read { path, .. }
            | Self::Write { path, .. }
            | Self::Append { path, .. } => path,
            Self::Move { from, .. } => from,
        }
    }

    /// Whether this call may answer with the `kind` refusal as itself
    /// (`allowsRefusal`, `driver.ts:310-313`): `stat`/`move` allow
    /// `not_found` only; `list`/`read` allow both; the write-class
    /// allows neither (their refusals map to `Failed`).
    #[must_use]
    pub fn allows_refusal(&self, kind: &str) -> bool {
        match self {
            Self::Stat { .. } | Self::Move { .. } => matches!(kind, "not_found"),
            Self::List { .. } | Self::Read { .. } => matches!(kind, "not_found" | "wrong_kind"),
            Self::Remove { .. } | Self::Mkdir { .. } | Self::Write { .. } | Self::Append { .. } => false,
        }
    }

    /// The exact home→worker JSON object for `req`
    /// (`{type:"fs", req, call, ...}`, `wire.ts:176-187`); `range` is
    /// omitted when `None` (`Schema.optional`).
    #[must_use]
    pub fn to_wire(&self, req: u64) -> Value {
        match self {
            Self::Stat { path } | Self::List { path } | Self::Remove { path } | Self::Mkdir { path } => {
                json!({"type": "fs", "req": req, "call": self.call_name(), "path": path})
            }
            Self::Read { path, range } => {
                let mut obj = json!({"type": "fs", "req": req, "call": "read", "path": path});
                if let Some(range) = range
                    && let Some(map) = obj.as_object_mut()
                {
                    map.insert("range".to_owned(), json!({"offset": range.offset, "length": range.length}));
                }
                obj
            }
            Self::Write { path, bytes } | Self::Append { path, bytes } => {
                json!({"type": "fs", "req": req, "call": self.call_name(), "path": path, "bytes": crate::pty_ws::base64_encode(bytes)})
            }
            Self::Move { from, to } => {
                json!({"type": "fs", "req": req, "call": "move", "from": from, "to": to})
            }
        }
    }
}

/// The home→worker `update` request (`wire.ts:234-239`): `mode`
/// omitted when `None` (`Schema.optionalKey`).
#[must_use]
pub fn update_request(req: u64, version: &str, mode: Option<&str>) -> Value {
    let mut obj = json!({"type": "update", "req": req, "version": version});
    if let (Some(mode), Some(map)) = (mode, obj.as_object_mut()) {
        map.insert("mode".to_owned(), json!(mode));
    }
    obj
}

/// One home→worker peer call, before it is given a `req`
/// (`wire.ts:193-210`, union member of `ToWorker` at `:232` via `:110`
/// `{req}`): the home links two *workers* over Iroh, then grants single
/// file transfers and port forwards on that link (`wire.ts:189-192` —
/// file bytes and forwarded streams never traverse the home connection).
/// `link` is the home-minted `PeerLink` brand (`wire.ts:64-66`, a plain
/// `String` here), `key` the other worker's paired key (also its Iroh
/// endpoint id), `token` a home-minted per-grant bearer string, and
/// `port` a `Port` (`wire.ts:109`, `1..=65535` — `u16` bounds the top;
/// port `0` is rejected by [`Self::is_valid`] and by
/// `machine_driver::MachineDriver::peer_call` before anything is sent).
/// `peer-revoke` is the only variant carrying no `link`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerCall {
    Accept { link: String, key: String },
    Connect { link: String, key: String },
    Receive { link: String, token: String, path: String },
    Send { link: String, token: String, path: String },
    Allow { link: String, token: String, port: u16 },
    Forward { link: String, token: String, port: u16 },
    Revoke { token: String },
    Close { link: String },
}

impl PeerCall {
    /// The wire `type` literal (`wire.ts:195-208`).
    #[must_use]
    pub const fn call_name(&self) -> &'static str {
        match self {
            Self::Accept { .. } => "peer-accept",
            Self::Connect { .. } => "peer-connect",
            Self::Receive { .. } => "peer-receive",
            Self::Send { .. } => "peer-send",
            Self::Allow { .. } => "peer-allow",
            Self::Forward { .. } => "peer-forward",
            Self::Revoke { .. } => "peer-revoke",
            Self::Close { .. } => "peer-close",
        }
    }

    /// The peer link this call names; `None` only for `peer-revoke`
    /// (`wire.ts:207` carries `token` alone).
    #[must_use]
    pub fn link(&self) -> Option<&str> {
        match self {
            Self::Accept { link, .. }
            | Self::Connect { link, .. }
            | Self::Receive { link, .. }
            | Self::Send { link, .. }
            | Self::Allow { link, .. }
            | Self::Forward { link, .. }
            | Self::Close { link } => Some(link),
            Self::Revoke { .. } => None,
        }
    }

    /// Wire validity the types cannot express: `port` in `1..=65535`
    /// (`wire.ts:109`); `u16` already bounds the top, so only `0`
    /// fails. Every other variant is valid as constructed.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        match self {
            Self::Allow { port, .. } | Self::Forward { port, .. } => is_valid_port(*port),
            _ => true,
        }
    }

    /// The exact home→worker JSON object for `req`
    /// (`{type:"peer-*", req, ...}`, `wire.ts:193-210`).
    #[must_use]
    pub fn to_wire(&self, req: u64) -> Value {
        match self {
            Self::Accept { link, key } => json!({"type": "peer-accept", "req": req, "link": link, "key": key}),
            Self::Connect { link, key } => json!({"type": "peer-connect", "req": req, "link": link, "key": key}),
            Self::Receive { link, token, path } => json!({"type": "peer-receive", "req": req, "link": link, "token": token, "path": path}),
            Self::Send { link, token, path } => json!({"type": "peer-send", "req": req, "link": link, "token": token, "path": path}),
            Self::Allow { link, token, port } => json!({"type": "peer-allow", "req": req, "link": link, "token": token, "port": port}),
            Self::Forward { link, token, port } => json!({"type": "peer-forward", "req": req, "link": link, "token": token, "port": port}),
            Self::Revoke { token } => json!({"type": "peer-revoke", "req": req, "token": token}),
            Self::Close { link } => json!({"type": "peer-close", "req": req, "link": link}),
        }
    }
}

/// Whether `port` is a wire `Port` (`wire.ts:109`: `1..=65535`).
#[must_use]
pub const fn is_valid_port(port: u16) -> bool {
    port >= 1
}

/// The home→worker frame for one peer `call` under `req`
/// ([`PeerCall::to_wire`]); free-function builder mirroring
/// [`update_request`]/[`start_request`].
#[must_use]
pub fn peer_request(call: &PeerCall, req: u64) -> Value {
    call.to_wire(req)
}

/// The one answer to a peer request (`wire.ts:154-155`):
/// `{type:"peer", req, ok:true}` or `{..., ok:false, message}` — no
/// other payload fields ever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerReply {
    pub req: u64,
    pub ok: bool,
    /// The worker's failure message; present iff not `ok`.
    pub message: Option<String>,
}

/// Parse a worker→home message as a `peer` reply; `None` when it is not
/// one (other `type`, missing/invalid `req`/`ok`, `ok:false` without a
/// string `message`, or a wrong-typed `message` on `ok:true`). The
/// `ok:true` variant carries no `message` key upstream (`wire.ts:154`);
/// its absence (or `null`) tolerates to `None`, mirroring the `stdin`
/// reply leniency in [`parse_process_reply`] (`wire.ts:130`).
#[must_use]
pub fn parse_peer_reply(value: &Value) -> Option<PeerReply> {
    if value.get("type").and_then(Value::as_str) != Some("peer") {
        return None;
    }
    let req = value.get("req").and_then(Value::as_u64)?;
    let ok = value.get("ok").and_then(Value::as_bool)?;
    let message = if ok {
        opt_str(value, "message")?
    } else {
        Some(req_str(value, "message")?)
    };
    Some(PeerReply { req, ok, message })
}

/// An unsolicited `peer-closed` (`wire.ts:157`): *a link that was up
/// ended, on either side* — no `req`, sent by the worker when its side
/// of the link ends for any reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerClosed {
    pub link: String,
}

/// Parse a worker→home message as `peer-closed`; `None` when it is not
/// one or `link` is missing/not a string. (Doc §6 sketched
/// `Option<String>`; the typed [`PeerClosed`] mirrors [`FsReply`]/
/// [`ProcessMsg`] here.)
#[must_use]
pub fn parse_peer_closed(value: &Value) -> Option<PeerClosed> {
    if value.get("type").and_then(Value::as_str) != Some("peer-closed") {
        return None;
    }
    Some(PeerClosed {
        link: req_str(value, "link")?,
    })
}

/// The signals a home can send to a worker process (`wire.ts:37-38`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Signal {
    #[serde(rename = "SIGTERM")]
    Sigterm,
    #[serde(rename = "SIGKILL")]
    Sigkill,
    #[serde(rename = "SIGINT")]
    Sigint,
}

impl Signal {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sigterm => "SIGTERM",
            Self::Sigkill => "SIGKILL",
            Self::Sigint => "SIGINT",
        }
    }
}

/// Which home request a worker `failed` answer refuses (`wire.ts:119`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FailRequest {
    Start,
    Attach,
    Kill,
}

impl FailRequest {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Attach => "attach",
            Self::Kill => "kill",
        }
    }
}

/// Which merged-stream half an `output` chunk belongs to (`wire.ts:127`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutStream {
    Stdout,
    Stderr,
}

impl OutStream {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// A worker→home process message (`wire.ts:114-139`), parsed by
/// [`parse_process_reply`] and consumed by `machine_driver`'s
/// `deliver_process`. `StdinReply` answers a `stdin` RPC (`ok:false`
/// carries the worker's failure message, e.g. a broken pipe); the two
/// `Exit*` variants carry the total merged `bytes` and are
/// discriminated on `code` (`wire.ts:138-139`): `ExitCode` requires an
/// integer `code` and no `signal` key, `ExitSignal` requires
/// `code: null` plus a string `signal` (any string, not the closed
/// [`Signal`] enum). `lines`/`outputError` are `optionalKey`
/// (`wire.ts:57-60`): absent is fine, present must be `u64`/`String` —
/// a present `null` is a decode failure, not `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessMsg {
    Started {
        id: String,
        pid: u64,
    },
    Failed {
        id: String,
        request: FailRequest,
        message: String,
    },
    Output {
        id: String,
        offset: u64,
        stream: OutStream,
        data: Vec<u8>,
    },
    StdinReply {
        id: String,
        req: u64,
        ok: bool,
        message: Option<String>,
    },
    ExitCode {
        id: String,
        bytes: u64,
        code: i64,
        lines: Option<u64>,
        output_error: Option<String>,
    },
    ExitSignal {
        id: String,
        bytes: u64,
        signal: String,
        lines: Option<u64>,
        output_error: Option<String>,
    },
}

impl ProcessMsg {
    /// The home-minted process id every variant names.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Started { id, .. }
            | Self::Failed { id, .. }
            | Self::Output { id, .. }
            | Self::StdinReply { id, .. }
            | Self::ExitCode { id, .. }
            | Self::ExitSignal { id, .. } => id,
        }
    }
}

fn req_str(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(ToOwned::to_owned)
}

fn req_u64(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

/// `optionalKey` u64: absent → `Some(None)`; present `u64` →
/// `Some(Some(..))`; present `null` or wrong type → `None` (the whole
/// message is rejected by [`parse_process_reply`], `wire.ts:57-60`).
fn opt_u64(value: &Value, key: &str) -> Option<Option<u64>> {
    match value.get(key) {
        None => Some(None),
        Some(v) => v.as_u64().map(Some),
    }
}

/// Like [`opt_u64`] for strings (`optionalKey(String)` semantics).
fn opt_str_strict(value: &Value, key: &str) -> Option<Option<String>> {
    match value.get(key) {
        None => Some(None),
        Some(v) => v.as_str().map(ToOwned::to_owned).map(Some),
    }
}

/// Lenient string lookup kept only for the `stdin` reply's `message`
/// on `ok: true` (the upstream variant carries no `message` key at
/// all, `wire.ts:130`): absent/`null` → `Some(None)`, wrong type →
/// `None`.
fn opt_str(value: &Value, key: &str) -> Option<Option<String>> {
    match value.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(v) => v.as_str().map(ToOwned::to_owned).map(Some),
    }
}

/// Parse a worker→home message as a process message; `None` when it is
/// not one or any required field is missing/wrong-typed (including bad
/// base64 in `output.data`, an `exit` with both/neither/neither-shaped
/// `code`/`signal`, and an `exit` whose `lines`/`outputError`
/// `optionalKey` is present as `null`). Unmatched ids/reqs are the
/// caller's drop decision, never a parse failure.
#[must_use]
pub fn parse_process_reply(value: &Value) -> Option<ProcessMsg> {
    let id = req_str(value, "id")?;
    match value.get("type").and_then(Value::as_str)? {
        "started" => Some(ProcessMsg::Started {
            id,
            pid: req_u64(value, "pid")?,
        }),
        "failed" => {
            let request = match value.get("request").and_then(Value::as_str)? {
                "start" => FailRequest::Start,
                "attach" => FailRequest::Attach,
                "kill" => FailRequest::Kill,
                _ => return None,
            };
            Some(ProcessMsg::Failed {
                id,
                request,
                message: req_str(value, "message")?,
            })
        }
        "output" => {
            let stream = match value.get("stream").and_then(Value::as_str)? {
                "stdout" => OutStream::Stdout,
                "stderr" => OutStream::Stderr,
                _ => return None,
            };
            let data = crate::pty_ws::base64_decode(value.get("data").and_then(Value::as_str)?)?;
            Some(ProcessMsg::Output {
                id,
                offset: req_u64(value, "offset")?,
                stream,
                data,
            })
        }
        "stdin" => {
            let req = req_u64(value, "req")?;
            let ok = value.get("ok").and_then(Value::as_bool)?;
            // `ok:false` must carry the worker's message (`wire.ts:131-137`).
            let message = if ok {
                opt_str(value, "message")?
            } else {
                Some(req_str(value, "message")?)
            };
            Some(ProcessMsg::StdinReply { id, req, ok, message })
        }
        "exit" => {
            // Two-variant union on `code` (`wire.ts:138-139`): an
            // integer `code` with no `signal` key, or `code: null`
            // with a string `signal`. Both/neither (including a
            // missing `code` key) is a decode failure.
            let bytes = req_u64(value, "bytes")?;
            let lines = opt_u64(value, "lines")?;
            let output_error = opt_str_strict(value, "outputError")?;
            match value.get("code") {
                Some(v) if !v.is_null() => {
                    if value.get("signal").is_some() {
                        return None;
                    }
                    Some(ProcessMsg::ExitCode {
                        id,
                        bytes,
                        code: v.as_i64()?,
                        lines,
                        output_error,
                    })
                }
                Some(Value::Null) => Some(ProcessMsg::ExitSignal {
                    id,
                    bytes,
                    signal: req_str(value, "signal")?,
                    lines,
                    output_error,
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// What a `start` asks the worker to run (`wire.ts:214-222`): `env` is
/// the call's env only (the server's env never crosses). `output_file`
/// is omitted from the frame when `None` (`Schema.optionalKey`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpawnSpec {
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub stdin: bool,
    pub output_file: Option<String>,
}

/// How a spawn's stdin is fed (`driver.ts:716-721`): the upstream
/// normalization is `stream = stdin ?? "ignore"`, `piped = stream ===
/// "pipe" || isStream`, and anything else (`"inherit"`, fd numbers)
/// is `unsupported("stdin is")`. The closed enum makes those
/// upstream-unsupported modes unrepresentable here: [`StdinMode::Pipe`]
/// is the `"pipe"` shorthand, [`StdinMode::Source`] is a live stream
/// source carrying upstream's `endOnDone` flag (default `true` for
/// the string/Stream shorthands, `:716-719`), and
/// [`StdinMode::Ignore`] is `"ignore"`. `Source{end_on_done: false}`
/// suppresses the EOF `write(null)` on both normal completion and
/// producer error (`:790,798-799`, audit §D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StdinMode {
    #[default]
    Ignore,
    Pipe,
    Source {
        end_on_done: bool,
    },
}

impl StdinMode {
    /// Whether the wire `start` frame carries `stdin: true`
    /// (`piped`, `driver.ts:720`).
    #[must_use]
    pub const fn piped(self) -> bool {
        matches!(self, Self::Pipe | Self::Source { .. })
    }

    /// Upstream `endOnDone`: shorthand modes default `true`
    /// (`driver.ts:716-719`); a `Source` carries its own flag.
    #[must_use]
    pub const fn end_on_done(self) -> bool {
        match self {
            Self::Source { end_on_done } => end_on_done,
            Self::Ignore | Self::Pipe => true,
        }
    }
}

/// The closed spawn-options struct (`driver.ts:711-725` restrictions,
/// audit §I.5/F1-F6): a single command (`argv`, never a piped
/// composition), a required `cwd` string, the closed [`Signal`]
/// enum, and the [`StdinMode`] enum — so piped commands, `shell:
/// true`, `additionalFds`, a missing `cwd`, and non-listed kill
/// signals are unrepresentable rather than runtime errors. The
/// remaining runtime restriction is [`Self::validate`]'s
/// piped-stdin + `outputFile` combination (upstream `spawnToFile`
/// hardcodes `stdin: false`, `driver.ts:859`).
///
/// `force_kill_after` mirrors upstream's scope-release escalation
/// (`driver.ts:687`, default 3 s there only): this slice stores it
/// on the process and documents it deferred — no scope-release path
/// exists in the Rust driver yet, and an explicit `kill()` never
/// escalates without one (audit §E3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnOptions {
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub stdin: StdinMode,
    pub kill_signal: Signal,
    pub force_kill_after: Option<Duration>,
    pub output_file: Option<String>,
}

impl SpawnOptions {
    /// The legacy wire shape this options value sends: piped stdin
    /// modes carry `stdin: true`, `Ignore` carries `false`
    /// (`driver.ts:720,737`).
    #[must_use]
    pub fn to_spec(&self) -> SpawnSpec {
        SpawnSpec {
            argv: self.argv.clone(),
            cwd: self.cwd.clone(),
            env: self.env.clone(),
            stdin: self.stdin.piped(),
            output_file: self.output_file.clone(),
        }
    }

    /// Runtime restrictions the closed types cannot express: a
    /// piped stdin mode combined with `outputFile` (upstream
    /// `spawnToFile` forces `stdin: false`, `driver.ts:859`).
    /// Returns the upstream `unsupported(what)` phrase (`"stdin is"`,
    /// `driver.ts:348-349,721`); the driver wraps it as
    /// `"{what} not supported on {machine}"`. An empty `cwd` is
    /// *not* rejected (upstream passes it through; the worker may
    /// refuse the start, audit §A5), and an empty `argv` likewise
    /// passes through to the worker.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.output_file.is_some() && self.stdin.piped() {
            return Err("stdin is");
        }
        Ok(())
    }
}

impl From<SpawnSpec> for SpawnOptions {
    fn from(spec: SpawnSpec) -> Self {
        Self::from(&spec)
    }
}

impl From<&SpawnSpec> for SpawnOptions {
    /// Legacy compat: the `stdin: bool` shorthand maps to
    /// `Pipe`/`Ignore` (upstream string-shorthand semantics,
    /// `driver.ts:716-720`), the kill signal defaults to `SIGTERM`
    /// (`:715`), and no force-kill escalation is requested.
    fn from(spec: &SpawnSpec) -> Self {
        Self {
            argv: spec.argv.clone(),
            cwd: spec.cwd.clone(),
            env: spec.env.clone(),
            stdin: if spec.stdin { StdinMode::Pipe } else { StdinMode::Ignore },
            kill_signal: Signal::Sigterm,
            force_kill_after: None,
            output_file: spec.output_file.clone(),
        }
    }
}

/// Worker stdin writes are chunked at 64 KiB (`driver.ts:33`, the
/// worker refuses a larger stdin write).
pub const STDIN_CHUNK: usize = 64 * 1024;

/// The home→worker `start` frame (`wire.ts:214-222`); `outputFile`
/// omitted when `None`.
#[must_use]
pub fn start_request(id: &str, spec: &SpawnSpec) -> Value {
    let mut obj = json!({
        "type": "start",
        "id": id,
        "argv": spec.argv,
        "cwd": spec.cwd,
        "env": spec.env,
        "stdin": spec.stdin,
    });
    if let (Some(output_file), Some(map)) = (&spec.output_file, obj.as_object_mut()) {
        map.insert("outputFile".to_owned(), json!(output_file));
    }
    obj
}

/// The home→worker `stdin` frame (`wire.ts:225`): `data` is standard
/// base64, or JSON `null` for EOF (never replayed).
#[must_use]
pub fn stdin_request(id: &str, req: u64, data: Option<&[u8]>) -> Value {
    match data {
        Some(data) => json!({"type": "stdin", "id": id, "req": req, "data": crate::pty_ws::base64_encode(data)}),
        None => json!({"type": "stdin", "id": id, "req": req, "data": null}),
    }
}

/// The `attach` frame: resume output from byte `from` (`wire.ts:227`).
#[must_use]
pub fn attach_request(id: &str, from: u64) -> Value {
    json!({"type": "attach", "id": id, "from": from})
}

/// The `kill` frame (`wire.ts:228`).
#[must_use]
pub fn kill_request(id: &str, signal: Signal) -> Value {
    json!({"type": "kill", "id": id, "signal": signal.as_str()})
}

/// The `release` frame: sent once the home has the exit (`wire.ts:230`).
#[must_use]
pub fn release_request(id: &str) -> Value {
    json!({"type": "release", "id": id})
}

/// A process the worker still holds, as its hello lists it
/// (`wire.ts:69,91-97`): a three-variant union on `state` —
/// `Running` carries neither `code` nor `signal`, `ExitedCode`
/// requires an integer `code` and no `signal` key, `ExitedSignal`
/// requires `code: null` plus a string `signal` (any string).
/// Parsed by the wiring layer into this shape for
/// `MachineDriver::on_connected`; any malformed entry refuses the
/// whole hello (`Array` of the union, `link.ts:215-216`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListedProcess {
    Running { id: String, pid: u64, bytes: u64 },
    ExitedCode { id: String, pid: u64, bytes: u64, code: i64 },
    ExitedSignal { id: String, pid: u64, bytes: u64, signal: String },
}

impl ListedProcess {
    /// The home-minted process id.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Running { id, .. } | Self::ExitedCode { id, .. } | Self::ExitedSignal { id, .. } => id,
        }
    }

    /// The worker pid.
    #[must_use]
    pub const fn pid(&self) -> u64 {
        match self {
            Self::Running { pid, .. } | Self::ExitedCode { pid, .. } | Self::ExitedSignal { pid, .. } => *pid,
        }
    }

    /// Total merged bytes the worker reports for the process.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        match self {
            Self::Running { bytes, .. } | Self::ExitedCode { bytes, .. } | Self::ExitedSignal { bytes, .. } => *bytes,
        }
    }

    /// The wire `state` literal (`"running"` / `"exited"`).
    #[must_use]
    pub const fn state(&self) -> &'static str {
        match self {
            Self::Running { .. } => "running",
            Self::ExitedCode { .. } | Self::ExitedSignal { .. } => "exited",
        }
    }

    /// Whether the worker still runs the process.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    /// The exit code, for [`Self::ExitedCode`] only.
    #[must_use]
    pub const fn code(&self) -> Option<i64> {
        match self {
            Self::ExitedCode { code, .. } => Some(*code),
            Self::Running { .. } | Self::ExitedSignal { .. } => None,
        }
    }

    /// The exit signal, for [`Self::ExitedSignal`] only.
    #[must_use]
    pub fn signal(&self) -> Option<&str> {
        match self {
            Self::ExitedSignal { signal, .. } => Some(signal),
            Self::Running { .. } | Self::ExitedCode { .. } => None,
        }
    }
}

impl Serialize for ListedProcess {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let value = match self {
            Self::Running { id, pid, bytes } => json!({"id": id, "pid": pid, "bytes": bytes, "state": "running"}),
            Self::ExitedCode { id, pid, bytes, code } => json!({"id": id, "pid": pid, "bytes": bytes, "state": "exited", "code": code}),
            Self::ExitedSignal { id, pid, bytes, signal } => {
                json!({"id": id, "pid": pid, "bytes": bytes, "state": "exited", "code": null, "signal": signal})
            }
        };
        value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ListedProcess {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        parse_listed_process(&value).ok_or_else(|| serde::de::Error::custom("malformed ListedProcess entry"))
    }
}

/// Strict parse of one hello `processes[]` entry into
/// [`ListedProcess`]; `None` on any missing/wrong-typed required
/// field, a `code`/`signal` key the `state` variant does not carry,
/// or any `state` other than `"running"`/`"exited"`.
#[must_use]
pub fn parse_listed_process(value: &Value) -> Option<ListedProcess> {
    let id = req_str(value, "id")?;
    let pid = req_u64(value, "pid")?;
    let bytes = req_u64(value, "bytes")?;
    match value.get("state").and_then(Value::as_str)? {
        "running" => {
            if value.get("code").is_some() || value.get("signal").is_some() {
                return None;
            }
            Some(ListedProcess::Running { id, pid, bytes })
        }
        "exited" => match value.get("code") {
            Some(v) if !v.is_null() => {
                if value.get("signal").is_some() {
                    return None;
                }
                Some(ListedProcess::ExitedCode {
                    id,
                    pid,
                    bytes,
                    code: v.as_i64()?,
                })
            }
            Some(Value::Null) => Some(ListedProcess::ExitedSignal {
                id,
                pid,
                bytes,
                signal: req_str(value, "signal")?,
            }),
            _ => None,
        },
        _ => None,
    }
}

/// The `type` tag of a worker→home message (`None` when absent or not
/// a string): the dispatch key in `tunnel_ws` (echo stand-in keeps
/// every type it does not dispatch — `fs` and `update` replies are
/// consumed by the driver and never echoed).
#[must_use]
pub fn message_type(value: &Value) -> Option<&str> {
    value.get("type").and_then(Value::as_str)
}

mod bytes_base64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&crate::pty_ws::base64_encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        crate::pty_ws::base64_decode(&text).ok_or_else(|| serde::de::Error::custom("invalid standard base64 Bytes field"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> FileInfo {
        FileInfo {
            file_type: FileType::File,
            size: 5,
            mtime_ms: 1_700_000_000_000.0,
        }
    }

    #[test]
    fn file_info_serde_roundtrip_exact_keys() {
        let wire = json!({"type": "file", "size": 5, "mtimeMs": 1700000000000.0});
        let parsed: FileInfo = serde_json::from_value(wire.clone()).expect("FileInfo parses");
        assert_eq!(parsed, info());
        assert_eq!(serde_json::to_value(&parsed).expect("FileInfo encodes"), wire);
        assert_eq!(FileType::Directory.as_str(), "directory");
        assert_eq!(FileType::Symlink.as_str(), "symlink");
        assert_eq!(FileType::Other.as_str(), "other");
    }

    #[test]
    fn dir_entry_and_list_result_roundtrip() {
        let entries = vec![
            DirEntry {
                name: "a.txt".to_owned(),
                file_type: FileType::File,
            },
            DirEntry {
                name: "sub".to_owned(),
                file_type: FileType::Directory,
            },
        ];
        let wire = serde_json::to_value(&entries).expect("list encodes");
        assert_eq!(
            wire,
            json!([{"name": "a.txt", "type": "file"}, {"name": "sub", "type": "directory"}])
        );
        let parsed: Vec<DirEntry> = serde_json::from_value(wire).expect("list parses");
        assert_eq!(parsed, entries);
    }

    #[test]
    fn read_result_bytes_base64_roundtrip() {
        let result = ReadResult {
            info: info(),
            bytes: b"hello".to_vec(),
        };
        let wire = serde_json::to_value(&result).expect("read encodes");
        assert_eq!(wire.get("bytes").and_then(Value::as_str), Some("aGVsbG8="));
        assert_eq!(
            wire.get("info"),
            Some(&json!({"type": "file", "size": 5, "mtimeMs": 1700000000000.0}))
        );
        let parsed: ReadResult = serde_json::from_value(wire).expect("read parses");
        assert_eq!(parsed, result);
        // Bad base64 is a decode failure, never a silent empty read.
        let bad = json!({"info": {"type": "file", "size": 1, "mtimeMs": 0}, "bytes": "!!!"});
        assert!(serde_json::from_value::<ReadResult>(bad).is_err(), "invalid base64 must fail");
    }

    #[test]
    fn fs_error_variants_roundtrip_and_kind() {
        let not_found = FsError::NotFound {
            message: "gone".to_owned(),
        };
        assert_eq!(not_found.kind(), "not_found");
        assert_eq!(not_found.message(), "gone");
        assert_eq!(
            serde_json::to_value(&not_found).expect("encodes"),
            json!({"kind": "not_found", "message": "gone"})
        );
        let parsed: FsError = serde_json::from_value(json!({"kind": "failed", "message": "boom"})).expect("failed parses");
        assert_eq!(
            parsed,
            FsError::Failed {
                message: "boom".to_owned()
            }
        );
        let wrong: FsError =
            serde_json::from_value(json!({"kind": "wrong_kind", "message": "dir", "actual": "directory"})).expect("wrong parses");
        assert_eq!(wrong.kind(), "wrong_kind");
        assert_eq!(
            wrong,
            FsError::WrongKind {
                message: "dir".to_owned(),
                actual: FileType::Directory
            }
        );
        assert_eq!(
            serde_json::to_value(&wrong).expect("wrong encodes"),
            json!({"kind": "wrong_kind", "message": "dir", "actual": "directory"})
        );
    }

    #[test]
    fn fs_reply_parse_ok_and_error_shapes() {
        let ok = parse_fs_reply(&json!({"type": "fs", "req": 7, "ok": true, "result": null})).expect("null result parses");
        assert_eq!(ok.req, 7);
        assert!(ok.ok);
        assert_eq!(ok.result, Some(Value::Null));
        assert_eq!(ok.error, None);

        let stat = parse_fs_reply(&json!({"type": "fs", "req": 2, "ok": true, "result": {"type": "file", "size": 1, "mtimeMs": 3}}))
            .expect("stat result parses");
        assert_eq!(stat.req, 2);

        let err = parse_fs_reply(&json!({"type": "fs", "req": 3, "ok": false, "error": {"kind": "not_found", "message": "no"}}))
            .expect("error parses");
        assert!(!err.ok);
        assert_eq!(err.error, Some(FsError::NotFound { message: "no".to_owned() }));
    }

    #[test]
    fn fs_reply_parse_tolerates_non_fs_and_malformed() {
        // Unknown/other types are not fs replies: the caller drops or
        // echoes them per type (never a decode panic).
        for value in [
            json!({"type": "ping"}),
            json!({"type": "started", "id": "p1", "pid": 1}),
            json!({"type": "update", "req": 1, "ok": true}),
            json!({"type": "fs", "ok": true, "result": null}),            // no req
            json!({"type": "fs", "req": -1, "ok": true, "result": null}), // negative req
            json!({"type": "fs", "req": 1}),                              // no ok
            json!({"type": "fs", "req": 1, "ok": true}),                  // no result
            json!({"type": "fs", "req": 1, "ok": false}),                 // no error
            json!({"type": "fs", "req": 1, "ok": false, "error": {"kind": "nope", "message": "x"}}),
            json!({"req": 1, "ok": true, "result": null}), // no type
            Value::Null,
            json!([1, 2, 3]),
        ] {
            assert_eq!(parse_fs_reply(&value), None, "must not parse as fs reply: {value}");
        }
    }

    #[test]
    fn file_call_wire_shapes_exact() {
        assert_eq!(FileCall::Stat { path: "/a".into() }.call_name(), "stat");
        assert_eq!(
            FileCall::Stat { path: "/a".into() }.to_wire(1),
            json!({"type": "fs", "req": 1, "call": "stat", "path": "/a"})
        );
        assert_eq!(
            FileCall::List { path: "/d".into() }.to_wire(2),
            json!({"type": "fs", "req": 2, "call": "list", "path": "/d"})
        );
        assert_eq!(
            FileCall::Remove { path: "/a".into() }.to_wire(3),
            json!({"type": "fs", "req": 3, "call": "remove", "path": "/a"})
        );
        assert_eq!(
            FileCall::Mkdir { path: "/a".into() }.to_wire(4),
            json!({"type": "fs", "req": 4, "call": "mkdir", "path": "/a"})
        );
        // Range omitted when None, present when Some (wire.ts optional).
        assert_eq!(
            FileCall::Read {
                path: "/a".into(),
                range: None
            }
            .to_wire(5),
            json!({"type": "fs", "req": 5, "call": "read", "path": "/a"})
        );
        assert_eq!(
            FileCall::Read {
                path: "/a".into(),
                range: Some(ReadRange { offset: 2, length: 3 })
            }
            .to_wire(6),
            json!({"type": "fs", "req": 6, "call": "read", "path": "/a", "range": {"offset": 2, "length": 3}})
        );
        // Bytes are standard base64 (b"hi" -> "aGk=").
        assert_eq!(
            FileCall::Write {
                path: "/a".into(),
                bytes: b"hi".to_vec()
            }
            .to_wire(7),
            json!({"type": "fs", "req": 7, "call": "write", "path": "/a", "bytes": "aGk="})
        );
        assert_eq!(
            FileCall::Append {
                path: "/a".into(),
                bytes: Vec::new()
            }
            .to_wire(8),
            json!({"type": "fs", "req": 8, "call": "append", "path": "/a", "bytes": ""})
        );
        assert_eq!(
            FileCall::Move {
                from: "/a".into(),
                to: "/b".into()
            }
            .to_wire(9),
            json!({"type": "fs", "req": 9, "call": "move", "from": "/a", "to": "/b"})
        );
    }

    #[test]
    fn file_call_path_and_refusal_matrix() {
        assert_eq!(
            FileCall::Move {
                from: "/a".into(),
                to: "/b".into()
            }
            .path(),
            "/a"
        );
        assert_eq!(
            FileCall::Write {
                path: "/a".into(),
                bytes: Vec::new()
            }
            .path(),
            "/a"
        );
        // allowsRefusal (driver.ts:310-313), pinned per call x kind.
        let cases: &[(FileCall, bool, bool)] = &[
            (FileCall::Stat { path: "/a".into() }, true, false),
            (
                FileCall::Move {
                    from: "/a".into(),
                    to: "/b".into(),
                },
                true,
                false,
            ),
            (FileCall::List { path: "/a".into() }, true, true),
            (
                FileCall::Read {
                    path: "/a".into(),
                    range: None,
                },
                true,
                true,
            ),
            (
                FileCall::Write {
                    path: "/a".into(),
                    bytes: Vec::new(),
                },
                false,
                false,
            ),
            (
                FileCall::Append {
                    path: "/a".into(),
                    bytes: Vec::new(),
                },
                false,
                false,
            ),
            (FileCall::Remove { path: "/a".into() }, false, false),
            (FileCall::Mkdir { path: "/a".into() }, false, false),
        ];
        for (call, not_found, wrong_kind) in cases {
            assert_eq!(call.allows_refusal("not_found"), *not_found, "{call:?} not_found");
            assert_eq!(call.allows_refusal("wrong_kind"), *wrong_kind, "{call:?} wrong_kind");
            assert!(!call.allows_refusal("failed"), "{call:?} failed never a refusal");
        }
    }

    #[test]
    fn read_range_validity_safe_int() {
        assert!(ReadRange { offset: 0, length: 0 }.is_valid());
        assert!(
            ReadRange {
                offset: (1u64 << 53) - 1,
                length: (1u64 << 53) - 1
            }
            .is_valid()
        );
        assert!(
            !ReadRange {
                offset: 1u64 << 53,
                length: 0
            }
            .is_valid()
        );
        assert!(
            !ReadRange {
                offset: 0,
                length: u64::MAX
            }
            .is_valid()
        );
    }

    #[test]
    fn update_request_wire_shape() {
        assert_eq!(
            update_request(4, "0.3.0", Some("drain")),
            json!({"type": "update", "req": 4, "version": "0.3.0", "mode": "drain"})
        );
        assert_eq!(
            update_request(4, "0.3.0", None),
            json!({"type": "update", "req": 4, "version": "0.3.0"})
        );
    }

    #[test]
    fn peer_call_wire_shapes_exact_all_eight() {
        let cases: Vec<(PeerCall, Value)> = vec![
            (
                PeerCall::Accept {
                    link: "l1".into(),
                    key: "k-other".into(),
                },
                json!({"type": "peer-accept", "req": 1, "link": "l1", "key": "k-other"}),
            ),
            (
                PeerCall::Connect {
                    link: "l1".into(),
                    key: "k-other".into(),
                },
                json!({"type": "peer-connect", "req": 2, "link": "l1", "key": "k-other"}),
            ),
            (
                PeerCall::Receive {
                    link: "l1".into(),
                    token: "tok".into(),
                    path: "/dst".into(),
                },
                json!({"type": "peer-receive", "req": 3, "link": "l1", "token": "tok", "path": "/dst"}),
            ),
            (
                PeerCall::Send {
                    link: "l1".into(),
                    token: "tok".into(),
                    path: "/src".into(),
                },
                json!({"type": "peer-send", "req": 4, "link": "l1", "token": "tok", "path": "/src"}),
            ),
            (
                PeerCall::Allow {
                    link: "l1".into(),
                    token: "tok".into(),
                    port: 8080,
                },
                json!({"type": "peer-allow", "req": 5, "link": "l1", "token": "tok", "port": 8080}),
            ),
            (
                PeerCall::Forward {
                    link: "l1".into(),
                    token: "tok".into(),
                    port: 9090,
                },
                json!({"type": "peer-forward", "req": 6, "link": "l1", "token": "tok", "port": 9090}),
            ),
            (
                PeerCall::Revoke { token: "tok".into() },
                json!({"type": "peer-revoke", "req": 7, "token": "tok"}),
            ),
            (
                PeerCall::Close { link: "l1".into() },
                json!({"type": "peer-close", "req": 8, "link": "l1"}),
            ),
        ];
        for (call, wire) in &cases {
            let req = wire.get("req").and_then(Value::as_u64).expect("req");
            assert_eq!(call.to_wire(req), *wire, "{call:?} to_wire");
            assert_eq!(peer_request(call, req), *wire, "{call:?} peer_request");
            assert_eq!(call.call_name(), wire.get("type").and_then(Value::as_str).expect("type"));
            assert!(call.is_valid(), "{call:?} valid");
        }
        assert_eq!(
            PeerCall::Accept {
                link: "l1".into(),
                key: "k".into()
            }
            .link(),
            Some("l1")
        );
        assert_eq!(PeerCall::Revoke { token: "t".into() }.link(), None, "revoke carries no link");
        assert_eq!(PeerCall::Close { link: "l1".into() }.link(), Some("l1"));
        // Port bounds (wire.ts:109): u16 caps the top; 0 is invalid.
        assert!(is_valid_port(1) && is_valid_port(65_535) && !is_valid_port(0));
        assert!(
            !PeerCall::Allow {
                link: "l1".into(),
                token: "t".into(),
                port: 0
            }
            .is_valid()
        );
        assert!(
            !PeerCall::Forward {
                link: "l1".into(),
                token: "t".into(),
                port: 0
            }
            .is_valid()
        );
    }

    #[test]
    fn peer_reply_and_closed_parse_ok_err_and_malformed() {
        assert_eq!(
            parse_peer_reply(&json!({"type": "peer", "req": 7, "ok": true})),
            Some(PeerReply {
                req: 7,
                ok: true,
                message: None
            })
        );
        // ok:true tolerates absent/null message (upstream variant has none).
        assert_eq!(
            parse_peer_reply(&json!({"type": "peer", "req": 7, "ok": true, "message": null})),
            Some(PeerReply {
                req: 7,
                ok: true,
                message: None
            })
        );
        assert_eq!(
            parse_peer_reply(&json!({"type": "peer", "req": 8, "ok": false, "message": "no such file"})),
            Some(PeerReply {
                req: 8,
                ok: false,
                message: Some("no such file".into())
            })
        );
        for value in [
            json!({"type": "peer", "req": 8, "ok": false}),               // failure without message
            json!({"type": "peer", "req": 8, "ok": false, "message": 3}), // message wrong type
            json!({"type": "peer", "req": 8, "ok": true, "message": 3}),  // ok message wrong type
            json!({"type": "peer", "ok": true}),                          // no req
            json!({"type": "peer", "req": -1, "ok": true}),               // negative req
            json!({"type": "peer", "req": 1}),                            // no ok
            json!({"type": "peer-closed", "link": "l1"}),                 // unsolicited, not a reply
            json!({"type": "fs", "req": 1, "ok": true, "result": null}),  // fs reply, not peer
            json!({"req": 1, "ok": true}),                                // no type
            Value::Null,
            json!([1, 2]),
        ] {
            assert_eq!(parse_peer_reply(&value), None, "must not parse as peer reply: {value}");
        }
        assert_eq!(
            parse_peer_closed(&json!({"type": "peer-closed", "link": "l1"})),
            Some(PeerClosed { link: "l1".into() })
        );
        for value in [
            json!({"type": "peer-closed"}),            // no link
            json!({"type": "peer-closed", "link": 7}), // link wrong type
            json!({"type": "peer-closed", "link": null}),
            json!({"type": "peer", "req": 1, "ok": true}), // reply, not closed
            json!({"link": "l1"}),                         // no type
            Value::Null,
        ] {
            assert_eq!(parse_peer_closed(&value), None, "must not parse as peer-closed: {value}");
        }
    }

    #[test]
    fn message_type_tag_extraction() {
        assert_eq!(message_type(&json!({"type": "fs"})), Some("fs"));
        assert_eq!(message_type(&json!({"type": "ping"})), Some("ping"));
        assert_eq!(message_type(&json!({})), None);
        assert_eq!(message_type(&json!({"type": 3})), None);
        assert_eq!(message_type(&Value::Null), None);
    }

    #[test]
    fn max_message_matches_frames_constant() {
        assert_eq!(MAX_MESSAGE, 160 * 1024 * 1024);
    }

    #[test]
    fn signal_failrequest_outstream_serde_exact() {
        for (signal, wire) in [
            (Signal::Sigterm, "SIGTERM"),
            (Signal::Sigkill, "SIGKILL"),
            (Signal::Sigint, "SIGINT"),
        ] {
            assert_eq!(signal.as_str(), wire);
            assert_eq!(serde_json::to_value(signal).expect("encodes"), json!(wire));
            assert_eq!(serde_json::from_value::<Signal>(json!(wire)).expect("parses"), signal);
        }
        assert!(serde_json::from_value::<Signal>(json!("TERM")).is_err());
        for (request, wire) in [
            (FailRequest::Start, "start"),
            (FailRequest::Attach, "attach"),
            (FailRequest::Kill, "kill"),
        ] {
            assert_eq!(request.as_str(), wire);
            assert_eq!(serde_json::to_value(request).expect("encodes"), json!(wire));
            assert_eq!(serde_json::from_value::<FailRequest>(json!(wire)).expect("parses"), request);
        }
        assert!(serde_json::from_value::<FailRequest>(json!("stop")).is_err());
        for (stream, wire) in [(OutStream::Stdout, "stdout"), (OutStream::Stderr, "stderr")] {
            assert_eq!(stream.as_str(), wire);
            assert_eq!(serde_json::to_value(stream).expect("encodes"), json!(wire));
            assert_eq!(serde_json::from_value::<OutStream>(json!(wire)).expect("parses"), stream);
        }
        assert!(serde_json::from_value::<OutStream>(json!("all")).is_err());
    }

    #[test]
    fn process_reply_parse_all_variants() {
        assert_eq!(
            parse_process_reply(&json!({"type": "started", "id": "p1", "pid": 4242})),
            Some(ProcessMsg::Started {
                id: "p1".into(),
                pid: 4242
            })
        );
        assert_eq!(
            parse_process_reply(&json!({"type": "failed", "id": "p1", "request": "attach", "message": "gone"})),
            Some(ProcessMsg::Failed {
                id: "p1".into(),
                request: FailRequest::Attach,
                message: "gone".into()
            })
        );
        // b"hi" -> "aGk=" standard base64.
        assert_eq!(
            parse_process_reply(&json!({"type": "output", "id": "p1", "offset": 3, "stream": "stderr", "data": "aGk="})),
            Some(ProcessMsg::Output {
                id: "p1".into(),
                offset: 3,
                stream: OutStream::Stderr,
                data: b"hi".to_vec()
            })
        );
        assert_eq!(
            parse_process_reply(&json!({"type": "stdin", "id": "p1", "req": 9, "ok": true})),
            Some(ProcessMsg::StdinReply {
                id: "p1".into(),
                req: 9,
                ok: true,
                message: None
            })
        );
        assert_eq!(
            parse_process_reply(&json!({"type": "stdin", "id": "p1", "req": 9, "ok": false, "message": "Broken pipe"})),
            Some(ProcessMsg::StdinReply {
                id: "p1".into(),
                req: 9,
                ok: false,
                message: Some("Broken pipe".into())
            })
        );
        assert_eq!(
            parse_process_reply(&json!({"type": "exit", "id": "p1", "bytes": 42, "code": 3})),
            Some(ProcessMsg::ExitCode {
                id: "p1".into(),
                bytes: 42,
                code: 3,
                lines: None,
                output_error: None
            })
        );
        assert_eq!(
            parse_process_reply(
                &json!({"type": "exit", "id": "p1", "bytes": 42, "code": null, "signal": "SIGTERM", "lines": 7, "outputError": "disk"})
            ),
            Some(ProcessMsg::ExitSignal {
                id: "p1".into(),
                bytes: 42,
                signal: "SIGTERM".into(),
                lines: Some(7),
                output_error: Some("disk".into())
            })
        );
    }

    #[test]
    fn process_reply_parse_rejects_malformed() {
        for value in [
            json!({"type": "started", "id": "p1"}),            // no pid
            json!({"type": "started", "pid": 1}),              // no id
            json!({"type": "started", "id": "p1", "pid": -1}), // negative pid
            json!({"type": "failed", "id": "p1", "request": "stop", "message": "x"}),
            json!({"type": "failed", "id": "p1", "request": "start"}), // no message
            json!({"type": "output", "id": "p1", "offset": 0, "stream": "all", "data": ""}),
            json!({"type": "output", "id": "p1", "offset": 0, "stream": "stdout", "data": "!!!"}), // bad base64
            json!({"type": "output", "id": "p1", "offset": 0, "stream": "stdout"}),                // no data
            json!({"type": "stdin", "id": "p1", "req": 1, "ok": false}),                           // failure without message
            json!({"type": "stdin", "id": "p1", "ok": true}),                                      // no req
            json!({"type": "stdin", "id": "p1", "req": 1}),                                        // no ok
            json!({"type": "exit", "id": "p1", "bytes": 1}),                                       // neither code nor signal
            json!({"type": "exit", "id": "p1", "bytes": 1, "code": null}),                         // code:null without signal
            json!({"type": "exit", "id": "p1", "bytes": 1, "signal": "SIGTERM"}),                  // signal without code key
            json!({"type": "exit", "id": "p1", "bytes": 1, "code": 0, "signal": "SIGTERM"}),       // both code and signal
            json!({"type": "exit", "id": "p1", "bytes": 1, "code": 0, "signal": null}),            // signal key on code variant
            json!({"type": "exit", "id": "p1", "bytes": 1, "code": "0"}),                          // code wrong type
            json!({"type": "exit", "id": "p1", "bytes": 1, "code": 1.5}),                          // code not an int
            json!({"type": "exit", "id": "p1", "bytes": 1, "code": null, "signal": 9}),            // signal wrong type
            json!({"type": "exit", "id": "p1", "bytes": 1, "code": 0, "lines": null}),             // optionalKey present null
            json!({"type": "exit", "id": "p1", "bytes": 1, "code": 0, "outputError": null}),       // optionalKey present null
            json!({"type": "exit", "id": "p1", "code": 0}),                                        // no bytes
            json!({"type": "exit", "id": "p1", "bytes": 1, "code": 0, "lines": "many"}),
            json!({"type": "exit", "id": "p1", "bytes": 1, "code": 0, "lines": -1}),
            json!({"type": "fs", "req": 1, "ok": true, "result": null}), // RPC reply, not process
            json!({"type": "ping"}),
            json!({"id": "p1", "pid": 1}), // no type
            Value::Null,
        ] {
            assert_eq!(parse_process_reply(&value), None, "must not parse: {value}");
        }
    }

    #[test]
    fn spawn_builders_wire_shapes_exact() {
        let spec = SpawnSpec {
            argv: vec!["/bin/echo".into(), "hi".into()],
            cwd: "/work".into(),
            env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
            stdin: true,
            output_file: None,
        };
        assert_eq!(
            start_request("p1", &spec),
            json!({"type": "start", "id": "p1", "argv": ["/bin/echo", "hi"], "cwd": "/work", "env": {"A": "1"}, "stdin": true}),
            "outputFile omitted when None"
        );
        let with_file = SpawnSpec {
            output_file: Some("/out.log".into()),
            ..spec.clone()
        };
        assert_eq!(
            start_request("p1", &with_file),
            json!({"type": "start", "id": "p1", "argv": ["/bin/echo", "hi"], "cwd": "/work", "env": {"A": "1"}, "stdin": true, "outputFile": "/out.log"})
        );
        assert_eq!(
            stdin_request("p1", 7, Some(b"hi")),
            json!({"type": "stdin", "id": "p1", "req": 7, "data": "aGk="})
        );
        assert_eq!(
            stdin_request("p1", 8, None),
            json!({"type": "stdin", "id": "p1", "req": 8, "data": null}),
            "null data is EOF"
        );
        assert_eq!(attach_request("p1", 12), json!({"type": "attach", "id": "p1", "from": 12}));
        assert_eq!(
            kill_request("p1", Signal::Sigkill),
            json!({"type": "kill", "id": "p1", "signal": "SIGKILL"})
        );
        assert_eq!(release_request("p1"), json!({"type": "release", "id": "p1"}));
        assert_eq!(STDIN_CHUNK, 64 * 1024);
    }

    #[test]
    fn spawn_options_modes_validation_and_spec_mapping() {
        // StdinMode wire truth: only Pipe/Source are piped (driver.ts:720);
        // endOnDone defaults true for shorthands (:716-719).
        assert!(!StdinMode::Ignore.piped() && StdinMode::Ignore.end_on_done());
        assert!(StdinMode::Pipe.piped() && StdinMode::Pipe.end_on_done());
        assert!(StdinMode::Source { end_on_done: true }.piped());
        assert!(StdinMode::Source { end_on_done: true }.end_on_done());
        assert!(!StdinMode::Source { end_on_done: false }.end_on_done());
        assert_eq!(StdinMode::default(), StdinMode::Ignore);

        let base = SpawnOptions {
            argv: vec!["/bin/echo".into()],
            cwd: "/work".into(),
            env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
            stdin: StdinMode::Ignore,
            kill_signal: Signal::Sigterm,
            force_kill_after: None,
            output_file: None,
        };
        // Valid combos map to the exact legacy spec/start frame.
        for (stdin, wire_stdin) in [
            (StdinMode::Ignore, false),
            (StdinMode::Pipe, true),
            (StdinMode::Source { end_on_done: true }, true),
            (StdinMode::Source { end_on_done: false }, true),
        ] {
            let options = SpawnOptions { stdin, ..base.clone() };
            assert_eq!(options.validate(), Ok(()), "{stdin:?} without outputFile validates");
            let spec = options.to_spec();
            assert_eq!(spec.stdin, wire_stdin, "{stdin:?} to_spec stdin");
            assert_eq!(
                start_request("p1", &spec),
                json!({"type": "start", "id": "p1", "argv": ["/bin/echo"], "cwd": "/work", "env": {"A": "1"}, "stdin": wire_stdin}),
                "{stdin:?} start frame"
            );
        }
        // outputFile + Ignore is the spawnToFile shape: valid, stdin false.
        let file_options = SpawnOptions {
            output_file: Some("/out.log".into()),
            ..base.clone()
        };
        assert_eq!(file_options.validate(), Ok(()));
        assert_eq!(
            start_request("p1", &file_options.to_spec()),
            json!({"type": "start", "id": "p1", "argv": ["/bin/echo"], "cwd": "/work", "env": {"A": "1"}, "stdin": false, "outputFile": "/out.log"})
        );
        // Unsupported combo: piped stdin with outputFile (driver.ts:859
        // forces stdin:false for outputFile runs) -> upstream phrase.
        for stdin in [
            StdinMode::Pipe,
            StdinMode::Source { end_on_done: true },
            StdinMode::Source { end_on_done: false },
        ] {
            let options = SpawnOptions {
                stdin,
                output_file: Some("/out.log".into()),
                ..base.clone()
            };
            assert_eq!(options.validate(), Err("stdin is"), "{stdin:?} + outputFile rejected");
        }
        // Empty cwd passes through upstream (audit A5): no rejection.
        assert_eq!(
            SpawnOptions {
                cwd: String::new(),
                ..base.clone()
            }
            .validate(),
            Ok(())
        );
        // From<SpawnSpec>: bool shorthand -> Pipe/Ignore, SIGTERM, no escalation.
        let spec = SpawnSpec {
            argv: vec!["/bin/cat".into()],
            cwd: "/w".into(),
            env: BTreeMap::new(),
            stdin: true,
            output_file: Some("/o".into()),
        };
        let from_owned = SpawnOptions::from(spec.clone());
        let from_ref = SpawnOptions::from(&spec);
        assert_eq!(from_owned, from_ref);
        assert_eq!(from_ref.stdin, StdinMode::Pipe);
        assert_eq!(from_ref.kill_signal, Signal::Sigterm);
        assert_eq!(from_ref.force_kill_after, None);
        // Round-trip through to_spec preserves the legacy shape exactly.
        assert_eq!(from_ref.to_spec(), spec);
        let quiet = SpawnOptions::from(SpawnSpec {
            stdin: false,
            ..spec.clone()
        });
        assert_eq!(quiet.stdin, StdinMode::Ignore);
    }

    #[test]
    fn listed_process_parse_and_serde() {
        let running = json!({"id": "p1", "pid": 9, "bytes": 12, "state": "running"});
        let parsed = parse_listed_process(&running).expect("running parses");
        assert_eq!(
            parsed,
            ListedProcess::Running {
                id: "p1".into(),
                pid: 9,
                bytes: 12
            }
        );
        assert_eq!(parsed.id(), "p1");
        assert_eq!(parsed.pid(), 9);
        assert_eq!(parsed.bytes(), 12);
        assert_eq!(parsed.state(), "running");
        assert!(parsed.is_running());
        assert_eq!(parsed.code(), None);
        assert_eq!(parsed.signal(), None);
        let exited_code = json!({"id": "p2", "pid": 10, "bytes": 3, "state": "exited", "code": -2});
        let parsed_code = parse_listed_process(&exited_code).expect("exited-code parses");
        assert_eq!(
            parsed_code,
            ListedProcess::ExitedCode {
                id: "p2".into(),
                pid: 10,
                bytes: 3,
                code: -2
            }
        );
        assert_eq!(parsed_code.state(), "exited");
        assert!(!parsed_code.is_running());
        assert_eq!(parsed_code.code(), Some(-2));
        assert_eq!(parsed_code.signal(), None);
        let exited_signal = json!({"id": "p3", "pid": 11, "bytes": 4, "state": "exited", "code": null, "signal": "SIGINT"});
        let parsed_signal = parse_listed_process(&exited_signal).expect("exited-signal parses");
        assert_eq!(
            parsed_signal,
            ListedProcess::ExitedSignal {
                id: "p3".into(),
                pid: 11,
                bytes: 4,
                signal: "SIGINT".into()
            }
        );
        assert_eq!(parsed_signal.signal(), Some("SIGINT"));
        assert_eq!(parsed_signal.code(), None);
        // Serde agrees both ways and round-trips the exact wire shapes.
        for (value, expected) in [
            (running.clone(), parsed.clone()),
            (exited_code.clone(), parsed_code.clone()),
            (exited_signal.clone(), parsed_signal.clone()),
        ] {
            let via_serde: ListedProcess = serde_json::from_value(value.clone()).expect("serde parses");
            assert_eq!(via_serde, expected);
            assert_eq!(serde_json::to_value(&expected).expect("serde encodes"), value);
        }
        for value in [
            json!({"pid": 9, "bytes": 12, "state": "running"}),   // no id
            json!({"id": "p1", "bytes": 12, "state": "running"}), // no pid
            json!({"id": "p1", "pid": 9, "state": "running"}),    // no bytes
            json!({"id": "p1", "pid": 9, "bytes": 12}),           // no state
            json!({"id": "p1", "pid": -1, "bytes": 12, "state": "running"}),
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "running", "code": "x"}),
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "running", "code": 0}), // running carries no code
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "running", "code": null}),
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "running", "signal": "SIGTERM"}),
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "exited"}), // exited without code
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "exited", "signal": "SIGTERM"}), // no code key
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "exited", "code": "0"}),
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "exited", "code": null}), // signal missing
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "exited", "code": null, "signal": 9}),
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "exited", "code": 0, "signal": "SIGTERM"}), // both
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "exited", "code": 0, "signal": null}),
            json!({"id": "p1", "pid": 9, "bytes": 12, "state": "done", "code": 0}), // unknown state
            json!({"id": "p1", "pid": "nope", "bytes": 12, "state": "running"}),
            Value::Null,
            json!(42),
        ] {
            assert_eq!(parse_listed_process(&value), None, "must not parse: {value}");
            assert!(
                serde_json::from_value::<ListedProcess>(value.clone()).is_err(),
                "serde must reject: {value}"
            );
        }
    }
}
