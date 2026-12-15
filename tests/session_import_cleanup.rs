//! Black-box regression tests for failed `/api/experimental/session/import`
//! cleanup: externalize_import_messages stores blobs/blob_refs before storage
//! validation, so every rejected import must roll back only its own newly
//! created side effects while leaving existing session/message/blob data
//! intact.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const HOST: &str = "127.0.0.1";

/// One spawned server per test; sequential because each uses temp dirs and a
/// free port but keeps resource use predictable.
static SERIAL: Mutex<()> = Mutex::new(());

struct Server {
    child: Child,
    port: u16,
    directory: PathBuf,
    db_path: PathBuf,
    _serial: MutexGuard<'static, ()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", self.db_path.display(), suffix));
        }
        let _ = std::fs::remove_file(format!("{}.space.json", self.db_path.display()));
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn free_port() -> u16 {
    let listener = TcpListener::bind((HOST, 0)).expect("bind ephemeral port");
    listener.local_addr().expect("ephemeral addr").port()
}

impl Server {
    fn start(prefix: &str) -> Self {
        let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
        let suffix = unique_suffix();
        let directory = std::env::temp_dir().join(format!("opencode-rust-import-cleanup-{prefix}-{suffix}"));
        std::fs::create_dir_all(&directory).expect("create temp directory");
        std::fs::write(directory.join("opencode.json"), r#"{"experimental":{"media_blob":true}}"#).expect("write opencode.json");
        let db_path = std::env::temp_dir().join(format!("opencode-rust-import-cleanup-{prefix}-{suffix}.db"));
        let port = free_port();
        let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
            .env("OPENCODE_RUST_PORT", port.to_string())
            .env("OPENCODE_RUST_HOST", HOST)
            .env("OPENCODE_RUST_DB", &db_path)
            .env("OPENCODE_RUST_DIRECTORY", &directory)
            .env("OPENCODE_RUST_MEDIA_BLOB", "1")
            .env_remove("OPENCODE_RUST_PASSWORD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn opencode-rust binary");
        let mut server = Self {
            child,
            port,
            directory,
            db_path,
            _serial: serial,
        };
        server.wait_until_ready();
        server
    }

    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early with {status}"),
                Ok(None) => {}
                Err(err) => panic!("failed to poll opencode-rust child process: {err}"),
            }
            if let Ok((status, _)) = try_request(self.port, "GET", "/api/info", None)
                && status == 200
            {
                return;
            }
            assert!(Instant::now() < deadline, "opencode-rust did not answer GET /api/info within 10s");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let payload = body.map(|value| serde_json::to_vec(value).expect("serialize request body"));
        let (status, raw) =
            try_request(self.port, method, path, payload.as_deref()).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"));
        let json = if raw.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw)
                .unwrap_or_else(|err| panic!("{method} {path} returned non-JSON ({err}): {:?}", String::from_utf8_lossy(&raw)))
        };
        (status, json)
    }

    fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        self.request("POST", path, Some(body))
    }

    fn get(&self, path: &str) -> (u16, Value) {
        self.request("GET", path, None)
    }
}

fn try_request(port: u16, method: &str, path: &str, body: Option<&[u8]>) -> std::io::Result<(u16, Vec<u8>)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let payload = body.unwrap_or(&[]);
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes())?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }

    let raw = read_response(&mut stream)?;
    parse_response(&raw)
}

fn read_response(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        if response_complete(&raw) {
            break;
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => {
                break;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(raw)
}

fn find_header_end(raw: &[u8]) -> Option<(usize, usize)> {
    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some((pos, 4));
    }
    raw.windows(2).position(|w| w == b"\n\n").map(|pos| (pos, 2))
}

fn header_value(headers: &str, name: &str) -> Option<String> {
    headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
    })
}

