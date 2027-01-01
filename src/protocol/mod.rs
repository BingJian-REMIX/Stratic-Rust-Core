//! RLRS-Protocol v1.0 + Pumice control-plane integration for Stratic (`rlrs.stratic`).
//!
//! Layer boundary (SPEC §1.2): Pumice carries raw bytes/service routes only;
//! this module implements the semantic control plane (`/rlrs` WebSocket):
//! envelope validation, capability declaration, token/trust authorization,
//! UDP 47624 discovery and Stratic's three business actions:
//!
//! * `stratic.commitPush`  (L2) — remote auto commit & push for one repo
//! * `stratic.syncArtifact` (L1) — upload a staged artifact (Alist)
//! * `stratic.triggerSync` (L1) — trigger an immediate sync for a repo path
//!
//! and pushes `stratic.notifyChange` (L0 event) to connected peers when the
//! watcher sees changes.

pub mod auth;
pub mod discovery;
pub mod messages;
pub mod pumice;
pub mod ws;

use crate::alist;
use crate::git::GitClient;
use crate::options::{Options, Strategy};
use crate::state::{now, states, SharedState};
use auth::{ConsentMode, TokenAuthority, TrustPolicy};
use discovery::DiscoveryBeacon;
use messages::*;
use pumice::PumiceClient;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use ws::{WsConn, WsWriter};

const ACTION_COMMIT_PUSH: &str = "stratic.commitPush";
const ACTION_SYNC_ARTIFACT: &str = "stratic.syncArtifact";
const ACTION_TRIGGER_SYNC: &str = "stratic.triggerSync";
const IDEMPOTENCY_LIMIT: usize = 4096;

/// 一个可供协议动作操作的仓库（由 CLI 从配置/命令行解析后传入）。
#[derive(Clone, Debug)]
pub struct ProtocolRepo {
    pub name: String,
    pub root: PathBuf,
    pub remote: Option<String>,
    pub branch: Option<String>,
    pub commit_message: String,
}

impl ProtocolRepo {
    fn render_commit_message(&self, secs: u64) -> String {
        let options = Options {
            path: self.root.clone(),
            strategy: Strategy::Delay,
            delay: Duration::from_secs(0),
            excludes: vec![],
            branch: self.branch.clone(),
            remote: self.remote.clone(),
            commit_message: self.commit_message.clone(),
            include_patterns: vec![],
            exclude_patterns: vec![],
        };
        options.render_commit_message_for(secs, &self.name)
    }
}

/// `stratic.syncArtifact` 的 Alist 目标配置；字段为空时回退到环境变量。
#[derive(Clone, Debug, Default)]
pub struct AlistConfig {
    pub url: Option<String>,
    pub token: Option<String>,
    pub remote_dir: String,
}

#[derive(Clone, Debug)]
pub struct ProtocolOptions {
    /// 协议状态目录（`device_id` / `token.key` / `trust.json`）。
    pub state_dir: PathBuf,
    /// `/rlrs` 控制面端口；0 表示自动分配。
    pub control_port: u16,
    /// `pumice-daemon` loopback 控制面端口。
    pub pumice_port: u16,
    /// 是否向 pumice-daemon 注册 `rlrs.stratic`。
    pub register_pumice: bool,
    /// 是否启用 UDP 47624 能力发现广播。
    pub discovery: bool,
    pub discovery_port: u16,
    /// 发现广播目标地址；默认 255.255.255.255（测试可用 127.0.0.1）。
    pub discovery_target: Option<IpAddr>,
    pub discovery_interval: Duration,
    /// headless 模式下是否自动同意 L1/L2 授权请求（默认拒绝）。
    pub auto_consent: bool,
    /// 覆盖 device_id（默认从 state_dir/device_id 读取或生成）。
    pub device_id: Option<String>,
    /// announce 里的本机 IP；默认自动探测。
    pub advertise_ip: Option<String>,
    /// 产物投递目录（`stratic.syncArtifact` 未显式传 path 时按 transfer_id 查找）。
    pub artifacts_dir: Option<PathBuf>,
    pub alist: AlistConfig,
    /// 覆盖 token.key（跨进程测试 / 共享密钥场景）。
    pub token_key: Option<Vec<u8>>,
}

impl Default for ProtocolOptions {
    fn default() -> Self {
        Self {
            state_dir: crate::state::default_home().join("protocol"),
            control_port: 0,
            pumice_port: DEFAULT_DAEMON_PORT,
            register_pumice: true,
            discovery: true,
            discovery_port: DISCOVERY_PORT,
            discovery_target: None,
            discovery_interval: Duration::from_secs(ANNOUNCE_INTERVAL_SECS),
            auto_consent: false,
            device_id: None,
            advertise_ip: None,
            artifacts_dir: None,
            alist: AlistConfig::default(),
            token_key: None,
        }
    }
}

