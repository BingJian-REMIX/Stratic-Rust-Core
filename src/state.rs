use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const HEARTBEAT_TIMEOUT_SECS: u64 = 15;

pub mod states {
    pub const STARTING: &str = "starting";
    pub const WATCHING: &str = "watching";
    pub const COUNTDOWN: &str = "countdown";
    pub const SYNCING: &str = "syncing";
    pub const REMINDED: &str = "reminded";
    pub const STOPPED: &str = "stopped";
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Compact human-readable duration, e.g. `09:42` / `1h02m10s`.
pub fn compact(secs: u64) -> String {
    if secs >= 3_600 {
        format!("{}h{:02}m{:02}s", secs / 3_600, (secs % 3_600) / 60, secs % 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

pub fn ago(timestamp: u64) -> String {
    if timestamp == 0 {
        return "-".to_string();
    }
    format!("{} ago", compact(now().saturating_sub(timestamp)))
}

pub fn remaining(timestamp: u64) -> String {
    if timestamp == 0 {
        return "-".to_string();
    }
    let left = timestamp.saturating_sub(now());
    if left == 0 {
        "due now".to_string()
    } else {
        compact(left)
    }
}

/// Snapshot consumed by `stratic status`. Stored outside the watched tree on purpose:
/// writing the state file inside the repo would trigger the watcher forever.
///
/// 多仓库之后顶层的扁平字段是 `repositories` 的**聚合视图**（单仓时与之逐字段相等），
/// 因此旧版本的读取方（`stratic status`、看板、外部脚本）不需要改就能继续用。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub pid: u32,
    pub process_name: String,
    pub started_at: u64,
    pub heartbeat_at: u64,
    pub repository: String,
    pub strategy: String,
    pub delay: String,
    pub excluded: Vec<String>,
    pub state: String,
    pub events_seen: u64,
    pub last_change_at: u64,
    pub next_sync_at: u64,
    pub last_sync_at: u64,
    pub last_sync_result: String,
    pub last_sync_message: String,
    pub pending_changes: usize,
    /// 多仓库快照。旧状态文件没有这个字段，反序列化为空数组。
    #[serde(default)]
    pub repositories: Vec<RepoState>,
    /// 本次运行使用的配置文件；CLI 单目录模式为空。
    #[serde(default)]
    pub config_path: String,
}

/// 单个仓库的运行状态。字段与顶层同名，聚合规则见 [`aggregate`]。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoState {
    pub path: String,
    /// 目录名，日志前缀与看板列表用；路径可能很长。
    #[serde(default)]
    pub name: String,
    pub strategy: String,
    pub delay: String,
    pub excluded: Vec<String>,
    pub state: String,
    #[serde(default)]
    pub events_seen: u64,
    #[serde(default)]
    pub last_change_at: u64,
    #[serde(default)]
    pub next_sync_at: u64,
    #[serde(default)]
    pub last_sync_at: u64,
    #[serde(default)]
    pub last_sync_result: String,
    #[serde(default)]
    pub last_sync_message: String,
    #[serde(default)]
    pub pending_changes: usize,
}

/// 顶层字段怎么从各仓库算出来。
///
/// 单仓时逐字段复制（这样单仓行为与 0.4.0 完全一致），多仓时取：
/// 最近的一次倒计时、最忙的阶段、最后一次同步的结果、事件与待提交求和。
pub fn aggregate(state: &mut State) {
    if state.repositories.is_empty() {
        return;
    }
    if state.repositories.len() == 1 {
        let repo = &state.repositories[0];
        state.repository = repo.path.clone();
        state.strategy = repo.strategy.clone();
        state.delay = repo.delay.clone();
        state.excluded = repo.excluded.clone();
        state.state = repo.state.clone();
        state.events_seen = repo.events_seen;
        state.last_change_at = repo.last_change_at;
        state.next_sync_at = repo.next_sync_at;
        state.last_sync_at = repo.last_sync_at;
        state.last_sync_result = repo.last_sync_result.clone();
        state.last_sync_message = repo.last_sync_message.clone();
        state.pending_changes = repo.pending_changes;
        return;
    }

    let repos = &state.repositories;
    state.repository = format!("{} 个仓库", repos.len());
    state.strategy = "mixed".to_string();
    // 各仓的延时不同，顶层不再表示某个具体时长；看板改用 `next` 里的仓库级数值。
    state.delay = String::new();
    state.excluded.clear();
    state.state = repos
        .iter()
        .max_by_key(|repo| phase_rank(&repo.state))
        .map(|repo| repo.state.clone())
        .unwrap_or_default();
    state.events_seen = repos.iter().map(|repo| repo.events_seen).sum();
    state.pending_changes = repos.iter().map(|repo| repo.pending_changes).sum();
    state.last_change_at = repos.iter().map(|repo| repo.last_change_at).max().unwrap_or(0);
    state.next_sync_at = repos
        .iter()
        .map(|repo| repo.next_sync_at)
        .filter(|value| *value > 0)
        .min()
        .unwrap_or(0);
    state.last_sync_at = repos.iter().map(|repo| repo.last_sync_at).max().unwrap_or(0);
    let latest = repos
        .iter()
        .filter(|repo| repo.last_sync_at == state.last_sync_at)
        .max_by_key(|repo| repo.last_sync_at);
    state.last_sync_result = latest.map(|repo| repo.last_sync_result.clone()).unwrap_or_default();
    state.last_sync_message = latest.map(|repo| repo.last_sync_message.clone()).unwrap_or_default();
}

/// 多仓聚合阶段时谁更「忙」。数字只用于比较，不对外暴露。
fn phase_rank(phase: &str) -> u8 {
    match phase {
        states::SYNCING => 5,
        states::COUNTDOWN => 4,
        states::REMINDED => 3,
        states::WATCHING => 2,
        states::STARTING => 1,
        _ => 0,
    }
}

/// 展示用的目录名：兼容 `/` 与 `\`，取最后一段。
pub fn repo_name(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

fn seed_from(state: &State) -> RepoState {
    RepoState {
        path: state.repository.clone(),
        name: repo_name(&state.repository),
        strategy: state.strategy.clone(),
        delay: state.delay.clone(),
        excluded: state.excluded.clone(),
        state: state.state.clone(),
        events_seen: state.events_seen,
        last_change_at: state.last_change_at,
        next_sync_at: state.next_sync_at,
        last_sync_at: state.last_sync_at,
        last_sync_result: state.last_sync_result.clone(),
        last_sync_message: state.last_sync_message.clone(),
        pending_changes: state.pending_changes,
    }
}

pub fn user_home() -> Option<PathBuf> {
    let base = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()?;
    if base.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(base))
    }
}

/// 旧名遗留：改名后仍认 `AETHER_HOME` / `~/.aether`，迁移期不打断既有配置。
const LEGACY_HOME_ENV: &str = "AETHER_HOME";
const HOME_DIR: &str = ".stratic";
const LEGACY_HOME_DIR: &str = ".aether";

fn non_empty_env(name: &str) -> Option<PathBuf> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Some(PathBuf::from(value)),
        _ => None,
    }
}

