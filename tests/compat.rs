//! 改名兼容：`STRATIC_*` / `~/.stratic` 为主导，旧名 `AETHER_*` / `~/.aether` 仍可读。
//!
//! 这两个用例保护「升级不打断既有配置」这一承诺：环境变量与目录都是进程级状态，
//! 只能在子进程里验证，不能在同进程并行测试中改。

use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

/// 跑一次 `status` 并合并 stdout / stderr——关键是看它认了哪个目录。
fn status_output(env: &[(&str, &Path)], user_home: &Path) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_stratic"));
    command
        .arg("status")
        .env_remove("STRATIC_HOME")
        .env_remove("AETHER_HOME")
        .env("USERPROFILE", user_home)
        .env("HOME", user_home);
    for (name, value) in env {
        command.env(name, value);
    }
    let output = command.output().expect("spawn stratic status");
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn legacy_aether_home_env_is_honoured_with_warning() {
    let dir = TempDir::new().unwrap();
    let legacy = dir.path().join("legacy-home");
    let text = status_output(&[("AETHER_HOME", legacy.as_path())], dir.path());

    assert!(text.contains("legacy-home"), "state path: {text}");
    assert!(text.contains("AETHER_HOME"), "should warn about legacy env: {text}");
}

#[test]
fn existing_legacy_dot_aether_dir_is_reused() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".aether")).unwrap();
    let text = status_output(&[], dir.path());

    assert!(text.contains(".aether"), "should reuse legacy dir: {text}");
    assert!(text.contains("legacy"), "should warn about legacy dir: {text}");
}

#[test]
fn stratic_home_wins_over_legacy_env() {
    let dir = TempDir::new().unwrap();
    let current = dir.path().join("new-home");
    let legacy = dir.path().join("old-home");
    let text = status_output(
        &[("STRATIC_HOME", current.as_path()), ("AETHER_HOME", legacy.as_path())],
        dir.path(),
    );

    assert!(text.contains("new-home"), "STRATIC_HOME should win: {text}");
    assert!(!text.contains("AETHER_HOME"), "no legacy warning expected: {text}");
}
