use stratic::alist;
use stratic::backup::{self, BackupOptions, ConflictPolicy, Outcome};
use stratic::config::{self, RepoConfig};
use stratic::engine::{log_line, Engine};
use stratic::git::GitClient;
use stratic::options::{
    format_duration, parse_duration, COMMIT_MESSAGE, Options, Strategy, DEFAULT_DELAY,
    DEFAULT_EXCLUDES,
};
use stratic::resume::{self, ResumeStore};
use stratic::state::{
    ago, default_home, is_running, now, remaining, states, RepoState, SharedState, State, StateStore,
};
use stratic::ui;
use stratic::watcher::RepoWatcher;
use clap::{Parser, Subcommand};
use serde::Serialize;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "stratic", version, about = "Cross-platform Git auto-sync engine")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start watching the repository (foreground; Ctrl+C to stop)
    ///
    /// 没有配置文件时是单目录模式，参数和以前一样；一旦检测到
    /// `~/.stratic/config.yml`（或 .yaml / .toml），就以文件里的仓库列表为准，
    /// 每个仓库独立使用自己的策略与延时。
    Start {
        /// immediate | delay | never
        #[arg(long, value_enum, default_value = "delay")]
        strategy: Strategy,
        /// Countdown length for `delay`, e.g. 10m, 30s, 2h, 500ms
        #[arg(long, default_value = DEFAULT_DELAY)]
        delay: String,
        /// Repository path; passing it explicitly disables the config file
        #[arg(long)]
        path: Option<PathBuf>,
        /// Config file to load; defaults to the first of ~/.stratic/config.{yml,yaml,toml}
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
    },
    /// Show the current watcher status
    Status {
        /// Emit raw state JSON for scripting
        #[arg(long)]
        json: bool,
        /// Refresh in place until Ctrl+C (terminal dashboard)
        #[arg(long)]
        watch: bool,
        /// Refresh interval for --watch, e.g. 1s, 500ms
        #[arg(long, default_value = "1s")]
        interval: String,
    },
    /// Serve a local status dashboard at http://127.0.0.1:<port>
    Ui {
        /// TCP port to listen on (0 picks a free port)
        #[arg(long, default_value_t = ui::DEFAULT_PORT)]
        port: u16,
        /// Open the dashboard in the default browser
        #[arg(long)]
        open: bool,
    },
    /// Upload a file or a directory tree to an Alist server (PUT /api/fs/put)
    Backup {
        /// Local file, or a directory to back up recursively
        #[arg(long, value_name = "PATH")]
        local: PathBuf,
        /// Alist remote directory, e.g. /backup
        #[arg(long, value_name = "DIR")]
        remote: String,
        /// Alist site root; overrides STRATIC_ALIST_URL / ALIST_URL
        #[arg(long, value_name = "URL")]
        url: Option<String>,
        /// Alist access token; overrides STRATIC_ALIST_TOKEN / ALIST_TOKEN
        #[arg(long, value_name = "TOKEN")]
        token: Option<String>,
        /// What to do when the cloud copy differs from the local file
        #[arg(long, value_enum, default_value = "skip")]
        on_conflict: ConflictPolicy,
        /// Emit the structured batch report as JSON (for scripts / future UI)
        #[arg(long)]
        json: bool,
        /// Resume an interrupted batch from ~/.stratic/backups (task-level checkpoint)
        #[arg(long)]
        resume: bool,
        /// Discard this job's checkpoint first, then run a full batch
        #[arg(long)]
        reset_resume: bool,
    },
}

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    match Cli::parse().command {
        Command::Start {
            strategy,
            delay,
            path,
            config,
        } => start(StartArgs {
            strategy,
            delay,
            path,
            config,
        }),
        Command::Status {
            json,
            watch,
            interval,
        } => status(json, watch, interval),
        Command::Ui { port, open } => match ui::serve(default_home(), port, open) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("error: {error}");
                1
            }
        },
        Command::Backup {
            local,
            remote,
            url,
            token,
            on_conflict,
            json,
            resume,
            reset_resume,
        } => backup(
            local,
            remote,
            url,
            token,
            on_conflict,
            json,
            resume,
            reset_resume,
        ),
    }
}

struct StartArgs {
    strategy: Strategy,
    delay: String,
    path: Option<PathBuf>,
    config: Option<PathBuf>,
}

/// 一个仓库在启动前的最终形态：配置 + 解析出的仓库根 + git 客户端。
struct PlannedRepo {
    opts: Options,
    root: PathBuf,
    git: GitClient,
}

