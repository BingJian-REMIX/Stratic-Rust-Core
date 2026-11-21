//! 多仓库配置：`~/.stratic/config.yml`（也认 `.yaml` / `.toml`）。
//!
//! 没有配置文件时 `stratic start` 保持原先的 CLI 单目录行为；一旦存在，就以文件
//! 里的 `repositories` 数组为准，每个仓库独立持有 `strategy` / `delay_time` /
//! `exclude_dirs`，并可额外指定 `branch` / `remote` / `commit_message` 以及
//! 基于正则的 `include_patterns` / `exclude_patterns`。
//!
//! 文件顶层可选的 `defaults` 块为所有仓库提供统一的缺省值；单个仓库字段会覆盖它。
//!
//! ```yaml
//! defaults:
//!   strategy: delay
//!   delay_time: 10m
//!   exclude_dirs: [target, node_modules]
//!
//! repositories:
//!   - path: D:/src/stratic
//!     strategy: delay
//!     delay_time: 30s
//!     exclude_dirs: [target]
//!     branch: main
//!     remote: origin
//!     commit_message: "auto: {repo} {date} {time}"
//!     include_patterns: ['\.rs$']
//!     exclude_patterns: ['/target/']
//!   - path: ~/code/blog
//!     strategy: immediate
//!   - path: D:/src/notes
//!     strategy: never
//! ```
//!
//! 字段都可省略：省略先回退到 `defaults`，再回退到 CLI 的硬编码默认
//! （delay / 10m / `.git bin obj`）。`deny_unknown_fields` 是刻意的——
//! 手写配置里 `exclude_dir` 少个 s 时，静默忽略比直接报错危险得多。
//!
//! `.git` 始终排除：监听它会让「提交」本身触发下一轮变更，形成自我循环。

use crate::options::{parse_duration, COMMIT_MESSAGE, DEFAULT_DELAY, DEFAULT_EXCLUDES, Strategy};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 探测顺序：同名目录里多个文件同时存在时靠前的生效。
pub const CONFIG_NAMES: [&str; 3] = ["config.yml", "config.yaml", "config.toml"];

/// 一个仓库的最终配置（时长、策略、排除项、分支/远端/模板都已解析）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoConfig {
    /// 已展开 `~`、已按配置文件所在目录补全的相对路径；仍可能是子目录，
    /// 交给 git 解析出真正的仓库根。
    pub path: PathBuf,
    pub strategy: Strategy,
    pub delay: Duration,
    pub excludes: Vec<String>,
    /// 推送目标分支；为空表示沿用当前分支 / upstream。
    pub branch: Option<String>,
    /// 推送目标远端；为空表示沿用 upstream，否则推 `origin`。
    pub remote: Option<String>,
    /// 提交信息模板，已应用硬编码默认；支持 `{repo}`/`{date}`/`{time}`/`{iso}`/`{timestamp}`。
    pub commit_message: String,
    /// 若非空，只有匹配任一正则的**相对路径**才被纳入监听（白名单）。
    pub include_patterns: Vec<String>,
    /// 匹配任一正则的**相对路径**一律排除（比目录排除更细粒度）。
    pub exclude_patterns: Vec<String>,
}

#[derive(Debug)]
pub struct Config {
    pub source: PathBuf,
    pub repos: Vec<RepoConfig>,
}

