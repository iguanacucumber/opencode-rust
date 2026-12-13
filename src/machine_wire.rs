//! Worker-protocol wire types for the files leg (round42 F-leg,
//! `docs/r42-worker-protocol.md` §1.3/§1.5/§4.3).
//!
//! Exact JSON shapes are upstream `packages/core/src/machine/wire.ts`:
//! one `fs` envelope per call (`{type:"fs", req, call, ...}`), answered
//! by `{type:"fs", req, ok:true, result}` / `{type:"fs", req, ok:false,
//! error}`; `Bytes` fields are standard base64 strings (`wire.ts:9-26`).
//! The spawn leg (`start`/`started`/`output`/...) is deliberately not
//! typed here yet; unknown post-hello message types keep the echo
//! stand-in in `tunnel_ws` (see the F-leg report). Correlation is by
//! the embedded `req` (per-machine counter, `machine_driver`), never
//! by message order.

use serde::{Deserialize, Serialize};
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
}