struct Idempotency {
    map: HashMap<String, Value>,
    order: VecDeque<String>,
}

impl Idempotency {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, id: &str) -> Option<Value> {
        self.map.get(id).cloned()
    }

    fn insert(&mut self, id: String, value: Value) {
        if self.map.contains_key(&id) {
            self.map.insert(id, value);
            return;
        }
        self.map.insert(id.clone(), value);
        self.order.push_back(id);
        while self.order.len() > IDEMPOTENCY_LIMIT {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }
}

struct Session {
    writer: Arc<Mutex<WsWriter>>,
    remote_app: Option<String>,
    remote_device: Option<String>,
}

struct HostInner {
    options: ProtocolOptions,
    device_id: String,
    instance_id: String,
    endpoint: Value,
    port: u16,
    repos: Vec<ProtocolRepo>,
    shared: Option<Arc<SharedState>>,
    tokens: TokenAuthority,
    trust: Mutex<TrustPolicy>,
    peers: Arc<Mutex<PeerDirectory>>,
    sessions: Mutex<HashMap<u64, Session>>,
    responses: Mutex<Idempotency>,
    stop: Arc<AtomicBool>,
    pumice_registered: Arc<AtomicBool>,
    discovery_active: Arc<AtomicBool>,
    next_session: AtomicU64,
    repo_gates: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    artifacts_dir: PathBuf,
}

