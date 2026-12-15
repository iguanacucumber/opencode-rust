//! Black-box tests for streamed/large upload handling: chunked blob uploads
//! with incremental SHA-256 + temp cleanup, streamed fs writes with atomic
//! rename/cleanup/limit handling, and bounded session-import bodies.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const HOST: &str = "127.0.0.1";
const BLOB_LIMIT: u64 = 512 * 1024 * 1024;
const DEFAULT_LIMIT: u64 = 2 * 1024 * 1024;
static SERIAL: Mutex<()> = Mutex::new(());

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

struct Server {
    child: Child,
    port: u16,
    directory: PathBuf,
    temp_dir: PathBuf,
    db_path: PathBuf,
    _serial: MutexGuard<'static, ()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(base) = self.db_path.parent() {
            let _ = fs::remove_dir_all(base);
        }
    }
}

impl Server {
    fn start(prefix: &str) -> Self {
        let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
        let base = std::env::temp_dir().join(format!("opencode-rust-upload-stream-{prefix}-{}", unique_suffix()));
        let directory = base.join("work");
        let temp_dir = base.join("tmp");
        fs::create_dir_all(&directory).expect("create work directory");
        fs::create_dir_all(&temp_dir).expect("create temp directory");
        fs::write(directory.join("opencode.json"), r#"{"experimental":{"media_blob":true}}"#).expect("write config");
        let db_path = base.join("db.sqlite");
        let port = free_port();
        let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
            .env("OPENCODE_RUST_PORT", port.to_string())
            .env("OPENCODE_RUST_HOST", HOST)
            .env("OPENCODE_RUST_DB", &db_path)
            .env("OPENCODE_RUST_DIRECTORY", &directory)
            .env("TMPDIR", &temp_dir)
            .env("TMP", &temp_dir)
            .env("TEMP", &temp_dir)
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
            temp_dir,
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
                Err(err) => panic!("failed to poll opencode-rust child: {err}"),
            }
            if let Ok(resp) = try_request(self.port, "GET", "/api/info", None, &[])
                && resp.status == 200
            {
                return;
            }
            assert!(Instant::now() < deadline, "opencode-rust did not answer GET /api/info within 10s");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value.as_str()))
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|err| panic!("response is not JSON ({err}): {:?}", String::from_utf8_lossy(&self.body)))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn connect(port: u16) -> std::io::Result<TcpStream> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    Ok(stream)
}

fn request_headers(method: &str, path: &str, port: u16, headers: &[(&str, &str)], has_body: bool) -> String {
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nConnection: close\r\n");
    let caller_has_ct = headers.iter().any(|(key, _)| key.eq_ignore_ascii_case("content-type"));
    if has_body && !caller_has_ct {
        raw.push_str("Content-Type: application/json\r\n");
    }
    for (key, value) in headers {
        raw.push_str(&format!("{key}: {value}\r\n"));
    }
    raw
}

