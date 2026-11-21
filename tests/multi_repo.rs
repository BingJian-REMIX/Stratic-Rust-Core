//! 端到端：真正拉起 `stratic start`，验证配置文件驱动的多仓库同步。
//!
//! 这里刻意不 mock 任何东西——配置解析、git 解析仓库根、每仓独立策略、
//! 状态文件聚合、真实推送，全部走一遍。慢，但这是「多仓」唯一值得信的证据。

use stratic::state::{is_running, StateStore};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn p(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git should be installed");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 一个带 bare 远端的真实仓库，初始提交已经推上去了。
fn repo(root: &Path, name: &str) -> PathBuf {
    let work = root.join(name);
    let bare = root.join(format!("{name}-remote.git"));
    fs::create_dir_all(&work).unwrap();
    git(root, &["init", "-b", "main", &p(&work)]);
    git(root, &["init", "--bare", "-b", "main", &p(&bare)]);
    git(&work, &["config", "user.email", "stratic@test.local"]);
    git(&work, &["config", "user.name", "Stratic Test"]);
    git(&work, &["remote", "add", "origin", &p(&bare)]);
    fs::write(work.join("README.md"), "seed\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "initial"]);
    git(&work, &["push", "-u", "origin", "main"]);
    work
}

fn commit_count(bare: &Path) -> usize {
    let output = Command::new("git")
        .args(["--git-dir", &p(bare), "rev-list", "--count", "HEAD"])
        .output()
        .expect("git rev-list");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_stratic(home: &Path, cwd: &Path, args: &[&str]) -> ChildGuard {
    let log = fs::File::create(cwd.join("stratic.log")).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_stratic"))
        .args(args)
        .current_dir(cwd)
        .env("STRATIC_HOME", home)
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .spawn()
        .expect("spawn stratic");
    ChildGuard(child)
}

fn diagnostics(cwd: &Path) -> String {
    fs::read_to_string(cwd.join("stratic.log")).unwrap_or_default()
}

fn wait_until(
    home: &Path,
    cwd: &Path,
    timeout: Duration,
    what: &str,
    predicate: impl Fn(&stratic::state::State) -> bool,
) -> stratic::state::State {
    let store = StateStore::new(home);
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(state) = store.load() {
            if predicate(&state) {
                return state;
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for {what}\nstate: {:?}\n--- stratic log ---\n{}",
                store.load(),
                diagnostics(cwd)
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn failure(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr).replace("\r\n", "\n")
}

#[test]
fn config_file_drives_independent_sync_per_repository() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();

    let alpha = repo(root, "alpha");
    let beta = repo(root, "beta");

    // alpha 走 1s 倒计时，beta 用 immediate（2s 静默窗口）。
    fs::write(
        home.join("config.yml"),
        format!(
            "repositories:\n  - path: {}\n    strategy: delay\n    delay_time: 1s\n    exclude_dirs: [dist]\n  - path: {}\n    strategy: immediate\n",
            p(&alpha),
            p(&beta)
        ),
    )
    .unwrap();

    let _child = spawn_stratic(&home, root, &["start"]);

    let state = wait_until(&home, root, Duration::from_secs(30), "both repos watching", |state| {
        state.repositories.len() == 2
            && state.repositories.iter().all(|repo| repo.state == "watching")
            && is_running(state)
    });
    assert_eq!(state.repositories.len(), 2);
    assert_eq!(state.repositories[0].name, "alpha");
    assert_eq!(state.repositories[1].name, "beta");
    assert_eq!(state.repositories[0].strategy, "delay");
    assert_eq!(state.repositories[1].strategy, "immediate");
    assert_eq!(
        state.repositories[0].excluded,
        [".git", "dist"],
        "每个仓库用自己的 exclude_dirs"
    );
    assert!(state.config_path.ends_with("config.yml"));
    assert_eq!(state.repository, "2 个仓库", "顶层是聚合视图");

    // 两个仓库几乎同时被改动，各自的策略独立生效。
    fs::write(alpha.join("alpha.txt"), "alpha\n").unwrap();
    fs::write(beta.join("beta.txt"), "beta\n").unwrap();

    let state = wait_until(&home, root, Duration::from_secs(60), "both repos synced", |state| {
        state.repositories.iter().all(|repo| {
            !repo.last_sync_result.is_empty()
                && repo.last_sync_result != "failed"
                && repo.last_sync_at > 0
        })
    });
    for repo in &state.repositories {
        assert_eq!(repo.last_sync_result, "ok", "{} 同步失败: {}", repo.name, repo.last_sync_message);
        assert_eq!(repo.pending_changes, 0);
    }

    assert_eq!(commit_count(&root.join("alpha-remote.git")), 2);
    assert_eq!(commit_count(&root.join("beta-remote.git")), 2);
    assert_eq!(
        state.last_sync_result, "ok",
        "聚合视图取最近一次同步的结果"
    );
}

#[test]
fn cli_single_repo_mode_still_works_without_a_config_file() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let solo = repo(root, "solo");

    let _child = spawn_stratic(
        &home,
        root,
        &["start", "--path", &p(&solo), "--delay", "1s"],
    );

    let state = wait_until(&home, root, Duration::from_secs(30), "watching", |state| {
        state.repositories.len() == 1 && state.repositories[0].state == "watching"
    });
    assert_eq!(
        state.config_path, "",
        "没有配置文件时不该假装用了配置"
    );
    assert_eq!(
        state.repository,
        p(&solo),
        "单仓时顶层字段仍然是那个仓库的路径"
    );
    assert_eq!(state.repositories[0].strategy, "delay");

    fs::write(solo.join("solo.txt"), "solo\n").unwrap();
    let state = wait_until(&home, root, Duration::from_secs(60), "synced", |state| {
        state.repositories[0].last_sync_at > 0
    });
    assert_eq!(state.repositories[0].last_sync_result, "ok");
    assert_eq!(commit_count(&root.join("solo-remote.git")), 2);
}

#[test]
fn missing_config_file_fails_fast() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_stratic"))
        .args(["start", "--config", "nope.yml"])
        .current_dir(dir.path())
        .env("STRATIC_HOME", &home)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(
        failure(&output.stderr).contains("config file not found"),
        "{}",
        failure(&output.stderr)
    );
}

#[test]
fn invalid_config_names_the_offending_field() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = home.join("config.yml");
    fs::write(
        &config,
        "repositories:\n  - path: /tmp/app\n    strategy: later\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_stratic"))
        .args(["start"])
        .current_dir(dir.path())
        .env("STRATIC_HOME", &home)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let stderr = failure(&output.stderr);
    assert!(stderr.contains("repositories[0].strategy"), "{stderr}");
    assert!(stderr.contains("later"), "{stderr}");
}

#[test]
fn bad_repository_path_does_not_leave_a_starting_state() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let missing = dir.path().join("not-there");
    fs::write(
        home.join("config.yaml"),
        format!("repositories:\n  - path: {}\n", p(&missing)),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_stratic"))
        .args(["start"])
        .current_dir(dir.path())
        .env("STRATIC_HOME", &home)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(
        failure(&output.stderr).contains("path does not exist"),
        "{}",
        failure(&output.stderr)
    );
    // 状态文件不该被写成「启动中」，否则下一次启动会被自己挡住。
    assert!(StateStore::new(&home).load().is_none());
}