impl HostInner {
    fn repo_gate(&self, repo: &ProtocolRepo) -> Arc<Mutex<()>> {
        let key = normalize_path(&repo.root.to_string_lossy());
        let mut gates = self
            .repo_gates
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Arc::clone(
            gates
                .entry(key)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn announce(&self) -> Value {
        let ip = self
            .options
            .advertise_ip
            .clone()
            .unwrap_or_else(discovery::local_ip);
        discovery::build_announce(&self.instance_id, &self.device_id, self.port, &ip, "online")
    }
}

/// 已启动的 RLRS-Protocol 宿主；drop 时自动注销 Pumice 服务并停线程。
pub struct ProtocolHost {
    inner: Arc<HostInner>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    stopped: AtomicBool,
}

impl ProtocolHost {
    pub fn start(
        options: ProtocolOptions,
        repos: Vec<ProtocolRepo>,
        shared: Option<Arc<SharedState>>,
    ) -> Result<Arc<Self>, String> {
        let state_dir = options.state_dir.clone();
        fs::create_dir_all(&state_dir)
            .map_err(|error| format!("cannot create {}: {error}", state_dir.display()))?;

        let tokens = match &options.token_key {
            Some(key) => TokenAuthority::from_slice(key)?,
            None => TokenAuthority::load_or_create(&state_dir)?,
        };
        let device_id = load_or_create_device_id(&state_dir, options.device_id.as_deref())?;
        let consent = if options.auto_consent {
            ConsentMode::AutoGrant
        } else {
            ConsentMode::Deny
        };
        let trust = TrustPolicy::load(&state_dir, consent)?;
        let artifacts_dir = options
            .artifacts_dir
            .clone()
            .unwrap_or_else(|| state_dir.join("artifacts"));
        fs::create_dir_all(&artifacts_dir).ok();

        let listener = TcpListener::bind(("127.0.0.1", options.control_port))
            .map_err(|error| format!("cannot bind /rlrs control port: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("cannot read control port: {error}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("cannot set listener nonblocking: {error}"))?;

        let instance_id = new_uuid();
        let endpoint = endpoint(APP_ID, &device_id, Some(&instance_id));
        let inner = Arc::new(HostInner {
            options,
            device_id,
            instance_id,
            endpoint,
            port,
            repos,
            shared,
            tokens,
            trust: Mutex::new(trust),
            peers: Arc::new(Mutex::new(PeerDirectory::default())),
            sessions: Mutex::new(HashMap::new()),
            responses: Mutex::new(Idempotency::new()),
            stop: Arc::new(AtomicBool::new(false)),
            pumice_registered: Arc::new(AtomicBool::new(false)),
            discovery_active: Arc::new(AtomicBool::new(false)),
            next_session: AtomicU64::new(1),
            repo_gates: Mutex::new(HashMap::new()),
            artifacts_dir,
        });

        let host = Arc::new(Self {
            inner: Arc::clone(&inner),
            threads: Mutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
        });

        // 1) /rlrs WebSocket 接入线程
        {
            let inner = Arc::clone(&inner);
            let handle = thread::Builder::new()
                .name("stratic-rlrs-listener".into())
                .spawn(move || listener_loop(inner, listener))
                .map_err(|error| format!("cannot spawn protocol listener: {error}"))?;
            host.threads.lock().unwrap().push(handle);
        }

        // 2) UDP 47624 能力发现
        if inner.options.discovery {
            match discovery::bind_socket(inner.options.discovery_port) {
                Ok(socket) => {
                    inner.discovery_active.store(true, Ordering::Relaxed);
                    let beacon = DiscoveryBeacon::new(
                        socket,
                        inner.options.discovery_target,
                        inner.options.discovery_port,
                    )
                    .with_interval(inner.options.discovery_interval);
                    let announce_inner = Arc::clone(&inner);
                    let stop = Arc::clone(&inner.stop);
                    let peers = Arc::clone(&inner.peers);
                    match thread::Builder::new()
                        .name("stratic-rlrs-discovery".into())
                        .spawn(move || {
                            beacon.run(stop, peers, move || announce_inner.announce());
                        }) {
                        Ok(handle) => host.threads.lock().unwrap().push(handle),
                        Err(error) => {
                            inner.discovery_active.store(false, Ordering::Relaxed);
                            log_line("protocol", &format!("warning: discovery thread failed: {error}"));
                        }
                    }
                }
                Err(error) => {
                    log_line("protocol", &format!("warning: discovery disabled: {error}"));
                }
            }
        }

        // 3) pumice-daemon 注册（后台重试；停止时注销）
        if inner.options.register_pumice {
            let inner = Arc::clone(&inner);
            match thread::Builder::new()
                .name("stratic-rlrs-pumice".into())
                .spawn(move || pumice_loop(inner))
            {
                Ok(handle) => host.threads.lock().unwrap().push(handle),
                Err(error) => {
                    log_line("protocol", &format!("warning: pumice registration thread failed: {error}"));
                }
            }
        }

        log_line(
            "protocol",
            &format!(
                "listening ws://127.0.0.1:{port}{CONTROL_PATH} device={} caps=[{}] discovery={} pumice={}",
                host.inner.device_id,
                CAPABILITIES.join(","),
                host.inner.discovery_active.load(Ordering::Relaxed),
                host.inner.options.register_pumice
            ),
        );
        Ok(host)
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    pub fn control_url(&self) -> String {
        format!("ws://127.0.0.1:{}{CONTROL_PATH}", self.inner.port)
    }

    pub fn device_id(&self) -> &str {
        &self.inner.device_id
    }

    pub fn instance_id(&self) -> &str {
        &self.inner.instance_id
    }

    pub fn capabilities(&self) -> &'static [&'static str] {
        &CAPABILITIES
    }

    pub fn state_dir(&self) -> &Path {
        &self.inner.options.state_dir
    }

    pub fn pumice_registered(&self) -> bool {
        self.inner.pumice_registered.load(Ordering::Relaxed)
    }

    pub fn discovery_active(&self) -> bool {
        self.inner.discovery_active.load(Ordering::Relaxed)
    }

    pub fn peer_count(&self) -> usize {
        self.inner
            .peers
            .lock()
            .map(|mut peers| {
                peers.prune();
                peers.len()
            })
            .unwrap_or(0)
    }

    pub fn trust(&self, app_id: &str, device_id: &str) -> Result<(), String> {
        self.inner
            .trust
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .trust(app_id, device_id)
    }

    pub fn untrust(&self, app_id: &str, device_id: &str) -> Result<(), String> {
        self.inner
            .trust
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .untrust(app_id, device_id)
    }

    pub fn trusted(&self) -> Vec<String> {
        self.inner
            .trust
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .list()
    }

    pub fn issue_token(
        &self,
        app_id: &str,
        device_id: &str,
        capabilities: &[String],
        level: u8,
        ttl_secs: u64,
    ) -> Result<String, String> {
        self.inner
            .tokens
            .issue(app_id, device_id, capabilities, level, ttl_secs)
    }

    /// 向已连接的生态对端推送 `stratic.notifyChange` 事件（L0），返回成功发送的会话数。
    pub fn notify_change(&self, repo: &str, changed_paths: &[String]) -> usize {
        let event = build_event(
            &self.inner.endpoint,
            ACTION_NOTIFY_CHANGE,
            json!({ "repo": repo, "changed_paths": changed_paths }),
        );
        let Ok(text) = serde_json::to_string(&event) else {
            return 0;
        };
        let writers: Vec<Arc<Mutex<WsWriter>>> = self
            .inner
            .sessions
            .lock()
            .map(|sessions| {
                sessions
                    .values()
                    .filter(|session| session.remote_app.is_some())
                    .map(|session| Arc::clone(&session.writer))
                    .collect()
            })
            .unwrap_or_default();
        let mut sent = 0;
        for writer in writers {
            let result = writer
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .send_text(&text);
            if result.is_ok() {
                sent += 1;
            }
        }
        sent
    }

    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner.stop.store(true, Ordering::SeqCst);
        if let Ok(sessions) = self.inner.sessions.lock() {
            for session in sessions.values() {
                session
                    .writer
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .shutdown();
            }
        }
        let handles: Vec<JoinHandle<()>> = self
            .threads
            .lock()
            .map(|mut threads| threads.drain(..).collect())
            .unwrap_or_default();
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for ProtocolHost {
    fn drop(&mut self) {
        self.stop();
    }
}

fn log_line(source: &str, message: &str) {
    crate::engine::log_line(source, message);
}

/// 把一条信任记录写入 `state_dir/trust.json`（`stratic protocol --trust` 用）。
pub fn add_trust_entry(state_dir: &Path, app_id: &str, device_id: &str) -> Result<(), String> {
    fs::create_dir_all(state_dir)
        .map_err(|error| format!("cannot create {}: {error}", state_dir.display()))?;
    let mut policy = TrustPolicy::load(state_dir, ConsentMode::Deny)?;
    policy.trust(app_id, device_id)
}

/// 用 `state_dir/token.key` 签发一个访问令牌并打印给调用方（`--issue-token` 用）。
pub fn issue_token_with_state(
    state_dir: &Path,
    app_id: &str,
    device_id: &str,
    capabilities: &[String],
    level: u8,
    ttl_secs: u64,
) -> Result<String, String> {
    fs::create_dir_all(state_dir)
        .map_err(|error| format!("cannot create {}: {error}", state_dir.display()))?;
    if !is_app_id(app_id) {
        return Err(format!("非法 app_id：{app_id}"));
    }
    let allowed: Vec<&str> = CAPABILITIES.to_vec();
    for cap in capabilities {
        if !allowed.contains(&cap.as_str()) {
            return Err(format!(
                "未知能力：{cap}（可选：{}）",
                CAPABILITIES.join(", ")
            ));
        }
    }
    let tokens = TokenAuthority::load_or_create(state_dir)?;
    tokens.issue(app_id, device_id, capabilities, level, ttl_secs)
}

/// 读取或生成 `state_dir/device_id`（不启动宿主；供 `--show-identity` / 管理命令使用）。
pub fn ensure_device_id(state_dir: &Path, override_id: Option<&str>) -> Result<String, String> {
    fs::create_dir_all(state_dir)
        .map_err(|error| format!("cannot create {}: {error}", state_dir.display()))?;
    load_or_create_device_id(state_dir, override_id)
}

fn normalize_path(text: &str) -> String {
    let unified = text.replace('\\', "/");
    let trimmed = unified.trim_end_matches('/');
    let result = if trimmed.is_empty() { "/" } else { trimmed };
    if cfg!(windows) {
        result.to_lowercase()
    } else {
        result.to_string()
    }
}

fn load_or_create_device_id(state_dir: &Path, override_id: Option<&str>) -> Result<String, String> {
    if let Some(id) = override_id {
        if !is_uuid(id) {
            return Err(format!("非法 device_id（需要 UUID）：{id}"));
        }
        return Ok(id.to_lowercase());
    }
    let file = state_dir.join("device_id");
    if let Ok(text) = fs::read_to_string(&file) {
        let trimmed = text.trim();
        if is_uuid(trimmed) {
            return Ok(trimmed.to_lowercase());
        }
    }
    let id = new_uuid();
    crate::state::atomic_write(&file, id.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", file.display()))?;
    Ok(id)
}

fn listener_loop(inner: Arc<HostInner>, listener: TcpListener) {
    while !inner.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                let inner = Arc::clone(&inner);
                let _ = thread::Builder::new()
                    .name("stratic-rlrs-session".into())
                    .spawn(move || session_loop(inner, stream));
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
}

fn session_loop(inner: Arc<HostInner>, stream: TcpStream) {
    let Ok(mut conn) = WsConn::accept(stream) else {
        return;
    };
    let writer = conn.writer();
    let id = inner.next_session.fetch_add(1, Ordering::Relaxed);
    {
        let mut sessions = inner
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        sessions.insert(
            id,
            Session {
                writer: Arc::clone(&writer),
                remote_app: None,
                remote_device: None,
            },
        );
    }
    let _ = conn.set_read_timeout(Some(Duration::from_millis(300)));
    loop {
        if inner.stop.load(Ordering::Relaxed) {
            break;
        }
        match conn.read_text() {
            Ok(Some(text)) => {
                if let Some(reply) = handle_text(&inner, id, &text) {
                    let serialized = reply.to_string();
                    let send = writer
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .send_text(&serialized);
                    if send.is_err() {
                        break;
                    }
                }
            }
            Ok(None) => break,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            Err(_) => break,
        }
    }
    if let Ok(mut sessions) = inner.sessions.lock() {
        sessions.remove(&id);
    }
    writer
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .send_close();
}

fn handle_text(inner: &Arc<HostInner>, session_id: u64, text: &str) -> Option<Value> {
    match parse_incoming(text) {
        Err(error) => Some(response_error(&new_uuid(), &error)),
        Ok(Incoming::Request(request)) => {
            update_session(inner, session_id, Some(&request.from_app), request.from_device.as_deref());
            Some(handle_request(inner, &request))
        }
        Ok(Incoming::Event) => {
            if let Ok(value) = serde_json::from_str::<Value>(text) {
                let from = &value["from"];
                update_session(
                    inner,
                    session_id,
                    from.get("app_id").and_then(Value::as_str),
                    from.get("device_id").and_then(Value::as_str),
                );
            }
            None
        }
        Ok(Incoming::Other) => None,
    }
}

fn update_session(
    inner: &HostInner,
    session_id: u64,
    app_id: Option<&str>,
    device_id: Option<&str>,
) {
    if let Ok(mut sessions) = inner.sessions.lock() {
        if let Some(session) = sessions.get_mut(&session_id) {
            if let Some(app_id) = app_id {
                session.remote_app = Some(app_id.to_string());
            }
            if let Some(device_id) = device_id {
                session.remote_device = Some(device_id.to_string());
            }
        }
    }
}

fn handle_request(inner: &Arc<HostInner>, request: &ParsedRequest) -> Value {
    if let Ok(cache) = inner.responses.lock() {
        if let Some(cached) = cache.get(&request.id) {
            return cached;
        }
    }
    let response = match request.action.as_str() {
        "PING" => response_ok(
            &request.id,
            json!({
                "seq": request.params.get("seq").cloned().unwrap_or(Value::Null),
                "ts": now(),
                "status": "ok",
            }),
        ),
        "DISCOVER" => {
            let result = inner
                .peers
                .lock()
                .map(|mut peers| peers.discover_result(&request.params))
                .unwrap_or_else(|_| json!({ "peers": [] }));
            response_ok(&request.id, result)
        }
        _ => match authorize(inner, request).and_then(|_| dispatch(inner, request)) {
            Ok((status, result)) => response_status(&request.id, status, result),
            Err(error) => response_error(&request.id, &error),
        },
    };
    if let Ok(mut cache) = inner.responses.lock() {
        cache.insert(request.id.clone(), response.clone());
    }
    response
}

fn authorize(inner: &Arc<HostInner>, request: &ParsedRequest) -> Result<(), RlrsError> {
    let now_secs = now() as i64;
    if let (Some(ts), Some(ttl)) = (request.ts, request.ttl) {
        if now_secs > ts + ttl {
            return Err(RlrsError::new(TIMEOUT, "请求 ttl 已过期"));
        }
    }
    if request.to_app != APP_ID {
        return Err(RlrsError::new(NOT_FOUND, "目标端点不匹配本机"));
    }
    if let Some(device) = &request.to_device {
        if !device.eq_ignore_ascii_case(&inner.device_id) {
            return Err(RlrsError::new(NOT_FOUND, "目标端点不匹配本机"));
        }
    }
    if !is_action(&request.action) {
        return Err(RlrsError::new(
            INVALID_PARAMS,
            format!("非法 action：{}", request.action),
        ));
    }
    let level = action_level(&request.action) as u8;
    if is_business_action(&request.action) && !CAPABILITIES.contains(&request.action.as_str()) {
        return Err(RlrsError::new(
            CAPABILITY_MISSING,
            format!("被叫方未声明该 action 能力：{}", request.action),
        ));
    }
    if level == 0 {
        return Ok(());
    }
    let token_text = request
        .auth_token
        .as_deref()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| RlrsError::new(AUTH_REQUIRED, "缺少 lithic 签发的 auth.token"))?;
    let token = inner
        .tokens
        .validate(token_text)
        .ok_or_else(|| RlrsError::new(AUTH_FAILED, "令牌签名无效或已过期"))?;
    if token.app_id != request.from_app {
        return Err(RlrsError::new(AUTH_FAILED, "令牌身份与请求 from 不一致"));
    }
    if let Some(device) = request.from_device.as_deref() {
        if !token.device_id.eq_ignore_ascii_case(device) {
            return Err(RlrsError::new(AUTH_FAILED, "令牌身份与请求 from 不一致"));
        }
    }
    if token.level < level {
        return Err(RlrsError::new(
            FORBIDDEN,
            format!("令牌权限 L{} 低于所需 L{}", token.level, level),
        ));
    }
    if !token.capabilities.is_empty()
        && !token.capabilities.iter().any(|cap| cap == &request.action)
    {
        return Err(RlrsError::new(
            FORBIDDEN,
            format!("令牌未授权 action：{}", request.action),
        ));
    }
    inner
        .trust
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .check(
            &request.from_app,
            request.from_device.as_deref(),
            &request.action,
            level,
        )
}

fn dispatch(
    inner: &Arc<HostInner>,
    request: &ParsedRequest,
) -> Result<(&'static str, Value), RlrsError> {
    match request.action.as_str() {
        ACTION_COMMIT_PUSH => handle_commit_push(inner, &request.params),
        ACTION_SYNC_ARTIFACT => handle_sync_artifact(inner, &request.params),
        ACTION_TRIGGER_SYNC => handle_trigger_sync(inner, &request.params),
        other => Err(RlrsError::new(
            CAPABILITY_MISSING,
            format!("Stratic 未实现 action：{other}"),
        )),
    }
}

fn find_repo<'a>(repos: &'a [ProtocolRepo], key: &str) -> Option<&'a ProtocolRepo> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = normalize_path(trimmed);
    repos.iter().find(|repo| {
        repo.name.eq_ignore_ascii_case(trimmed)
            || normalize_path(&repo.root.to_string_lossy()) == normalized
    })
}

/// 按路径找仓库：精确匹配名称/根目录，否则取包含该路径的最深仓库根。
fn find_repo_for_path<'a>(repos: &'a [ProtocolRepo], path: &str) -> Option<&'a ProtocolRepo> {
    if let Some(repo) = find_repo(repos, path) {
        return Some(repo);
    }
    let target = normalize_path(path);
    let mut best: Option<&ProtocolRepo> = None;
    for repo in repos {
        let root = normalize_path(&repo.root.to_string_lossy());
        let prefix = if root.ends_with('/') {
            root.clone()
        } else {
            format!("{root}/")
        };
        if target == root || target.starts_with(&prefix) {
            let better = best
                .map(|current| root.len() > normalize_path(&current.root.to_string_lossy()).len())
                .unwrap_or(true);
            if better {
                best = Some(repo);
            }
        }
    }
    best
}

