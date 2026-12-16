//! Black-box coverage for the workerd profile entrypoint
//! (`OPENCODE_RUST_PROFILE=workerd`): `/api/info` version/profile shape,
//! password authorization, bare-location filesystem/pty 503s and Durable Object
//! KV machine-identity persistence across restarts.
//!
//! Unit tests for Durable Object storage, alarms, the replacement graph,
//! `WebSocketPair` semantics and machine-link-over-pair live in `src/workerd.rs`.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14229;
const HOST: &str = "127.0.0.1";
const AUTH: &str = "Basic b3BlbmNvZGU6c2VjcmV0";

static SERIAL: Mutex<()> = Mutex::new(());

struct Server {
    child: Child,
    directory: PathBuf,
    db_path: PathBuf,
    state_path: Option<PathBuf>,
    password: Option<String>,
    profile: bool,
    version: Option<String>,
    envs: Vec<(String, String)>,
    _serial: MutexGuard<'static, ()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", self.db_path.display(), suffix));
        }
        if let Some(state) = &self.state_path {
            let _ = std::fs::remove_file(state);
        }
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

impl Server {
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn restart(&mut self) {
        self.stop();
        self.child = self.spawn_child();
        self.wait_until_ready();
    }

    fn spawn_child(&self) -> Child {
        spawn_process(
            &self.directory,
            &self.db_path,
            self.state_path.as_deref(),
            self.password.as_deref(),
            self.profile,
            self.version.as_deref(),
            &self.envs,
        )
    }

    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early with {status}"),
                Ok(None) => {}
                Err(err) => panic!("failed to poll child: {err}"),
            }
            if let Ok((status, _)) = try_request("GET", "/api/info", None, None, None)
                && (status == 200 || status == 401)
            {
                return;
            }
            if Instant::now() >= deadline {
                panic!("opencode-rust did not answer /api/info within 5s");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn spawn_process(
    directory: &std::path::Path,
    db_path: &std::path::Path,
    state_path: Option<&std::path::Path>,
    password: Option<&str>,
    profile: bool,
    version: Option<&str>,
    envs: &[(String, String)],
) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
    command
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", db_path)
        .env("OPENCODE_RUST_DIRECTORY", directory)
        // Keep each spawn hermetic from the host's caches/config.
        .env("XDG_CACHE_HOME", directory.join(".cache"))
        .env("XDG_CONFIG_HOME", directory.join(".config"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if profile {
        command.env("OPENCODE_RUST_PROFILE", "workerd");
    } else {
        command.env_remove("OPENCODE_RUST_PROFILE");
    }
    match password {
        Some(password) => {
            command.env("OPENCODE_RUST_PASSWORD", password);
        }
        None => {
            command.env_remove("OPENCODE_RUST_PASSWORD");
        }
    }
    match version {
        Some(version) => {
            command.env("OPENCODE_RUST_VERSION", version);
        }
        None => {
            command.env_remove("OPENCODE_RUST_VERSION");
        }
    }
    match state_path {
        Some(path) => {
            command.env("OPENCODE_RUST_WORKERD_STATE", path);
        }
        None => {
            command.env_remove("OPENCODE_RUST_WORKERD_STATE");
        }
    }
    for (key, value) in envs {
        command.env(key, value);
    }
    command.spawn().expect("spawn opencode-rust binary")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn start_server(profile: bool, password: Option<&str>, version: Option<&str>, state: bool) -> Server {
    start_server_with_setup(profile, password, version, state, |_| {})
}

fn start_server_with_setup(
    profile: bool,
    password: Option<&str>,
    version: Option<&str>,
    state: bool,
    setup: impl FnOnce(&std::path::Path),
) -> Server {
    start_server_with_env(profile, password, version, state, &[], setup)
}

fn start_server_with_env(
    profile: bool,
    password: Option<&str>,
    version: Option<&str>,
    state: bool,
    envs: &[(&str, &str)],
    setup: impl FnOnce(&std::path::Path),
) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-workerd-profile-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory");
    setup(&directory);
    let db_path = std::env::temp_dir().join(format!("opencode-rust-workerd-profile-{suffix}.db"));
    let state_path = state.then(|| std::env::temp_dir().join(format!("opencode-rust-workerd-profile-{suffix}.do.json")));
    let owned_envs: Vec<(String, String)> = envs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
    let child = spawn_process(&directory, &db_path, state_path.as_deref(), password, profile, version, &owned_envs);
    let mut server = Server {
        child,
        directory,
        db_path,
        state_path,
        password: password.map(str::to_owned),
        profile,
        version: version.map(str::to_owned),
        envs: owned_envs,
        _serial: serial,
    };
    server.wait_until_ready();
    server
}

fn try_request(
    method: &str,
    path: &str,
    body: Option<&str>,
    auth: Option<&str>,
    content_type: Option<&str>,
) -> std::io::Result<(u16, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], PORT));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let payload = body.unwrap_or("");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{PORT}\r\nAccept: application/json\r\nConnection: close\r\n");
    if let Some(auth) = auth {
        request.push_str(&format!("Authorization: {auth}\r\n"));
    }
    if let Some(content_type) = content_type {
        request.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    if body.is_some() {
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    request.push_str("\r\n");
    request.push_str(payload);
    stream.write_all(request.as_bytes())?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => break,
            Err(err) => return Err(err),
        }
    }
    parse_response(&raw)
}