/// 解析后的全局默认：任一项为 `None` 时退回 CLI 硬编码默认。
#[derive(Clone, Debug, Default)]
struct ResolvedDefaults {
    strategy: Option<Strategy>,
    delay: Option<Duration>,
    excludes: Option<Vec<String>>,
    branch: Option<String>,
    remote: Option<String>,
    commit_message: Option<String>,
    include_patterns: Option<Vec<String>>,
    exclude_patterns: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    defaults: Option<GlobalDefaults>,
    repositories: Vec<RawRepository>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobalDefaults {
    strategy: Option<String>,
    delay_time: Option<String>,
    exclude_dirs: Option<Vec<String>>,
    branch: Option<String>,
    remote: Option<String>,
    commit_message: Option<String>,
    include_patterns: Option<Vec<String>>,
    exclude_patterns: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepository {
    path: String,
    strategy: Option<String>,
    delay_time: Option<String>,
    exclude_dirs: Option<Vec<String>>,
    branch: Option<String>,
    remote: Option<String>,
    commit_message: Option<String>,
    include_patterns: Option<Vec<String>>,
    exclude_patterns: Option<Vec<String>>,
}

/// 找到要用的配置文件。显式传入的路径必须存在，探测失败则返回 `None`（走 CLI 模式）。
pub fn locate(explicit: Option<&Path>, home: &Path) -> Result<Option<PathBuf>, String> {
    if let Some(path) = explicit {
        return if path.is_file() {
            Ok(Some(path.to_path_buf()))
        } else {
            Err(format!("config file not found: {}", path.display()))
        };
    }
    Ok(CONFIG_NAMES
        .iter()
        .map(|name| home.join(name))
        .find(|candidate| candidate.is_file()))
}

pub fn load(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let raw: FileConfig = match extension.as_str() {
        "yml" | "yaml" => serde_yaml_ng::from_str(&text)
            .map_err(|error| format!("{}: {error}", path.display()))?,
        "toml" => toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?,
        other => {
            return Err(format!(
                "{}: unsupported extension '{other}'; use .yml, .yaml or .toml",
                path.display()
            ))
        }
    };

    // 相对路径以配置文件所在目录为基准：配置文件的位置是稳定的，
    // 而进程的工作目录会随调用方式变化，按 cwd 解释会得到「同一条配置两种含义」。
    let base = path.parent().unwrap_or(Path::new("."));
    let defaults = resolve_defaults(raw.defaults.as_ref())?;
    let mut repos = Vec::with_capacity(raw.repositories.len());
    for (index, entry) in raw.repositories.into_iter().enumerate() {
        repos.push(convert(base, index, entry, &defaults)?);
    }
    if repos.is_empty() {
        return Err(format!(
            "{}: `repositories` is empty; add at least one repository or delete the file",
            path.display()
        ));
    }
    Ok(Config {
        source: path.to_path_buf(),
        repos,
    })
}

/// 把文件里的 `defaults` 块解析成「已解析」的形式，省得 convert 每条仓库重复解析。
fn resolve_defaults(raw: Option<&GlobalDefaults>) -> Result<ResolvedDefaults, String> {
    let Some(raw) = raw else {
        return Ok(ResolvedDefaults::default());
    };
    let strategy = match raw.strategy.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(value) => Some(Strategy::parse(value).ok_or_else(|| {
            format!(
                "defaults.strategy: unknown strategy '{value}'; expected immediate, delay or never"
            )
        })?),
    };
    let delay = match raw.delay_time.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(value) => Some(
            parse_duration(value)
                .map_err(|error| format!("defaults.delay_time: {error}"))?,
        ),
    };
    // 目录类默认同样强制补回 .git，避免「默认值漏掉 .git」导致自我循环。
    let excludes = raw.exclude_dirs.clone().map(normalize_excludes);
    Ok(ResolvedDefaults {
        strategy,
        delay,
        excludes,
        branch: raw.branch.clone(),
        remote: raw.remote.clone(),
        commit_message: raw.commit_message.clone(),
        include_patterns: raw.include_patterns.clone(),
        exclude_patterns: raw.exclude_patterns.clone(),
    })
}

fn convert(
    base: &Path,
    index: usize,
    raw: RawRepository,
    defaults: &ResolvedDefaults,
) -> Result<RepoConfig, String> {
    let field = |name: &str| format!("repositories[{index}].{name}");

    let text = raw.path.trim();
    if text.is_empty() {
        return Err(format!("{}: must not be empty", field("path")));
    }
    let path = expand_path(base, text);

    let strategy = match raw.strategy.as_deref().map(str::trim) {
        None | Some("") => defaults.strategy.unwrap_or(Strategy::Delay),
        Some(value) => Strategy::parse(value).ok_or_else(|| {
            format!(
                "{}: unknown strategy '{value}'; expected immediate, delay or never",
                field("strategy")
            )
        })?,
    };

    let delay = match raw.delay_time.as_deref().map(str::trim) {
        None | Some("") => match defaults.delay {
            Some(value) => value,
            None => parse_duration(DEFAULT_DELAY)
                .map_err(|error| format!("{}: {error}", field("delay_time")))?,
        },
        Some(value) => parse_duration(value).map_err(|error| format!("{}: {error}", field("delay_time")))?,
    };

    // 仓库显式给 exclude_dirs 时整段替换 defaults（不叠加）：用户列了通常就是要精确控制；
    // 都省略才退回 CLI 硬编码默认。.git 永远强制保留。
    let excludes = match raw.exclude_dirs {
        Some(list) => normalize_excludes(list),
        None => match &defaults.excludes {
            Some(list) => normalize_excludes(list.clone()),
            None => DEFAULT_EXCLUDES.iter().map(|name| (*name).to_string()).collect(),
        },
    };

    let branch = raw
        .branch
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| defaults.branch.clone());
    let remote = raw
        .remote
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| defaults.remote.clone());
    let commit_message = raw
        .commit_message
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| defaults.commit_message.clone())
        .unwrap_or_else(|| COMMIT_MESSAGE.to_string());
    let include_patterns = raw
        .include_patterns
        .clone()
        .unwrap_or_else(|| defaults.include_patterns.clone().unwrap_or_default());
    let exclude_patterns = raw
        .exclude_patterns
        .clone()
        .unwrap_or_else(|| defaults.exclude_patterns.clone().unwrap_or_default());

    Ok(RepoConfig {
        path,
        strategy,
        delay,
        excludes,
        branch,
        remote,
        commit_message,
        include_patterns,
        exclude_patterns,
    })
}

