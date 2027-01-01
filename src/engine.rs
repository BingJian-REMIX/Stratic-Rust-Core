use crate::git::GitClient;
use crate::options::{Options, Strategy, REMINDER_THROTTLE};
use crate::state::{now, states, SharedState};
use crate::watcher::{RepoWatcher, WatchEvent};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const POLL_SLICE: Duration = Duration::from_millis(200);

/// 变更通知回调：`(仓库短名, 相对仓库根的新增/修改路径列表)`。
/// CLI 在启用 `--protocol` 时接上，用 `stratic.notifyChange` 事件推送对端。
pub type ChangeHook = Arc<dyn Fn(&str, &[String]) + Send + Sync>;

/// Strategy state machine: coalesces a burst of file events into one sync.
///
/// 一个 `Engine` 只负责一个仓库：多仓库时由 `main` 每个仓库起一个实例，
/// 各自的 watcher / 倒计时 / 策略互不干扰，共享同一份状态文件。
pub struct Engine {
    opts: Options,
    git: GitClient,
    watcher: RepoWatcher,
    shared: Arc<SharedState>,
    /// 本引擎在 `State::repositories` 里的下标。
    slot: usize,
    /// 日志前缀：仓库目录名，多仓并行时用来分辨输出来自谁。
    label: String,
    last_reminder: Mutex<Instant>,
    change_hook: Option<ChangeHook>,
}

impl Engine {
    pub fn new(
        opts: Options,
        git: GitClient,
        watcher: RepoWatcher,
        shared: Arc<SharedState>,
        slot: usize,
    ) -> Self {
        let label = opts.name();
        Self {
            opts,
            git,
            watcher,
            shared,
            slot,
            label,
            last_reminder: Mutex::new(Instant::now() - REMINDER_THROTTLE),
            change_hook: None,
        }
    }

    /// 注册变更回调（在引擎线程里同步调用，必须快速返回）。
    pub fn set_change_hook(&mut self, hook: ChangeHook) {
        self.change_hook = Some(hook);
    }

    pub fn shared(&self) -> Arc<SharedState> {
        Arc::clone(&self.shared)
    }

    pub fn run(&self, stop: Arc<AtomicBool>) -> io::Result<()> {
        let heartbeat = self.spawn_heartbeat(Arc::clone(&stop));
        self.publish(states::WATCHING, 0);
        self.log(&format!("watching {}", self.git.workdir().display()));
        self.log(&format!(
            "strategy {}; excluded: {}",
            self.opts.strategy_label(),
            self.opts.excludes.join(", ")
        ));
        match self.git.remotes() {
            Ok(result) if !result.stdout.trim().is_empty() => {
                let first = result.stdout.lines().next().unwrap_or_default().trim();
                self.log(&format!("remote: {first}"));
            }
            _ => self.log(
                "warning: no git remote; commits stay local and push is reported as failed",
            ),
        }

        while !stop.load(Ordering::Relaxed) {
            let first = match self.watcher.events.recv_timeout(POLL_SLICE) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let mut paths = Vec::new();
            let mut count = self.handle(first, &mut paths);
            count += self.drain(&mut paths);
            self.register(count);
            self.emit_changes(&paths);

            if self.opts.strategy == Strategy::Never {
                self.remind();
                continue;
            }

            let window = self.opts.trigger_window();
            let mut deadline = Instant::now() + window;
            self.publish(states::COUNTDOWN, now() + window.as_secs());
            self.log(&format!(
                "change detected; sync in {}",
                crate::options::format_duration(window)
            ));

            if !self.wait_window(&mut deadline, window, &stop) {
                break;
            }
            self.sync();
            self.publish(states::WATCHING, 0);
        }

        self.publish(states::STOPPED, 0);
        self.log("watcher stopped");
        let _ = heartbeat.join();
        Ok(())
    }