fn request(method: &str, path: &str, body: Option<&str>, auth: Option<&str>) -> (u16, String) {
    try_request(method, path, body, auth, body.map(|_| "application/json")).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn parse_response(raw: &[u8]) -> std::io::Result<(u16, String)> {
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed HTTP response");
    let (header_end, sep_len) = if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        (pos, 4)
    } else if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
        (pos, 2)
    } else {
        return Err(invalid());
    };
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|token| token.parse().ok())
        .ok_or_else(invalid)?;
    let body = String::from_utf8_lossy(&raw[header_end + sep_len..]).into_owned();
    Ok((status, body))
}

fn decode_base64url(input: &str) -> Vec<u8> {
    let trimmed = input.trim_end_matches('=');
    let mut vals = Vec::with_capacity(trimmed.len());
    for byte in trimmed.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            other => panic!("invalid base64url byte {other}"),
        };
        vals.push(u32::from(value));
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        let mut n = 0u32;
        for &value in chunk {
            n = (n << 6) | value;
        }
        n <<= 6 * (4 - chunk.len());
        out.push(u8::try_from((n >> 16) & 0xff).unwrap());
        if chunk.len() > 2 {
            out.push(u8::try_from((n >> 8) & 0xff).unwrap());
        }
        if chunk.len() > 3 {
            out.push(u8::try_from(n & 0xff).unwrap());
        }
    }
    out
}

fn join_home(join: &str) -> String {
    let encoded = join
        .strip_prefix("ocjoin_")
        .unwrap_or_else(|| panic!("machine add join must start with ocjoin_: {join}"));
    let bytes = decode_base64url(encoded);
    let value: serde_json::Value = serde_json::from_slice(&bytes).expect("join payload JSON");
    value
        .get("home")
        .and_then(serde_json::Value::as_str)
        .expect("join payload home")
        .to_owned()
}

#[test]
fn workerd_profile_boots_with_password_and_info_shape() {
    let server = start_server(true, Some("secret"), Some("workerd-test"), false);
    let (status, body) = request("GET", "/api/info", None, None);
    assert_eq!(status, 401, "unauthenticated profile /api/info body: {body}");
    assert!(body.contains("UnauthorizedError"), "401 body: {body}");

    let (status, body) = request("GET", "/api/info", None, Some("Basic b3BlbmNvZGU6d3Jvbmc="));
    assert_eq!(status, 401, "wrong password profile /api/info body: {body}");
    assert!(body.contains("UnauthorizedError"), "wrong password body: {body}");

    let (status, body) = request("GET", "/api/info", None, Some(AUTH));
    assert_eq!(status, 200, "authenticated profile /api/info body: {body}");
    let info: serde_json::Value = serde_json::from_str(&body).expect("/api/info JSON");
    assert_eq!(info["version"], "workerd-test");
    assert_eq!(info["capabilities"]["persistentPty"], false);
    assert!(info["pid"].is_u64());
    assert!(info["hostname"].is_string());
    assert_eq!(info["urls"], serde_json::json!([format!("http://127.0.0.1:{PORT}")]));
    assert_eq!(info["paths"]["tmp"], "/tmp/opencode");

    drop(server);
}