struct SyncOutcome {
    commit: String,
    pushed: bool,
    status: &'static str,
    detail: String,
}

fn run_repo_sync(
    inner: &HostInner,
    repo: &ProtocolRepo,
    message: Option<&str>,
) -> Result<SyncOutcome, RlrsError> {
    let gate = inner.repo_gate(repo);
    let _guard = gate.lock().unwrap_or_else(|error| error.into_inner());
    let git = GitClient::new(&repo.root);
    let add = git
        .add_all()
        .map_err(|error| RlrsError::new(BUSY, format!("git add failed: {error}")))?;
    if !add.ok() {
        return Err(RlrsError::new(BUSY, format!("git add failed: {}", add.output())));
    }
    let staged = git
        .check_staged()
        .map_err(|error| RlrsError::new(BUSY, format!("git status failed: {error}")))?;
    if staged.code == 0 {
        let outcome = SyncOutcome {
            commit: String::new(),
            pushed: false,
            status: "skipped",
            detail: "no changes to commit".to_string(),
        };
        record_sync_state(inner, repo, &outcome);
        return Ok(outcome);
    }
    if staged.code != 1 {
        return Err(RlrsError::new(
            BUSY,
            format!("git status failed: {}", staged.output()),
        ));
    }
    let message = match message.map(str::trim).filter(|text| !text.is_empty()) {
        Some(custom) => custom.to_string(),
        None => repo.render_commit_message(now()),
    };
    let commit = git
        .commit(&message)
        .map_err(|error| RlrsError::new(BUSY, format!("git commit failed: {error}")))?;
    if !commit.ok() {
        return Err(RlrsError::new(
            BUSY,
            format!("git commit failed: {}", commit.output()),
        ));
    }
    let hash = git
        .run(&["rev-parse", "HEAD"])
        .ok()
        .filter(|result| result.ok())
        .map(|result| result.stdout.trim().to_string())
        .unwrap_or_default();
    let push = git
        .push_to(repo.remote.as_deref(), repo.branch.as_deref())
        .map_err(|error| RlrsError::new(BUSY, format!("git push failed: {error}")))?;
    let outcome = if push.ok() {
        let summary = commit
            .stdout
            .lines()
            .next()
            .unwrap_or("commit created")
            .trim()
            .to_string();
        SyncOutcome {
            commit: hash,
            pushed: true,
            status: "ok",
            detail: format!("pushed: {summary}"),
        }
    } else {
        SyncOutcome {
            commit: hash,
            pushed: false,
            status: "partial",
            detail: format!("commit created but push failed: {}", push.output()),
        }
    };
    record_sync_state(inner, repo, &outcome);
    Ok(outcome)
}

