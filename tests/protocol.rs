//! End-to-end tests for the RLRS-Protocol v1.0 control plane in stratic-core:
//! real WebSocket clients, real git repos and mock HTTP servers for
//! pumice-daemon / Alist.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use stratic::engine::{ChangeHook, Engine};
use stratic::git::GitClient;
use stratic::options::{Options, Strategy};
use stratic::protocol::messages::{endpoint, new_uuid};
use stratic::protocol::ws::{WsConn, WsWriter};
use stratic::protocol::{AlistConfig, ProtocolHost, ProtocolOptions, ProtocolRepo};
use stratic::state::{now, states, RepoState, SharedState, State, StateStore};
use stratic::watcher::RepoWatcher;
use tempfile::TempDir;

fn p(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

struct Fixture {
    _dir: TempDir,
    work: PathBuf,
    bare: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let work = dir.path().join("work");
        let bare = dir.path().join("remote.git");
        let bootstrap = GitClient::new(dir.path());
        bootstrap.run(&["init", "-b", "main", &p(&work)]).unwrap();
        bootstrap.run(&["init", "--bare", "-b", "main", &p(&bare)]).unwrap();
        let git = GitClient::new(&work);
        git.run(&["config", "user.email", "stratic@test.local"]).unwrap();
        git.run(&["config", "user.name", "Stratic Test"]).unwrap();
        git.run(&["remote", "add", "origin", &p(&bare)]).unwrap();
        fs::write(work.join("README.md"), "initial\n").unwrap();
        assert!(git.add_all().unwrap().ok());
        assert!(git.commit("initial").unwrap().ok());
        assert!(git.push().unwrap().ok(), "initial push failed");
        Self {
            _dir: dir,
            work,
            bare,
        }
    }

    fn repo(&self) -> ProtocolRepo {
        ProtocolRepo {
            name: "demo".into(),
            root: self.work.clone(),
            remote: None,
            branch: None,
            commit_message: "auto: {repo} {timestamp}".into(),
        }
    }

    fn remote_log(&self, format: &str) -> String {
        let result = GitClient::new(self.bare.parent().unwrap())
            .run(&["--git-dir", &p(&self.bare), "log", "-1", &format!("--pretty={format}")])
            .unwrap();
        assert!(result.ok(), "{}", result.output());
        result.stdout.trim().to_string()
    }

    fn remote_count(&self) -> usize {
        let result = GitClient::new(self.bare.parent().unwrap())
            .run(&["--git-dir", &p(&self.bare), "rev-list", "--count", "HEAD"])
            .unwrap();
        result.stdout.trim().parse().unwrap()
    }
}

fn test_options(state_dir: &Path) -> ProtocolOptions {
    ProtocolOptions {
        state_dir: state_dir.to_path_buf(),
        control_port: 0,
        register_pumice: false,
        discovery: false,
        auto_consent: true,
        ..Default::default()
    }
}

struct TestClient {
    conn: WsConn,
    writer: Arc<Mutex<WsWriter>>,
    app_id: String,
    device_id: String,
    instance_id: String,
}

impl TestClient {
    fn connect(port: u16, app_id: &str) -> Self {
        let conn = WsConn::connect(
            &format!("127.0.0.1:{port}"),
            "/rlrs",
            Duration::from_secs(5),
        )
        .unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        let writer = conn.writer();
        Self {
            conn,
            writer,
            app_id: app_id.to_string(),
            device_id: new_uuid(),
            instance_id: new_uuid(),
        }
    }

    fn endpoint(&self) -> Value {
        endpoint(&self.app_id, &self.device_id, Some(&self.instance_id))
    }

    fn send_raw(&mut self, message: &Value) {
        self.writer
            .lock()
            .unwrap()
            .send_text(&message.to_string())
            .unwrap();
    }

    fn read_response_for(&mut self, id: &str) -> Value {
        loop {
            let text = self
                .conn
                .read_text()
                .unwrap()
                .expect("connection closed before response");
            let value: Value = serde_json::from_str(&text).unwrap();
            if value.get("type").and_then(Value::as_str) == Some("event") {
                continue;
            }
            assert_eq!(value["id"], id, "unexpected response: {value}");
            return value;
        }
    }

