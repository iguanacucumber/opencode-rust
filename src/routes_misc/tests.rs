use super::*;

#[cfg(test)]
mod video_generation_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
    const FIXTURE: &[u8] = b"0123456789abcdefghij";

    #[derive(Clone, Copy)]
    enum FakeVideo {
        Completed,
        Failed,
        SubmitError,
    }

    struct FakeVideoServer {
        base_url: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl FakeVideoServer {
        fn requests(&self) -> Vec<String> {
            self.requests.lock().map(|guard| guard.clone()).unwrap_or_default()
        }
    }

    fn find_header_end(buffer: &[u8]) -> Option<usize> {
        buffer.windows(4).position(|window| window == b"\r\n\r\n")
    }

    fn request_content_length(header_block: &[u8]) -> usize {
        String::from_utf8_lossy(header_block)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap_or(0))
            })
            .unwrap_or(0)
    }

    fn spawn_video_server(kind: FakeVideo) -> FakeVideoServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind video fake server");
        listener.set_nonblocking(true).expect("nonblocking video fake server");
        let port = listener.local_addr().expect("video fake server addr").port();
        let base_url = format!("http://127.0.0.1:{port}");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let base_for_thread = base_url.clone();
        let expected = match kind {
            FakeVideo::Completed => 3,
            FakeVideo::Failed => 2,
            FakeVideo::SubmitError => 1,
        };
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut served = 0;
            while served < expected && Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => return,
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    if let Some(header_end) = find_header_end(&request) {
                        if request.len() >= header_end + 4 + request_content_length(&request[..header_end]) {
                            break;
                        }
                    }
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                let text = String::from_utf8_lossy(&request).into_owned();
                let first = text.lines().next().unwrap_or("").to_owned();
                if let Ok(mut slot) = captured.lock() {
                    slot.push(text);
                }
                let (status_line, content_type, body) = if first.starts_with("POST /videos") {
                    match kind {
                        FakeVideo::SubmitError => (
                            "HTTP/1.1 402 Payment Required",
                            "application/json",
                            serde_json::json!({"error": {"message": "Insufficient credits"}})
                                .to_string()
                                .into_bytes(),
                        ),
                        _ => (
                            "HTTP/1.1 200 OK",
                            "application/json",
                            serde_json::json!({
                                "id": "or_job_1",
                                "polling_url": format!("{base_for_thread}/poll"),
                                "status": "pending",
                            })
                            .to_string()
                            .into_bytes(),
                        ),
                    }
                } else if first.starts_with("GET /poll") {
                    let body = match kind {
                        FakeVideo::Failed => serde_json::json!({
                            "id": "or_job_1",
                            "status": "failed",
                            "error": {"message": "provider exploded"},
                        }),
                        _ => serde_json::json!({
                            "id": "or_job_1",
                            "status": "completed",
                            "unsigned_urls": [format!("{base_for_thread}/content")],
                        }),
                    };
                    ("HTTP/1.1 200 OK", "application/json", body.to_string().into_bytes())
                } else if first.starts_with("GET /content") {
                    ("HTTP/1.1 200 OK", "video/mp4", FIXTURE.to_vec())
                } else {
                    ("HTTP/1.1 404 Not Found", "text/plain", b"not found".to_vec())
                };
                let response = format!(
                    "{status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
                served += 1;
            }
        });
        FakeVideoServer { base_url, requests }
    }

    fn test_state() -> crate::AppState {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("opencode-rust-video-test-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create video test directory");
        let db = Arc::new(crate::storage::Db::open(&root.join("video.db")).expect("open video test db"));
        let registry = Arc::new(crate::providers::build_registry());
        let bus = crate::events::EventBus::new();
        let directory = root.display().to_string();
        let engine = Arc::new(crate::session::Engine::new(registry.clone(), bus.clone(), db, directory.clone()));
        crate::AppState {
            registry,
            engine,
            bus,
            directory,
            listen_host: "127.0.0.1".to_string(),
            models_json: Arc::new(std::sync::RwLock::new(crate::catalog::ModelsCache::empty())),
            pty_hub: Arc::new(crate::pty_ws::PtyHub::default()),
            pty_tickets: Arc::new(crate::pty_ws::TicketStore::default()),
            pty_persistent: Arc::new(crate::pty_ws::PersistentPtyHub::default()),
            space_store: Arc::new(crate::space::SpaceStore::new()),
            password: None,
            bound_port: Arc::new(std::sync::OnceLock::new()),
            pairing: Arc::new(crate::pairing::PairingStore::default()),
            service_status: crate::service_status::SharedServiceStatus::new(),
            workerd: None,
            jobs: Arc::new(crate::job::JobStore::new()),
            machine_store: crate::machine::global(),
        }
    }

    fn test_model(base_url: &str) -> crate::types::ModelInfo {
        crate::types::ModelInfo {
            id: "google/gemini-omni-1.1-flash".into(),
            model_id: "google/gemini-omni-1.1-flash".into(),
            provider_id: "openrouter".into(),
            model_type: "video".into(),
            family: None,
            name: "Gemini Omni".into(),
            package: None,
            settings: json!({"baseURL": base_url}).into(),
            headers: BTreeMap::new().into(),
            capabilities: json!({}).into(),
            variants: Vec::new().into(),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    async fn wait_video_done(id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(job) = video_job(id) {
                let status = job.get("status").and_then(Value::as_str).unwrap_or("");
                if status == "completed" || status == "failed" {
                    return job;
                }
            }
            assert!(Instant::now() < deadline, "video job {id} did not finish");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn video_job_completes_and_stores_blob_catalog_and_job() {
        let server = spawn_video_server(FakeVideo::Completed);
        let state = test_state();
        let model = test_model(&server.base_url);
        let provider = crate::providers::openrouter::OpenRouterProvider::new(Some("test-key".into()), server.base_url.clone());

        let started = start_video_job(&state, provider, &model, "a red square")
            .await
            .expect("video start succeeds");
        let id = started.get("id").and_then(Value::as_str).expect("job id").to_owned();
        assert_eq!(started["status"], json!("running"));

        let job = wait_video_done(&id).await;
        assert_eq!(job["status"], json!("completed"), "{job}");
        let blobs = job.get("blobs").and_then(Value::as_array).expect("job blobs");
        assert_eq!(blobs.len(), 1, "{job}");
        let blob_id = blobs[0].get("id").and_then(Value::as_str).expect("blob id");

        let wire = video_job_wire(&state, &job);
        assert_eq!(wire["status"], json!("completed"));
        assert_eq!(wire["blobs"][0]["type"], json!("video"));
        assert_eq!(wire["blobs"][0]["mime"], json!("video/mp4"));
        assert_eq!(wire["blobs"][0]["bytes"], json!(FIXTURE.len()));
        assert!(wire["blobs"][0].get("hash").is_none(), "catalog hash must not leak: {wire}");

        let catalog = state
            .engine
            .db
            .get_catalog_wire(blob_id)
            .expect("read catalog")
            .expect("catalog row");
        assert_eq!(catalog["type"], json!("video"));
        assert_eq!(catalog["mime"], json!("video/mp4"));
        assert_eq!(catalog["bytes"], json!(FIXTURE.len()));

        let hash = crate::storage::sha256_hex(FIXTURE);
        let (bytes, mime) = state.engine.db.get_blob(&hash).expect("read blob").expect("blob bytes");
        assert_eq!(bytes, FIXTURE);
        assert_eq!(mime, "video/mp4");

        let requests = server.requests();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert!(requests[0].starts_with("POST /videos"), "{}", requests[0]);
        assert!(
            requests[0].to_ascii_lowercase().contains("authorization: bearer test-key"),
            "{}",
            requests[0]
        );
        let posted: Value = serde_json::from_str(requests[0].split_once("\r\n\r\n").expect("POST body").1).expect("start body JSON");
        assert_eq!(posted["model"], json!("google/gemini-omni-1.1-flash"));
        assert_eq!(posted["prompt"], json!("a red square"));
        assert!(requests[1].starts_with("GET /poll"), "{}", requests[1]);
        assert!(requests[2].starts_with("GET /content"), "{}", requests[2]);
    }

    #[tokio::test]
    async fn video_job_marks_provider_failure() {
        let server = spawn_video_server(FakeVideo::Failed);
        let state = test_state();
        let model = test_model(&server.base_url);
        let provider = crate::providers::openrouter::OpenRouterProvider::new(Some("test-key".into()), server.base_url.clone());

        let started = start_video_job(&state, provider, &model, "a blue circle")
            .await
            .expect("video start succeeds");
        let id = started.get("id").and_then(Value::as_str).expect("job id").to_owned();

        let job = wait_video_done(&id).await;
        assert_eq!(job["status"], json!("failed"), "{job}");
        assert_eq!(job["reason"], json!("failed"));
        assert!(
            job.get("error").and_then(Value::as_str).unwrap_or("").contains("provider exploded"),
            "{job}"
        );
        let wire = video_job_wire(&state, &job);
        assert_eq!(wire["status"], json!("error"));
        assert_eq!(wire["reason"], json!("failed"));
        assert!(
            wire.get("error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .contains("provider exploded"),
            "{wire}"
        );
        assert!(state.engine.db.list_catalog_wire().expect("list catalog").is_empty());
    }

    #[tokio::test]
    async fn video_start_failure_creates_no_job() {
        let server = spawn_video_server(FakeVideo::SubmitError);
        let state = test_state();
        let model = test_model(&server.base_url);
        let provider = crate::providers::openrouter::OpenRouterProvider::new(Some("test-key".into()), server.base_url.clone());

        let response = start_video_job(&state, provider, &model, "no-credits-prompt")
            .await
            .expect_err("402 submit fails");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.expect("error body bytes");
        let body: Value = serde_json::from_slice(&body).expect("error body JSON");
        assert_eq!(body["_tag"], json!("ProviderRequestError"));
        assert!(
            body.get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .contains("Insufficient credits"),
            "{body}"
        );
        assert!(
            lock_video_jobs()
                .iter()
                .all(|job| job.get("prompt").and_then(Value::as_str) != Some("no-credits-prompt")),
            "submit failure must not create a job"
        );
    }
}

#[cfg(test)]
mod machine_file_ticket_tests {
    use super::*;

    const PASSWORD: &str = "test-secret";
    const PATH: &str = "gpu:/work/a.png";
    const NOW_MS: i64 = 1_700_000_000_000;

    #[test]
    fn mint_matches_upstream_node_vector() {
        // Node:
        //   const key = crypto.createHmac("sha256", "test-secret")
        //     .update("opencode-machine-file-v1").digest()
        //   crypto.createHmac("sha256", key)
        //     .update("1700003600\ngpu:/work/a.png").digest("base64url")
        // => ticket "1700003600.3KG4njCY8E63ZxZ1hHBf3cwtZcYZQMT6deMAVHQCSqg",
        //    expires 1700003600 * 1000.
        let (ticket, expires) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        assert_eq!(ticket, "1700003600.3KG4njCY8E63ZxZ1hHBf3cwtZcYZQMT6deMAVHQCSqg");
        assert_eq!(expires, 1_700_003_600_000);
        assert_eq!(ticket.split('.').count(), 2, "ticket is <expires>.<mac>");
        assert!(machine_ticket_valid(&ticket, PATH, PASSWORD, NOW_MS));
    }

    #[test]
    fn roundtrip_is_valid_until_expiry() {
        let (ticket, expires) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        assert!(machine_ticket_valid(&ticket, PATH, PASSWORD, NOW_MS));
        assert!(machine_ticket_valid(&ticket, PATH, PASSWORD, expires - 1));
        // Verification is `expiry * 1000 > now`, so the instant is exclusive.
        assert!(!machine_ticket_valid(&ticket, PATH, PASSWORD, expires));
        assert!(!machine_ticket_valid(&ticket, PATH, PASSWORD, expires + 1));
    }

    #[test]
    fn wrong_path_is_rejected() {
        let (ticket, _) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        assert!(!machine_ticket_valid(&ticket, "gpu:/work/b.png", PASSWORD, NOW_MS));
        assert!(!machine_ticket_valid(&ticket, "gpu:/work/a.png ", PASSWORD, NOW_MS));
        assert!(!machine_ticket_valid(&ticket, "", PASSWORD, NOW_MS));
    }

    #[test]
    fn expired_ticket_is_rejected() {
        let (ticket, expires) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        assert!(!machine_ticket_valid(&ticket, PATH, PASSWORD, expires));
        assert!(!machine_ticket_valid(&ticket, PATH, PASSWORD, NOW_MS + 86_400_000));
    }

    #[test]
    fn tampered_ticket_is_rejected() {
        let (ticket, _) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        let (stamp, mac) = ticket.split_once('.').expect("minted ticket has two parts");

        let mut bad_mac = mac.to_string();
        bad_mac.pop();
        bad_mac.push(if mac.ends_with('g') { 'h' } else { 'g' });
        assert!(!machine_ticket_valid(&format!("{stamp}.{bad_mac}"), PATH, PASSWORD, NOW_MS));

        let bumped = stamp.parse::<i64>().expect("numeric stamp") + 1;
        assert!(!machine_ticket_valid(&format!("{bumped}.{mac}"), PATH, PASSWORD, NOW_MS));

        // Password rotation revokes every outstanding ticket.
        assert!(!machine_ticket_valid(&ticket, PATH, "rotated-secret", NOW_MS));
    }

    #[test]
    fn ticket_url_form_encoding_matches_urlsearchparams() {
        // Upstream fileTicket builds the URL with WHATWG
        // `URLSearchParams` (handlers/machine.ts): space -> `+`,
        // `~` -> `%7E`, only alphanumerics and `* - . _` verbatim.
        // Vectors from bun:
        //   new URLSearchParams({path:"gpu:~/a b.png"})
        //   new URLSearchParams({path:"gpu:~/é b~.png +*&"})
        assert_eq!(form_urlencode_component("gpu:~/a b.png"), "gpu%3A%7E%2Fa+b.png");
        assert_eq!(
            form_urlencode_component("AZaz09*-._~!'()* @:+/\\?=&%#,;"),
            "AZaz09*-._%7E%21%27%28%29*+%40%3A%2B%2F%5C%3F%3D%26%25%23%2C%3B"
        );
        assert_eq!(
            form_urlencode_component("gpu:~/é b~.png +*&"),
            "gpu%3A%7E%2F%C3%A9+b%7E.png+%2B*%26"
        );
        // Ticket alphabet (digits, `.`, base64url) is form-invariant.
        assert_eq!(form_urlencode_component("1700003600.abcXYZ09-_"), "1700003600.abcXYZ09-_");
        // Contrast: the content-header encoder keeps `~`, uses `%20`.
        assert_eq!(percent_encode_component("~ "), "~%20");
    }

    #[test]
    fn malformed_ticket_is_rejected() {
        let (ticket, _) = machine_file_ticket_mint(PASSWORD, PATH, NOW_MS);
        let (stamp, mac) = ticket.split_once('.').expect("minted ticket has two parts");
        let malformed = [
            String::new(),
            stamp.to_string(),
            format!(".{mac}"),
            format!("{stamp}."),
            format!("{ticket}.extra"),
            format!("-{stamp}.{mac}"),
            format!(" {stamp}.{mac}"),
            format!("1e9.{mac}"),
            format!("{stamp}.{mac}="),
            format!("999999999999999999999999999.{mac}"),
        ];
        for candidate in malformed {
            assert!(
                !machine_ticket_valid(&candidate, PATH, PASSWORD, NOW_MS),
                "malformed ticket must fail: {candidate:?}"
            );
        }
    }
}

#[cfg(test)]
mod media_blob_tests {
    use super::*;
    use std::sync::Arc;

    fn media_test_state() -> crate::AppState {
        let db = Arc::new(crate::storage::Db::in_memory().expect("open in-memory db"));
        let registry = Arc::new(crate::providers::build_registry());
        let bus = crate::events::EventBus::new();
        let engine = Arc::new(crate::session::Engine::new(registry.clone(), bus.clone(), db, "/tmp".to_string()));
        crate::AppState {
            registry,
            engine,
            bus,
            directory: "/tmp".to_string(),
            listen_host: "127.0.0.1".to_string(),
            models_json: Arc::new(std::sync::RwLock::new(crate::catalog::ModelsCache::empty())),
            pty_hub: Arc::new(crate::pty_ws::PtyHub::default()),
            pty_tickets: Arc::new(crate::pty_ws::TicketStore::default()),
            pty_persistent: Arc::new(crate::pty_ws::PersistentPtyHub::default()),
            space_store: Arc::new(crate::space::SpaceStore::new()),
            password: None,
            bound_port: Arc::new(std::sync::OnceLock::new()),
            pairing: Arc::new(crate::pairing::PairingStore::default()),
            service_status: crate::service_status::SharedServiceStatus::new(),
            workerd: None,
            jobs: Arc::new(crate::job::JobStore::new()),
            machine_store: crate::machine::global(),
        }
    }

    fn user_ref_wire(hash: &str) -> Value {
        json!({"files": [{"uri": format!("media:{hash}"), "mime": "image/png", "name": "gone.png", "source": {"type": "inline"}}]})
    }

    fn placeholder_b64() -> String {
        base64_encode(b"[media unavailable: gone.png (image/png)]")
    }

    async fn media_status(state: &crate::AppState, hash: &str) -> StatusCode {
        media_get(State(state.clone()), HeaderMap::new(), Path(hash.to_string()))
            .await
            .into_response()
            .status()
    }

    async fn media_get_with_inm(state: &crate::AppState, hash: &str, if_none_match: Option<&str>) -> axum::response::Response {
        let mut headers = HeaderMap::new();
        if let Some(tag) = if_none_match {
            headers.insert(
                "if-none-match",
                axum::http::HeaderValue::from_str(tag).expect("valid if-none-match value"),
            );
        }
        media_get(State(state.clone()), headers, Path(hash.to_string()))
            .await
            .into_response()
    }

    /// G5 orphan case (upstream `media.test.ts:219-266`): a stored blob no
    /// ref names is not served by the media route (404) and is not offered
    /// as a ref to opted-in (`keep_refs`) clients — placeholder instead.
    /// Plain hydration follows upstream `hydrate` (existence-only inline).
    #[tokio::test]
    async fn orphan_media_not_served_nor_offered_as_ref() {
        let state = media_test_state();
        let hash = crate::storage::sha256_hex(b"abc");
        state.engine.db.put_blob(&hash, b"abc", "image/png").unwrap();
        assert!(!state.engine.db.blob_referenced(&hash));

        assert_eq!(media_status(&state, &hash).await, StatusCode::NOT_FOUND);

        let mut opted = user_ref_wire(&hash);
        media_transform_message(&state, &mut opted, true);
        let file = &opted["files"][0];
        assert_eq!(file.get("uri"), None, "unreferenced blob must not be offered as ref: {file}");
        assert_eq!(file["data"], json!(placeholder_b64()));
        assert_eq!(file["mime"], json!("text/plain"));

        // Tool-file items take the same gated path on keep_refs.
        let mut tool = json!({"content": [{"type": "tool", "state": {"content": [
            {"type": "file", "uri": format!("media:{hash}"), "mime": "image/png", "name": "gone.png"}
        ]}}]});
        media_transform_message(&state, &mut tool, true);
        assert_eq!(
            tool["content"][0]["state"]["content"][0],
            json!({"type": "text", "text": "[media unavailable: gone.png (image/png)]"})
        );

        // Plain (non-opted) hydrate: upstream `load` inlines by existence.
        let mut plain = user_ref_wire(&hash);
        media_transform_message(&state, &mut plain, false);
        assert_eq!(
            plain["files"][0]["data"],
            json!("YWJj"),
            "plain hydrate inlines stored bytes: {plain}"
        );
        assert_eq!(plain["files"][0].get("uri"), None);
    }

    /// Referenced blob: media route 200 with bytes, keep_refs keeps the ref
    /// (gaining `bytes`), plain clients hydrate inline.
    #[tokio::test]
    async fn referenced_media_served_and_kept_as_ref() {
        let state = media_test_state();
        let hash = crate::storage::sha256_hex(b"abc");
        state.engine.db.put_blob(&hash, b"abc", "image/png").unwrap();
        state.engine.db.add_ref(&hash, "ses_1", "msg_1").unwrap();

        let resp = media_get(State(state.clone()), HeaderMap::new(), Path(hash.clone()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.expect("media body");
        assert_eq!(&body[..], b"abc");

        let mut opted = user_ref_wire(&hash);
        media_transform_message(&state, &mut opted, true);
        assert_eq!(opted["files"][0]["uri"], json!(format!("media:{hash}")));
        assert_eq!(opted["files"][0]["bytes"], json!(3));
        assert_eq!(opted["files"][0].get("data"), None);

        let mut plain = user_ref_wire(&hash);
        media_transform_message(&state, &mut plain, false);
        assert_eq!(plain["files"][0]["data"], json!("YWJj"));
    }

    /// ETag/304 validation runs off the lightweight metadata row: a matching
    /// `If-None-Match` answers 304 with an empty body, while the 404
    /// precedence (missing/unreferenced before the conditional check), the
    /// raster mime rule and the 200 headers/body stay unchanged.
    #[tokio::test]
    async fn media_etag_304_uses_metadata_and_preserves_precedence() {
        let state = media_test_state();
        let bytes = b"conditional-bytes";
        let hash = crate::storage::sha256_hex(bytes);
        state.engine.db.put_blob(&hash, bytes, "image/png").unwrap();
        state.engine.db.add_ref(&hash, "ses_1", "msg_1").unwrap();
        let etag = format!("\"{hash}\"");

        // Baseline 200: exact bytes plus content-type/etag/content-length.
        let ok = media_get_with_inm(&state, &hash, None).await;
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.headers().get("etag").unwrap().to_str().unwrap(), etag);
        assert_eq!(ok.headers().get("content-type").unwrap().to_str().unwrap(), "image/png");
        assert_eq!(
            ok.headers().get("content-length").unwrap().to_str().unwrap(),
            bytes.len().to_string()
        );
        let body = axum::body::to_bytes(ok.into_body(), 4096).await.expect("200 body");
        assert_eq!(&body[..], bytes);

        // Strong validator -> 304, empty body, and no content-length pushed.
        let not_modified = media_get_with_inm(&state, &hash, Some(&etag)).await;
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(not_modified.headers().get("etag").unwrap().to_str().unwrap(), etag);
        assert_eq!(not_modified.headers().get("content-type").unwrap().to_str().unwrap(), "image/png");
        assert!(not_modified.headers().get("content-length").is_none());
        let body = axum::body::to_bytes(not_modified.into_body(), 4096).await.expect("304 body");
        assert!(body.is_empty());

        // Weak validator and the `*` wildcard match the same etag.
        let weak = format!("W/{etag}");
        assert_eq!(
            media_get_with_inm(&state, &hash, Some(&weak)).await.status(),
            StatusCode::NOT_MODIFIED
        );
        assert_eq!(
            media_get_with_inm(&state, &hash, Some("*")).await.status(),
            StatusCode::NOT_MODIFIED
        );

        // A non-matching validator falls through to the full 200 response.
        let stale = media_get_with_inm(&state, &hash, Some("\"some-other-etag\"")).await;
        assert_eq!(stale.status(), StatusCode::OK);
        let body = axum::body::to_bytes(stale.into_body(), 4096).await.expect("200 body");
        assert_eq!(&body[..], bytes);

        // Precedence: an unreferenced stored blob is 404 even when the
        // validator matches (the ref gate runs before the conditional check).
        let orphan_hash = crate::storage::sha256_hex(b"orphan-bytes");
        state.engine.db.put_blob(&orphan_hash, b"orphan-bytes", "image/png").unwrap();
        let orphan_etag = format!("\"{orphan_hash}\"");
        let orphan = media_get_with_inm(&state, &orphan_hash, Some(&orphan_etag)).await;
        assert_eq!(orphan.status(), StatusCode::NOT_FOUND);

        // Missing row (valid hash) -> 404; malformed hash -> 400, regardless
        // of the conditional header.
        let missing_hash = crate::storage::sha256_hex(b"never-stored");
        assert_eq!(
            media_get_with_inm(&state, &missing_hash, Some("*")).await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            media_get_with_inm(&state, "not-a-valid-hash", Some("*")).await.status(),
            StatusCode::BAD_REQUEST
        );

        // Non-raster stored mime is downgraded on the metadata-driven path.
        let octet_hash = crate::storage::sha256_hex(b"octet-bytes");
        state.engine.db.put_blob(&octet_hash, b"octet-bytes", "text/plain").unwrap();
        state.engine.db.add_ref(&octet_hash, "ses_1", "msg_2").unwrap();
        let octet_etag = format!("\"{octet_hash}\"");
        let octet = media_get_with_inm(&state, &octet_hash, Some(&octet_etag)).await;
        assert_eq!(octet.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            octet.headers().get("content-type").unwrap().to_str().unwrap(),
            "application/octet-stream"
        );
    }

    /// Inline files convert to `media:` refs on keep_refs only when the
    /// stored blob is referenced; an unreferenced stored blob stays inline
    /// instead of becoming a ref the media route would 404.
    #[test]
    fn inline_to_ref_conversion_requires_reference() {
        let state = media_test_state();
        let hash = crate::storage::sha256_hex(b"abc");
        state.engine.db.put_blob(&hash, b"abc", "image/png").unwrap();
        let inline_wire = || json!({"files": [{"data": "YWJj", "mime": "image/png", "name": "x.png"}]});

        let mut orphan = inline_wire();
        media_transform_message(&state, &mut orphan, true);
        assert_eq!(
            orphan["files"][0]["data"],
            json!("YWJj"),
            "unreferenced inline stays inline: {orphan}"
        );
        assert_eq!(orphan["files"][0].get("uri"), None);

        state.engine.db.add_ref(&hash, "ses_1", "msg_1").unwrap();
        let mut referenced = inline_wire();
        media_transform_message(&state, &mut referenced, true);
        assert_eq!(referenced["files"][0]["uri"], json!(format!("media:{hash}")));
        assert_eq!(referenced["files"][0]["bytes"], json!(3));
        assert_eq!(referenced["files"][0].get("data"), None);
    }

    fn valid_test_blob_id(tag: &str) -> String {
        // `blob_` + 12 lowercase-hex chars + 14 alphanumeric chars.
        format!("blob_000000000001{tag}")
    }

    async fn blob_delete_status(state: &crate::AppState, id: &str) -> StatusCode {
        blob_delete(State(state.clone()), Path(id.to_string()))
            .await
            .into_response()
            .status()
    }

    /// v2.6 blob DELETE release: a session reference blocks deletion with
    /// 409 ConflictError and leaves refs/bytes/row intact; unreferenced
    /// rows delete and shared bytes survive until the last catalog row goes.
    #[tokio::test]
    async fn blob_delete_releases_bytes_only_at_zero_refs() {
        let state = media_test_state();
        let db = &state.engine.db;

        // Catalog-shared hash: first unreferenced delete keeps bytes.
        let hash = crate::storage::sha256_hex(b"catalog-shared");
        db.put_blob(&hash, b"catalog-shared", "video/mp4").unwrap();
        let (id_a, id_b) = (valid_test_blob_id("AGAAAABBBBCCCC"), valid_test_blob_id("AGAAAABBBBCCCD"));
        db.put_catalog(&id_a, &hash, "video/mp4", 14, None).unwrap();
        db.put_catalog(&id_b, &hash, "video/mp4", 14, None).unwrap();
        assert_eq!(blob_delete_status(&state, &id_a).await, StatusCode::NO_CONTENT);
        assert!(matches!(db.get_blob(&hash), Ok(Some(_))), "surviving catalog row keeps bytes");

        // Catalog-keyed ref on the last row: 409 ConflictError, nothing removed.
        db.add_ref(&id_b, "ses_x", "msg_1").unwrap();
        let conflict = blob_delete(State(state.clone()), Path(id_b.clone())).await.into_response();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(conflict.into_body(), 1024).await.expect("conflict body");
        let body: Value = serde_json::from_slice(&body).expect("conflict json");
        assert_eq!(body["_tag"], json!("ConflictError"));
        assert_eq!(body["message"], json!(format!("Blob {id_b} is still referenced by a session")));
        assert_eq!(body["resource"], json!(id_b));
        assert_eq!(db.refcount(&id_b).unwrap(), 1, "ref survives conflict");
        assert!(matches!(db.get_catalog(&id_b), Ok(Some(_))), "row survives conflict");
        assert!(matches!(db.get_blob(&hash), Ok(Some(_))), "bytes survive conflict");

        // Release the ref: delete succeeds and shared bytes go with last row.
        db.release_refs_for_message("ses_x", "msg_1").unwrap();
        assert_eq!(blob_delete_status(&state, &id_b).await, StatusCode::NO_CONTENT);
        assert!(matches!(db.get_blob(&hash), Ok(None)), "bytes released at zero refs");
        assert_eq!(db.refcount(&id_b).unwrap(), 0);

        // Bare-hash (media) ref also blocks catalog deletion in this store.
        let hash2 = crate::storage::sha256_hex(b"media-ref-kept");
        db.put_blob(&hash2, b"media-ref-kept", "image/png").unwrap();
        let id_c = valid_test_blob_id("AGAAAABBBBCCCE");
        db.put_catalog(&id_c, &hash2, "image/png", 14, None).unwrap();
        db.add_ref(&hash2, "ses_y", "msg_2").unwrap();
        assert_eq!(blob_delete_status(&state, &id_c).await, StatusCode::CONFLICT);
        assert!(matches!(db.get_catalog(&id_c), Ok(Some(_))), "catalog row kept while referenced");
        assert_eq!(media_status(&state, &hash2).await, StatusCode::OK);
        db.release_refs_for_message("ses_y", "msg_2").unwrap();
        assert_eq!(blob_delete_status(&state, &id_c).await, StatusCode::NO_CONTENT);
        assert!(matches!(db.get_blob(&hash2), Ok(None)), "bytes released after ref release");
    }

    /// G7 session-delete release: a blob referenced by two sessions
    /// survives deleting one (still served 200 from the other) and is
    /// released when the last referencing session is deleted.
    #[tokio::test]
    async fn shared_blob_survives_one_session_delete() {
        let state = media_test_state();
        let db = &state.engine.db;
        let hash = crate::storage::sha256_hex(b"shared-media");
        db.put_blob(&hash, b"shared-media", "image/png").unwrap();
        db.add_ref(&hash, "ses_a", "msg_1").unwrap();
        db.add_ref(&hash, "ses_b", "msg_2").unwrap();

        db.delete_session("ses_a").unwrap();
        assert!(matches!(db.get_blob(&hash), Ok(Some(_))), "shared blob retained for ses_b");
        assert!(db.blob_referenced(&hash));
        assert_eq!(media_status(&state, &hash).await, StatusCode::OK);

        db.delete_session("ses_b").unwrap();
        assert!(matches!(db.get_blob(&hash), Ok(None)), "bytes released with last ref");
        assert!(!db.blob_referenced(&hash));
        assert_eq!(media_status(&state, &hash).await, StatusCode::NOT_FOUND);
    }
}

#[cfg(test)]
mod shell_lifecycle_tests {
    use super::*;
    use std::time::{Duration, Instant};

    static SHELL_TEST_LOCK: Mutex<()> = Mutex::new(());
    static SHELL_TEST_CTR: AtomicU64 = AtomicU64::new(0);

    fn reset_shell_store() {
        let mut guard = lock_shell_runs();
        let files: Vec<String> = guard
            .iter()
            .filter_map(|e| e.get("file").and_then(Value::as_str).filter(|f| !f.is_empty()).map(str::to_owned))
            .collect();
        guard.clear();
        drop(guard);
        for file in files {
            shell_remove_capture_file(&file);
        }
        lock_shell_machine_handles().clear();
    }

    struct ShellTestEnv {
        state: crate::AppState,
        dir: PathBuf,
        capture_dir: PathBuf,
    }

    impl Drop for ShellTestEnv {
        fn drop(&mut self) {
            let mut guard = lock_shell_runs();
            let files: Vec<String> = guard
                .iter()
                .filter_map(|e| e.get("file").and_then(Value::as_str).filter(|f| !f.is_empty()).map(str::to_owned))
                .collect();
            guard.clear();
            drop(guard);
            for file in files {
                shell_remove_capture_file(&file);
            }
            let _ = std::fs::remove_dir_all(&self.capture_dir);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn shell_test_env() -> ShellTestEnv {
        let seq = SHELL_TEST_CTR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "opencode-shell-lifecycle-{}-{}-{seq}",
            std::process::id(),
            crate::types::now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("create shell test directory");
        let directory = dir.display().to_string();
        let registry = Arc::new(crate::providers::build_registry());
        let bus = crate::events::EventBus::new();
        let db = Arc::new(crate::storage::Db::in_memory().expect("open in-memory db"));
        let engine = Arc::new(crate::session::Engine::new(registry.clone(), bus.clone(), db, directory.clone()));
        let state = crate::AppState {
            registry,
            engine,
            bus,
            directory: directory.clone(),
            listen_host: "127.0.0.1".to_string(),
            models_json: Arc::new(std::sync::RwLock::new(crate::catalog::ModelsCache::empty())),
            pty_hub: Arc::new(crate::pty_ws::PtyHub::default()),
            pty_tickets: Arc::new(crate::pty_ws::TicketStore::default()),
            pty_persistent: Arc::new(crate::pty_ws::PersistentPtyHub::default()),
            space_store: Arc::new(crate::space::SpaceStore::new()),
            password: None,
            bound_port: Arc::new(std::sync::OnceLock::new()),
            pairing: Arc::new(crate::pairing::PairingStore::default()),
            service_status: crate::service_status::SharedServiceStatus::new(),
            workerd: None,
            jobs: Arc::new(crate::job::JobStore::new()),
            machine_store: crate::machine::global(),
        };
        let capture_dir = shell_output_dir(&directory);
        ShellTestEnv { state, dir, capture_dir }
    }

    async fn read_shell_response(resp: axum::response::Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024).await.unwrap_or_default();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    async fn create_shell(state: &crate::AppState, command: &str, metadata: Option<Value>) -> (StatusCode, Value) {
        let mut body = json!({"command": command});
        if let Some(metadata) = metadata {
            body["metadata"] = metadata;
        }
        read_shell_response(
            shell_create(State(state.clone()), axum::body::Bytes::from(body.to_string()))
                .await
                .into_response(),
        )
        .await
    }

    async fn get_shell(state: &crate::AppState, id: &str) -> (StatusCode, Value) {
        read_shell_response(shell_get(State(state.clone()), Path(id.to_owned())).await.into_response()).await
    }

    async fn delete_shell(state: &crate::AppState, id: &str) -> (StatusCode, Value) {
        read_shell_response(shell_delete(State(state.clone()), Path(id.to_owned())).await.into_response()).await
    }

    async fn output_shell(state: &crate::AppState, id: &str, pairs: &[(&str, &str)]) -> (StatusCode, Value) {
        let query: HashMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
        read_shell_response(
            shell_output(State(state.clone()), Path(id.to_owned()), Query(query))
                .await
                .into_response(),
        )
        .await
    }

    async fn wait_shell_terminal(state: &crate::AppState, id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (status, body) = get_shell(state, id).await;
            assert_eq!(status, StatusCode::OK, "shell get {id}: {body}");
            let data = body["data"].clone();
            if data.get("status").and_then(Value::as_str) != Some("running") {
                return data;
            }
            assert!(Instant::now() < deadline, "shell {id} stayed running: {data}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn next_shell_event(rx: &mut tokio::sync::broadcast::Receiver<Value>, ty: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(event)) if event.get("type").and_then(Value::as_str) == Some(ty) => return event,
                Ok(Ok(_)) => continue,
                Ok(Err(e)) => panic!("shell event bus failed while waiting for {ty}: {e}"),
                Err(_) => panic!("timed out waiting for shell event {ty}"),
            }
        }
    }

    #[tokio::test]
    async fn shell_local_lifecycle_events_output_pagination_and_recording() {
        let _lock = SHELL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_shell_store();
        let env = shell_test_env();
        let session = env.state.engine.create_session_with(Default::default()).expect("create session");
        let session_id = session["id"].as_str().expect("session id").to_owned();
        let mut rx = env.state.bus.subscribe();

        let (status, created) = create_shell(&env.state, "printf 'aé€😀z'", Some(json!({"sessionID": session_id}))).await;
        assert_eq!(status, StatusCode::OK, "shell create: {created}");
        let info = &created["data"];
        let id = info["id"].as_str().expect("created shell id").to_owned();
        assert!(id.starts_with("sh_"), "shell id: {id}");
        assert_eq!(info["status"], json!("running"));
        assert_eq!(info["command"], json!("printf 'aé€😀z'"));
        assert_eq!(info["shell"], json!("/bin/bash"));
        assert_eq!(info["metadata"]["sessionID"], json!(session_id));
        assert!(info["time"]["started"].is_number());
        let file = info["file"].as_str().expect("capture file").to_owned();
        assert!(std::path::Path::new(&file).is_absolute(), "capture path absolute: {file}");
        assert!(std::path::Path::new(&file).exists(), "capture file created synchronously: {file}");

        let created_event = next_shell_event(&mut rx, "shell.created").await;
        assert!(created_event["id"].as_str().is_some_and(|v| v.starts_with("evt_")));
        assert!(created_event["created"].is_number());
        assert_eq!(created_event["data"]["info"]["id"], json!(id));
        assert_eq!(created_event["data"]["info"]["file"], json!(file));

        let exited_event = next_shell_event(&mut rx, "shell.exited").await;
        assert_eq!(exited_event["data"]["id"], json!(id));
        assert_eq!(exited_event["data"]["status"], json!("exited"));
        assert_eq!(exited_event["data"]["exit"], json!(0));
        assert!(
            exited_event["data"].get("signal").is_none(),
            "exited event stays schema-shaped: {exited_event}"
        );

        let terminal = wait_shell_terminal(&env.state, &id).await;
        assert_eq!(terminal["status"], json!("exited"));
        assert_eq!(terminal["exit"], json!(0));
        assert!(terminal["time"]["completed"].is_number());
        assert_eq!(std::fs::read(&file).expect("read capture file"), "aé€😀z".as_bytes());

        let (status, body) = output_shell(&env.state, &id, &[]).await;
        assert_eq!(status, StatusCode::OK, "default output: {body}");
        assert_eq!(
            body["data"],
            json!({"output": "aé€😀z", "cursor": 11, "size": 11, "truncated": false})
        );

        let (_, body) = output_shell(&env.state, &id, &[("cursor", "1"), ("limit", "1")]).await;
        assert_eq!(body["data"], json!({"output": "é", "cursor": 3, "size": 11, "truncated": false}));
        let (_, body) = output_shell(&env.state, &id, &[("cursor", "6"), ("limit", "1")]).await;
        assert_eq!(body["data"], json!({"output": "😀", "cursor": 10, "size": 11, "truncated": false}));
        let (_, body) = output_shell(&env.state, &id, &[("cursor", "4"), ("limit", "0")]).await;
        assert_eq!(body["data"], json!({"output": "", "cursor": 4, "size": 11, "truncated": false}));
        let (_, body) = output_shell(&env.state, &id, &[("cursor", "999")]).await;
        assert_eq!(body["data"], json!({"output": "", "cursor": 11, "size": 11, "truncated": false}));
        let (_, body) = output_shell(&env.state, &id, &[("cursor", "999"), ("limit", "0")]).await;
        assert_eq!(body["data"], json!({"output": "", "cursor": 11, "size": 11, "truncated": false}));

        let (status, _) = delete_shell(&env.state, &id).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let deleted_event = next_shell_event(&mut rx, "shell.deleted").await;
        assert_eq!(deleted_event["data"]["id"], json!(id));
        assert!(!std::path::Path::new(&file).exists(), "delete removes capture file");

        let (status, missing) = get_shell(&env.state, &id).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(missing["_tag"], json!("ShellNotFoundError"));
        assert_eq!(missing["id"], json!(id));
        assert_eq!(missing["message"], json!(format!("Shell command not found: {id}")));
        let (status, missing_output) = output_shell(&env.state, &id, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(missing_output["_tag"], json!("ShellNotFoundError"));

        let log = env.state.engine.session_log(&session_id, 100);
        let recorded: Vec<(&str, &Value)> = log
            .iter()
            .filter_map(|event| {
                let ty = event["type"].as_str()?;
                ty.starts_with("shell.").then_some((ty, &event["data"]))
            })
            .collect();
        assert_eq!(
            recorded.iter().map(|(ty, _)| *ty).collect::<Vec<_>>(),
            vec!["shell.created", "shell.exited", "shell.deleted"]
        );
        assert_eq!(recorded[0].1["info"]["id"], json!(id));
        assert_eq!(recorded[1].1["id"], json!(id));
        assert_eq!(recorded[2].1["id"], json!(id));
    }

    #[tokio::test]
    async fn shell_local_capture_preserves_interleaving_and_large_output() {
        let _lock = SHELL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_shell_store();
        let env = shell_test_env();
        let command = "printf 'first-out\\n'; printf 'first-err\\n' >&2; \
                       printf '%*s' 120000 '' | tr ' ' x; printf '\\nsecond-out\\n'";
        let (status, created) = create_shell(&env.state, command, None).await;
        assert_eq!(status, StatusCode::OK, "shell create: {created}");
        let id = created["data"]["id"].as_str().expect("shell id").to_owned();
        let terminal = wait_shell_terminal(&env.state, &id).await;
        assert_eq!(terminal["status"], json!("exited"));
        assert_eq!(terminal["exit"], json!(0));
        let file = terminal["file"].as_str().expect("capture file").to_owned();
        let bytes = std::fs::read(&file).expect("read capture file");
        let text = String::from_utf8(bytes.clone()).expect("utf-8 capture");
        assert!(
            text.starts_with("first-out\nfirst-err\n"),
            "stdout/stderr interleaving preserved: {:?}",
            &text[..text.len().min(40)]
        );
        assert!(text.ends_with("\nsecond-out\n"));
        assert_eq!(text.matches('x').count(), 120000);
        assert!(
            bytes.len() > 100 * 1024,
            "capture exceeds old 100 KiB per-stream cap: {}",
            bytes.len()
        );

        let (status, body) = output_shell(&env.state, &id, &[("limit", "200000")]).await;
        assert_eq!(status, StatusCode::OK, "large output: {body}");
        assert_eq!(body["data"]["output"].as_str(), Some(text.as_str()));
        assert_eq!(body["data"]["cursor"].as_u64(), Some(bytes.len() as u64));
        assert_eq!(body["data"]["size"].as_u64(), Some(bytes.len() as u64));
        assert_eq!(body["data"]["truncated"], json!(false));

        let (status, _) = delete_shell(&env.state, &id).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!std::path::Path::new(&file).exists(), "delete removes capture file");
    }

    #[tokio::test]
    async fn shell_retention_evicts_oldest_exited_and_cleans_files() {
        let _lock = SHELL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_shell_store();
        let env = shell_test_env();
        let (status, running) = create_shell(&env.state, "sleep 30", None).await;
        assert_eq!(status, StatusCode::OK, "running shell: {running}");
        let running_id = running["data"]["id"].as_str().expect("running id").to_owned();
        let running_file = running["data"]["file"].as_str().expect("running file").to_owned();

        let mut completed = Vec::new();
        for index in 0..26 {
            let command = format!("printf q{index}");
            let (status, created) = create_shell(&env.state, &command, None).await;
            assert_eq!(status, StatusCode::OK, "quick shell {index}: {created}");
            let id = created["data"]["id"].as_str().expect("quick id").to_owned();
            let file = created["data"]["file"].as_str().expect("quick file").to_owned();
            let terminal = wait_shell_terminal(&env.state, &id).await;
            assert_eq!(terminal["status"], json!("exited"), "quick shell {index}: {terminal}");
            completed.push((id, file));
        }

        let (oldest_id, oldest_file) = &completed[0];
        let (status, evicted) = get_shell(&env.state, oldest_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "oldest exited evicted: {evicted}");
        assert_eq!(evicted["_tag"], json!("ShellNotFoundError"));
        assert!(
            !std::path::Path::new(oldest_file).exists(),
            "evicted capture file cleaned up: {oldest_file}"
        );

        for (id, file) in &completed[1..] {
            let (status, body) = get_shell(&env.state, id).await;
            assert_eq!(status, StatusCode::OK, "retained shell {id}: {body}");
            assert_eq!(body["data"]["status"], json!("exited"));
            assert!(std::path::Path::new(file).exists(), "retained capture file remains: {file}");
        }
        let (status, body) = get_shell(&env.state, &running_id).await;
        assert_eq!(status, StatusCode::OK, "running shell not evicted: {body}");
        assert_eq!(body["data"]["status"], json!("running"));
        assert!(
            std::path::Path::new(&running_file).exists(),
            "running capture file remains: {running_file}"
        );
        assert_eq!(
            lock_shell_runs()
                .iter()
                .filter(|entry| entry.get("status").and_then(Value::as_str) == Some("exited"))
                .count(),
            25,
            "exited retention cap holds at 25"
        );
        let (_, list) = read_shell_response(shell_list(State(env.state.clone())).await.into_response()).await;
        let running_ids: Vec<&str> = list["data"]
            .as_array()
            .expect("shell list array")
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
        assert_eq!(running_ids, vec![running_id.as_str()], "list shows only active shell");

        let (status, _) = delete_shell(&env.state, &running_id).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!std::path::Path::new(&running_file).exists(), "running delete removes capture file");
    }

    #[tokio::test]
    async fn shell_output_running_utf8_partial_and_malformed_matches_upstream() {
        let _lock = SHELL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_shell_store();
        let env = shell_test_env();
        std::fs::create_dir_all(&env.capture_dir).expect("create capture dir");
        let file = env.capture_dir.join("sh_utf8partial.out");
        std::fs::write(&file, [0xff, 0xf0, 0x9f]).expect("write partial utf-8");
        let id = "sh_utf8partial";
        lock_shell_runs().push(json!({
            "id": id,
            "status": "running",
            "command": "partial",
            "cwd": env.dir.display().to_string(),
            "shell": "/bin/bash",
            "file": file.display().to_string(),
            "metadata": {},
            "time": {"started": crate::types::now_ms()},
            "_output": "",
        }));

        let (status, body) = output_shell(&env.state, id, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], json!({"output": "�", "cursor": 1, "size": 3, "truncated": false}));
        let (_, body) = output_shell(&env.state, id, &[("cursor", "1"), ("limit", "1")]).await;
        assert_eq!(body["data"], json!({"output": "", "cursor": 1, "size": 3, "truncated": false}));

        std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .and_then(|mut f| {
                use std::io::Write as _;
                f.write_all(&[0x98, 0x80, 0xe0, 0x80, 0xe2])
            })
            .expect("append partial utf-8");
        let (_, body) = output_shell(&env.state, id, &[("cursor", "1")]).await;
        assert_eq!(body["data"], json!({"output": "😀��", "cursor": 7, "size": 8, "truncated": false}));

        if let Some(entry) = lock_shell_runs().iter_mut().find(|entry| entry["id"].as_str() == Some(id)) {
            entry["status"] = json!("exited");
        }
        let (_, body) = output_shell(&env.state, id, &[("cursor", "7")]).await;
        assert_eq!(body["data"], json!({"output": "�", "cursor": 8, "size": 8, "truncated": false}));
    }

    #[test]
    fn shell_startup_cleanup_removes_expired_capture_files() {
        let _lock = SHELL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("opencode-shell-cleanup-{}-{}", std::process::id(), crate::types::now_ms()));
        let first = root.join("proj_first");
        let second = root.join("proj_second");
        std::fs::create_dir_all(&first).expect("create first project dir");
        std::fs::create_dir_all(&second).expect("create second project dir");
        let old = first.join("sh_old0000000000000000000.out");
        let recent = second.join("sh_recent0000000000000000.out");
        let unrelated = first.join("notes.out");
        std::fs::write(&old, b"old").expect("write old capture");
        std::fs::write(&recent, b"recent").expect("write recent capture");
        std::fs::write(&unrelated, b"unrelated").expect("write unrelated file");
        let expired = std::time::SystemTime::now()
            .checked_sub(Duration::from_secs(8 * 24 * 60 * 60))
            .expect("expired timestamp");
        let times = std::fs::FileTimes::new().set_modified(expired);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&old)
            .and_then(|f| f.set_times(times))
            .expect("age old capture");
        let times = std::fs::FileTimes::new().set_modified(expired);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&unrelated)
            .and_then(|f| f.set_times(times))
            .expect("age unrelated file");

        shell_cleanup_expired_in(&root);
        assert!(!old.exists(), "expired capture removed");
        assert!(recent.exists(), "recent capture kept");
        assert!(unrelated.exists(), "non-capture file kept");
        let _ = std::fs::remove_dir_all(&root);
    }
}