fn record_sync_state(inner: &HostInner, repo: &ProtocolRepo, outcome: &SyncOutcome) {
    let Some(shared) = &inner.shared else {
        return;
    };
    let target = normalize_path(&repo.root.to_string_lossy());
    let snapshot = shared.snapshot();
    let Some(slot) = snapshot
        .repositories
        .iter()
        .position(|item| normalize_path(&item.path) == target)
    else {
        return;
    };
    let timestamp = now();
    let result = if outcome.pushed {
        "ok"
    } else if outcome.status == "skipped" {
        "skipped"
    } else {
        "partial"
    };
    shared.update_repo(slot, |state| {
        state.last_sync_at = timestamp;
        state.last_sync_result = result.to_string();
        state.last_sync_message = outcome.detail.clone();
        state.pending_changes = 0;
        state.next_sync_at = 0;
        if state.state != states::SYNCING {
            state.state = states::WATCHING.to_string();
        }
    });
}

fn handle_commit_push(
    inner: &Arc<HostInner>,
    params: &Value,
) -> Result<(&'static str, Value), RlrsError> {
    let repo_key = params
        .get("repo")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "stratic.commitPush 需要 repo 参数"))?;
    let repo = find_repo(&inner.repos, repo_key).ok_or_else(|| {
        RlrsError::new(NOT_FOUND, format!("未知仓库：{repo_key}"))
    })?;
    let message = params.get("message").and_then(Value::as_str);
    let outcome = run_repo_sync(inner, repo, message)?;
    let mut result = json!({
        "commit": outcome.commit,
        "pushed": outcome.pushed,
    });
    if outcome.status != "ok" {
        result["detail"] = json!(outcome.detail);
    }
    Ok(("ok", result))
}