/// R68 (workerd.test.ts:294 W9 degrade shapes, BB-PROF labelled):
/// under the bare workerd profile the VCS reads degrade to their
/// empty-repo shapes (provider null, empty status/branches/diff,
/// null base), init flips unsupported (501
/// VcsInitNotSupportedError), worktree list is `[]` and create
/// fails WorktreeError 400. Snapshot has no HTTP surface in
/// either binary (service-level upstream) — no wire leg.
#[test]
fn workerd_profile_vcs_and_worktree_degrade_shapes() {
    let server = start_server(true, Some("secret"), Some("workerd-test"), false);
    let auth = Some(AUTH);

    let (status, body) = request("GET", "/api/vcs?location[directory]=/", None, auth);
    assert_eq!(status, 200, "profile vcs info degraded body: {body}");
    assert!(body.contains("\"provider\":null"), "profile vcs info provider null: {body}");

    for path in [
        "/api/vcs/status?location[directory]=/",
        "/api/vcs/branch?location[directory]=/",
        "/api/vcs/diff?mode=working&location[directory]=/",
    ] {
        let (status, body) = request("GET", path, None, auth);
        assert_eq!(status, 200, "profile {path} degraded body: {body}");
        assert!(body.contains("\"data\":[]"), "profile {path} empty data: {body}");
    }

    let (status, body) = request("GET", "/api/vcs/base?location[directory]=/", None, auth);
    assert_eq!(status, 200, "profile vcs base degraded body: {body}");
    assert!(body.contains("\"data\":null"), "profile vcs base null data: {body}");

    let (status, body) = request("POST", "/api/vcs/init?provider=git&location[directory]=/", Some("{}"), auth);
    assert_eq!(status, 501, "profile vcs init unsupported body: {body}");
    assert!(body.contains("VcsInitNotSupportedError"), "profile vcs init tag: {body}");

    let (status, body) = request("GET", "/api/worktree?projectID=proj_x", None, auth);
    assert_eq!(status, 200, "profile worktree list body: {body}");
    assert_eq!(body.trim(), "[]", "profile worktree list empty: {body}");

    let (status, body) = request("POST", "/api/worktree", Some("{\"projectID\":\"proj_x\"}"), auth);
    assert_eq!(status, 400, "profile worktree create degraded body: {body}");
    assert!(body.contains("WorktreeError"), "profile worktree create tag: {body}");

    drop(server);
}