fn start(args: StartArgs) -> i32 {
    let home = default_home();
    // Ctrl+C 只置 shutdown：它跨轮次存活，触发本轮 stop 但不触发 reload，
    // 于是主循环 join 完 worker 后直接退出。
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_signal = Arc::clone(&shutdown);
    if let Err(error) = ctrlc::set_handler(move || shutdown_signal.store(true, Ordering::Relaxed)) {
        eprintln!("warning: could not install Ctrl+C handler: {error}");
    }

    // 一个进程对应一个生命周期，但配置文件变化时在循环内重建 watcher / engine，
    // 不新起进程。is_running 自检只在首轮做，避免把「重载的自己」误判为第二个实例。
    let mut first_round = true;
    loop {
        let (repos, config_path) = match plan_repositories(&args, &home) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("error: {error}");
                return 2;
            }
        };
        // --path 是显式单目录模式，优先级最高，既不读配置也不参与热重载。
        let hot_reload = config_path.is_some() && args.path.is_none();

        let planned = match resolve_all(repos) {
            Ok(value) => value,
            Err(errors) => {
                for error in errors {
                    eprintln!("error: {error}");
                }
                return 2;
            }
        };

        if first_round {
            if let Some(existing) = StateStore::from_default_home().load() {
                if is_running(&existing) {
                    eprintln!(
                        "error: Stratic is already running (PID {}) on {}.",
                        existing.pid, existing.repository
                    );
                    eprintln!("Stop that instance before starting a new one.");
                    return 3;
                }
            }
            first_round = false;
        }

        // 先建好所有 watcher 再登记状态：任何一步失败都不会留下「启动中」的假状态。
        let mut watchers = Vec::with_capacity(planned.len());
        let mut setup_failed = false;
        for repo in &planned {
            match RepoWatcher::new(
                &repo.root,
                &repo.opts.excludes,
                &repo.opts.include_patterns,
                &repo.opts.exclude_patterns,
            ) {
                Ok(watcher) => watchers.push(watcher),
                Err(error) => {
                    eprintln!("error: cannot watch {}: {error}", repo.root.display());
                    setup_failed = true;
                    break;
                }
            }
        }
        if setup_failed {
            return 2;
        }

        let initial = State {
            pid: std::process::id(),
            process_name: "stratic".to_string(),
            started_at: now(),
            heartbeat_at: now(),
            config_path: config_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            repositories: planned
                .iter()
                .map(|repo| RepoState {
                    path: repo.root.to_string_lossy().into_owned(),
                    name: repo.opts.name(),
                    strategy: repo.opts.strategy.as_str().to_string(),
                    delay: format_duration(repo.opts.delay),
                    excluded: repo.opts.excludes.clone(),
                    state: states::STARTING.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let shared = SharedState::new(initial, StateStore::from_default_home());
        log_line(
            "stratic",
            &format!("state file: {}", shared.store_path().display()),
        );

        match &config_path {
            Some(path) => log_line(
                "stratic",
                &format!("config {} ({} repositories)", path.display(), planned.len()),
            ),
            None => log_line(
                "stratic",
                &format!(
                    "config none: CLI single-repo mode; create {} for multi-repo",
                    home.join("config.yml").display()
                ),
            ),
        }

        let stop = Arc::new(AtomicBool::new(false));
        let reload = Arc::new(AtomicBool::new(false));
        // 只有配置文件模式才轮询配置内容变化；每轮一个 watchdog，退出时 join 掉。
        let watchdog = if hot_reload {
            Some(spin_config_watchdog(
                config_path.clone().unwrap_or_default(),
                Arc::clone(&shutdown),
                Arc::clone(&stop),
                Arc::clone(&reload),
            ))
        } else {
            None
        };

        let mut workers = Vec::with_capacity(planned.len());
        for (slot, (repo, watcher)) in planned.into_iter().zip(watchers).enumerate() {
            let engine = Engine::new(repo.opts, repo.git, watcher, Arc::clone(&shared), slot);
            let worker_stop = Arc::clone(&stop);
            workers.push(thread::spawn(move || {
                let result = engine.run(Arc::clone(&worker_stop));
                // 任一仓库的引擎挂了就整体退出：一个进程对应一个生命周期，
                // 只剩部分仓库在同步的状态更难排查。
                if result.is_err() {
                    worker_stop.store(true, Ordering::Relaxed);
                }
                result
            }));
        }

        let mut code = 0;
        for worker in workers {
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    eprintln!("error: engine stopped: {error}");
                    code = 1;
                }
                Err(_) => {
                    eprintln!("error: engine worker panicked");
                    code = 1;
                }
            }
        }
        if let Some(guard) = watchdog {
            let _ = guard.join();
        }

        // Ctrl+C 优先于 reload 退出；仅在配置确实变化且未收到关停信号时重建。
        if reload.load(Ordering::Relaxed) && !shutdown.load(Ordering::Relaxed) {
            log_line("stratic", "configuration changed; reloading repositories");
            continue;
        }
        return code;
    }
}

