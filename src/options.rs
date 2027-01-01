use chrono::{TimeZone, Utc};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

pub const COMMIT_MESSAGE: &str = "Stratic Auto-Sync";
pub const DEFAULT_EXCLUDES: [&str; 3] = [".git", "bin", "obj"];
pub const DEFAULT_DELAY: &str = "10m";

/// Silence required before an immediate sync, so one save is not split into many commits.
pub const QUIET_WINDOW: Duration = Duration::from_secs(2);
/// Minimum gap between two `never` reminders.
pub const REMINDER_THROTTLE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    Immediate,
    Delay,
    Never,
}

impl Strategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Strategy::Immediate => "immediate",
            Strategy::Delay => "delay",
            Strategy::Never => "never",
        }
    }

    /// 配置文件里的写法。大小写不敏感，和 CLI 的 `--strategy` 取值一致。
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "immediate" => Some(Strategy::Immediate),
            "delay" => Some(Strategy::Delay),
            "never" => Some(Strategy::Never),
            _ => None,
        }
    }
}

impl fmt::Display for Strategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Strategy {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Strategy::parse(text)
            .ok_or_else(|| format!("invalid strategy `{text}`: expected immediate | delay | never"))
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub path: PathBuf,
    pub strategy: Strategy,
    pub delay: Duration,
    pub excludes: Vec<String>,
    /// 推送目标分支；为空沿用 upstream / 当前分支。
    pub branch: Option<String>,
    /// 推送目标远端；为空沿用 upstream，否则推 `origin`。
    pub remote: Option<String>,
    /// 提交信息模板；支持 `{repo}`/`{date}`/`{time}`/`{iso}`/`{timestamp}`。
    pub commit_message: String,
    /// 白名单正则；非空时只监听匹配的相对路径。
    pub include_patterns: Vec<String>,
    /// 黑名单正则；匹配的相对路径排除。
    pub exclude_patterns: Vec<String>,
}

impl Options {
    /// Time the engine waits after the most recent change before syncing.
    pub fn trigger_window(&self) -> Duration {
        match self.strategy {
            Strategy::Immediate => QUIET_WINDOW,
            _ => self.delay,
        }
    }

    pub fn strategy_label(&self) -> String {
        match self.strategy {
            Strategy::Immediate => "immediate".to_string(),
            Strategy::Delay => format!("delay ({})", format_duration(self.delay)),
            Strategy::Never => "never".to_string(),
        }
    }

    /// 日志前缀与看板用的短名：仓库目录名；取不到就退回完整路径。
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.to_string_lossy().into_owned())
    }

    /// 把提交信息模板渲染成最终字符串：填入仓库名与时间变量。
    /// 变量：`{repo}` 目录名、`{date}` YYYY-MM-DD、`{time}` HH:MM:SS、
    /// `{iso}` 完整时间戳、`{timestamp}` Unix 秒。`secs` 通常传 `state::now()`。
    pub fn render_commit_message(&self, secs: u64) -> String {
        self.render_commit_message_for(secs, &self.name())
    }

    /// 同 [`render_commit_message`]，但由调用方显式给出 `{repo}` 的值
    /// （协议动作使用仓库配置名，而非目录名）。
    pub fn render_commit_message_for(&self, secs: u64, repo: &str) -> String {
        let dt = Utc.timestamp_opt(secs as i64, 0).single();
        let (date, time, iso) = match dt {
            Some(dt) => (
                dt.format("%Y-%m-%d").to_string(),
                dt.format("%H:%M:%S").to_string(),
                dt.format("%Y-%m-%dT%H:%M:%S").to_string(),
            ),
            None => (String::new(), String::new(), String::new()),
        };
        self.commit_message
            .replace("{repo}", repo)
            .replace("{date}", &date)
            .replace("{time}", &time)
            .replace("{iso}", &iso)
            .replace("{timestamp}", &secs.to_string())
    }
}

/// Parses `10m`, `30s`, `2h`, `500ms`, `1.5m`. A bare number means minutes.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("empty duration".to_string());
    }
    let split = trimmed
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(trimmed.len());
    let (number, unit) = trimmed.split_at(split);
    let amount: f64 = number
        .parse()
        .map_err(|_| format!("invalid duration '{text}'"))?;
    if !amount.is_finite() || amount < 0.0 {
        return Err(format!("invalid duration '{text}'"));
    }

    let factor = match unit.trim().to_ascii_lowercase().as_str() {
        "ms" => 0.001,
        "s" => 1.0,
        "" | "m" => 60.0,
        "h" => 3_600.0,
        "d" => 86_400.0,
        other => return Err(format!("unknown duration unit '{other}' in '{text}'")),
    };
    let seconds = amount * factor;
    if seconds > f64::from(u32::MAX) {
        return Err(format!("duration '{text}' is too long"));
    }
    Ok(Duration::from_secs_f64(seconds))
}

pub fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis == 0 {
        return "0s".to_string();
    }
    if millis < 1_000 {
        return format!("{millis}ms");
    }
    let secs = duration.as_secs();
    if secs >= 86_400 && secs % 86_400 == 0 {
        return format!("{}d", secs / 86_400);
    }
    if secs >= 3_600 && secs % 3_600 == 0 {
        return format!("{}h", secs / 3_600);
    }
    if secs >= 60 && secs % 60 == 0 {
        return format!("{}m", secs / 60);
    }
    format!("{secs}s")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("1.5m").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("15").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_duration("1d").unwrap(), Duration::from_secs(86400));
    }

    #[test]
    fn rejects_invalid_durations() {
        for bad in ["", "abc", "-1m", "10x", "1..5m", "NaN", "999999999999d"] {
            assert!(parse_duration(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(Duration::from_secs(600)), "10m");
        assert_eq!(format_duration(Duration::from_secs(90)), "90s");
        assert_eq!(format_duration(Duration::from_millis(500)), "500ms");
        assert_eq!(format_duration(Duration::from_secs(7200)), "2h");
    }

    #[test]
    fn immediate_uses_quiet_window() {
        let opts = Options {
            path: PathBuf::from("."),
            strategy: Strategy::Immediate,
            delay: Duration::from_secs(600),
            excludes: vec![],
            branch: None,
            remote: None,
            commit_message: COMMIT_MESSAGE.to_string(),
            include_patterns: vec![],
            exclude_patterns: vec![],
        };
        assert_eq!(opts.trigger_window(), QUIET_WINDOW);
    }

    #[test]
    fn renders_commit_message_variables() {
        let opts = Options {
            path: PathBuf::from("D:/src/my-repo"),
            strategy: Strategy::Delay,
            delay: Duration::from_secs(600),
            excludes: vec![],
            branch: None,
            remote: None,
            commit_message: "auto: {repo} {date} {time} {iso} {timestamp}".to_string(),
            include_patterns: vec![],
            exclude_patterns: vec![],
        };
        // 1700000000 = 2023-11-14T22:13:20Z
        let rendered = opts.render_commit_message(1_700_000_000);
        assert!(rendered.starts_with("auto: my-repo 2023-11-14 22:13:20"), "{rendered}");
        assert!(rendered.contains("2023-11-14T22:13:20"), "{rendered}");
        assert!(rendered.ends_with("1700000000"), "{rendered}");
    }
}