fn warn_legacy(source: &str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        eprintln!("[stratic] warning: using legacy {source}; migrate to STRATIC_HOME or ~/.stratic");
    });
}

/// 配置 / 状态目录。优先级：`STRATIC_HOME` → `AETHER_HOME`（旧名，告警）
/// → `~/.stratic` → `~/.aether`（旧目录，仅当新目录尚未创建，告警）。
pub fn default_home() -> PathBuf {
    if let Some(dir) = non_empty_env("STRATIC_HOME") {
        return dir;
    }
    if let Some(dir) = non_empty_env(LEGACY_HOME_ENV) {
        warn_legacy("AETHER_HOME");
        return dir;
    }
    let Some(home) = user_home() else {
        return PathBuf::from(HOME_DIR);
    };
    let current = home.join(HOME_DIR);
    if current.exists() {
        return current;
    }
    let legacy = home.join(LEGACY_HOME_DIR);
    if legacy.is_dir() {
        warn_legacy("~/.aether");
        return legacy;
    }
    current
}

pub struct StateStore {
    path: PathBuf,
}

impl StateStore {
    pub fn new(home: impl AsRef<Path>) -> Self {
        Self {
            path: home.as_ref().join("state.json"),
        }
    }

    pub fn from_default_home() -> Self {
        Self::new(default_home())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Option<State> {
        let text = fs::read_to_string(&self.path).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Atomic replace, so `status` never reads a half-written file.
    pub fn save(&self, state: &State) -> io::Result<()> {
        let json = serde_json::to_string_pretty(state).map_err(io::Error::other)?;
        atomic_write(&self.path, json.as_bytes())
    }
}

/// 写临时文件再 rename，供 `StateStore` 与断点清单共用。
///
/// 临时文件名由目标文件名派生，避免不同文件在同一目录下抢同一个 `.tmp`
/// （心跳线程与备份进程并发写时曾出现过这种竞态）。
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut temp_name = path.file_name().unwrap_or_default().to_os_string();
    temp_name.push(".tmp");
    let temp = path.with_file_name(temp_name);
    fs::write(&temp, bytes)?;
    fs::rename(&temp, path)?;
    Ok(())
}

/// Thread-safe state snapshot shared between the engine loop and the heartbeat thread.
pub struct SharedState {
    inner: Mutex<State>,
    store: StateStore,
}

impl SharedState {
    pub fn new(initial: State, store: StateStore) -> Arc<Self> {
        let mut initial = initial;
        // 单仓调用方（测试、旧的 embedding）只填扁平字段：这里把它折成唯一的仓库槽位，
        // 之后引擎按槽位写入，聚合再把值镜像回扁平字段。
        if initial.repositories.is_empty() {
            initial.repositories.push(seed_from(&initial));
        }
        aggregate(&mut initial);
        let shared = Arc::new(Self {
            inner: Mutex::new(initial),
            store,
        });
        shared.update(|_| {}); // persist the initial snapshot immediately
        shared
    }