    fn read_event(&mut self) -> Value {
        loop {
            let text = self
                .conn
                .read_text()
                .unwrap()
                .expect("connection closed before event");
            let value: Value = serde_json::from_str(&text).unwrap();
            if value.get("type").and_then(Value::as_str) == Some("event") {
                return value;
            }
        }
    }

    fn request_full(
        &mut self,
        id: &str,
        action: &str,
        params: Value,
        token: Option<&str>,
        ts: Option<i64>,
        ttl: Option<i64>,
    ) -> Value {
        let mut message = json!({
            "v": "1.0",
            "type": "request",
            "id": id,
            "from": self.endpoint(),
            "to": endpoint("rlrs.stratic", HOST_DEVICE.with(|cell| cell.borrow().clone()).as_str(), None),
            "action": action,
            "params": params,
            "ts": ts.unwrap_or_else(|| now() as i64),
            "ttl": ttl.unwrap_or(30),
        });
        if let Some(token) = token {
            message["auth"] = json!({ "token": token });
        }
        self.send_raw(&message);
        self.read_response_for(id)
    }

    fn request(&mut self, action: &str, params: Value, token: Option<&str>) -> Value {
        let id = new_uuid();
        self.request_full(&id, action, params, token, None, None)
    }
}

// 每个测试的 host device_id 通过 thread-local 传给客户端构造 `to`（单线程测试）。
thread_local! {
    static HOST_DEVICE: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
}

fn connect_client(host: &ProtocolHost, app_id: &str) -> TestClient {
    HOST_DEVICE.with(|cell| *cell.borrow_mut() = host.device_id().to_string());
    let mut client = TestClient::connect(host.port(), app_id);
    HOST_DEVICE.with(|cell| *cell.borrow_mut() = host.device_id().to_string());
    let _ = &mut client;
    client
}

/// 简单的 HTTP/1.1 mock：responder 接收 (request_line, headers_lowercase, file_path_header, body)。
struct MockHttp {
    port: u16,
    calls: Arc<Mutex<Vec<(String, HashMap<String, String>, Vec<u8>)>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockHttp {
    fn start<F>(responder: F) -> Self
    where
        F: Fn(&str, &HashMap<String, String>, &[u8]) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let responder = Arc::new(responder);
        let calls_bg = Arc::clone(&calls);
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let responder = Arc::clone(&responder);
                        let calls = Arc::clone(&calls_bg);
                        thread::spawn(move || handle_mock_connection(stream, responder, calls));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            calls,
            stop,
            handle: Some(handle),
        }
    }

    fn calls(&self) -> Vec<(String, HashMap<String, String>, Vec<u8>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl Drop for MockHttp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_mock_connection<F>(
    mut stream: TcpStream,
    responder: Arc<F>,
    calls: Arc<Mutex<Vec<(String, HashMap<String, String>, Vec<u8>)>>>,
) where
    F: Fn(&str, &HashMap<String, String>, &[u8]) -> (u16, String),
{
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut raw = Vec::new();
    let mut buffer = [0u8; 8192];
    let header_end;
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return,
            Ok(n) => {
                raw.extend_from_slice(&buffer[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = pos;
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&buffer[..n]),
            Err(_) => break,
        }
    }
    body.truncate(content_length);
    calls
        .lock()
        .unwrap()
        .push((request_line.clone(), headers.clone(), body.clone()));
    let (status, payload) = responder(&request_line, &headers, &body);
    let response = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, condition: F, what: &str) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        thread::sleep(Duration::from_millis(30));
    }
    panic!("timeout waiting for {what}");
}