fn is_chunked(headers: &str) -> bool {
    header_value(headers, "transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
}

fn content_length(headers: &str) -> Option<usize> {
    header_value(headers, "content-length")?.parse().ok()
}

fn response_complete(raw: &[u8]) -> bool {
    let Some((header_end, sep_len)) = find_header_end(raw) else {
        return false;
    };
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let body = &raw[header_end + sep_len..];
    if is_chunked(&headers) {
        return decode_chunked(body).is_some();
    }
    match content_length(&headers) {
        Some(len) => body.len() >= len,
        None => headers.starts_with("HTTP/1.1 204") || headers.starts_with("HTTP/1.1 304"),
    }
}

fn parse_response(raw: &[u8]) -> std::io::Result<(u16, Vec<u8>)> {
    let invalid = || std::io::Error::new(ErrorKind::InvalidData, "malformed HTTP response");
    let (header_end, sep_len) = find_header_end(raw).ok_or_else(invalid)?;
    let headers_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let status: u16 = headers_text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|token| token.parse().ok())
        .ok_or_else(invalid)?;
    let body = &raw[header_end + sep_len..];
    let decoded: Vec<u8> = if is_chunked(&headers_text) {
        decode_chunked(body).unwrap_or_else(|| body.to_vec())
    } else if let Some(len) = content_length(&headers_text) {
        body[..body.len().min(len)].to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, decoded))
}