/// 轮询配置文件的完整内容（而非 mtime：编辑器原子保存时 mtime 会变但内容未必变）。
/// 内容变化 → 同时置 stop（结束本轮 worker）与 reload（主循环重建）；
/// shutdown 置位 → 只置 stop，主循环 join 后因 reload=false 退出。
fn spin_config_watchdog(
    path: PathBuf,
    shutdown: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    reload: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let baseline = std::fs::read_to_string(&path).ok();
        loop {
            if shutdown.load(Ordering::Relaxed) {
                stop.store(true, Ordering::Relaxed);
                break;
            }
            thread::sleep(Duration::from_millis(500));
            if shutdown.load(Ordering::Relaxed) {
                stop.store(true, Ordering::Relaxed);
                break;
            }
            let current = std::fs::read_to_string(&path).ok();
            if current != baseline {
                log_line("stratic", &format!("config {} changed", path.display()));
                reload.store(true, Ordering::Relaxed);
                stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    })
}

/// 决定这次盯哪些仓库：`--path` > `--config` / 探测到的配置文件 > CLI 单目录 `.`。
fn plan_repositories(
    args: &StartArgs,
    home: &Path,
) -> Result<(Vec<RepoConfig>, Option<PathBuf>), String> {
    let found = config::locate(args.config.as_deref(), home)?;
    if let Some(path) = &args.path {
        if let Some(ignored) = &found {
            log_line(
                "stratic",
                &format!("--path overrides config {}", ignored.display()),
            );
        }
        return Ok((vec![cli_repo(args, path.clone())?], None));
    }
    match found {
        Some(path) => {
            let config = config::load(&path)?;
            Ok((config.repos, Some(config.source)))
        }
        None => Ok((vec![cli_repo(args, PathBuf::from("."))?], None)),
    }
}

fn cli_repo(args: &StartArgs, path: PathBuf) -> Result<RepoConfig, String> {
    Ok(RepoConfig {
        path,
        strategy: args.strategy,
        delay: parse_duration(&args.delay)?,
        excludes: DEFAULT_EXCLUDES
            .iter()
            .map(|name| (*name).to_string())
            .collect(),
        // CLI 回退模式没有这些概念，保持中性值：沿用 upstream、默认提交信息、不过滤。
        branch: None,
        remote: None,
        commit_message: COMMIT_MESSAGE.to_string(),
        include_patterns: vec![],
        exclude_patterns: vec![],
    })
}

/// 逐个解析仓库根并去重；把所有错误一次性报出来，省得改一个错重跑一次。
fn resolve_all(repos: Vec<RepoConfig>) -> Result<Vec<PlannedRepo>, Vec<String>> {
    let mut planned = Vec::with_capacity(repos.len());
    let mut errors = Vec::new();
    let mut seen: HashMap<String, String> = HashMap::new();

    for repo in repos {
        let configured = repo.path.display().to_string();
        match resolve_repo(repo) {
            Ok(item) => {
                let key = repo_key(&item.root);
                if let Some(previous) = seen.get(&key) {
                    errors.push(format!(
                        "duplicate repository: {configured} and {previous} both resolve to {}",
                        item.root.display()
                    ));
                    continue;
                }
                seen.insert(key, configured);
                planned.push(item);
            }
            Err(error) => errors.push(error),
        }
    }
    if errors.is_empty() {
        Ok(planned)
    } else {
        Err(errors)
    }
}