/// R72 (workerd.test.ts:201 W8 attached-workspace FS, BB-PROF
/// labelled): under the workerd profile, FS routes at an
/// attached workspace root (registered via the machine workspace
/// route) route through to the disk driver — write/read/list/
/// find all succeed — while bare locations keep the typed 503.
/// Upstream drives a memory driver; Rust's registry provider is
/// disk, so the routing is mirrored, the driver is not.
#[test]
fn workerd_profile_attached_workspace_fs_routes_through() {
    let server = start_server(true, Some("secret"), Some("workerd-test"), false);
    let auth = Some(AUTH);
    let root = std::env::temp_dir().join(format!("opencode-rust-w8-ws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let root_str = root.display().to_string();

    let body = format!("{{\"directory\":\"{root_str}\"}}");
    let (status, resp) = request("POST", "/api/experimental/machine/workspace", Some(&body), auth);
    assert_eq!(status, 200, "workspace create body: {resp}");
    assert!(resp.contains("wrk_"), "workspace id minted: {resp}");

    let write_path = format!("/api/experimental/fs/write?location[directory]={root_str}&path=app.ts");
    let (status, resp) = try_request(
        "POST",
        &write_path,
        Some("export const ok = true"),
        auth,
        Some("application/octet-stream"),
    )
    .expect("attached fs write request");
    assert_eq!(status, 200, "attached fs write body: {resp}");

    let (status, resp) = request("GET", &format!("/api/fs/read/app.ts?location[directory]={root_str}"), None, auth);
    assert_eq!(status, 200, "attached fs read body: {resp}");
    assert_eq!(resp, "export const ok = true");

    let (status, resp) = request("GET", &format!("/api/fs/list?location[directory]={root_str}&path=."), None, auth);
    assert_eq!(status, 200, "attached fs list body: {resp}");
    assert!(resp.contains("app.ts"), "attached list shows app.ts: {resp}");

    let (status, resp) = request("GET", &format!("/api/fs/find?location[directory]={root_str}&query=app"), None, auth);
    assert_eq!(status, 200, "attached fs find body: {resp}");
    assert!(resp.contains("app.ts"), "attached find shows app.ts: {resp}");

    let (status, resp) = request("GET", "/api/fs/read/app.ts?location[directory]=/", None, auth);
    assert_eq!(status, 503, "bare fs read still 503: {resp}");

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn workerd_profile_bare_location_fs_and_pty_unavailable() {
    let server = start_server(true, Some("secret"), Some("workerd-test"), false);
    let auth = Some(AUTH);

    let (status, body) = request("GET", "/api/fs/list?location[directory]=/", None, auth);
    assert_eq!(status, 503, "fs/list body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("fs/list JSON");
    assert_eq!(value["_tag"], "ServiceUnavailableError");
    assert_eq!(value["service"], "filesystem");

    let (status, body) = request("GET", "/api/fs/read/a.txt?location[directory]=/", None, auth);
    assert_eq!(status, 503, "fs/read body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("fs/read JSON");
    assert_eq!(value["_tag"], "ServiceUnavailableError");
    assert_eq!(value["service"], "filesystem");

    let (status, body) = request("GET", "/api/fs/find?location[directory]=/&query=a", None, auth);
    assert_eq!(status, 503, "fs/find body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("fs/find JSON");
    assert_eq!(value["_tag"], "ServiceUnavailableError");
    assert_eq!(value["service"], "filesystem");

    let (status, body) = try_request(
        "POST",
        "/api/experimental/fs/write?location[directory]=/&path=/out.txt",
        Some("unavailable"),
        auth,
        Some("application/octet-stream"),
    )
    .expect("fs write request");
    assert_eq!(status, 503, "fs/write body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("fs/write JSON");
    assert_eq!(value["_tag"], "ServiceUnavailableError");
    assert_eq!(value["service"], "filesystem");

    let (status, body) = request("GET", "/api/pty?location[directory]=/", None, auth);
    assert_eq!(status, 200, "pty list body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("pty list JSON");
    assert_eq!(value["data"], serde_json::json!([]), "workerd pty list is empty");

    let (status, body) = request("GET", "/api/pty/pty_missing?location[directory]=/", None, auth);
    assert_eq!(status, 404, "pty get body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("pty get JSON");
    assert_eq!(value["_tag"], "PtyNotFoundError");
    assert_eq!(value["ptyID"], "pty_missing");

    let (status, body) = request("POST", "/api/pty?location[directory]=/", Some("{}"), auth);
    assert_eq!(status, 503, "pty create body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("pty create JSON");
    assert_eq!(value["_tag"], "ServiceUnavailableError");
    assert_eq!(value["service"], "pty");
    assert_eq!(value["message"], "PTY sessions are not available in this runtime");

    drop(server);
}

/// R79 (workerd.test.ts:114 W3, BB-PROF labelled): the profile serves
/// the bundled catalog snapshot — it ignores a host disk cache with live
/// models and still merges explicit config models.
#[test]
fn workerd_profile_serves_bundled_models_without_host_cache() {
    let server = start_server_with_setup(true, Some("secret"), Some("workerd-test"), false, |directory| {
        let cache_dir = directory.join(".cache").join("opencode-rust");
        std::fs::create_dir_all(&cache_dir).expect("create cache dir");
        std::fs::write(
            cache_dir.join("models.json"),
            r#"[{"id":"cache-sentinel","modelID":"cache-sentinel","providerID":"opencode-go","name":"Host Cache Sentinel"}]"#,
        )
        .expect("seed host cache sentinel");
        std::fs::write(
            directory.join("opencode.json"),
            r#"{"providers":{"local":{"package":"aisdk:@ai-sdk/openai-compatible","settings":{"baseURL":"http://127.0.0.1:1/v1"},"models":{"explicit-model":{"name":"Explicit Model"}}}}}"#,
        )
        .expect("write config");
    });

    let (status, body) = request("GET", "/api/model", None, Some(AUTH));
    assert_eq!(status, 200, "profile /api/model body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("/api/model JSON");
    let ids: Vec<&str> = value["data"]
        .as_array()
        .expect("model data array")
        .iter()
        .filter_map(|model| model["id"].as_str())
        .collect();
    assert!(
        !ids.contains(&"cache-sentinel"),
        "profile must not load the host disk cache: {ids:?}"
    );
    assert!(
        !ids.contains(&"disc-discovered"),
        "profile must not run config-provider discovery: {ids:?}"
    );
    assert!(ids.contains(&"muse-ember-1.1-free"), "bundled fallback model present: {ids:?}");
    assert!(ids.contains(&"explicit-model"), "explicit config model still merged: {ids:?}");

    drop(server);
}

/// R79 (workerd.test.ts:401 W12 + :122/:430 W4/W13, BB-PROF labelled):
/// booting the workerd profile leaves no idle timer churning DO storage,
/// and plugin update reports the clear npm-unavailable error instead of
/// running an installer or arming a 24-hour loop.
#[test]
fn workerd_profile_no_idle_timers_and_plugin_update_npm_error() {
    let server = start_server(true, Some("secret"), Some("workerd-test"), true);
    let state_path = server.state_path.clone().expect("state path");
    assert!(state_path.exists(), "profile boot should write the DO storage snapshot");

    // Let any startup task settle, then verify the DO snapshot is static:
    // the default profile's 150 ms automation scheduler would rewrite its
    // leader lease every tick.
    std::thread::sleep(Duration::from_millis(100));
    let before = std::fs::read(&state_path).expect("read DO snapshot before");
    std::thread::sleep(Duration::from_millis(650));
    let after = std::fs::read(&state_path).expect("read DO snapshot after");
    assert_eq!(before, after, "workerd profile must not run idle timer loops that write DO storage");

    let (status, body) = request("POST", "/api/plugin/update", Some(r#"{"targets":[]}"#), Some(AUTH));
    assert_eq!(status, 204, "empty plugin targets body: {body}");

    let (status, body) = request("POST", "/api/plugin/update", Some(r#"{"targets":["some-package"]}"#), Some(AUTH));
    assert_eq!(status, 503, "plugin update npm body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("plugin update JSON");
    assert_eq!(value["_tag"], "ServiceUnavailableError");
    assert_eq!(value["service"], "npm");
    assert_eq!(value["message"], "Npm.add is not supported in this runtime");

    drop(server);
}

/// R85 (workerd.test.ts:449/531 W14 inline env leg, BB-PROF
/// labelled): `{env:NAME}` in the directory config is substituted
/// before `experimental.machines` is resolved, so the same profile
/// config toggles the machines gate with the child env value.
#[test]
fn workerd_profile_machines_flag_substitutes_env_in_config() {
    for (value, expect_status) in [("true", 200_u16), ("false", 403_u16)] {
        let server = start_server_with_env(
            true,
            Some("secret"),
            Some("workerd-test"),
            false,
            &[("OPENCODE_WORKERD_MACHINES_TEST", value)],
            |directory| {
                std::fs::write(
                    directory.join("opencode.json"),
                    r#"{"experimental":{"machines":{env:OPENCODE_WORKERD_MACHINES_TEST}}}"#,
                )
                .expect("write config");
            },
        );
        let (status, body) = request("GET", "/api/experimental/machine", None, Some(AUTH));
        assert_eq!(
            status, expect_status,
            "machines flag via {{env:}}={value} body: {body}"
        );
        if expect_status == 403 {
            assert!(body.contains("ForbiddenError"), "disabled machines error body: {body}");
        }
        drop(server);
    }
}

/// R84 (workerd.test.ts:164 W7, BB-PROF labelled): creating a
/// workspace under the workerd profile arms the 20-minute Durable
/// Object idle alarm (persisted alarm + idle deadline), and a wake
/// with a due alarm sweeps the deadline and clears the alarm.
#[test]
fn workerd_profile_workspace_create_arms_idle_alarm_and_sweep_clears() {
    let mut server = start_server(true, Some("secret"), Some("workerd-test"), true);
    let state_path = server.state_path.clone().expect("state path");
    let before = now_ms();
    let (status, body) = request(
        "POST",
        "/api/experimental/machine/workspace",
        Some(r#"{"directory":"/tmp"}"#),
        Some(AUTH),
    );
    assert_eq!(status, 200, "workspace create body: {body}");
    let created: serde_json::Value = serde_json::from_str(&body).expect("workspace create JSON");
    let id = created["data"]["id"].as_str().expect("workspace id").to_string();
    let after = now_ms();

    let snapshot: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).expect("read state")).expect("state JSON");
    let alarm = snapshot["alarm"].as_i64().expect("workspace create arms DO alarm");
    assert!(
        alarm >= before + 20 * 60 * 1000 && alarm <= after + 20 * 60 * 1000,
        "idle alarm is 20 minutes ahead: {alarm} not in [{before},{after}]+1200000"
    );
    let idle_key = format!("workspace.idle.{id}");
    assert!(
        snapshot["entries"].get(&idle_key).is_some(),
        "idle deadline entry persisted: {snapshot}"
    );

    // Simulate the DO waking with the deadline/alarm already due:
    // the alarm loop sweeps the workspace deadline and clears the alarm.
    let mut due = snapshot;
    due["alarm"] = serde_json::json!(1);
    due["entries"][&idle_key] = serde_json::json!([49]); // "1" ms deadline
    std::fs::write(&state_path, serde_json::to_string(&due).expect("serialize due state")).expect("write due state");
    server.restart();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut swept = serde_json::Value::Null;
    while Instant::now() < deadline {
        swept = serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap_or_default()).unwrap_or(serde_json::Value::Null);
        if swept["alarm"].is_null() && swept["entries"].get(&idle_key).is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(swept["alarm"].is_null(), "due alarm swept and cleared: {swept}");
    assert!(
        swept["entries"].get(&idle_key).is_none(),
        "due workspace idle deadline removed: {swept}"
    );
    server.stop();
}

#[test]
fn workerd_profile_identity_persists_in_durable_object_storage() {
    let mut server = start_server(true, Some("secret"), Some("workerd-test"), true);
    let state_path = server.state_path.clone().expect("state path");
    assert!(state_path.exists(), "profile boot should write the DO storage snapshot");

    let (status, body) = request(
        "POST",
        "/api/experimental/machine",
        Some(r#"{"name":"gpu","reach":[]}"#),
        Some(AUTH),
    );
    assert_eq!(status, 200, "machine add body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("machine add JSON");
    let join = value["data"]["join"].as_str().expect("machine add join");
    let home_first = join_home(join);
    assert_eq!(home_first.len(), 43, "Ed25519 home base64url length");

    assert!(state_path.exists(), "DO storage snapshot should be written");
    let snapshot = std::fs::read_to_string(&state_path).expect("read DO storage snapshot");
    assert!(snapshot.contains("machine.home-key"), "snapshot: {snapshot}");

    server.restart();
    let (status, body) = request(
        "POST",
        "/api/experimental/machine",
        Some(r#"{"name":"gpu","reach":[]}"#),
        Some(AUTH),
    );
    assert_eq!(status, 200, "machine add after restart body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).expect("machine add after restart JSON");
    let join = value["data"]["join"].as_str().expect("restarted machine add join");
    assert_eq!(join_home(join), home_first, "DO KV identity must survive restart");

    server.stop();
}

#[test]
fn default_profile_keeps_persistent_pty_capability() {
    let server = start_server(false, None, None, false);
    let (status, body) = request("GET", "/api/info", None, None);
    assert_eq!(status, 200, "default /api/info body: {body}");
    let info: serde_json::Value = serde_json::from_str(&body).expect("/api/info JSON");
    assert_eq!(info["capabilities"]["persistentPty"], true);
    drop(server);
}