fn try_request(port: u16, method: &str, path: &str, body: Option<&[u8]>, headers: &[(&str, &str)]) -> std::io::Result<Response> {
    let mut stream = connect(port)?;
    let payload = body.unwrap_or(&[]);
    let mut raw_request = request_headers(method, path, port, headers, body.is_some());
    if body.is_some() {
        raw_request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    raw_request.push_str("\r\n");
    stream.write_all(raw_request.as_bytes())?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    let raw = read_response(&mut stream)?;
    parse_response(&raw)
}

fn request(port: u16, method: &str, path: &str, body: Option<&[u8]>, headers: &[(&str, &str)]) -> Response {
    try_request(port, method, path, body, headers).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn chunked_request(port: u16, method: &str, path: &str, chunks: &[&[u8]], headers: &[(&str, &str)]) -> std::io::Result<Response> {
    let mut stream = connect(port)?;
    let mut raw_request = request_headers(method, path, port, headers, true);
    raw_request.push_str("Transfer-Encoding: chunked\r\n\r\n");
    stream.write_all(raw_request.as_bytes())?;
    let mut write_error: Option<std::io::Error> = None;
    for chunk in chunks {
        if chunk.is_empty() {
            continue;
        }
        let write = (|| -> std::io::Result<()> {
            stream.write_all(format!("{:x}\r\n", chunk.len()).as_bytes())?;
            stream.write_all(chunk)?;
            stream.write_all(b"\r\n")
        })();
        if let Err(error) = write {
            write_error = Some(error);
            break;
        }
    }
    if write_error.is_none() {
        if let Err(error) = stream.write_all(b"0\r\n\r\n") {
            write_error = Some(error);
        }
    }
    let raw = match read_response(&mut stream) {
        Ok(raw) => raw,
        Err(error) => {
            if let Some(write_error) = write_error {
                return Err(write_error);
            }
            return Err(error);
        }
    };
    parse_response(&raw)
}

/// Chunked upload for tests that expect an early 413: the writer runs on a
/// separate thread while the response arrives, then the socket is shutdown so
/// the writer unblocks.
fn chunked_request_expect_early_response(
    port: u16,
    method: &str,
    path: &str,
    chunks: &[&[u8]],
    headers: &[(&str, &str)],
) -> std::io::Result<Response> {
    let stream = connect(port)?;
    let mut writer = stream.try_clone()?;
    let mut raw_request = request_headers(method, path, port, headers, true);
    raw_request.push_str("Transfer-Encoding: chunked\r\n\r\n");
    let owned_chunks: Vec<Vec<u8>> = chunks.iter().map(|chunk| chunk.to_vec()).collect();
    let write_thread = std::thread::spawn(move || {
        if writer.write_all(raw_request.as_bytes()).is_err() {
            return;
        }
        for chunk in owned_chunks {
            if chunk.is_empty() {
                continue;
            }
            if writer.write_all(format!("{:x}\r\n", chunk.len()).as_bytes()).is_err()
                || writer.write_all(&chunk).is_err()
                || writer.write_all(b"\r\n").is_err()
            {
                return;
            }
        }
        let _ = writer.write_all(b"0\r\n\r\n");
        let _ = writer.flush();
    });
    let mut stream = stream;
    let raw = read_response(&mut stream)?;
    let _ = stream.shutdown(Shutdown::Both);
    drop(stream);
    let _ = write_thread.join();
    parse_response(&raw)
}

fn request_declared_length_no_body(port: u16, method: &str, path: &str, declared: u64, headers: &[(&str, &str)]) -> Response {
    let mut stream = connect(port).expect("connect");
    let mut raw = request_headers(method, path, port, headers, true);
    raw.push_str(&format!("Content-Length: {declared}\r\n\r\n"));
    stream.write_all(raw.as_bytes()).expect("write headers");
    let raw = read_response(&mut stream).expect("read response");
    parse_response(&raw).expect("parse response")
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
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => break,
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
    header_value(headers, "transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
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

fn parse_response(raw: &[u8]) -> std::io::Result<Response> {
    let invalid = || std::io::Error::new(ErrorKind::InvalidData, "malformed HTTP response");
    let (header_end, sep_len) = find_header_end(raw).ok_or_else(invalid)?;
    let headers_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut lines = headers_text.lines();
    let status: u16 = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|token| token.parse().ok())
        .ok_or_else(invalid)?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
        })
        .collect();
    let body = &raw[header_end + sep_len..];
    let decoded: Vec<u8> = if is_chunked(&headers_text) {
        decode_chunked(body).unwrap_or_else(|| body.to_vec())
    } else if let Some(len) = content_length(&headers_text) {
        body[..body.len().min(len)].to_vec()
    } else {
        body.to_vec()
    };
    Ok(Response {
        status,
        headers,
        body: decoded,
    })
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

fn create_session(server: &Server) -> String {
    let resp = request(server.port, "POST", "/api/session", Some(b"{}"), &[]);
    assert_eq!(resp.status, 200, "session create body: {}", resp.text());
    resp.json()["data"]["id"].as_str().expect("session id").to_string()
}

fn split_chunks(payload: &[u8]) -> Vec<&[u8]> {
    let pattern = [1usize, 7, 4093, 8191, 65536, 131072, 262144];
    let mut chunks = Vec::new();
    let mut offset = 0usize;
    let mut index = 0usize;
    while offset < payload.len() {
        let want = pattern[index % pattern.len()];
        let end = (offset + want).min(payload.len());
        chunks.push(&payload[offset..end]);
        offset = end;
        index += 1;
    }
    chunks
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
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

fn open_db(server: &Server) -> Connection {
    let conn = Connection::open(&server.db_path).expect("open db");
    conn.busy_timeout(Duration::from_secs(5)).expect("busy timeout");
    conn
}

fn count_table(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
        .unwrap_or_else(|err| panic!("count {table}: {err}"))
}

fn table_counts(server: &Server) -> Vec<i64> {
    let conn = open_db(server);
    ["sessions", "messages", "blobs", "blob_catalog", "blob_refs"]
        .into_iter()
        .map(|table| count_table(&conn, table))
        .collect()
}

fn collect_temp_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_temp_files(&path, out);
        } else if let Some(name) = path.file_name().and_then(|name| name.to_str())
            && name.starts_with('.')
            && name.contains("opencode-rust-")
            && name.ends_with(".tmp")
        {
            out.push(path);
        }
    }
}