#[test]
fn ping_discover_and_auth_pipeline() {
    let dir = TempDir::new().unwrap();
    let fixture = Fixture::new();
    let mut options = test_options(&dir.path().join("state"));
    // 这一条验证 headless 默认拒绝用户授权（Deny 语义），不能用 AutoGrant。
    options.auto_consent = false;
    let host = ProtocolHost::start(options, vec![fixture.repo()], None).unwrap();
    let mut agate = connect_client(&host, "rlrs.agate");

    // L0：PING / DISCOVER 无需令牌。
    let ping = agate.request("PING", json!({"seq": 7}), None);
    assert_eq!(ping["status"], "ok");
    assert_eq!(ping["result"]["seq"], 7);
    assert_eq!(ping["result"]["status"], "ok");
    let discover = agate.request("DISCOVER", json!({}), None);
    assert_eq!(discover["status"], "ok");
    assert!(discover["result"]["peers"].is_array());

    // 缺令牌 / 坏令牌。
    let no_token = agate.request("stratic.commitPush", json!({"repo": "demo"}), None);
    assert_eq!(no_token["status"], "error");
    assert_eq!(no_token["error"]["code"], "E_AUTH_REQUIRED");
    let bad_token = agate.request(
        "stratic.commitPush",
        json!({"repo": "demo"}),
        Some("not-a-token"),
    );
    assert_eq!(bad_token["error"]["code"], "E_AUTH_FAILED");

    // 权限级别不足 / 能力不符 / 未信任 / 未授权逐级拒绝。
    let device = agate.device_id.clone();
    let l1_token = host
        .issue_token("rlrs.agate", &device, &["stratic.commitPush".into()], 1, 300)
        .unwrap();
    let reply = agate.request(
        "stratic.commitPush",
        json!({"repo": "demo"}),
        Some(&l1_token),
    );
    assert_eq!(reply["error"]["code"], "E_FORBIDDEN");

    let wrong_cap = host
        .issue_token("rlrs.agate", &device, &["stratic.triggerSync".into()], 2, 300)
        .unwrap();
    let reply = agate.request(
        "stratic.commitPush",
        json!({"repo": "demo"}),
        Some(&wrong_cap),
    );
    assert_eq!(reply["error"]["code"], "E_FORBIDDEN");

    let l2_token = host
        .issue_token("rlrs.agate", &device, &["stratic.commitPush".into()], 2, 300)
        .unwrap();
    let reply = agate.request(
        "stratic.commitPush",
        json!({"repo": "demo"}),
        Some(&l2_token),
    );
    assert_eq!(reply["error"]["code"], "E_FORBIDDEN");

    // 信任但 headless 无授权：E_AUTH_REQUIRED。
    host.trust("rlrs.agate", &device).unwrap();
    let reply = agate.request(
        "stratic.commitPush",
        json!({"repo": "demo"}),
        Some(&l2_token),
    );
    assert_eq!(reply["error"]["code"], "E_AUTH_REQUIRED");

    // 令牌身份与 from 不一致。
    let other_device = new_uuid();
    let foreign = host
        .issue_token("rlrs.agate", &other_device, &["stratic.commitPush".into()], 2, 300)
        .unwrap();
    let reply = agate.request(
        "stratic.commitPush",
        json!({"repo": "demo"}),
        Some(&foreign),
    );
    assert_eq!(reply["error"]["code"], "E_AUTH_FAILED");

    // 未声明的业务 action → E_CAPABILITY_MISSING。
    let reply = agate.request("stratic.nope", json!({}), Some(&l2_token));
    assert_eq!(reply["error"]["code"], "E_CAPABILITY_MISSING");

    // ttl 过期（非 PING 请求在鉴权阶段检查）。
    let id = new_uuid();
    let expired_ts = now() as i64 - 120;
    let reply = agate.request_full(
        &id,
        "stratic.commitPush",
        json!({"repo": "demo"}),
        Some(&l2_token),
        Some(expired_ts),
        Some(30),
    );
    assert_eq!(reply["error"]["code"], "E_TIMEOUT");

    // 幂等：相同 id 重发返回首次响应（缓存）。
    let id = new_uuid();
    let first = agate.request_full(&id, "PING", json!({"seq": 1}), None, None, None);
    let second = agate.request_full(&id, "PING", json!({"seq": 2}), None, None, None);
    assert_eq!(first["result"]["seq"], 1);
    assert_eq!(second["result"]["seq"], 1);
}