fn handle_trigger_sync(
    inner: &Arc<HostInner>,
    params: &Value,
) -> Result<(&'static str, Value), RlrsError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "stratic.triggerSync 需要 path 参数"))?;
    let repo = find_repo_for_path(&inner.repos, path)
        .ok_or_else(|| RlrsError::new(NOT_FOUND, format!("路径不在任何已配置仓库中：{path}")))?;
    let outcome = run_repo_sync(inner, repo, None)?;
    Ok((
        "ok",
        json!({
            "repo": repo.name,
            "commit": outcome.commit,
            "pushed": outcome.pushed,
            "status": outcome.status,
            "detail": outcome.detail,
        }),
    ))
}

fn handle_sync_artifact(
    inner: &Arc<HostInner>,
    params: &Value,
) -> Result<(&'static str, Value), RlrsError> {
    let transfer_id = params
        .get("transfer_id")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "stratic.syncArtifact 需要 transfer_id 参数"))?;
    let backend = params
        .get("backend")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_ascii_lowercase())
        .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "stratic.syncArtifact 需要 backend 参数（alist | git-lfs）"))?;

    let artifact = locate_artifact(inner, params, transfer_id)?;
    let metadata = fs::metadata(&artifact)
        .map_err(|error| RlrsError::new(NOT_FOUND, format!("无法读取产物 {}: {error}", artifact.display())))?;
    if !metadata.is_file() {
        return Err(RlrsError::new(
            INVALID_PARAMS,
            format!("产物不是普通文件：{}", artifact.display()),
        ));
    }
    let bytes = fs::read(&artifact)
        .map_err(|error| RlrsError::new(BUSY, format!("cannot read artifact: {error}")))?;
    let sha256 = sha256_hex(&bytes);
    let name = artifact
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| transfer_id.to_string());

    match backend.as_str() {
        "alist" => {
            let url = inner
                .options
                .alist
                .url
                .clone()
                .or_else(|| env_first(&["STRATIC_ALIST_URL", "AETHER_ALIST_URL", "ALIST_URL"]))
                .ok_or_else(|| {
                    RlrsError::new(
                        INVALID_PARAMS,
                        "Alist URL 未配置（STRATIC_ALIST_URL 或 protocol alist 配置）",
                    )
                })?;
            let token = inner
                .options
                .alist
                .token
                .clone()
                .or_else(|| env_first(&["STRATIC_ALIST_TOKEN", "AETHER_ALIST_TOKEN", "ALIST_TOKEN"]))
                .ok_or_else(|| {
                    RlrsError::new(
                        INVALID_PARAMS,
                        "Alist token 未配置（STRATIC_ALIST_TOKEN 或 protocol alist 配置）",
                    )
                })?;
            let default_dir = if inner.options.alist.remote_dir.trim().is_empty() {
                "/stratic-artifacts"
            } else {
                inner.options.alist.remote_dir.as_str()
            };
            let remote_dir = params
                .get("remote_dir")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .unwrap_or(default_dir);
            let remote_path = alist::upload_to_alist(&url, &token, &artifact, remote_dir)
                .map_err(|error| RlrsError::new(BUSY, format!("Alist 上传失败：{error}")))?;
            let encoded = alist::encode_file_path(remote_path.trim_start_matches('/'));
            let public_url = format!("{}/{}", url.trim().trim_end_matches('/'), encoded);
            Ok((
                "ok",
                json!({
                    "url": public_url,
                    "backend": "alist",
                    "remote_path": remote_path,
                    "name": name,
                    "size": metadata.len(),
                    "sha256": sha256,
                }),
            ))
        }
        "git-lfs" => Err(RlrsError::new(
            INVALID_PARAMS,
            "stratic.syncArtifact 的 git-lfs 后端尚未实现（当前支持 alist）",
        )),
        other => Err(RlrsError::new(
            INVALID_PARAMS,
            format!("未知 backend：{other}（应为 alist | git-lfs）"),
        )),
    }
}