fn resolve_repo(repo: RepoConfig) -> Result<PlannedRepo, String> {
    let path = repo.path;
    if !path.exists() {
        return Err(format!("path does not exist: {}", path.display()));
    }
    // Ask git for the real repository root, so running from a subdirectory still
    // watches the whole worktree. Avoid canonicalize(): on Windows it yields a
    // \\?\ verbatim path that git and notify handle inconsistently.
    let root = GitClient::new(&path)
        .repo_root()
        .map_err(|error| format!("{}: cannot run git: {error}", path.display()))?;
    if !root.ok() {
        return Err(format!(
            "not a git repository: {}\n{}",
            path.display(),
            root.output()
        ));
    }
    let root = PathBuf::from(root.stdout.trim());
    Ok(PlannedRepo {
        opts: Options {
            path: root.clone(),
            strategy: repo.strategy,
            delay: repo.delay,
            excludes: repo.excludes,
            branch: repo.branch,
            remote: repo.remote,
            commit_message: repo.commit_message,
            include_patterns: repo.include_patterns,
            exclude_patterns: repo.exclude_patterns,
        },
        git: GitClient::new(&root),
        root,
    })
}

/// 去重键：Windows 下大小写不敏感，斜杠统一后再比较。
fn repo_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    })
}

fn human_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KIB {
        format!("{bytes} B")
    } else if value < KIB * KIB {
        format!("{:.1} KiB", value / KIB)
    } else if value < KIB * KIB * KIB {
        format!("{:.1} MiB", value / (KIB * KIB))
    } else {
        format!("{:.2} GiB", value / (KIB * KIB * KIB))
    }
}

/// Git Bash / MSYS2 rewrites a leading `/foo` argument into a Windows path such
/// as `/D:/.../foo`. Alist remote paths are always POSIX-style, so detect the
/// conversion and fail loudly instead of uploading into a nonsense directory.
fn msys_converted_path(remote: &str) -> bool {
    remote
        .replace('\\', "/")
        .split('/')
        .any(|segment| {
            let bytes = segment.as_bytes();
            bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
        })
}