#[test]
fn commit_push_and_trigger_sync_actions() {
    let dir = TempDir::new().unwrap();
    let fixture = Fixture::new();
    let state_home = dir.path().join("stratic-home");
    let initial = State {
        pid: std::process::id(),
        heartbeat_at: now(),
        repository: p(&fixture.work),
        repositories: vec![RepoState {
            path: p(&fixture.work),
            name: "demo".into(),
            state: states::WATCHING.into(),
            pending_changes: 3,
            ..Default::default()
        }],
        ..Default::default()
    };
    let shared = SharedState::new(initial, StateStore::new(&state_home));
    let host = ProtocolHost::start(
        test_options(&dir.path().join("state")),
        vec![fixture.repo()],
        Some(Arc::clone(&shared)),
    )
    .unwrap();

    let mut agate = connect_client(&host, "rlrs.agate");
    let agate_device = agate.device_id.clone();
    host.trust("rlrs.agate", &agate_device).unwrap();
    let token = host
        .issue_token("rlrs.agate", &agate_device, &["stratic.commitPush".into()], 2, 300)
        .unwrap();

    // 没有改动：skipped，不产生提交。
    let initial_count = fixture.remote_count();
    let reply = agate.request(
        "stratic.commitPush",
        json!({"repo": "demo", "message": "should not commit"}),
        Some(&token),
    );
    assert_eq!(reply["status"], "ok");
    assert_eq!(reply["result"]["commit"], "");
    assert_eq!(reply["result"]["pushed"], false);
    assert_eq!(fixture.remote_count(), initial_count);

    // 修改文件 → 指定 message 提交并推送。
    fs::write(fixture.work.join("note.txt"), "hello protocol\n").unwrap();
    let reply = agate.request(
        "stratic.commitPush",
        json!({"repo": "demo", "message": "remote: update note"}),
        Some(&token),
    );
    assert_eq!(reply["status"], "ok", "{reply}");
    assert_eq!(reply["result"]["pushed"], true);
    let commit = reply["result"]["commit"].as_str().unwrap().to_string();
    assert_eq!(commit.len(), 40, "expected full sha: {commit}");
    assert_eq!(fixture.remote_count(), initial_count + 1);
    assert_eq!(fixture.remote_log("%s"), "remote: update note");
    assert_eq!(fixture.remote_log("%H"), commit);

    let snapshot = shared.snapshot();
    assert_eq!(snapshot.repositories[0].last_sync_result, "ok");
    assert!(snapshot.repositories[0].last_sync_message.starts_with("pushed:"));
    assert_eq!(snapshot.repositories[0].pending_changes, 0);

    // 未知仓库。
    let reply = agate.request(
        "stratic.commitPush",
        json!({"repo": "missing", "message": "x"}),
        Some(&token),
    );
    assert_eq!(reply["error"]["code"], "E_NOT_FOUND");
    assert_eq!(reply["status"], "error");

    // Lapidyn 触发立即同步：用默认提交模板，按子路径定位仓库。
    let mut lapidyn = connect_client(&host, "rlrs.lapidyn");
    let lapidyn_device = lapidyn.device_id.clone();
    host.trust("rlrs.lapidyn", &lapidyn_device).unwrap();
    let sync_token = host
        .issue_token("rlrs.lapidyn", &lapidyn_device, &["stratic.triggerSync".into()], 1, 300)
        .unwrap();
    fs::create_dir_all(fixture.work.join("src")).unwrap();
    fs::write(fixture.work.join("src").join("lib.rs"), "pub fn x() {}\n").unwrap();
    let reply = lapidyn.request(
        "stratic.triggerSync",
        json!({"path": p(&fixture.work.join("src").join("lib.rs"))}),
        Some(&sync_token),
    );
    assert_eq!(reply["status"], "ok", "{reply}");
    assert_eq!(reply["result"]["repo"], "demo");
    assert_eq!(reply["result"]["pushed"], true);
    assert_eq!(reply["result"]["status"], "ok");
    assert_eq!(fixture.remote_count(), initial_count + 2);
    let subject = fixture.remote_log("%s");
    assert!(subject.starts_with("auto: demo "), "unexpected subject: {subject}");

    // 仓库外路径 → E_NOT_FOUND。
    let reply = lapidyn.request(
        "stratic.triggerSync",
        json!({"path": p(&dir.path().join("outside.txt"))}),
        Some(&sync_token),
    );
    assert_eq!(reply["error"]["code"], "E_NOT_FOUND");
}