fn upload_temp_files(server: &Server) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_temp_files(&server.directory, &mut out);
    collect_temp_files(&server.temp_dir, &mut out);
    out
}

#[test]
fn blob_chunked_upload_streams_correct_hash_and_roundtrips() {
    let server = Server::start("blob");
    let session_id = create_session(&server);
    let payload: Vec<u8> = (0..(3 * 1024 * 1024 + 777)).map(|i| ((i * 31 + (i >> 8)) & 0xff) as u8).collect();
    let chunks = split_chunks(&payload);
    let resp = chunked_request(
        server.port,
        "POST",
        &format!("/api/experimental/blob?name=stream.bin&sessionID={session_id}"),
        &chunks,
        &[("Content-Type", "application/octet-stream")],
    )
    .expect("chunked blob request");
    assert_eq!(resp.status, 200, "chunked blob create body: {}", resp.text());
    let body = resp.json();
    let info = &body["data"];
    let blob_id = info["id"].as_str().expect("blob id").to_string();
    assert!(blob_id.starts_with("blob_"), "{blob_id}");
    assert_eq!(info["type"], json!("file"));
    assert_eq!(info["mime"], json!("application/octet-stream"));
    assert_eq!(info["bytes"], json!(payload.len()));
    assert_eq!(info["name"], json!("stream.bin"));
    assert_eq!(info["sessionID"], json!(session_id));
    assert!(info.get("hash").is_none(), "hash leaked: {info}");
    assert!(info.get("size").is_none(), "legacy size leaked: {info}");

    let expected_hash = sha256_hex(&payload);
    let conn = open_db(&server);
    let (stored_hash, stored_mime, stored_bytes): (String, String, Vec<u8>) = conn
        .query_row("SELECT hash, mime, data FROM blobs", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .expect("blob row");
    assert_eq!(stored_hash, expected_hash, "incremental SHA-256 matches file bytes");
    assert_eq!(stored_mime, "application/octet-stream");
    assert_eq!(stored_bytes, payload, "blob bytes stored intact");
    let (catalog_hash, catalog_size): (String, i64) = conn
        .query_row("SELECT hash, size FROM blob_catalog WHERE id = ?1", [&blob_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .expect("catalog row");
    assert_eq!(catalog_hash, expected_hash);
    assert_eq!(catalog_size as usize, payload.len());
    drop(conn);

    let content = request(server.port, "GET", &format!("/api/experimental/blob/{blob_id}/content"), None, &[]);
    assert_eq!(content.status, 200, "blob content body: {}", content.text());
    assert_eq!(content.body, payload);
    assert_eq!(content.header("content-type"), Some("application/octet-stream"));
    assert!(
        upload_temp_files(&server).is_empty(),
        "blob temp leaked: {:?}",
        upload_temp_files(&server)
    );
}

#[test]
fn blob_oversize_content_length_413_leaves_no_temp_or_db_rows() {
    let server = Server::start("blob-limit");
    let resp = request_declared_length_no_body(
        server.port,
        "POST",
        "/api/experimental/blob",
        BLOB_LIMIT + 1,
        &[("Content-Type", "application/octet-stream")],
    );
    assert_eq!(resp.status, 413, "oversize blob body: {}", resp.text());
    let body = resp.json();
    assert_eq!(body["_tag"], json!("InvalidRequestError"));
    assert_eq!(body["kind"], json!("Payload"));
    assert!(
        body["message"].as_str().is_some_and(|message| message.contains("too large")),
        "413 message: {body}"
    );
    assert!(upload_temp_files(&server).is_empty(), "limit reject leaked temp");
    let conn = open_db(&server);
    assert_eq!(count_table(&conn, "blobs"), 0);
    assert_eq!(count_table(&conn, "blob_catalog"), 0);
}

#[test]
fn blob_client_disconnect_mid_upload_cleans_temp_and_leaves_db_clean() {
    let server = Server::start("blob-disconnect");
    let session_id = create_session(&server);
    let mut stream = connect(server.port).expect("connect");
    let head = format!(
        "POST /api/experimental/blob?sessionID={session_id} HTTP/1.1\r\nHost: {HOST}:{}\r\nContent-Type: application/octet-stream\r\nContent-Length: 10000000\r\nConnection: close\r\n\r\n",
        server.port
    );
    stream.write_all(head.as_bytes()).expect("write headers");
    stream.write_all(&vec![0xab; 128 * 1024]).expect("write partial body");
    stream.flush().expect("flush partial body");
    drop(stream);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if upload_temp_files(&server).is_empty() {
            let conn = open_db(&server);
            if count_table(&conn, "blobs") == 0 && count_table(&conn, "blob_catalog") == 0 {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "disconnect cleanup did not settle; temp files: {:?}",
            upload_temp_files(&server)
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let info = request(server.port, "GET", "/api/info", None, &[]);
    assert_eq!(info.status, 200, "server survives client disconnect");
}

#[test]
fn fs_write_chunked_raw_and_json_uploads_are_atomic_and_clean() {
    let server = Server::start("fs-stream");
    let payload: Vec<u8> = (0..(1536 * 1024 + 11)).map(|i| ((i * 17 + (i >> 7)) & 0xff) as u8).collect();
    let chunks = split_chunks(&payload);
    let resp = chunked_request(
        server.port,
        "POST",
        "/api/experimental/fs/write?path=nested/stream.bin",
        &chunks,
        &[("Content-Type", "application/octet-stream")],
    )
    .expect("chunked fs write");
    assert_eq!(resp.status, 200, "chunked fs write body: {}", resp.text());
    let body = resp.json();
    assert_eq!(body["location"]["directory"], json!(server.directory.display().to_string()));
    let written = body["data"]["path"].as_str().expect("written path");
    assert!(written.ends_with("nested/stream.bin"), "{written}");
    assert_eq!(fs::read(server.directory.join("nested/stream.bin")).expect("read written"), payload);
    assert!(
        upload_temp_files(&server).is_empty(),
        "fs temp leaked: {:?}",
        upload_temp_files(&server)
    );

    let json_body = br#"{"path":"json/chunked.txt","content":"json chunked content"}"#;
    let resp = chunked_request(
        server.port,
        "POST",
        "/api/experimental/fs/write",
        &[&json_body[..12], &json_body[12..]],
        &[("Content-Type", "application/json")],
    )
    .expect("chunked JSON fs write");
    assert_eq!(resp.status, 200, "chunked JSON fs write body: {}", resp.text());
    assert_eq!(
        fs::read_to_string(server.directory.join("json/chunked.txt")).expect("read JSON-written file"),
        "json chunked content"
    );
    assert!(upload_temp_files(&server).is_empty());
}

#[test]
fn fs_write_limit_rejection_and_atomic_rename_failure_clean_temp() {
    let server = Server::start("fs-limit");
    fs::write(server.directory.join("keep.txt"), b"keep-old").expect("seed existing file");
    fs::create_dir(server.directory.join("blocked-dir")).expect("seed blocked dir");

    let over: Vec<u8> = vec![b'x'; (DEFAULT_LIMIT as usize) + 37];
    let chunks = split_chunks(&over);
    let resp = chunked_request_expect_early_response(
        server.port,
        "POST",
        "/api/experimental/fs/write?path=keep.txt",
        &chunks,
        &[("Content-Type", "application/octet-stream")],
    )
    .expect("over-limit fs write");
    assert_eq!(resp.status, 413, "over-limit fs write body: {}", resp.text());
    let body = resp.json();
    assert_eq!(body["_tag"], json!("InvalidRequestError"));
    assert_eq!(body["kind"], json!("Payload"));
    assert_eq!(
        fs::read(server.directory.join("keep.txt")).expect("read keep.txt"),
        b"keep-old",
        "limit rejection must not modify existing target"
    );
    assert!(
        upload_temp_files(&server).is_empty(),
        "limit rejection leaked fs temp: {:?}",
        upload_temp_files(&server)
    );

    let resp = request(
        server.port,
        "POST",
        "/api/experimental/fs/write?path=blocked-dir",
        Some(b"new-bytes"),
        &[("Content-Type", "application/octet-stream")],
    );
    assert_eq!(resp.status, 500, "rename onto directory body: {}", resp.text());
    let body = resp.json();
    assert_eq!(body["_tag"], json!("UnknownError"));
    assert!(body["ref"].as_str().is_some_and(|value| value.starts_with("err_")), "{body}");
    assert!(server.directory.join("blocked-dir").is_dir(), "blocked directory intact");
    assert!(
        upload_temp_files(&server).is_empty(),
        "atomic rename failure leaked temp: {:?}",
        upload_temp_files(&server)
    );

    let resp = request(
        server.port,
        "POST",
        "/api/experimental/fs/write?path=after.txt",
        Some(b"ok"),
        &[("Content-Type", "application/octet-stream")],
    );
    assert_eq!(resp.status, 200, "fs write after failures body: {}", resp.text());
    assert_eq!(fs::read(server.directory.join("after.txt")).expect("read after.txt"), b"ok");
}

#[test]
fn session_import_chunked_upload_and_bounded_failures_leave_db_clean() {
    let server = Server::start("import");
    let template_id = create_session(&server);
    let template = request(server.port, "GET", &format!("/api/session/{template_id}"), None, &[]).json()["data"].clone();
    let mut info = template.clone();
    info["id"] = json!("ses_chunk_import");
    info["title"] = json!("Chunk import");
    if let Some(object) = info.as_object_mut() {
        object.remove("parentID");
    }
    let file_bytes: Vec<u8> = (0..(256 * 1024)).map(|i| ((i * 13 + (i >> 5)) & 0xff) as u8).collect();
    let payload = json!({
        "info": info,
        "messages": [{
            "id": "msg_chunk_file",
            "type": "user",
            "text": "chunked import",
            "time": {"created": 1},
            "files": [{"data": base64_encode(&file_bytes), "mime": "application/octet-stream"}]
        }]
    });
    let payload_bytes = serde_json::to_vec(&payload).expect("serialize import payload");
    let chunks = split_chunks(&payload_bytes);
    let resp = chunked_request(
        server.port,
        "POST",
        "/api/experimental/session/import",
        &chunks,
        &[("Content-Type", "application/json")],
    )
    .expect("chunked import");
    assert_eq!(resp.status, 200, "chunked import body: {}", resp.text());
    assert_eq!(resp.json()["data"]["id"], json!("ses_chunk_import"));
    let expected_hash = sha256_hex(&file_bytes);
    let conn = open_db(&server);
    let (stored_hash, stored_mime, stored_bytes): (String, String, Vec<u8>) = conn
        .query_row("SELECT hash, mime, data FROM blobs", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .expect("imported blob row");
    assert_eq!(stored_hash, expected_hash);
    assert_eq!(stored_mime, "application/octet-stream");
    assert_eq!(stored_bytes, file_bytes);
    let refs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM blob_refs WHERE blob_id = ?1 AND session_id = ?2 AND message_id = ?3",
            rusqlite::params![expected_hash, "ses_chunk_import", "msg_chunk_file"],
            |row| row.get(0),
        )
        .expect("blob ref count");
    assert_eq!(refs, 1, "chunked import records the blob ref");
    drop(conn);

    let before = table_counts(&server);
    let over: Vec<u8> = vec![b'x'; (DEFAULT_LIMIT as usize) + 29];
    let over_chunks = split_chunks(&over);
    let resp = chunked_request_expect_early_response(
        server.port,
        "POST",
        "/api/experimental/session/import",
        &over_chunks,
        &[("Content-Type", "application/json")],
    )
    .expect("over-limit import");
    assert_eq!(resp.status, 413, "over-limit import body: {}", resp.text());
    let body = resp.json();
    assert_eq!(body["_tag"], json!("InvalidRequestError"));
    assert_eq!(body["kind"], json!("Payload"));
    assert_eq!(table_counts(&server), before, "limit rejection must not change DB rows");

    let resp = chunked_request(
        server.port,
        "POST",
        "/api/experimental/session/import",
        &[b"{bad"],
        &[("Content-Type", "application/json")],
    )
    .expect("malformed import");
    assert_eq!(resp.status, 400, "malformed import body: {}", resp.text());
    let body = resp.json();
    assert_eq!(body["_tag"], json!("InvalidRequestError"));
    assert_eq!(body["kind"], json!("Payload"));
    assert_eq!(table_counts(&server), before, "malformed body must not change DB rows");
}