fn decode_chunked(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = body[pos..].iter().position(|&b| b == b'\n')? + pos;
        let line = String::from_utf8_lossy(&body[pos..line_end]);
        let size_str = line.trim().split(';').next()?.trim();
        let size = usize::from_str_radix(size_str, 16).ok()?;
        pos = line_end + 1;
        if size == 0 {
            return Some(out);
        }
        let end = pos.checked_add(size)?;
        if body.len() < end {
            return None;
        }
        out.extend_from_slice(&body[pos..end]);
        pos = end;
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn create_template(server: &Server) -> Value {
    let (status, body) = server.post("/api/session", &json!({"title": "Template"}));
    assert_eq!(status, 200, "create template session failed: {body}");
    body["data"].clone()
}

fn import_info(template: &Value, id: &str, parent: Option<&str>) -> Value {
    let mut info = template.clone();
    let obj = info.as_object_mut().expect("template info object");
    obj.insert("id".to_string(), json!(id));
    obj.insert("title".to_string(), json!(format!("Import {id}")));
    match parent {
        Some(parent) => {
            obj.insert("parentID".to_string(), json!(parent));
        }
        None => {
            obj.remove("parentID");
        }
    }
    info
}

fn inline_user_message(id: &str, base64_data: &str) -> Value {
    json!({
        "id": id,
        "type": "user",
        "text": "Inline media",
        "time": {"created": 1},
        "files": [{"data": base64_data, "mime": "text/plain"}]
    })
}

fn inline_tool_message(id: &str, base64_data: &str) -> Value {
    json!({
        "id": id,
        "type": "assistant",
        "agent": "build",
        "model": {"providerID": "test", "id": "test"},
        "content": [{
            "type": "tool",
            "id": format!("call_{id}"),
            "name": "read",
            "state": {
                "status": "completed",
                "input": {},
                "content": [{
                    "uri": format!("data:text/plain;base64,{base64_data}"),
                    "mime": "text/plain"
                }]
            }
        }],
        "finish": "stop",
        "time": {"created": 2, "completed": 3}
    })
}

fn post_import(server: &Server, info: &Value, messages: Vec<Value>) -> (u16, Value) {
    server.post("/api/experimental/session/import", &json!({"info": info, "messages": messages}))
}

#[derive(Debug, PartialEq, Eq)]
struct DbSnapshot {
    sessions: Vec<String>,
    messages: Vec<String>,
    blobs: Vec<String>,
    blob_refs: Vec<String>,
    blob_catalog: Vec<String>,
}

fn dump_table(conn: &Connection, table: &str) -> Vec<String> {
    let sql = format!("SELECT * FROM {table} ORDER BY rowid");
    let mut stmt = conn.prepare(&sql).unwrap_or_else(|err| panic!("prepare dump {table}: {err}"));
    let columns = stmt.column_count();
    let mut rows = stmt.query([]).unwrap_or_else(|err| panic!("query dump {table}: {err}"));
    let mut out = Vec::new();
    while let Some(row) = rows.next().unwrap_or_else(|err| panic!("row dump {table}: {err}")) {
        let mut fields = Vec::with_capacity(columns);
        for index in 0..columns {
            let value: SqlValue = row.get(index).unwrap_or_else(|err| panic!("column {index} dump {table}: {err}"));
            fields.push(format!("{value:?}"));
        }
        out.push(fields.join("|"));
    }
    out
}

fn snapshot(db_path: &Path) -> DbSnapshot {
    let conn = Connection::open(db_path).expect("open db for snapshot");
    conn.busy_timeout(Duration::from_secs(5)).expect("busy timeout");
    DbSnapshot {
        sessions: dump_table(&conn, "sessions"),
        messages: dump_table(&conn, "messages"),
        blobs: dump_table(&conn, "blobs"),
        blob_refs: dump_table(&conn, "blob_refs"),
        blob_catalog: dump_table(&conn, "blob_catalog"),
    }
}

#[test]
fn session_import_success_keeps_externalized_blobs_and_refs() {
    let server = Server::start("ok");
    let template = create_template(&server);
    let id = "ses_import_ok";
    let (status, body) = post_import(
        &server,
        &import_info(&template, id, None),
        vec![
            inline_user_message("msg_ok_file", "aGVsbG8="),
            inline_tool_message("msg_ok_tool", "d29ybGQ="),
        ],
    );
    assert_eq!(status, 200, "successful import body: {body}");
    assert_eq!(body["data"]["id"], json!(id));

    let hello = sha256_hex(b"hello");
    let world = sha256_hex(b"world");
    let conn = Connection::open(&server.db_path).expect("open db");
    let mut stmt = conn
        .prepare("SELECT blob_id, message_id FROM blob_refs WHERE session_id = ?1 ORDER BY message_id")
        .expect("prepare refs query");
    let refs: Vec<(String, String)> = stmt
        .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query refs")
        .collect::<rusqlite::Result<_>>()
        .expect("collect refs");
    assert_eq!(
        refs,
        vec![
            (hello.clone(), "msg_ok_file".to_string()),
            (world.clone(), "msg_ok_tool".to_string()),
        ]
    );

    for (hash, expected) in [(hello, b"hello".as_slice()), (world, b"world".as_slice())] {
        let blob: Option<(Vec<u8>, String)> = conn
            .query_row("SELECT data, mime FROM blobs WHERE hash = ?1", [&hash], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()
            .expect("query blob");
        assert_eq!(blob, Some((expected.to_vec(), "text/plain".to_string())));
    }

    let (status, body) = server.get(&format!("/api/session/{id}"));
    assert_eq!(status, 200, "read imported session body: {body}");
    assert_eq!(body["data"]["id"], json!(id));
}

#[test]
fn session_import_invalid_payload_rolls_back_externalized_side_effects() {
    let server = Server::start("invalid");
    let template = create_template(&server);
    let existing = "ses_existing_invalid";
    let (status, body) = post_import(
        &server,
        &import_info(&template, existing, None),
        vec![inline_user_message("msg_existing_media", "cHJlZXhpc3Rpbmc=")],
    );
    assert_eq!(status, 200, "seed existing session body: {body}");

    let before = snapshot(&server.db_path);
    let bad_id = "ses_bad_invalid";
    let (status, body) = post_import(
        &server,
        &import_info(&template, bad_id, None),
        vec![
            inline_user_message("msg_bad_file", "aGVsbG8="),
            inline_tool_message("msg_bad_tool", "d29ybGQ="),
            json!({"id": "msg_bad_invalid", "type": "assistant"}),
        ],
    );
    assert_eq!(status, 400, "invalid import body: {body}");
    assert_eq!(body["_tag"], json!("InvalidRequestError"));
    assert_eq!(body["kind"], json!("Payload"));
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains(r#"["messages"][2]"#)),
        "invalid message pointer in body: {body}"
    );

    let after = snapshot(&server.db_path);
    assert_eq!(after, before, "failed invalid import must not change session/message/blob/ref rows");
    let (status, body) = server.get(&format!("/api/session/{bad_id}"));
    assert_eq!(status, 404, "rejected import session must not exist: {body}");
}

#[test]
fn session_import_session_conflict_rolls_back_externalized_side_effects() {
    let server = Server::start("conflict");
    let template = create_template(&server);
    let existing = "ses_conflict_existing";
    let (status, body) = post_import(
        &server,
        &import_info(&template, existing, None),
        vec![inline_user_message("msg_conflict_existing", "cHJlZXhpc3Rpbmc=")],
    );
    assert_eq!(status, 200, "seed existing session body: {body}");

    let before = snapshot(&server.db_path);
    // Reuses both the existing session id and its existing message id, but a
    // new inline payload: externalization inserts a new blob + ref triple for
    // a pre-existing message, both of which the conflict rollback must remove
    // without touching the existing message's pre-existing blob/ref.
    let (status, body) = post_import(
        &server,
        &import_info(&template, existing, None),
        vec![inline_user_message("msg_conflict_existing", "bmV3Y29uZmxpY3Q=")],
    );
    assert_eq!(status, 409, "session conflict import body: {body}");
    assert_eq!(body["_tag"], json!("ConflictError"));
    assert_eq!(body["resource"], json!(existing));

    let after = snapshot(&server.db_path);
    assert_eq!(
        after, before,
        "failed conflict import must not change session/message/blob/ref rows"
    );

    let old_hash = sha256_hex(b"preexisting");
    let conn = Connection::open(&server.db_path).expect("open db");
    let refs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM blob_refs WHERE blob_id = ?1 AND session_id = ?2 AND message_id = ?3",
            rusqlite::params![old_hash, existing, "msg_conflict_existing"],
            |row| row.get(0),
        )
        .expect("count existing ref");
    assert_eq!(refs, 1, "pre-existing ref for existing message stays intact");
    let blob: Option<(Vec<u8>, String)> = conn
        .query_row("SELECT data, mime FROM blobs WHERE hash = ?1", [&old_hash], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()
        .expect("query existing blob");
    assert_eq!(
        blob,
        Some((b"preexisting".to_vec(), "text/plain".to_string())),
        "pre-existing blob stays intact"
    );
}

#[test]
fn session_import_message_conflicts_roll_back_externalized_side_effects() {
    let server = Server::start("msgconflict");
    let template = create_template(&server);
    let owner = "ses_msg_owner";
    let (status, body) = post_import(
        &server,
        &import_info(&template, owner, None),
        vec![inline_user_message("msg_shared", "b3duZXI=")],
    );
    assert_eq!(status, 200, "seed owner session body: {body}");

    let before = snapshot(&server.db_path);

    // Existing message id under another session -> MessageConflict.
    let clone_id = "ses_msg_conflict_clone";
    let (status, body) = post_import(
        &server,
        &import_info(&template, clone_id, None),
        vec![
            inline_user_message("msg_shared", "Y2xvbmU="),
            inline_tool_message("msg_clone_tool", "dG9vbGNsb25l"),
        ],
    );
    assert_eq!(status, 409, "existing message conflict body: {body}");
    assert_eq!(body["_tag"], json!("ConflictError"));
    assert_eq!(body["resource"], json!(clone_id));
    assert_eq!(
        snapshot(&server.db_path),
        before,
        "failed existing-message conflict import must not change db rows"
    );

    // Repeated message id inside the same payload -> MessageConflict.
    let dup_id = "ses_dup_message_ids";
    let (status, body) = post_import(
        &server,
        &import_info(&template, dup_id, None),
        vec![
            inline_user_message("msg_repeated", "aGVsbG8="),
            inline_user_message("msg_repeated", "d29ybGQ="),
        ],
    );
    assert_eq!(status, 409, "duplicate payload message conflict body: {body}");
    assert_eq!(body["_tag"], json!("ConflictError"));
    assert_eq!(body["resource"], json!(dup_id));
    assert_eq!(
        snapshot(&server.db_path),
        before,
        "failed duplicate-message import must not change db rows"
    );
}

#[test]
fn session_import_missing_and_self_parent_roll_back_externalized_side_effects() {
    let server = Server::start("parent");
    let template = create_template(&server);
    let before = snapshot(&server.db_path);

    let missing_parent = "ses_parent_missing";
    let child_id = "ses_child_missing_parent";
    let (status, body) = post_import(
        &server,
        &import_info(&template, child_id, Some(missing_parent)),
        vec![inline_user_message("msg_orphan_file", "b3JwaGFu")],
    );
    assert_eq!(status, 404, "missing parent import body: {body}");
    assert_eq!(body["_tag"], json!("SessionNotFoundError"));
    assert_eq!(body["sessionID"], json!(missing_parent));
    assert_eq!(
        snapshot(&server.db_path),
        before,
        "failed missing-parent import must not change db rows"
    );

    let self_id = "ses_self_parent";
    let (status, body) = post_import(
        &server,
        &import_info(&template, self_id, Some(self_id)),
        vec![inline_tool_message("msg_self_parent_tool", "dG9vbHBhcmVudA==")],
    );
    assert_eq!(status, 404, "self parent import body: {body}");
    assert_eq!(body["_tag"], json!("SessionNotFoundError"));
    assert_eq!(body["sessionID"], json!(self_id));
    assert_eq!(
        snapshot(&server.db_path),
        before,
        "failed self-parent import must not change db rows"
    );
}