fn locate_artifact(
    inner: &HostInner,
    params: &Value,
    transfer_id: &str,
) -> Result<PathBuf, RlrsError> {
    if let Some(path) = params
        .get("path")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(RlrsError::new(
            NOT_FOUND,
            format!("产物文件不存在：{}", path.display()),
        ));
    }
    if let Some(name) = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        if name.contains('/') || name.contains('\\') || name.contains("..") {
            return Err(RlrsError::new(INVALID_PARAMS, "name 不能包含路径分隔符或 .."));
        }
        let candidate = inner.artifacts_dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
        return Err(RlrsError::new(
            NOT_FOUND,
            format!("产物目录中不存在 {name}（{}）", inner.artifacts_dir.display()),
        ));
    }
    let directory = &inner.artifacts_dir;
    let mut matches: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = fs::read_dir(directory) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if file_name == transfer_id
                || file_name.starts_with(&format!("{transfer_id}."))
                || file_name.starts_with(&format!("{transfer_id}-"))
                || file_name.starts_with(&format!("{transfer_id}_"))
            {
                matches.push(path);
            }
        }
    }
    match matches.len() {
        0 => Err(RlrsError::new(
            NOT_FOUND,
            format!(
                "未在 {} 找到 transfer_id={transfer_id} 的产物（可通过 path/name 显式指定）",
                directory.display()
            ),
        )),
        1 => Ok(matches.remove(0)),
        _ => Err(RlrsError::new(
            INVALID_PARAMS,
            format!("transfer_id={transfer_id} 匹配到多个产物，请传 name 或 path"),
        )),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    })
}