    pub fn update(&self, change: impl FnOnce(&mut State)) {
        // Keep the write inside the lock: the heartbeat thread and the engine
        // loop would otherwise race on the same .tmp file during atomic replace.
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        change(&mut guard);
        self.save(&guard);
    }

    /// 写入第 `slot` 个仓库，并重算顶层聚合字段。
    ///
    /// 顺带刷新 `heartbeat_at`：能写状态就说明进程还活着，也省掉一次额外的落盘。
    pub fn update_repo(&self, slot: usize, change: impl FnOnce(&mut RepoState)) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(repo) = guard.repositories.get_mut(slot) else {
            // 槽位对不上说明启动时少登记了仓库；宁可丢一次更新也不要 panic
            // 带走整个工作线程。
            eprintln!("[stratic] warning: state has no repository slot {slot}; update dropped");
            return;
        };
        change(repo);
        guard.heartbeat_at = now();
        aggregate(&mut guard);
        self.save(&guard);
    }

    fn save(&self, state: &State) {
        if let Err(error) = self.store.save(state) {
            eprintln!("[stratic] warning: state write failed: {error}");
        }
    }

    pub fn snapshot(&self) -> State {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn store_path(&self) -> &Path {
        self.store.path()
    }
}

/// A running instance is one that stopped recently OR kept its heartbeat fresh.
pub fn is_running(state: &State) -> bool {
    state.state != states::STOPPED
        && now().saturating_sub(state.heartbeat_at) <= HEARTBEAT_TIMEOUT_SECS
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn save_and_load_roundtrip() {
        let dir = TempDir::new().unwrap();
        let store = StateStore::new(dir.path());
        let mut state = State::default();
        state.pid = 1234;
        state.repository = "D:/repo".to_string();
        state.state = states::COUNTDOWN.into();
        state.next_sync_at = now() + 600;
        store.save(&state).unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded.pid, 1234);
        assert_eq!(loaded.repository, "D:/repo");
        assert_eq!(loaded.state, states::COUNTDOWN);
        assert_eq!(loaded.next_sync_at, state.next_sync_at);
    }

    #[test]
    fn repeated_saves_overwrite_atomically() {
        let dir = TempDir::new().unwrap();
        let store = StateStore::new(dir.path());
        for i in 0..20 {
            let mut state = State::default();
            state.events_seen = i;
            store.save(&state).unwrap();
            assert_eq!(store.load().unwrap().events_seen, i);
        }
    }

    #[test]
    fn heartbeat_determines_running() {
        let mut state = State::default();
        state.state = states::WATCHING.into();
        state.heartbeat_at = now();
        assert!(is_running(&state));

        state.heartbeat_at = now() - HEARTBEAT_TIMEOUT_SECS - 10;
        assert!(!is_running(&state));

        state.heartbeat_at = now();
        state.state = states::STOPPED.into();
        assert!(!is_running(&state));
    }

    #[test]
    fn missing_state_file_loads_none() {
        let dir = TempDir::new().unwrap();
        assert!(StateStore::new(dir.path()).load().is_none());
    }

    fn repo(path: &str, phase: &str) -> RepoState {
        RepoState {
            path: path.to_string(),
            name: repo_name(path),
            strategy: "delay".into(),
            delay: "10m".into(),
            excluded: vec![".git".into()],
            state: phase.into(),
            ..Default::default()
        }
    }

    #[test]
    fn single_repo_keeps_the_flat_view_identical() {
        let mut repo = repo("D:/src/stratic", states::COUNTDOWN);
        repo.strategy = "immediate".into();
        repo.delay = "2s".into();
        repo.excluded = vec![".git".into(), "target".into()];
        repo.events_seen = 4;
        repo.pending_changes = 2;
        repo.next_sync_at = now() + 30;

        let mut state = State {
            pid: 7,
            repositories: vec![repo],
            ..Default::default()
        };
        aggregate(&mut state);

        assert_eq!(state.repository, "D:/src/stratic");
        assert_eq!(state.strategy, "immediate");
        assert_eq!(state.delay, "2s");
        assert_eq!(state.excluded, [".git", "target"]);
        assert_eq!(state.state, states::COUNTDOWN);
        assert_eq!(state.events_seen, 4);
        assert_eq!(state.pending_changes, 2);
    }