/// 去空白、去空项、去重，并强制保留 `.git`。
fn normalize_excludes(list: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(list.len() + 1);
    for name in list {
        let name = name.trim();
        if name.is_empty() || out.iter().any(|existing| existing == name) {
            continue;
        }
        out.push(name.to_string());
    }
    if !out.iter().any(|name| name == ".git") {
        out.insert(0, ".git".to_string());
    }
    out
}

fn expand_path(base: &Path, text: &str) -> PathBuf {
    let trimmed = text.trim();
    if trimmed == "~" {
        if let Some(home) = crate::state::user_home() {
            return home;
        }
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Some(home) = crate::state::user_home() {
            return home.join(rest);
        }
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write(dir: &TempDir, name: &str, body: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn parses_yaml_with_per_repo_settings() {
        let dir = TempDir::new().unwrap();
        let path = write(
            &dir,
            "config.yml",
            r#"
repositories:
  - path: D:/src/stratic
    strategy: delay
    delay_time: 30s
    exclude_dirs: [target, node_modules]
  - path: /tmp/blog
    strategy: immediate
  - path: /tmp/notes
    strategy: never
"#,
        );

        let config = load(&path).unwrap();
        assert_eq!(config.source, path);
        assert_eq!(config.repos.len(), 3);

        let first = &config.repos[0];
        assert_eq!(first.strategy, Strategy::Delay);
        assert_eq!(first.delay, Duration::from_secs(30));
        // .git 被强制补回并放在最前，其余保持用户书写顺序。
        assert_eq!(first.excludes, [".git", "target", "node_modules"]);

        assert_eq!(config.repos[1].strategy, Strategy::Immediate);
        assert_eq!(config.repos[1].delay, Duration::from_secs(600));
        assert_eq!(config.repos[2].strategy, Strategy::Never);
    }

    #[test]
    fn parses_the_same_schema_from_toml() {
        let dir = TempDir::new().unwrap();
        let path = write(
            &dir,
            "config.toml",
            r#"
[[repositories]]
path = "/tmp/stratic"
strategy = "delay"
delay_time = "90s"
exclude_dirs = ["dist"]

[[repositories]]
path = "/tmp/blog"
strategy = "immediate"
"#,
        );

        let config = load(&path).unwrap();
        assert_eq!(config.repos.len(), 2);
        assert_eq!(config.repos[0].delay, Duration::from_secs(90));
        assert_eq!(config.repos[0].excludes, [".git", "dist"]);
        assert_eq!(config.repos[1].strategy, Strategy::Immediate);
    }

    #[test]
    fn relative_paths_resolve_against_the_config_directory() {
        let dir = TempDir::new().unwrap();
        let path = write(
            &dir,
            "config.yml",
            "repositories:\n  - path: repos/app\n",
        );
        let config = load(&path).unwrap();
        assert_eq!(config.repos[0].path, dir.path().join("repos/app"));
    }

    #[test]
    fn rejects_typos_instead_of_silently_ignoring_them() {
        let dir = TempDir::new().unwrap();
        let path = write(
            &dir,
            "config.yml",
            "repositories:\n  - path: /tmp/app\n    exclude_dir: [dist]\n",
        );
        let error = load(&path).unwrap_err();
        // serde 会列出允许的字段名，用户能直接看出少了个 s。
        assert!(error.contains("exclude_dir"), "{error}");
        assert!(error.contains("exclude_dirs"), "{error}");
    }

    #[test]
    fn rejects_unknown_strategy_and_bad_duration() {
        let dir = TempDir::new().unwrap();
        let strategy = write(
            &dir,
            "bad-strategy.yml",
            "repositories:\n  - path: /tmp/app\n    strategy: later\n",
        );
        let error = load(&strategy).unwrap_err();
        assert!(error.contains("repositories[0].strategy"), "{error}");
        assert!(error.contains("later"), "{error}");

        let duration = write(
            &dir,
            "bad-delay.yml",
            "repositories:\n  - path: /tmp/app\n    delay_time: 10x\n",
        );
        let error = load(&duration).unwrap_err();
        assert!(error.contains("repositories[0].delay_time"), "{error}");
    }

    #[test]
    fn rejects_empty_or_missing_repository_list() {
        let dir = TempDir::new().unwrap();
        let empty = write(&dir, "empty.yml", "repositories: []\n");
        let error = load(&empty).unwrap_err();
        assert!(error.contains("empty"), "{error}");

        let missing = write(&dir, "missing.yml", "repos:\n  - path: /tmp/app\n");
        assert!(load(&missing).is_err());

        let blank_path = write(&dir, "blank.yml", "repositories:\n  - path: '  '\n");
        let error = load(&blank_path).unwrap_err();
        assert!(error.contains("must not be empty"), "{error}");
    }

    #[test]
    fn locates_the_first_known_filename() {
        let dir = TempDir::new().unwrap();
        assert_eq!(locate(None, dir.path()).unwrap(), None);

        write(&dir, "config.toml", "repositories = []\n");
        assert_eq!(
            locate(None, dir.path()).unwrap(),
            Some(dir.path().join("config.toml"))
        );

        // .yml 排在 .toml 之前：同时存在时以 .yml 为准。
        write(&dir, "config.yml", "repositories: []\n");
        assert_eq!(
            locate(None, dir.path()).unwrap(),
            Some(dir.path().join("config.yml"))
        );
    }

    #[test]
    fn explicit_path_must_exist() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("nope.yml");
        assert!(locate(Some(&missing), dir.path()).is_err());
    }

    #[test]
    fn unsupported_extension_is_reported() {
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "config.json", "{\"repositories\":[]}");
        let error = load(&path).unwrap_err();
        assert!(error.contains("unsupported extension"), "{error}");
    }

    #[test]
    fn defaults_block_backfills_missing_repo_fields() {
        let dir = TempDir::new().unwrap();
        let path = write(
            &dir,
            "config.yml",
            r#"
defaults:
  strategy: never
  delay_time: 5m
  exclude_dirs: [target]
  branch: main
  remote: origin
  commit_message: "default {repo}"
  include_patterns: ['\.rs$']
  exclude_patterns: ['/gen/']

repositories:
  - path: /tmp/app
  - path: /tmp/override
    strategy: immediate
    delay_time: 20s
    exclude_dirs: [build]
    commit_message: "mine {repo}"
"#,
        );
        let config = load(&path).unwrap();
        assert_eq!(config.repos.len(), 2);

        let inherited = &config.repos[0];
        assert_eq!(inherited.strategy, Strategy::Never);
        assert_eq!(inherited.delay, Duration::from_secs(300));
        assert_eq!(inherited.excludes, [".git", "target"]);
        assert_eq!(inherited.branch.as_deref(), Some("main"));
        assert_eq!(inherited.remote.as_deref(), Some("origin"));
        assert_eq!(inherited.commit_message, "default {repo}");
        assert_eq!(inherited.include_patterns, [r"\.rs$"]);
        assert_eq!(inherited.exclude_patterns, ["/gen/"]);

        // 第二个仓库覆盖了 strategy/delay/exclude/commit，其余仍继承默认。
        let over = &config.repos[1];
        assert_eq!(over.strategy, Strategy::Immediate);
        assert_eq!(over.delay, Duration::from_secs(20));
        assert_eq!(over.excludes, [".git", "build"]);
        assert_eq!(over.commit_message, "mine {repo}");
        assert_eq!(over.branch.as_deref(), Some("main"));
    }

    #[test]
    fn repo_exclude_dirs_replace_defaults_rather_than_merge() {
        let dir = TempDir::new().unwrap();
        let path = write(
            &dir,
            "config.yml",
            r#"
defaults:
  exclude_dirs: [target, node_modules]
repositories:
  - path: /tmp/app
    exclude_dirs: [dist]
"#,
        );
        let config = load(&path).unwrap();
        // 显式列出 [dist] 应替换默认，而不是和 [target, node_modules] 叠加。
        assert_eq!(config.repos[0].excludes, [".git", "dist"]);
    }

    #[test]
    fn parses_branch_remote_commit_and_patterns() {
        let dir = TempDir::new().unwrap();
        let path = write(
            &dir,
            "config.yml",
            r#"
repositories:
  - path: /tmp/app
    branch: release
    remote: upstream
    commit_message: "auto {repo} {date}"
    include_patterns: ['src/.*\.rs$', "README"]
    exclude_patterns: ['/tmp/app/.cache/']
"#,
        );
        let config = load(&path).unwrap();
        let repo = &config.repos[0];
        assert_eq!(repo.branch.as_deref(), Some("release"));
        assert_eq!(repo.remote.as_deref(), Some("upstream"));
        assert_eq!(repo.commit_message, "auto {repo} {date}");
        assert_eq!(repo.include_patterns, ["src/.*\\.rs$", "README"]);
        assert_eq!(repo.exclude_patterns, ["/tmp/app/.cache/"]);
    }
}