fn backup(
    local: PathBuf,
    remote: String,
    url: Option<String>,
    token: Option<String>,
    policy: ConflictPolicy,
    as_json: bool,
    use_resume: bool,
    reset_resume: bool,
) -> i32 {
    let alist_url = match url.or_else(|| env_first(&["STRATIC_ALIST_URL", "AETHER_ALIST_URL", "ALIST_URL"])) {
        Some(value) => value.trim().to_string(),
        None => {
            eprintln!("error: Alist URL is missing; pass --url or set STRATIC_ALIST_URL");
            return 2;
        }
    };
    let token = token
        .or_else(|| env_first(&["STRATIC_ALIST_TOKEN", "AETHER_ALIST_TOKEN", "ALIST_TOKEN"]))
        .unwrap_or_default();
    if token.is_empty() && !as_json {
        eprintln!("[stratic] warning: no Alist token; attempting anonymous upload");
    }
    if msys_converted_path(&remote) {
        eprintln!("error: --remote looks like a Windows path rewritten by Git Bash: {remote}");
        eprintln!("hint: retry with MSYS_NO_PATHCONV=1, or use PowerShell / CMD");
        return 2;
    }
    if let Err(error) = std::fs::metadata(&local) {
        eprintln!("error: {}: {error}", local.display());
        return 2;
    }

    let planned = match backup::plan(&local, &remote) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("error: {error}");
            return 2;
        }
    };
    if planned.is_empty() {
        eprintln!("error: no files to back up under {}", local.display());
        return 2;
    }
    let total = backup::plan_total(&planned);
    let client = match alist::new_client() {
        Ok(value) => value,
        Err(error) => {
            eprintln!("error: {error}");
            return 2;
        }
    };

    // 断点清单放 ~/.stratic/backups/<job>.json（STRATIC_HOME 可覆盖），
    // 绝不放进被备份的目录树；任务身份由站点 + 远程目录 + 本地绝对路径决定。
    let local_abs = std::path::absolute(&local).unwrap_or_else(|_| local.clone());
    let local_key = local_abs.to_string_lossy().into_owned();
    let site = alist_url.trim_end_matches('/');
    let remote_key = alist::normalize_remote_dir(&remote);
    let job = resume::JobSpec {
        alist_url: site,
        remote_dir: &remote_key,
        local: &local_key,
    };
    let mut checkpoint: Option<ResumeStore> = if use_resume || reset_resume {
        match ResumeStore::open(&default_home(), job) {
            Ok(value) => Some(value),
            Err(error) => {
                eprintln!("error: {error}");
                return 2;
            }
        }
    } else {
        None
    };
    if reset_resume {
        if let Some(store) = checkpoint.as_mut() {
            if let Err(error) = store.reset() {
                eprintln!("error: {error}");
                return 2;
            }
        }
    }

    if !as_json {
        println!("[stratic] backup  {}", local.display());
        println!(
            "[stratic] files   {} ({}, {total} bytes)",
            planned.len(),
            human_size(total)
        );
        println!("[stratic] target  {}", alist::normalize_remote_dir(&remote));
        println!(
            "[stratic] policy  {}",
            format!("{policy:?}").to_ascii_lowercase()
        );
        println!("[stratic] uploading to {alist_url}/api/fs/put ...");
        println!(
            "[stratic] token   {}",
            if token.is_empty() { "none" } else { "set" }
        );
        if let Some(store) = checkpoint.as_ref() {
            println!(
                "[stratic] resume  {} ({} completed, {})",
                store.path().display(),
                store.len(),
                if reset_resume { "reset" } else { "enabled" }
            );
        }
    }

    let sent = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (sent_bg, stop_bg) = (Arc::clone(&sent), Arc::clone(&stop));
    let show_progress = !as_json;
    let progress = thread::spawn(move || {
        // Tiny uploads finish before the first tick: don't flash a stray "0%".
        thread::sleep(Duration::from_millis(200));
        let mut last: Option<u64> = None;
        while !stop_bg.load(Ordering::Relaxed) {
            let done = sent_bg.load(Ordering::Relaxed);
            let percent = if total == 0 {
                100
            } else {
                (done.saturating_mul(100) / total).min(100)
            };
            if show_progress && last != Some(percent) && percent < 100 {
                eprintln!("[stratic] {percent}%  {}/{}", human_size(done), human_size(total));
                last = Some(percent);
            }
            thread::sleep(Duration::from_millis(120));
        }
    });

    let options = BackupOptions {
        alist_url: &alist_url,
        token: &token,
        policy,
    };
    let started_at = std::time::Instant::now();
    let result = backup::run_backup(
        &client,
        &local,
        &remote,
        &options,
        Arc::clone(&sent),
        if use_resume { checkpoint.as_mut() } else { None },
    );
    stop.store(true, Ordering::Relaxed);
    let _ = progress.join();
    let elapsed = started_at.elapsed().as_secs();

    let report = match result {
        Ok(value) => value,
        Err(error) => {
            eprintln!("error: {error}");
            return 2;
        }
    };
    // 摘要落盘失败不该让一次成功的备份变成失败，只提示。
    let summary = backup::BackupSummary::from_report(&report, &local, &remote, total, elapsed);
    if let Err(error) = summary.save(&default_home()) {
        eprintln!("warning: cannot record backup summary: {error}");
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
        return if report.ok() { 0 } else { 1 };
    }

    for entry in &report.items {
        let label = match entry.outcome {
            Outcome::Uploaded => "OK: uploaded to",
            Outcome::Skipped => "skipped",
            Outcome::Failed => "failed",
        };
        println!("[stratic] {label} {}", entry.remote);
        if !entry.detail.is_empty() {
            if entry.outcome == Outcome::Failed {
                eprintln!("           {}", entry.detail);
            } else {
                println!("           {}", entry.detail);
            }
        }
    }
    let (uploaded, skipped, failed) = report.counts();
    println!("[stratic] done: {uploaded} uploaded, {skipped} skipped, {failed} failed");
    if report.resumed > 0 {
        println!(
            "[stratic]          ({} restored from checkpoint, no network request)",
            report.resumed
        );
    }
    if report.ok() { 0 } else { 1 }
}

#[derive(Serialize)]
struct StatusEnvelope {
    #[serde(flatten)]
    state: State,
    running: bool,
}