    #[test]
    fn multi_repo_aggregates_nearest_deadline_and_latest_result() {
        let mut busy = repo("D:/src/stratic", states::COUNTDOWN);
        busy.events_seen = 5;
        busy.pending_changes = 2;
        busy.next_sync_at = now() + 300;
        busy.last_sync_at = now() - 100;
        busy.last_sync_result = "ok".into();
        busy.last_sync_message = "pushed: abc".into();

        let mut idle = repo("D:/src/blog", states::WATCHING);
        idle.events_seen = 7;
        idle.pending_changes = 1;
        idle.last_sync_at = now() - 10;
        idle.last_sync_result = "failed".into();
        idle.last_sync_message = "push failed".into();

        let mut state = State {
            repositories: vec![busy, idle],
            ..Default::default()
        };
        aggregate(&mut state);

        assert_eq!(state.repository, "2 个仓库");
        assert_eq!(state.strategy, "mixed");
        assert_eq!(state.delay, "", "多仓没有统一延时");
        assert_eq!(state.state, states::COUNTDOWN, "取最忙的阶段");
        assert_eq!(state.events_seen, 12);
        assert_eq!(state.pending_changes, 3);
        assert_eq!(state.next_sync_at, now() + 300, "取最近的一个倒计时");
        assert_eq!(state.last_sync_result, "failed", "取最近一次同步的结果");
        assert_eq!(state.last_sync_message, "push failed");
    }

    #[test]
    fn update_repo_only_touches_its_own_slot() {
        let dir = TempDir::new().unwrap();
        let mut first = repo("D:/src/stratic", states::WATCHING);
        first.pending_changes = 1;
        let mut second = repo("D:/src/blog", states::WATCHING);
        second.pending_changes = 9;

        let state = State {
            pid: 1,
            repositories: vec![first, second],
            ..Default::default()
        };
        let shared = SharedState::new(state, StateStore::new(dir.path()));

        shared.update_repo(1, |repo| repo.pending_changes = 0);

        let snapshot = shared.snapshot();
        assert_eq!(snapshot.repositories[0].pending_changes, 1);
        assert_eq!(snapshot.repositories[1].pending_changes, 0);
        assert_eq!(snapshot.pending_changes, 1, "聚合随槽位更新");
        assert_eq!(
            StateStore::new(dir.path()).load().unwrap().pending_changes,
            1,
            "更新必须落盘"
        );
    }

    #[test]
    fn unknown_slot_is_reported_without_panicking() {
        let dir = TempDir::new().unwrap();
        let state = State {
            repositories: vec![repo("D:/src/stratic", states::WATCHING)],
            ..Default::default()
        };
        let shared = SharedState::new(state, StateStore::new(dir.path()));
        shared.update_repo(3, |repo| repo.pending_changes = 5);
        assert_eq!(shared.snapshot().repositories[0].pending_changes, 0);
    }

    #[test]
    fn legacy_state_file_without_repositories_still_loads() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("state.json");
        // 0.4.0 写出的完整形状：没有 repositories / configPath 两个新字段。
        std::fs::write(
            &path,
            r#"{
              "pid": 9,
              "processName": "stratic",
              "startedAt": 100,
              "heartbeatAt": 200,
              "repository": "D:/src/stratic",
              "strategy": "delay",
              "delay": "10m",
              "excluded": [".git", "bin", "obj"],
              "state": "watching",
              "eventsSeen": 4,
              "lastChangeAt": 190,
              "nextSyncAt": 0,
              "lastSyncAt": 180,
              "lastSyncResult": "ok",
              "lastSyncMessage": "pushed: abc",
              "pendingChanges": 3
            }"#,
        )
        .unwrap();

        let state = StateStore::new(dir.path()).load().unwrap();
        assert_eq!(state.pid, 9);
        assert_eq!(state.pending_changes, 3);
        assert!(state.repositories.is_empty());
        assert_eq!(state.config_path, "");
    }

    #[test]
    fn repo_names_fall_back_to_the_last_segment() {
        assert_eq!(repo_name("D:/src/stratic/"), "stratic");
        assert_eq!(repo_name("D:\\src\\blog"), "blog");
        assert_eq!(repo_name("stratic"), "stratic");
    }
}