#[test]
fn sync_artifact_alist_mock() {
    let mock = MockHttp::start(|line, _headers, _body| {
        if line.starts_with("PUT /api/fs/put ") {
            (200, r#"{"code":200,"message":"success","data":null}"#.to_string())
        } else {
            (404, r#"{"code":404,"message":"not found"}"#.to_string())
        }
    });
    let dir = TempDir::new().unwrap();
    let artifacts = dir.path().join("artifacts");
    fs::create_dir_all(&artifacts).unwrap();
    let transfer_id = new_uuid();
    let artifact_file = artifacts.join(format!("{transfer_id}.zip"));
    fs::write(&artifact_file, b"artifact-bytes-123").unwrap();

    let mut options = test_options(&dir.path().join("state"));
    options.artifacts_dir = Some(artifacts.clone());
    options.alist = AlistConfig {
        url: Some(format!("http://127.0.0.1:{}", mock.port)),
        token: Some("alist-token".into()),
        remote_dir: "/stratic-artifacts".into(),
    };
    let host = ProtocolHost::start(options, vec![], None).unwrap();

    let mut basalt = connect_client(&host, "rlrs.basalt");
    let device = basalt.device_id.clone();
    host.trust("rlrs.basalt", &device).unwrap();
    let token = host
        .issue_token("rlrs.basalt", &device, &["stratic.syncArtifact".into()], 1, 300)
        .unwrap();

    let reply = basalt.request(
        "stratic.syncArtifact",
        json!({"transfer_id": transfer_id, "backend": "alist"}),
        Some(&token),
    );
    assert_eq!(reply["status"], "ok", "{reply}");
    let result = &reply["result"];
    assert_eq!(result["backend"], "alist");
    assert_eq!(result["name"], format!("{transfer_id}.zip"));
    assert_eq!(result["size"], 18);
    assert!(result["url"]
        .as_str()
        .unwrap()
        .ends_with(&format!("/stratic-artifacts/{transfer_id}.zip")));
    assert_eq!(result["sha256"].as_str().unwrap().len(), 64);

    let calls = mock.calls();
    assert_eq!(calls.len(), 1);
    let (line, headers, body) = &calls[0];
    assert!(line.starts_with("PUT /api/fs/put "), "{line}");
    assert_eq!(
        headers.get("file-path").map(String::as_str),
        Some(format!("/stratic-artifacts/{transfer_id}.zip").as_str())
    );
    assert_eq!(headers.get("authorization").map(String::as_str), Some("alist-token"));
    assert_eq!(body.as_slice(), b"artifact-bytes-123");

    // 找不到 transfer_id / 未知 backend / unsupported git-lfs。
    let missing = basalt.request(
        "stratic.syncArtifact",
        json!({"transfer_id": new_uuid(), "backend": "alist"}),
        Some(&token),
    );
    assert_eq!(missing["error"]["code"], "E_NOT_FOUND");
    let bad_backend = basalt.request(
        "stratic.syncArtifact",
        json!({"transfer_id": transfer_id, "backend": "nope"}),
        Some(&token),
    );
    assert_eq!(bad_backend["error"]["code"], "E_INVALID_PARAMS");
    let lfs = basalt.request(
        "stratic.syncArtifact",
        json!({"transfer_id": transfer_id, "backend": "git-lfs"}),
        Some(&token),
    );
    assert_eq!(lfs["error"]["code"], "E_INVALID_PARAMS");
}

#[test]
fn notify_change_reaches_connected_chert_peer() {
    let dir = TempDir::new().unwrap();
    let host = ProtocolHost::start(test_options(&dir.path().join("state")), vec![], None).unwrap();
    let mut chert = connect_client(&host, "rlrs.chert");
    // 先发 PING 让服务端记录对端端点（事件按已识别会话投递）。
    let pong = chert.request("PING", json!({"seq": 1}), None);
    assert_eq!(pong["status"], "ok");
    let delivered = host.notify_change("demo", &["src/main.rs".into(), "README.md".into()]);
    assert_eq!(delivered, 1);
    let event = chert.read_event();
    assert_eq!(event["action"], "stratic.notifyChange");
    assert_eq!(event["from"]["app_id"], "rlrs.stratic");
    assert_eq!(event["params"]["repo"], "demo");
    assert_eq!(event["params"]["changed_paths"][0], "src/main.rs");
    assert_eq!(event["params"]["changed_paths"][1], "README.md");
}

#[test]
fn engine_change_hook_emits_watcher_paths() {
    let fixture = Fixture::new();
    let dir = TempDir::new().unwrap();
    let shared = SharedState::new(
        State {
            pid: std::process::id(),
            heartbeat_at: now(),
            repository: p(&fixture.work),
            ..Default::default()
        },
        StateStore::new(dir.path().join("state-home")),
    );
    let opts = Options {
        path: fixture.work.clone(),
        strategy: Strategy::Immediate,
        delay: Duration::from_secs(1),
        excludes: vec![".git".into()],
        branch: None,
        remote: None,
        commit_message: "auto: {repo}".into(),
        include_patterns: vec![],
        exclude_patterns: vec![],
    };
    let watcher = RepoWatcher::new(&fixture.work, &opts.excludes, &[], &[]).unwrap();
    let mut engine = Engine::new(opts, GitClient::new(&fixture.work), watcher, Arc::clone(&shared), 0);
    let seen: Arc<Mutex<Vec<(String, Vec<String>)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen);
    let hook: ChangeHook = Arc::new(move |repo: &str, paths: &[String]| {
        seen_bg
            .lock()
            .unwrap()
            .push((repo.to_string(), paths.to_vec()));
    });
    engine.set_change_hook(hook);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = thread::spawn(move || engine.run(stop_bg));
    thread::sleep(Duration::from_millis(150));
    fs::write(fixture.work.join("hooked.txt"), "changed\n").unwrap();
    wait_until(
        Duration::from_secs(6),
        || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|(_, paths)| paths.iter().any(|item| item.ends_with("hooked.txt")))
        },
        "engine change hook",
    );
    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls[0].0, "work");
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join().unwrap();
}