fn render_status(state: &State, running: bool, state_path: &std::path::Path) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Stratic: {}\n",
        if running {
            "RUNNING"
        } else {
            "NOT RUNNING (stopped or stale state)"
        }
    ));
    out.push_str(&format!("  PID          {} ({})\n", state.pid, state.process_name));
    out.push_str(&format!("  Started      {}\n", ago(state.started_at)));
    out.push_str(&format!("  Heartbeat    {}\n", ago(state.heartbeat_at)));
    if state.repositories.len() > 1 {
        // 多仓：每个仓库一段，顶层聚合值（mixed / N 个仓库）单独看没有意义。
        out.push_str(&format!("  Repositories {}\n", state.repositories.len()));
        for (index, repo) in state.repositories.iter().enumerate() {
            let strategy = if repo.strategy == "delay" {
                format!("delay ({})", repo.delay)
            } else {
                repo.strategy.clone()
            };
            out.push_str(&format!(
                "  -- {}/{}  {}  [{}]\n",
                index + 1,
                state.repositories.len(),
                repo.name,
                strategy
            ));
            out.push_str(&format!("     {}\n", repo.path));
            let mut bits = vec![repo.state.clone()];
            if repo.next_sync_at != 0 {
                bits.push(format!("next in {}", remaining(repo.next_sync_at)));
            }
            bits.push(format!(
                "{} pending, {} event(s)",
                repo.pending_changes, repo.events_seen
            ));
            if repo.last_sync_at != 0 {
                bits.push(format!(
                    "last {} {} ({})",
                    repo.last_sync_result.to_uppercase(),
                    ago(repo.last_sync_at),
                    repo.last_sync_message
                ));
            }
            out.push_str(&format!("     {}\n", bits.join(" · ")));
        }
    } else {
        out.push_str(&format!("  Repository   {}\n", state.repository));
        let strategy = if state.strategy == "delay" {
            format!("delay ({})", state.delay)
        } else {
            state.strategy.clone()
        };
        out.push_str(&format!("  Strategy     {strategy}\n"));
        out.push_str(&format!("  Excluded     {}\n", state.excluded.join(", ")));
        out.push_str(&format!("  State        {}\n", state.state));
        out.push_str(&format!(
            "  Events       {} change(s), last {}\n",
            state.events_seen,
            ago(state.last_change_at)
        ));
        out.push_str(&format!("  Pending      {} file(s)\n", state.pending_changes));
        if state.next_sync_at != 0 {
            out.push_str(&format!("  Next sync    in {}\n", remaining(state.next_sync_at)));
        }
        if state.last_sync_at != 0 {
            out.push_str(&format!(
                "  Last sync    {}  {}  {}\n",
                ago(state.last_sync_at),
                state.last_sync_result.to_uppercase(),
                state.last_sync_message
            ));
        }
    }
    if !state.config_path.is_empty() {
        out.push_str(&format!("  Config       {}\n", state.config_path));
    }
    out.push_str(&format!("  State file   {}\n", state_path.display()));
    out
}

/// `status --watch`：原地刷新，Ctrl+C 退出。返回最后一次读到的运行状态。
fn watch_status(interval: Duration) -> i32 {
    let store = StateStore::from_default_home();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_signal = Arc::clone(&stop);
    if let Err(error) = ctrlc::set_handler(move || stop_signal.store(true, Ordering::Relaxed)) {
        eprintln!("warning: could not install Ctrl+C handler: {error}");
    }

    let tick = Duration::from_millis(100);
    let mut code = 1;
    while !stop.load(Ordering::Relaxed) {
        let (body, running) = match store.load() {
            Some(state) => {
                let running = is_running(&state);
                (render_status(&state, running, store.path()), running)
            }
            None => (
                format!(
                    "Stratic: NOT RUNNING (no state file at {})\n",
                    store.path().display()
                ),
                false,
            ),
        };
        code = if running { 0 } else { 1 };
        // 清屏 + 回原点；Windows 10+ 终端默认支持 VT 序列。
        print!("\x1b[2J\x1b[H{body}\x1b[2m  refresh {}\x1b[0m\n", format_duration(interval));
        let _ = std::io::stdout().flush();

        let mut slept = Duration::ZERO;
        while slept < interval && !stop.load(Ordering::Relaxed) {
            thread::sleep(tick);
            slept += tick;
        }
    }
    println!();
    code
}

fn status(as_json: bool, watch: bool, interval_text: String) -> i32 {
    if watch {
        if as_json {
            eprintln!("error: --watch cannot be combined with --json");
            return 2;
        }
        let interval = match parse_duration(&interval_text) {
            Ok(value) if value >= Duration::from_millis(100) => value,
            Ok(_) => {
                eprintln!("error: --interval must be at least 100ms");
                return 2;
            }
            Err(error) => {
                eprintln!("error: {error}");
                return 2;
            }
        };
        return watch_status(interval);
    }

    let store = StateStore::from_default_home();
    let Some(state) = store.load() else {
        if as_json {
            println!("null");
        } else {
            println!(
                "Stratic: NOT RUNNING (no state file at {})",
                store.path().display()
            );
        }
        return 1;
    };

    let running = is_running(&state);
    if as_json {
        let envelope = StatusEnvelope { state, running };
        println!(
            "{}",
            serde_json::to_string_pretty(&envelope).unwrap_or_default()
        );
        return if running { 0 } else { 1 };
    }

    print!("{}", render_status(&state, running, store.path()));
    if running {
        0
    } else {
        1
    }
}
