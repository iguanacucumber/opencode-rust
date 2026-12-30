//! Black-box tests for the durable experimental blob store.
//!
//! Spawns the built `opencode-rust` binary against a temporary file-backed DB
//! and exercises uploads above axum's default 2 MiB body limit, restart
//! durability, newest-first keyset pagination with filter-carrying cursors,
//! patch/get/content/delete consistency, and shared-byte deletion semantics.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const HOST: &str = "127.0.0.1";
static SERIAL: Mutex<()> = Mutex::new(());

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn free_port() -> u16 {
    let listener = TcpListener::bind((HOST, 0)).expect("bind ephemeral port");
    listener.local_addr().expect("ephemeral local addr").port()
}

struct Server {
    child: Child,
    port: u16,
    directory: PathBuf,
    db_path: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for suffix in ["", "-wal", "-shm"] {
            let path = PathBuf::from(format!("{}{}", self.db_path.display(), suffix));
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_file(format!("{}.space.json", self.db_path.display()));
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn spawn_child(port: u16, db_path: &PathBuf, directory: &PathBuf) -> Child {
    Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", port.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", db_path)
        .env("OPENCODE_RUST_DIRECTORY", directory)
        .env_remove("OPENCODE_RUST_PASSWORD")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn opencode-rust binary")
}

impl Server {
    fn start(prefix: &str) -> Self {
        let suffix = unique_suffix();
        let directory = std::env::temp_dir().join(format!("opencode-rust-{prefix}-{suffix}"));
        std::fs::create_dir_all(&directory).expect("create temp directory");
        let db_path = std::env::temp_dir().join(format!("opencode-rust-{prefix}-{suffix}.db"));
        let port = free_port();
        let child = spawn_child(port, &db_path, &directory);
        let mut server = Self {
            child,
            port,
            directory,
            db_path,
        };
        server.wait_until_ready();
        server
    }

    fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.port = free_port();
        self.child = spawn_child(self.port, &self.db_path, &self.directory);
        self.wait_until_ready();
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
            .unwrap_or_else(|err| panic!("response body is not JSON ({err}): {:?}", String::from_utf8_lossy(&self.body)))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn request(port: u16, method: &str, path: &str, body: Option<&[u8]>, headers: &[(&str, &str)]) -> Response {
    try_request(port, method, path, body, headers).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn try_request(port: u16, method: &str, path: &str, body: Option<&[u8]>, headers: &[(&str, &str)]) -> std::io::Result<Response> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;

    let payload = body.unwrap_or(&[]);
    let mut raw_request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nConnection: close\r\n");
    let caller_has_ct = headers.iter().any(|(key, _)| key.eq_ignore_ascii_case("content-type"));
    if body.is_some() && !caller_has_ct {
        raw_request.push_str("Content-Type: application/json\r\n");
    }
    for (key, value) in headers {
        raw_request.push_str(&format!("{key}: {value}\r\n"));
    }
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
        // Bodyless responses (204/304) with no content-length/transfer-encoding.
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

fn create_session(port: u16) -> String {
    let resp = request(port, "POST", "/api/session", Some(b"{}"), &[]);
    assert_eq!(resp.status, 200, "session create body: {}", resp.text());
    let value = resp.json();
    value["data"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("session create missing data.id: {value}"))
        .to_string()
}

fn blob_path(query: &str) -> String {
    if query.is_empty() {
        "/api/experimental/blob".to_string()
    } else {
        format!("/api/experimental/blob?{query}")
    }
}

fn create_blob(port: u16, query: &str, mime: &str, bytes: &[u8]) -> (Response, Value) {
    let resp = request(port, "POST", &blob_path(query), Some(bytes), &[("Content-Type", mime)]);
    let value = resp.json();
    (resp, value)
}

fn blob_info_ids(list: &Value) -> Vec<String> {
    list["data"]
        .as_array()
        .unwrap_or_else(|| panic!("list missing data array: {list}"))
        .iter()
        .map(|item| item["id"].as_str().expect("blob id string").to_string())
        .collect()
}

fn get_blob_info(port: u16, id: &str) -> Response {
    request(port, "GET", &format!("/api/experimental/blob/{id}"), None, &[])
}

fn get_blob_content(port: u16, id: &str, extra: &[(&str, &str)]) -> Response {
    request(port, "GET", &format!("/api/experimental/blob/{id}/content"), None, extra)
}

fn list_blobs(port: u16, query: &str) -> Response {
    request(port, "GET", &blob_path(query), None, &[])
}

#[test]
fn large_blob_upload_above_default_limit_roundtrips() {
    let _serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let server = Server::start("blob-large");
    let session_id = create_session(server.port);

    let len = 3 * 1024 * 1024 + 17;
    let big: Vec<u8> = (0..len).map(|i| ((i * 31 + (i >> 8)) & 0xff) as u8).collect();
    assert!(len > 2 * 1024 * 1024);

    let (created, body) = create_blob(
        server.port,
        &format!("name=big.bin&sessionID={session_id}"),
        "application/octet-stream",
        &big,
    );
    assert_eq!(created.status, 200, "large blob create body: {}", created.text());
    let info = &body["data"];
    let blob_id = info["id"].as_str().expect("blob id").to_string();
    assert!(blob_id.starts_with("blob_"), "blob id: {blob_id}");
    assert_eq!(info["type"], json!("file"));
    assert_eq!(info["mime"], json!("application/octet-stream"));
    assert_eq!(info["bytes"], json!(len));
    assert_eq!(info["name"], json!("big.bin"));
    assert_eq!(info["sessionID"], json!(session_id));
    assert!(info.get("hash").is_none(), "internal hash leaked: {info}");
    assert!(info.get("size").is_none(), "legacy size leaked: {info}");

    let fetched = get_blob_info(server.port, &blob_id);
    assert_eq!(fetched.status, 200, "blob get body: {}", fetched.text());
    assert_eq!(fetched.json()["data"], *info);

    let content = get_blob_content(server.port, &blob_id, &[]);
    assert_eq!(content.status, 200, "blob content status");
    assert_eq!(content.body.len(), len, "blob content length");
    assert_eq!(content.body, big, "3 MiB blob content round-trips");
    assert_eq!(content.header("content-type"), Some("application/octet-stream"));
    assert_eq!(content.header("etag"), Some(format!("\"{blob_id}\"").as_str()), "content etag");
    assert_eq!(content.header("accept-ranges"), Some("bytes"));
    assert_eq!(content.header("content-disposition"), Some("attachment"));
    assert_eq!(content.header("cache-control"), Some("private, max-age=31536000, immutable"));
    assert_eq!(content.header("x-content-type-options"), Some("nosniff"));

    let slice = get_blob_content(server.port, &blob_id, &[("Range", "bytes=100-199")]);
    assert_eq!(slice.status, 206, "range status");
    assert_eq!(slice.body, big[100..200]);
    assert_eq!(slice.header("content-range"), Some(format!("bytes 100-199/{len}").as_str()));

    let unsatisfiable = get_blob_content(server.port, &blob_id, &[("Range", &format!("bytes={len}-"))]);
    assert_eq!(unsatisfiable.status, 416, "unsatisfiable range status");
    assert_eq!(unsatisfiable.header("content-range"), Some(format!("bytes */{len}").as_str()));
}

#[test]
fn blob_metadata_name_content_survive_server_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let mut server = Server::start("blob-restart");
    let session_id = create_session(server.port);
    let payload = b"durable-blob-bytes";

    let (created, created_body) = create_blob(server.port, &format!("name=orig.txt&sessionID={session_id}"), "text/plain", payload);
    assert_eq!(created.status, 200, "create body: {}", created.text());
    let id = created_body["data"]["id"].as_str().expect("blob id").to_string();
    let created_time = created_body["data"]["time"]["created"].as_i64().expect("created time");

    std::thread::sleep(Duration::from_millis(5));
    let patched = request(
        server.port,
        "PATCH",
        &format!("/api/experimental/blob/{id}"),
        Some(br#"{"metadata":{"starred":true,"count":2}}"#),
        &[],
    );
    assert_eq!(patched.status, 200, "patch metadata body: {}", patched.text());
    let patched_json = patched.json();
    assert_eq!(patched_json["data"]["name"], json!("orig.txt"));
    assert_eq!(patched_json["data"]["metadata"], json!({"starred": true, "count": 2}));
    assert_eq!(patched_json["data"]["mime"], json!("text/plain"));
    assert_eq!(patched_json["data"]["bytes"], json!(payload.len()));
    let updated_after_metadata = patched_json["data"]["time"]["updated"].as_i64().expect("updated time");
    assert!(updated_after_metadata > created_time, "patch bumps time.updated");

    std::thread::sleep(Duration::from_millis(5));
    let renamed = request(
        server.port,
        "PATCH",
        &format!("/api/experimental/blob/{id}"),
        Some(br#"{"name":"renamed.txt"}"#),
        &[],
    );
    assert_eq!(renamed.status, 200, "patch name body: {}", renamed.text());
    let renamed_json = renamed.json();
    assert_eq!(renamed_json["data"]["name"], json!("renamed.txt"));
    assert_eq!(
        renamed_json["data"]["metadata"],
        json!({"starred": true, "count": 2}),
        "name patch leaves metadata untouched"
    );
    assert_eq!(renamed_json["data"]["time"]["created"], json!(created_time));
    let updated_before_restart = renamed_json["data"]["time"]["updated"].as_i64().expect("updated time");

    // Empty patch is a no-op and does not bump time.updated.
    std::thread::sleep(Duration::from_millis(5));
    let empty_patch = request(server.port, "PATCH", &format!("/api/experimental/blob/{id}"), Some(b"{}"), &[]);
    assert_eq!(empty_patch.status, 200, "empty patch body: {}", empty_patch.text());
    assert_eq!(
        empty_patch.json()["data"]["time"]["updated"],
        json!(updated_before_restart),
        "empty patch preserves updated"
    );

    // Restart on the same DB: metadata, name, bytes, and list visibility persist.
    server.restart();

    let info = get_blob_info(server.port, &id);
    assert_eq!(info.status, 200, "get after restart body: {}", info.text());
    let info_json = info.json();
    assert_eq!(info_json["data"]["id"], json!(id));
    assert_eq!(info_json["data"]["type"], json!("file"));
    assert_eq!(info_json["data"]["mime"], json!("text/plain"));
    assert_eq!(info_json["data"]["bytes"], json!(payload.len()));
    assert_eq!(info_json["data"]["name"], json!("renamed.txt"));
    assert_eq!(info_json["data"]["sessionID"], json!(session_id));
    assert_eq!(info_json["data"]["metadata"], json!({"starred": true, "count": 2}));
    assert_eq!(info_json["data"]["time"]["created"], json!(created_time));
    assert_eq!(info_json["data"]["time"]["updated"], json!(updated_before_restart));

    let content = get_blob_content(server.port, &id, &[]);
    assert_eq!(content.status, 200, "content after restart status");
    assert_eq!(content.body, payload, "content bytes persist across restart");

    let listed = list_blobs(server.port, &format!("sessionID={session_id}"));
    assert_eq!(listed.status, 200, "list after restart body: {}", listed.text());
    assert_eq!(blob_info_ids(&listed.json()), vec![id.clone()]);

    // Patch after restart persists back to the same DB.
    let cleared = request(
        server.port,
        "PATCH",
        &format!("/api/experimental/blob/{id}"),
        Some(br#"{"name":null,"metadata":{"phase":"after-restart"}}"#),
        &[],
    );
    assert_eq!(cleared.status, 200, "patch after restart body: {}", cleared.text());
    let cleared_json = cleared.json();
    assert!(cleared_json["data"].get("name").is_none(), "null clears name");
    assert_eq!(cleared_json["data"]["metadata"], json!({"phase": "after-restart"}));
    let after_patch = get_blob_info(server.port, &id).json();
    assert!(after_patch["data"].get("name").is_none());
    assert_eq!(after_patch["data"]["metadata"], json!({"phase": "after-restart"}));
}

#[test]
fn blob_list_newest_first_cursor_filters_and_clamps_limit() {
    let _serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let server = Server::start("blob-list");
    let session_a = create_session(server.port);
    let session_b = create_session(server.port);

    // Creation order: v_mp4, image, audio, v_webm, upper, odd.
    let mut created = Vec::new();
    let mut make = |query: &str, mime: &str, body: &[u8]| {
        let (resp, value) = create_blob(server.port, query, mime, body);
        assert_eq!(resp.status, 200, "create {query} body: {}", resp.text());
        created.push(value["data"].clone());
        value["data"]["id"].as_str().expect("blob id").to_string()
    };
    let v_mp4 = make(&format!("name=one.bin&sessionID={session_a}"), "video/mp4", b"one");
    let image = make(&format!("name=two.bin&sessionID={session_b}"), "image/png", b"two");
    let audio = make(&format!("name=three.bin&sessionID={session_a}"), "audio/mpeg", b"three");
    let v_webm = make(&format!("name=four.bin&sessionID={session_a}"), "video/webm", b"four");
    let upper = make(&format!("name=five.bin&sessionID={session_b}"), "Video/MP4", b"five");
    let odd = make(&format!("name=six.bin&sessionID={session_a}"), "text/x-%*", b"six");

    // Newest first even for rapid same-millisecond creations; wire objects match create.
    let all = list_blobs(server.port, "");
    assert_eq!(all.status, 200, "list all body: {}", all.text());
    let all_json = all.json();
    assert_eq!(
        blob_info_ids(&all_json),
        vec![
            odd.clone(),
            upper.clone(),
            v_webm.clone(),
            audio.clone(),
            image.clone(),
            v_mp4.clone()
        ]
    );
    let expected_all: Vec<Value> = created.iter().rev().cloned().collect();
    assert_eq!(all_json["data"], json!(expected_all));

    // limit is strictly validated: non-positive, non-numeric, overflow, and
    // above the page cap are 400s instead of being silently clamped/defaulted.
    for bad in ["0", "not-a-number", "-1", "999999"] {
        let resp = list_blobs(server.port, &format!("limit={bad}"));
        assert_eq!(resp.status, 400, "limit={bad} body: {}", resp.text());
        let body = resp.json();
        assert_eq!(body["_tag"], json!("InvalidRequestError"), "limit={bad} body: {body}");
        assert_eq!(body["message"], json!(format!("invalid limit: {:?}", bad)));
    }

    // Newest-first keyset pagination with next and previous anchors.
    let page1 = list_blobs(server.port, "limit=2").json();
    assert_eq!(blob_info_ids(&page1), vec![odd.clone(), upper.clone()]);
    let next1 = page1["cursor"]["next"].as_str().expect("page1 cursor.next").to_string();
    let prev1 = page1["cursor"]["previous"].as_str().expect("page1 cursor.previous").to_string();
    assert!(!prev1.is_empty());
    let page2 = list_blobs(server.port, &format!("limit=2&cursor={next1}")).json();
    assert_eq!(blob_info_ids(&page2), vec![v_webm.clone(), audio.clone()]);
    let prev2 = page2["cursor"]["previous"].as_str().expect("page2 cursor.previous").to_string();
    let next2 = page2["cursor"]["next"].as_str().expect("page2 cursor.next").to_string();
    let back = list_blobs(server.port, &format!("limit=2&cursor={prev2}")).json();
    assert_eq!(blob_info_ids(&back), vec![odd.clone(), upper.clone()]);
    let page3 = list_blobs(server.port, &format!("limit=2&cursor={next2}")).json();
    assert_eq!(blob_info_ids(&page3), vec![image.clone(), v_mp4.clone()]);
    let next3 = page3["cursor"]["next"].as_str().expect("page3 cursor.next").to_string();
    let empty = list_blobs(server.port, &format!("limit=2&cursor={next3}")).json();
    assert_eq!(empty["data"], json!([]));
    assert_eq!(empty["cursor"], json!({"next": null, "previous": null}));

    // Mime prefix is case-sensitive and literal; cursor carries its filter
    // (passing mime=image/ with a video/ cursor is ignored).
    let video_first = list_blobs(server.port, "mime=video%2F&limit=1").json();
    assert_eq!(blob_info_ids(&video_first), vec![v_webm.clone()]);
    assert!(video_first["cursor"]["next"].is_string());
    let video_next = video_first["cursor"]["next"].as_str().unwrap().to_string();
    let carried = list_blobs(server.port, &format!("mime=image%2F&cursor={video_next}")).json();
    assert_eq!(blob_info_ids(&carried), vec![v_mp4.clone()]);
    let video_end = list_blobs(
        server.port,
        &format!("cursor={}", carried["cursor"]["next"].as_str().expect("carried next")),
    )
    .json();
    assert_eq!(video_end["data"], json!([]));
    assert_eq!(video_end["cursor"], json!({"next": null, "previous": null}));

    let odd_filtered = list_blobs(server.port, "mime=text%2Fx-%25%2A").json();
    assert_eq!(blob_info_ids(&odd_filtered), vec![odd.clone()]);
    assert_eq!(blob_info_ids(&list_blobs(server.port, "mime=%25").json()), Vec::<String>::new());
    assert_eq!(blob_info_ids(&list_blobs(server.port, "mime=%2A").json()), Vec::<String>::new());

    // Session filter and cursor-carried session filter.
    let session_a_list = list_blobs(server.port, &format!("sessionID={session_a}")).json();
    assert_eq!(
        blob_info_ids(&session_a_list),
        vec![odd.clone(), v_webm.clone(), audio.clone(), v_mp4.clone()]
    );
    let session_b_list = list_blobs(server.port, &format!("sessionID={session_b}")).json();
    assert_eq!(blob_info_ids(&session_b_list), vec![upper.clone(), image.clone()]);
    let a_first = list_blobs(server.port, &format!("sessionID={session_a}&limit=1")).json();
    assert_eq!(blob_info_ids(&a_first), vec![odd.clone()]);
    let a_next = a_first["cursor"]["next"].as_str().unwrap().to_string();
    let a_carried = list_blobs(server.port, &format!("sessionID={session_b}&limit=1&cursor={a_next}")).json();
    assert_eq!(blob_info_ids(&a_carried), vec![v_webm.clone()]);

    // Invalid cursor shape/payload -> 400 InvalidCursorError.
    let bad_cursor = list_blobs(server.port, "cursor=not-a-cursor");
    assert_eq!(bad_cursor.status, 400, "bad cursor body: {}", bad_cursor.text());
    let bad_json = bad_cursor.json();
    assert_eq!(bad_json["_tag"], json!("InvalidCursorError"));
    assert_eq!(bad_json["message"], json!("Invalid cursor"));
}

#[test]
fn blob_patch_delete_content_headers_and_shared_bytes() {
    let _serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let server = Server::start("blob-crud");
    let payload = b"shared-bytes";

    let (first_resp, first_body) = create_blob(server.port, "name=first.bin", "application/octet-stream", payload);
    assert_eq!(first_resp.status, 200, "create first body: {}", first_resp.text());
    let first_id = first_body["data"]["id"].as_str().unwrap().to_string();
    let (second_resp, second_body) = create_blob(server.port, "name=second.bin", "application/octet-stream", payload);
    assert_eq!(second_resp.status, 200, "create second body: {}", second_resp.text());
    let second_id = second_body["data"]["id"].as_str().unwrap().to_string();
    assert_ne!(first_id, second_id);

    assert_eq!(get_blob_content(server.port, &first_id, &[]).body, payload);
    assert_eq!(get_blob_content(server.port, &second_id, &[]).body, payload);

    // Deleting one catalog blob with shared bytes leaves the other readable.
    let deleted_first = request(server.port, "DELETE", &format!("/api/experimental/blob/{first_id}"), None, &[]);
    assert_eq!(deleted_first.status, 204, "delete first body: {}", deleted_first.text());
    assert_eq!(get_blob_info(server.port, &first_id).status, 404);
    assert_eq!(get_blob_content(server.port, &first_id, &[]).status, 404);
    let second_content = get_blob_content(server.port, &second_id, &[]);
    assert_eq!(second_content.status, 200, "shared bytes survive other delete");
    assert_eq!(second_content.body, payload);

    // HTML uploads are served with the inert content-type downgrade and
    // download hardening headers.
    let html_bytes = b"<script>alert(1)</script>";
    let (html_resp, html_body) = create_blob(server.port, "name=page.bin", "text/html", html_bytes);
    assert_eq!(html_resp.status, 200, "create html body: {}", html_resp.text());
    let html_id = html_body["data"]["id"].as_str().unwrap().to_string();
    let html_content = get_blob_content(server.port, &html_id, &[]);
    assert_eq!(html_content.status, 200);
    assert_eq!(html_content.body, html_bytes);
    assert_eq!(html_content.header("content-type"), Some("text/plain; charset=utf-8"));
    assert_eq!(
        html_content.header("content-security-policy"),
        Some("default-src 'none'; img-src 'self'; media-src 'self'; sandbox")
    );
    assert_eq!(html_content.header("referrer-policy"), Some("no-referrer"));

    // Unknown/valid ids are 404 across get/patch/content/delete; malformed id 400.
    let unknown_id = "blob_000000000000aaaaaaaaaaaaaa";
    let missing_get = get_blob_info(server.port, unknown_id);
    assert_eq!(missing_get.status, 404, "missing get body: {}", missing_get.text());
    let missing_json = missing_get.json();
    assert_eq!(missing_json["_tag"], json!("BlobNotFoundError"));
    assert_eq!(missing_json["blobID"], json!(unknown_id));
    assert_eq!(missing_json["message"], json!(format!("Blob not found: {unknown_id}")));
    assert_eq!(get_blob_content(server.port, unknown_id, &[]).status, 404);
    let missing_patch = request(
        server.port,
        "PATCH",
        &format!("/api/experimental/blob/{unknown_id}"),
        Some(br#"{"name":"x"}"#),
        &[],
    );
    assert_eq!(missing_patch.status, 404, "missing patch body: {}", missing_patch.text());
    assert_eq!(
        request(server.port, "DELETE", &format!("/api/experimental/blob/{unknown_id}"), None, &[]).status,
        404
    );
    let malformed = get_blob_info(server.port, "blob_..%2F..%2Fsecret");
    assert_eq!(malformed.status, 400, "malformed id body: {}", malformed.text());

    // Patch metadata/name persists, metadata > 102400 bytes is 400 before lookup.
    let patched = request(
        server.port,
        "PATCH",
        &format!("/api/experimental/blob/{second_id}"),
        Some(br#"{"metadata":{"starred":true}}"#),
        &[],
    );
    assert_eq!(patched.status, 200, "patch metadata body: {}", patched.text());
    let patched_json = patched.json();
    assert_eq!(patched_json["data"]["metadata"], json!({"starred": true}));
    assert_eq!(patched_json["data"]["mime"], json!("application/octet-stream"));
    assert_eq!(patched_json["data"]["bytes"], json!(payload.len()));
    assert_eq!(patched_json["data"]["name"], json!("second.bin"));
    let updated_before_empty = patched_json["data"]["time"]["updated"].as_i64().unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let empty = request(
        server.port,
        "PATCH",
        &format!("/api/experimental/blob/{second_id}"),
        Some(b"{}"),
        &[],
    );
    assert_eq!(empty.status, 200);
    assert_eq!(empty.json()["data"]["time"]["updated"], json!(updated_before_empty));

    let big_metadata = format!(r#"{{"metadata":{{"note":"{}"}}}}"#, "x".repeat(100 * 1024));
    let too_big = request(
        server.port,
        "PATCH",
        &format!("/api/experimental/blob/{second_id}"),
        Some(big_metadata.as_bytes()),
        &[],
    );
    assert_eq!(too_big.status, 400, "oversize metadata body: {}", too_big.text());
    let too_big_json = too_big.json();
    assert_eq!(too_big_json["_tag"], json!("InvalidRequestError"));
    assert_eq!(too_big_json["field"], json!("metadata"));
    let after_big = get_blob_info(server.port, &second_id).json();
    assert_eq!(after_big["data"]["metadata"], json!({"starred": true}));

    // Oversize metadata is rejected before the id lookup.
    let unknown_too_big = request(
        server.port,
        "PATCH",
        &format!("/api/experimental/blob/{unknown_id}"),
        Some(big_metadata.as_bytes()),
        &[],
    );
    assert_eq!(
        unknown_too_big.status,
        400,
        "oversize metadata on missing id body: {}",
        unknown_too_big.text()
    );

    let non_object = request(
        server.port,
        "PATCH",
        &format!("/api/experimental/blob/{second_id}"),
        Some(br#"{"metadata":[1,2]}"#),
        &[],
    );
    assert_eq!(non_object.status, 400, "non-object metadata body: {}", non_object.text());

    let null_metadata = request(
        server.port,
        "PATCH",
        &format!("/api/experimental/blob/{second_id}"),
        Some(br#"{"name":"renamed.bin","metadata":null}"#),
        &[],
    );
    assert_eq!(null_metadata.status, 200, "null metadata patch body: {}", null_metadata.text());
    let null_json = null_metadata.json();
    assert_eq!(null_json["data"]["name"], json!("renamed.bin"));
    assert!(null_json["data"].get("metadata").is_none(), "null clears metadata");

    // Deleting the last blob sharing the bytes succeeds and removes it from list.
    let deleted_second = request(server.port, "DELETE", &format!("/api/experimental/blob/{second_id}"), None, &[]);
    assert_eq!(deleted_second.status, 204, "delete second body: {}", deleted_second.text());
    assert_eq!(get_blob_info(server.port, &second_id).status, 404);
    assert_eq!(get_blob_content(server.port, &second_id, &[]).status, 404);
    let listed = list_blobs(server.port, "").json();
    let ids = blob_info_ids(&listed);
    assert!(!ids.contains(&second_id), "deleted blob absent from list: {listed}");
    assert!(!ids.contains(&first_id), "deleted blob absent from list: {listed}");
    assert!(ids.contains(&html_id), "unrelated blob remains listed: {listed}");
}