fn pumice_loop(inner: Arc<HostInner>) {
    let client = PumiceClient::new(inner.options.pumice_port);
    let owner = format!("stratic:{}", std::process::id());
    let mut warned = false;
    while !inner.stop.load(Ordering::Relaxed) {
        if !inner.pumice_registered.load(Ordering::Relaxed) {
            match client.register_service(APP_ID, inner.port, &owner) {
                Ok(_) => {
                    inner.pumice_registered.store(true, Ordering::Relaxed);
                    log_line(
                        "protocol",
                        &format!(
                            "registered {} -> {} on pumice-daemon :{}",
                            APP_ID, inner.port, inner.options.pumice_port
                        ),
                    );
                }
                Err(error) => {
                    if !warned {
                        warned = true;
                        log_line(
                            "protocol",
                            &format!("pumice-daemon unavailable ({error}); retrying in background"),
                        );
                    }
                }
            }
        }
        for _ in 0..10 {
            if inner.stop.load(Ordering::Relaxed) {
                break;
            }
            thread::sleep(Duration::from_millis(500));
        }
    }
    if inner.pumice_registered.swap(false, Ordering::Relaxed) {
        let _ = client.unregister_service(APP_ID, &owner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_lookup_by_name_root_and_subpath() {
        let root = if cfg!(windows) {
            PathBuf::from(r"D:\work\alpha")
        } else {
            PathBuf::from("/work/alpha")
        };
        let repos = vec![ProtocolRepo {
            name: "alpha".into(),
            root: root.clone(),
            remote: None,
            branch: None,
            commit_message: "sync {repo}".into(),
        }];
        assert_eq!(find_repo(&repos, "alpha").unwrap().name, "alpha");
        assert_eq!(find_repo(&repos, "ALPHA").unwrap().name, "alpha");
        assert!(find_repo(&repos, "beta").is_none());
        let child = root.join("src").join("main.rs");
        assert_eq!(
            find_repo_for_path(&repos, &child.to_string_lossy()).unwrap().name,
            "alpha"
        );
        let sibling = if cfg!(windows) {
            r"D:\work\alpha2\x".to_string()
        } else {
            "/work/alpha2/x".to_string()
        };
        assert!(find_repo_for_path(&repos, &sibling).is_none());
    }

    #[test]
    fn commit_message_template_renders_repo_name() {
        let repo = ProtocolRepo {
            name: "demo".into(),
            root: PathBuf::from("D:/x/demo"),
            remote: None,
            branch: None,
            commit_message: "auto {repo} {timestamp}".into(),
        };
        assert!(repo.render_commit_message(100).starts_with("auto demo "));
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