#[test]
fn pumice_registration_against_mock_daemon() {
    let mock = MockHttp::start(|line, _headers, _body| {
        if line.starts_with("POST /v1/services/unregister ") {
            (200, r#"{"ok":true}"#.to_string())
        } else if line.starts_with("POST /v1/services ") {
            (201, r#"{"ok":true,"service":{"name":"rlrs.stratic"}}"#.to_string())
        } else {
            (200, r#"{"ok":true}"#.to_string())
        }
    });
    let dir = TempDir::new().unwrap();
    let mut options = test_options(&dir.path().join("state"));
    options.register_pumice = true;
    options.pumice_port = mock.port;
    let host = ProtocolHost::start(options, vec![], None).unwrap();
    let control_port = host.port();
    wait_until(
        Duration::from_secs(3),
        || host.pumice_registered(),
        "pumice registration",
    );
    let calls = mock.calls();
    let register = calls
        .iter()
        .find(|(line, _, _)| line.starts_with("POST /v1/services "))
        .expect("register call");
    let body: Value = serde_json::from_slice(&register.2).unwrap();
    assert_eq!(body["name"], "rlrs.stratic");
    assert_eq!(body["port"], control_port);
    assert_eq!(body["owner"], format!("stratic:{}", std::process::id()));

    host.stop();
    let calls = mock.calls();
    let unregister = calls
        .iter()
        .find(|(line, _, _)| line.starts_with("POST /v1/services/unregister "))
        .expect("unregister call");
    let body: Value = serde_json::from_slice(&unregister.2).unwrap();
    assert_eq!(body["name"], "rlrs.stratic");
}

#[test]
fn focuses_bytes_on_ws_control_plane_and_ignores_wrong_target() {
    let dir = TempDir::new().unwrap();
    let host = ProtocolHost::start(test_options(&dir.path().join("state")), vec![], None).unwrap();
    let mut agate = connect_client(&host, "rlrs.agate");
    // 手工构造 to.device_id 指向别处 → E_NOT_FOUND。
    let id = new_uuid();
    let message = json!({
        "v": "1.0", "type": "request", "id": id,
        "from": agate.endpoint(),
        "to": endpoint("rlrs.stratic", &new_uuid(), None),
        "action": "PING", "params": {}, "ts": now(), "ttl": 30
    });
    agate.send_raw(&message);
    let response = agate.read_response_for(&id);
    // PING 在鉴权前处理，不校验 to；改用业务 action 校验 to。
    assert_eq!(response["status"], "ok");

    let token = host
        .issue_token("rlrs.agate", &agate.device_id, &["stratic.triggerSync".into()], 1, 300)
        .unwrap();
    host.trust("rlrs.agate", &agate.device_id).unwrap();
    let id = new_uuid();
    let message = json!({
        "v": "1.0", "type": "request", "id": id,
        "from": agate.endpoint(),
        "to": endpoint("rlrs.stratic", &new_uuid(), None),
        "action": "stratic.triggerSync", "params": {"path": "x"},
        "auth": {"token": token}, "ts": now(), "ttl": 30
    });
    agate.send_raw(&message);
    let response = agate.read_response_for(&id);
    assert_eq!(response["error"]["code"], "E_NOT_FOUND");
}