    /// Returns true when the countdown elapsed, false on shutdown/disconnect.
    /// Any new change restarts the countdown, so active editing never gets committed mid-burst.
    fn wait_window(
        &self,
        deadline: &mut Instant,
        window: Duration,
        stop: &AtomicBool,
    ) -> bool {
        loop {
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return true;
            }
            match self.watcher.events.recv_timeout(remaining) {
                Ok(event) => {
                    let mut paths = Vec::new();
                    let mut count = self.handle(event, &mut paths);
                    count += self.drain(&mut paths);
                    self.register(count);
                    self.emit_changes(&paths);
                    *deadline = Instant::now() + window;
                    self.publish(states::COUNTDOWN, now() + window.as_secs());
                }
                Err(RecvTimeoutError::Timeout) => return true,
                Err(RecvTimeoutError::Disconnected) => return false,
            }
        }
    }

    fn drain(&self, paths: &mut Vec<String>) -> u64 {
        let mut count = 0;
        while let Ok(event) = self.watcher.events.try_recv() {
            count += self.handle(event, paths);
        }
        count
    }

    fn handle(&self, event: WatchEvent, paths: &mut Vec<String>) -> u64 {
        match event {
            WatchEvent::Changed(path) => {
                let relative = path.strip_prefix(self.git.workdir()).unwrap_or(&path);
                let text = relative.to_string_lossy().replace('\\', "/");
                if !text.is_empty() && !paths.iter().any(|item| item == &text) {
                    paths.push(text);
                }
                1
            }
            WatchEvent::Error(message) => {
                self.log(&format!("warning: watcher error: {message}; treating as a change"));
                1
            }
        }
    }

    fn emit_changes(&self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        if let Some(hook) = &self.change_hook {
            hook(&self.label, paths);
        }
    }

    fn register(&self, count: u64) {
        if count == 0 {
            return;
        }
        self.shared.update_repo(self.slot, |repo| {
            repo.events_seen += count;
            repo.last_change_at = now();
        });
    }

    fn remind(&self) {
        {
            let mut last = self
                .last_reminder
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if last.elapsed() < REMINDER_THROTTLE {
                self.publish(states::REMINDED, 0);
                return;
            }
            *last = Instant::now();
        }

        let pending = self
            .git
            .pending()
            .map(|result| {
                if result.ok() {
                    GitClient::count_lines(&result.stdout)
                } else {
                    0
                }
            })
            .unwrap_or(0);
        self.shared.update_repo(self.slot, |repo| repo.pending_changes = pending);
        self.publish(states::REMINDED, 0);
        self.log(&format!(
            "[never] {pending} pending change(s). No commit/push performed. Sync manually when ready."
        ));
    }

    fn sync(&self) {
        self.publish(states::SYNCING, 0);
        self.log("sync started: git add . -> git commit -> git push");

        let (result, message) = self.execute_sync();
        self.shared.update_repo(self.slot, |repo| {
            repo.last_sync_at = now();
            repo.last_sync_result = result.clone();
            repo.last_sync_message = message.clone();
            repo.pending_changes = 0;
        });
        self.publish(states::WATCHING, 0);
        self.log(&format!("sync {}: {message}", result.to_uppercase()));
    }

    fn execute_sync(&self) -> (String, String) {
        let add = match self.git.add_all() {
            Ok(result) => result,
            Err(error) => return ("failed".into(), error.to_string()),
        };
        if !add.ok() {
            return ("failed".into(), format!("{}: {}", add.cmd, add.output()));
        }

        let staged = match self.git.check_staged() {
            Ok(result) => result,
            Err(error) => return ("failed".into(), error.to_string()),
        };
        if staged.code == 0 {
            return ("skipped".into(), "no changes to commit".into());
        }
        if staged.code != 1 {
            return ("failed".into(), format!("{}: {}", staged.cmd, staged.output()));
        }

        // 提交信息模板在每次同步时渲染：{date}/{time}/{timestamp} 取当前时刻，
        // 这样同一份配置每次提交都带上真实时间。
        let message = self.opts.render_commit_message(now());
        let commit = match self.git.commit(&message) {
            Ok(result) => result,
            Err(error) => return ("failed".into(), error.to_string()),
        };
        if !commit.ok() {
            return ("failed".into(), format!("{}: {}", commit.cmd, commit.output()));
        }

        let push = match self
            .git
            .push_to(self.opts.remote.as_deref(), self.opts.branch.as_deref())
        {
            Ok(result) => result,
            Err(error) => return ("failed".into(), error.to_string()),
        };
        if !push.ok() {
            return (
                "partial".into(),
                format!("commit created but push failed: {}", push.output()),
            );
        }
        let summary = commit
            .stdout
            .lines()
            .next()
            .unwrap_or("commit created")
            .trim()
            .to_string();
        ("ok".into(), format!("pushed: {summary}"))
    }

    fn publish(&self, state: &str, next_sync_at: u64) {
        self.shared.update_repo(self.slot, |repo| {
            repo.state = state.to_string();
            repo.next_sync_at = next_sync_at;
        });
    }

    fn spawn_heartbeat(&self, stop: Arc<AtomicBool>) -> JoinHandle<()> {
        let shared = Arc::clone(&self.shared);
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                shared.update(|state| state.heartbeat_at = now());
                // Sleep in small slices so shutdown is immediate.
                let mut waited = Duration::ZERO;
                while waited < HEARTBEAT_INTERVAL && !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(100));
                    waited += Duration::from_millis(100);
                }
            }
        })
    }

    fn log(&self, message: &str) {
        log_line(&self.label, message);
    }
}

/// 带来源前缀的日志行。多仓并行时前缀就是仓库目录名。
pub fn log_line(label: &str, message: &str) {
    let secs = now() % 86_400;
    println!(
        "[{:02}:{:02}:{:02}Z] [{label}] {message}",
        secs / 3_600,
        (secs % 3_600) / 60,
        secs % 60
    );
}
