//! 本地状态面板（TODO #4 的零依赖形态）。
//!
//! 不引入托盘 / GUI 框架：一个进程内 HTTP 服务 + 单页看板，把
//! `~/.stratic/state.json` 里已有的字段（策略、倒计时、待提交、上次同步结果）
//! 可视化出来。选择 HTTP 而不是原生窗口的理由：
//!
//! 1. 面板与 `stratic start` 解耦，引擎被强杀后看板仍能显示「未运行」；
//! 2. 不新增任何 crate，`std::net` 足够，windows-gnu 上不需要额外 C 工具链；
//! 3. 页面本身可被浏览器、手机（局域网另说）或后续 tray 复用同一份 JSON。
//!
//! 只监听 `127.0.0.1`：面板没有鉴权，暴露到 0.0.0.0 等于把仓库路径与提交信息
//! 公开到局域网。
//!
//! # 配色约定（改样式前必读）
//!
//! 这个页面同时支持浅色 / 深色 / 跟随系统三种模式，**所有颜色只能来自
//! `:root` 与 `html[data-resolved="dark"]` 里的 CSS 变量**。
//!
//! 一旦在组件里写死颜色，就会出现本项目反复踩过的「黑底黑字」：
//! 暗色下 `--panel` 是近黑色，而写死的 `color:#101620` 仍是深色，整块文字读不出来。
//! 反过来写死 `background:#fff` 配上主题文字色，则在暗色下变成白底白字。
//! 因此：
//!
//! * 文字色只允许 `var(--*)` / `currentColor` / `inherit`（有测试拦截字面色）；
//! * 内联 SVG 图标必须自带 `stroke="currentColor"`，否则 SVG 默认填充是黑色；
//! * 两套主题的 `--ink` 与 `--panel` 亮度必须反向（有对比度测试拦截）。

use crate::backup::BackupSummary;
use crate::options::parse_duration;
use crate::state::{is_running, now, repo_name, RepoState, State, StateStore};
use serde::Serialize;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// 默认端口取 7878，避开常见的 8000/8080 争论。
pub const DEFAULT_PORT: u16 = 7878;

/// 单次请求最多读 8 KiB 头部，防止异常客户端把内存吃满。
const MAX_HEADER_BYTES: usize = 8 * 1024;

/// 面板对外暴露的 JSON 结构。`state` 为 `null` 表示从未启动过。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    running: bool,
    now: u64,
    /// 距离下次同步的秒数；无倒计时（从未变动 / never 策略）时为 0。
    remaining_seconds: u64,
    /// `delay` 策略的总时长，前端用来画进度环。
    delay_seconds: u64,
    /// 心跳距今秒数，用来判断「运行中但卡住」。
    heartbeat_age_seconds: u64,
    state_path: String,
    state: Option<State>,
    /// 最近的一个倒计时。多仓库时环形进度只能表示一个截止时间，
    /// 由服务端挑出最近的那个，前端不用自己比较。
    next: Option<NextDeadline>,
    /// 最近一次 `stratic backup` 的摘要；从未备份过为 `null`。
    last_backup: Option<BackupSummary>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NextDeadline {
    name: String,
    repository: String,
    strategy: String,
    remaining_seconds: u64,
    delay_seconds: u64,
}

fn next_deadline(repos: &[RepoState]) -> Option<NextDeadline> {
    repos
        .iter()
        .filter(|repo| repo.next_sync_at > 0)
        .min_by_key(|repo| repo.next_sync_at)
        .map(|repo| NextDeadline {
            name: if repo.name.is_empty() {
                repo_name(&repo.path)
            } else {
                repo.name.clone()
            },
            repository: repo.path.clone(),
            strategy: repo.strategy.clone(),
            remaining_seconds: repo.next_sync_at.saturating_sub(now()),
            delay_seconds: parse_duration(&repo.delay)
                .map(|value| value.as_secs())
                .unwrap_or(0),
        })
}

fn snapshot(store: &StateStore, home: &Path) -> Snapshot {
    let state = store.load();
    let running = state.as_ref().map(is_running).unwrap_or(false);
    let next = state
        .as_ref()
        .and_then(|value| next_deadline(&value.repositories));
    // 没有仓库级倒计时时（旧状态文件 / never 策略）退回顶层字段，
    // 保证 0.4.0 写出的状态文件仍然解释得一样。
    let delay_seconds = match &next {
        Some(next) => next.delay_seconds,
        None => state
            .as_ref()
            .and_then(|value| parse_duration(&value.delay).ok())
            .map(|value| value.as_secs())
            .unwrap_or(0),
    };
    let remaining_seconds = match &next {
        Some(next) => next.remaining_seconds,
        None => state
            .as_ref()
            .map(|value| value.next_sync_at.saturating_sub(now()))
            .unwrap_or(0),
    };
    let heartbeat_age_seconds = state
        .as_ref()
        .map(|value| now().saturating_sub(value.heartbeat_at))
        .unwrap_or(0);
    Snapshot {
        running,
        now: now(),
        remaining_seconds,
        delay_seconds,
        heartbeat_age_seconds,
        state_path: store.path().display().to_string().replace('\\', "/"),
        state,
        next,
        last_backup: BackupSummary::load(home),
    }
}

/// 一个已绑定端口的看板服务。`stop()` 之后端口释放。
pub struct UiServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl UiServer {
    /// 绑定 `127.0.0.1:port`（`port = 0` 时由系统分配，测试用）。
    pub fn start(home: impl Into<PathBuf>, port: u16) -> Result<Self, String> {
        let home = home.into();
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|error| format!("cannot bind 127.0.0.1:{port}: {error}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("cannot configure listener: {error}"))?;
        let addr = listener
            .local_addr()
            .map_err(|error| format!("cannot read listener address: {error}"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // Windows：accept 出来的 socket 会继承监听 socket 的非阻塞属性，
                        // 不显式改回阻塞，读请求头时会随机拿到 WouldBlock 而丢连接。
                        let _ = stream.set_nonblocking(false);
                        let home = home.clone();
                        // 一连接一线程：并发请求互不阻塞，也避免 keep-alive 状态机。
                        thread::spawn(move || handle_connection(stream, &home));
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(100)),
                }
            }
        });

        Ok(Self {
            addr,
            stop,
            handle: Some(handle),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(mut stream: TcpStream, home: &Path) {
    let Some(request_line) = read_request_line(&mut stream) else {
        return;
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");

    if method != "GET" {
        write_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            format!("method {method} is not allowed\n").as_bytes(),
        );
        return;
    }

    let store = StateStore::new(home);
    match path {
        "/" | "/index.html" => write_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            INDEX_HTML.as_bytes(),
        ),
        "/api/state" => {
            let body =
                serde_json::to_vec(&snapshot(&store, home)).unwrap_or_else(|_| b"{}".to_vec());
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                &body,
            );
        }
        "/healthz" => write_response(&mut stream, "200 OK", "text/plain; charset=utf-8", b"ok\n"),
        _ => {
            let body = format!("not found: {path}\n");
            write_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                body.as_bytes(),
            );
        }
    }
}

fn read_request_line(stream: &mut TcpStream) -> Option<String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n")
                    || buffer.len() >= MAX_HEADER_BYTES
                {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if buffer.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&buffer);
    text.lines().next().map(|line| line.trim().to_string())
}

fn write_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

/// 阻塞式入口：`stratic ui` 用它。Ctrl+C 退出。
pub fn serve(home: PathBuf, port: u16, open_browser: bool) -> Result<(), String> {
    let state_path = StateStore::new(&home).path().display().to_string();
    let server = UiServer::start(home, port)?;
    let url = server.url();
    println!("[stratic] ui       {url}");
    println!("[stratic] state    {state_path}");
    println!("[stratic] hint     Ctrl+C to stop");
    if open_browser {
        open_in_browser(&url);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_signal = Arc::clone(&stop);
    if let Err(error) = ctrlc::set_handler(move || stop_signal.store(true, Ordering::Relaxed)) {
        eprintln!("warning: could not install Ctrl+C handler: {error}");
    }
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(120));
    }
    server.stop();
    println!("[stratic] ui stopped");
    Ok(())
}

fn open_in_browser(url: &str) {
    #[cfg(target_os = "windows")]
    let (program, args): (&str, Vec<&str>) = ("cmd", vec!["/C", "start", "", url]);
    #[cfg(target_os = "macos")]
    let (program, args): (&str, Vec<&str>) = ("open", vec![url]);
    #[cfg(all(unix, not(target_os = "macos")))]
    let (program, args): (&str, Vec<&str>) = ("xdg-open", vec![url]);

    match std::process::Command::new(program).args(args).spawn() {
        Ok(_) => println!("[stratic] opened   default browser"),
        Err(error) => eprintln!("[stratic] warning: cannot open browser: {error}"),
    }
}

const INDEX_HTML: &str = r##"<!doctype html>
<html lang="zh-CN" data-theme="auto" data-resolved="light">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Stratic · 同步状态</title>
<script>
/* 主题必须在首帧之前定下来，否则深色用户会看到一次白闪。
   data-resolved 是 CSS 唯一的着色依据：auto 时由 matchMedia 折算成 light / dark。
   ?theme=light|dark 优先于本地存储，方便分享链接与截图，但不写回存储。 */
(function () {
  var root = document.documentElement;
  var media = window.matchMedia('(prefers-color-scheme: dark)');
  var choice = 'auto';
  try {
    var fromUrl = new URLSearchParams(window.location.search).get('theme');
    choice = fromUrl || localStorage.getItem('stratic-theme') || 'auto';
  } catch (error) { /* 隐私模式下 localStorage 会抛异常，退回 auto */ }
  if (choice !== 'light' && choice !== 'dark') { choice = 'auto'; }

  function resolve() {
    root.setAttribute('data-theme', choice);
    root.setAttribute('data-resolved', choice === 'auto' ? (media.matches ? 'dark' : 'light') : choice);
  }

  resolve();
  window.__theme = {
    get: function () { return choice; },
    set: function (next) {
      choice = (next === 'light' || next === 'dark') ? next : 'auto';
      try { localStorage.setItem('stratic-theme', choice); } catch (error) {}
      resolve();
    }
  };
  /* 只有 auto 模式跟随系统切换；显式选择过就不再被系统改写。 */
  if (media.addEventListener) {
    media.addEventListener('change', function () { if (choice === 'auto') { resolve(); } });
  }
})();
</script>
<style>
  /* ── 唯一的颜色来源 ────────────────────────────────────────────────
     组件里禁止出现字面颜色。深色主题下 --panel 接近纯黑，
     此时写死 color:#101620 就是「黑底黑字」；写死 background:#fff 则是白底白字。
     改配色只改下面两个块。 */
  :root{
    color-scheme: light;
    --bg:#f1f4f8;
    --panel:#ffffff;
    --panel-soft:#f6f8fb;
    /* 比 --bg 更深的「凹槽」：分段控件轨道用它，选中块用 --panel 才形成凸起。
       若轨道用 --panel-soft、选中用 --panel，深色主题下两者亮度会反过来。 */
    --sunken:#e8ecf2;
    --ink:#101620;
    --ink-soft:#39424f;
    --muted:#5f6a76;
    --line:#e2e7ee;
    --line-strong:#ccd4de;
    --accent:#2563eb;
    --ok:#15803d;
    --warn:#b45309;
    --bad:#c9252d;
    --track:#e3e9f1;
    --shadow:0 1px 2px rgba(16,24,40,.05),0 10px 28px -18px rgba(16,24,40,.3);
  }
  html[data-resolved="dark"]{
    color-scheme: dark;
    --bg:#0a0e14;
    --panel:#131a23;
    --panel-soft:#18202b;
    --sunken:#06090d;
    --ink:#e9eef6;
    --ink-soft:#c9d2de;
    --muted:#96a2b1;
    --line:#26303c;
    --line-strong:#374250;
    --accent:#74b0ff;
    --ok:#4ade80;
    --warn:#fbbf24;
    --bad:#ff7b72;
    --track:#26303c;
    --shadow:0 1px 2px rgba(0,0,0,.55),0 14px 34px -20px rgba(0,0,0,.9);
  }
  *{box-sizing:border-box}
  /* 表单控件不吃 UA 默认色（buttontext 会随系统主题反相，是暗色下最难查的一类黑字）。 */
  button{font:inherit; color:inherit; background:none; border:0; padding:0; cursor:pointer; -webkit-appearance:none; appearance:none}
  html{min-height:100%}
  body{
    margin:0; min-height:100vh; background:var(--bg); color:var(--ink);
    font:14px/1.55 ui-sans-serif,-apple-system,"Segoe UI","PingFang SC","Microsoft YaHei",sans-serif;
    display:flex; justify-content:center; padding:28px 20px;
    -webkit-text-size-adjust:100%;
  }
  .shell{width:min(880px,100%); min-width:0; margin:auto; display:flex; flex-direction:column; gap:16px}
  /* 图标精灵：不能 display:none，否则部分浏览器不渲染 <use> 的引用。 */
  .sprite{position:absolute; width:0; height:0; overflow:hidden}
  /* 图标颜色一律 currentColor，跟随所在文字；fill:none 由 TDesign stroke 图标自身保证。 */
  .ico{width:1em; height:1em; flex:0 0 auto; display:block; color:inherit; fill:none}
  header{display:flex; align-items:center; gap:10px 14px; flex-wrap:wrap}
  .brand{display:flex; align-items:center; gap:9px; min-width:0}
  .logo{
    display:grid; place-items:center; width:28px; height:28px; border-radius:9px; font-size:17px;
    border:1px solid var(--line); background:var(--panel-soft); color:var(--accent);
  }
  .brand h1{font-size:18px; margin:0; letter-spacing:-.01em; color:var(--ink)}
  .dot{width:8px; height:8px; border-radius:50%; background:var(--muted); box-shadow:0 0 0 4px var(--line)}
  body[data-running="on"] .dot{background:var(--ok); box-shadow:0 0 0 4px color-mix(in srgb,var(--ok) 22%,var(--panel))}
  .pill{
    font-size:12px; padding:3px 10px; border-radius:999px;
    border:1px solid var(--line); color:var(--muted); background:var(--panel);
    white-space:nowrap;
  }
  body[data-running="on"] .pill{color:var(--ok); border-color:var(--ok)}
  .tools{display:flex; align-items:center; gap:10px; margin-left:auto; min-width:0; flex:1 1 auto; justify-content:flex-end}
  /* 主题切换：用 aria-pressed 表示选中，避免额外的状态类。
     轨道 --sunken 比 --bg 更深，选中块 --panel 更亮，两个主题都成立。 */
  .seg{display:inline-flex; gap:2px; padding:3px; border:1px solid var(--line); border-radius:10px; background:var(--sunken); flex:0 0 auto}
  .seg button{
    width:28px; height:24px; display:grid; place-items:center; border-radius:7px; font-size:15px;
    color:var(--muted); background:transparent; border:1px solid transparent;
    transition:color .15s, background .15s, border-color .15s;
  }
  .seg button:hover{color:var(--ink)}
  .seg button[aria-pressed="true"]{color:var(--ink); background:var(--panel); border-color:var(--line-strong)}
  .seg button:focus-visible{outline:2px solid var(--accent); outline-offset:2px}
  /* 仓库路径可能很长：允许收缩并省略号截断，否则 nowrap 的 max-content 会把整页撑宽。 */
  .repo{font-size:12px; color:var(--muted); flex:1 1 12ch; min-width:0; max-width:44ch; text-align:right; overflow:hidden; text-overflow:ellipsis; white-space:nowrap}
  @media (max-width:560px){
    body{padding:18px 14px}
    .tools{flex-basis:100%; order:3}
    .repo{text-align:left; max-width:none; flex:1 1 auto}
  }
  .hero{display:grid; grid-template-columns:190px 1fr; gap:14px; align-items:stretch}
  @media (max-width:640px){ .hero{grid-template-columns:1fr} }
  .ring{background:var(--panel); border:1px solid var(--line); border-radius:18px; box-shadow:var(--shadow); display:grid; place-items:center; padding:14px; min-width:0}
  .ring svg{width:158px; height:158px; transform:rotate(-90deg); fill:none}
  .ring circle{fill:none; stroke-width:8; stroke-linecap:round}
  .track{stroke:var(--track)}
  .bar{stroke:var(--accent); transition:stroke-dashoffset .28s linear, stroke .3s}
  .ring-wrap{position:relative; display:grid; place-items:center}
  .ring .label{position:absolute; display:flex; flex-direction:column; align-items:center; gap:2px; text-align:center; color:var(--ink)}
  .count{display:block; font-size:26px; font-weight:650; letter-spacing:-.02em; font-variant-numeric:tabular-nums; line-height:1.1; color:var(--ink)}
  /* small 与 .count 是兄弟节点，选择器不能写成 `.count small`（子代），否则整行挤在一起。 */
  .ring .label small{display:block; font-size:11px; font-weight:500; color:var(--muted); letter-spacing:0; line-height:1.2}
  .grid{display:grid; grid-template-columns:repeat(2,minmax(0,1fr)); gap:12px}
  /* 手机宽度下两列会挤成豆腐块，改成单列。必须写在 `.grid` 之后才生效。 */
  @media (max-width:520px){ .grid{grid-template-columns:1fr} }
  .card{background:var(--panel); border:1px solid var(--line); border-radius:14px; padding:11px 13px; box-shadow:var(--shadow); min-width:0}
  .card .k{display:flex; align-items:center; gap:6px; font-size:11px; color:var(--muted); letter-spacing:.04em; text-transform:uppercase}
  .card .k .ico{font-size:14px}
  .card strong{display:block; font-size:15px; font-weight:600; margin-top:3px; color:var(--ink); overflow:hidden; text-overflow:ellipsis; white-space:nowrap}
  .card em{display:block; font-style:normal; font-size:12px; color:var(--muted); margin-top:1px; overflow:hidden; text-overflow:ellipsis; white-space:nowrap}
  .card strong.ok{color:var(--ok)}
  .card strong.warn{color:var(--warn)}
  .card strong.bad{color:var(--bad)}
  .flow{display:flex; gap:8px; flex-wrap:wrap; background:var(--panel); border:1px solid var(--line); border-radius:14px; padding:11px 13px; box-shadow:var(--shadow)}
  .step{
    display:flex; align-items:center; gap:7px; font-size:12px; color:var(--muted);
    padding:4px 11px; border-radius:999px; border:1px dashed var(--line-strong); background:var(--panel-soft);
  }
  .step .ico{font-size:15px}
  /* 选中态：背景由 --accent 与 --panel 混合，永远落在面板色上，
     不能混 transparent —— 那会透出页底，暗色下变成一块更黑的底。 */
  .step.on{color:var(--ink); border-style:solid; border-color:var(--accent); background:color-mix(in srgb,var(--accent) 12%,var(--panel))}
  .step.on .ico{color:var(--accent)}
  /* 备份摘要：一行式，和上面两张面板区分开。 */
  .strip{display:flex; align-items:center; gap:8px 14px; flex-wrap:wrap; background:var(--panel); border:1px solid var(--line); border-radius:14px; padding:10px 13px; box-shadow:var(--shadow)}
  .strip .k{display:flex; align-items:center; gap:6px; font-size:11px; color:var(--muted); letter-spacing:.04em; text-transform:uppercase}
  .strip .k .ico{font-size:13px}
  .strip strong{font-size:13px; font-weight:600; color:var(--ink)}
  .strip .meta{font-size:11px; color:var(--muted); min-width:0; overflow:hidden; text-overflow:ellipsis; white-space:nowrap}
  .strip .ok{color:var(--ok)} .strip .warn{color:var(--warn)} .strip .bad{color:var(--bad)}
  /* 多仓库列表：单个仓库时不渲染（页面与 0.4.0 完全一致）。
     `[hidden]` 的 display:none 来自 UA 样式表，会被下面的 display:flex 覆盖，
     所以必须显式写一条；否则单仓时留下一个只有标题的空框。 */
  .repos{background:var(--panel); border:1px solid var(--line); border-radius:14px; padding:10px 13px; box-shadow:var(--shadow); display:flex; flex-direction:column; min-width:0}
  .repos[hidden]{display:none}
  .repos-head{display:flex; align-items:center; gap:7px; font-size:11px; color:var(--muted); letter-spacing:.04em; text-transform:uppercase}
  .repos-head .ico{font-size:13px}
  .repos-head .meta{margin-left:auto; font-size:11px; color:var(--muted); letter-spacing:0; text-transform:none}
  .repo-row{display:flex; align-items:center; gap:10px; padding:7px 0; border-top:1px solid var(--line); min-width:0}
  .repo-row:first-child{border-top:0; padding-top:6px}
  .rdot{width:7px; height:7px; border-radius:50%; background:var(--muted); flex:0 0 auto}
  .rdot[data-phase="syncing"]{background:var(--accent)}
  .rdot[data-phase="countdown"]{background:var(--warn)}
  .rdot[data-phase="watching"]{background:var(--ok)}
  .rdot[data-phase="reminded"]{background:var(--warn)}
  .rdot[data-phase="stopped"]{background:var(--bad)}
  .rmain{display:flex; flex-direction:column; gap:1px; min-width:0; flex:1 1 auto}
  .rmain strong{font-size:13px; font-weight:600; color:var(--ink); overflow:hidden; text-overflow:ellipsis; white-space:nowrap}
  .rmain em{font-style:normal; color:var(--muted); overflow:hidden; text-overflow:ellipsis; white-space:nowrap; max-width:100%}
  .rside{display:flex; flex-direction:column; align-items:flex-end; gap:2px; flex:0 0 auto; max-width:45%; min-width:0}
  .rside .pill{font-size:11px; padding:1px 8px; max-width:100%; overflow:hidden; text-overflow:ellipsis}
  .rside .rmeta{font-size:11px; color:var(--muted); white-space:nowrap; overflow:hidden; text-overflow:ellipsis; max-width:100%}
  footer{display:flex; justify-content:space-between; gap:10px; font-size:11px; color:var(--muted); flex-wrap:wrap}
  .path{display:flex; align-items:center; gap:6px; min-width:0; color:var(--muted)}
  .path .ico{font-size:12px}
  .mono{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace; font-size:11px; overflow:hidden; text-overflow:ellipsis; white-space:nowrap; max-width:56ch}
  .offline{color:var(--bad)}
</style>
</head>
<body data-running="off">
<!-- 图标内联自 tdesign-icons-svg 0.4.8（MIT，Copyright (c) 2021-present TDesign）。
     处理过两处：view-box 属性名笔误修正为 viewBox；去掉无定义的 clip-path 与透明占位路径。
     所有 path 显式 stroke="currentColor"，漏掉就会退回 SVG 默认的黑色填充。 -->
<svg class="sprite" aria-hidden="true" focusable="false" xmlns="http://www.w3.org/2000/svg">
  <symbol id="i-sync" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M21.448 13C20.9483 17.7767 16.909 21.5 12 21.5C8.18227 21.5 4.89052 19.248 3.38065 16M2.5 20.5V15.5H5.5M2.55176 11C3.05145 6.22334 7.09079 2.5 11.9998 2.5C15.8175 2.5 19.1092 4.75197 20.6191 8M21.4998 3.5V8.5H18.4998"/></symbol>
  <symbol id="i-watch" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M11.9997 4C6.86881 4 2.52275 7.36017 1.04199 12C2.52275 16.6398 6.86881 20 11.9997 20C17.1306 20 21.4766 16.6398 22.9574 12C21.4766 7.36017 17.1306 4 11.9997 4Z"/><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M16 12C16 14.2091 14.2091 16 12 16C9.79086 16 8 14.2091 8 12C8 9.79086 9.79086 8 12 8C14.2091 8 16 9.79086 16 12Z"/></symbol>
  <symbol id="i-clock" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M2 12C2 6.47715 6.47715 2 12 2C17.5228 2 22 6.47715 22 12C22 17.5228 17.5228 22 12 22C6.47715 22 2 17.5228 2 12Z"/><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M12 6.5L12 12L15 15"/></symbol>
  <symbol id="i-commit" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M8 12H2M8 12C8 14.2091 9.79086 16 12 16C14.2091 16 16 14.2091 16 12M8 12C8 9.79086 9.79086 8 12 8C14.2091 8 16 9.79086 16 12M16 12H22"/></symbol>
  <symbol id="i-push" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M4 17.4003C2.21916 16.4899 1 14.6373 1 12.5C1 9.79943 2.94636 7.55346 5.51282 7.08835C5.72518 3.69029 8.54842 1 12 1C15.4516 1 18.2748 3.69029 18.4872 7.08835C21.0536 7.55346 23 9.79943 23 12.5C23 14.6373 21.7808 16.4899 20 17.4003"/><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M8 15L12 11L16 15M12 22V12.25"/></symbol>
  <symbol id="i-branch" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M5.5 15V9M18.5 8.5V9.5C18.5 11.1569 17.1569 12.5 15.5 12.5H8.5C6.84315 12.5 5.5 13.8431 5.5 15.5M18.5 8.5C17.1193 8.5 16 7.38071 16 6C16 4.61929 17.1193 3.5 18.5 3.5C19.8807 3.5 21 4.61929 21 6C21 7.38071 19.8807 8.5 18.5 8.5ZM5.5 15.5C6.88071 15.5 8 16.6193 8 18C8 19.3807 6.88071 20.5 5.5 20.5C4.11929 20.5 3 19.3807 3 18C3 16.6193 4.11929 15.5 5.5 15.5ZM8 6C8 4.61929 6.88071 3.5 5.5 3.5C4.11929 3.5 3 4.61929 3 6C3 7.38071 4.11929 8.5 5.5 8.5C6.88071 8.5 8 7.38071 8 6Z"/></symbol>
  <symbol id="i-check" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M2 12C2 6.47715 6.47715 2 12 2C17.5228 2 22 6.47715 22 12C22 17.5228 17.5228 22 12 22C6.47715 22 2 17.5228 2 12Z"/><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M16.5 9L10.5 15L7.5 12"/></symbol>
  <symbol id="i-heart" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M4.19633 12.1965C2.15461 10.1548 2.15461 6.84451 4.19634 4.80278C6.23806 2.76105 9.54836 2.76105 11.5901 4.80278L12.0008 5.21354L12.4108 4.80429C14.4525 2.76256 17.7628 2.76256 19.8046 4.80429C21.8463 6.84602 21.8463 10.1563 19.8046 12.198L12 20.0011L4.19633 12.1965Z"/></symbol>
  <symbol id="i-folder" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M2 3.5H9L11 6H22V20H2V3.5Z"/></symbol>
  <symbol id="i-sun" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" d="M17 12C17 14.7614 14.7614 17 12 17C9.23858 17 7 14.7614 7 12C7 9.23858 9.23858 7 12 7C14.7614 7 17 9.23858 17 12Z"/><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M12 21V22M12 2V3M3 12H2M22 12H21M5.63603 18.3635L4.92892 19.0706M19.0711 4.92848L18.364 5.63559M5.63601 5.63563L4.9289 4.92852M19.071 19.0707L18.3639 18.3636"/></symbol>
  <symbol id="i-moon" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" d="M20.5387 14.8522C20.0408 14.9492 19.5263 15 19 15C14.5817 15 11 11.4183 11 7C11 5.54296 11.3194 4.17663 12 3C7.02944 3 3 7.02944 3 12C3 16.9706 7.02944 21 12 21C15.9737 21 19.3459 18.4248 20.5387 14.8522Z"/></symbol>
  <symbol id="i-auto" viewBox="0 0 24 24" fill="none"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" d="M12 17V21M8 21H16M2 4H22V17H2V4Z"/></symbol>
</svg>

<main class="shell">
  <header>
    <div class="brand">
      <span class="logo"><svg class="ico" aria-hidden="true"><use href="#i-sync"></use></svg></span>
      <h1>Stratic</h1>
      <span class="dot" aria-hidden="true"></span>
      <span class="pill" id="status">连接中</span>
    </div>
    <div class="tools">
      <div class="seg" role="group" aria-label="配色方案">
        <button type="button" data-theme-set="auto" title="跟随系统" aria-label="跟随系统配色" aria-pressed="true">
          <svg class="ico" aria-hidden="true"><use href="#i-auto"></use></svg>
        </button>
        <button type="button" data-theme-set="light" title="浅色" aria-label="浅色主题" aria-pressed="false">
          <svg class="ico" aria-hidden="true"><use href="#i-sun"></use></svg>
        </button>
        <button type="button" data-theme-set="dark" title="深色" aria-label="深色主题" aria-pressed="false">
          <svg class="ico" aria-hidden="true"><use href="#i-moon"></use></svg>
        </button>
      </div>
      <div class="repo mono" id="repo">-</div>
    </div>
  </header>

  <section class="hero">
    <div class="ring">
      <div class="ring-wrap">
        <svg viewBox="0 0 120 120" aria-hidden="true">
          <circle class="track" cx="60" cy="60" r="52"></circle>
          <circle class="bar" id="bar" cx="60" cy="60" r="52"
                  stroke-dasharray="326.7" stroke-dashoffset="326.7"></circle>
        </svg>
        <div class="label"><small id="countRepo"></small><span class="count" id="count">--:--</span><small id="countLabel">倒计时</small></div>
      </div>
    </div>
    <div class="grid">
      <div class="card">
        <span class="k"><svg class="ico" aria-hidden="true"><use href="#i-branch"></use></svg>策略</span>
        <strong id="strategy">-</strong><em id="excluded"></em>
      </div>
      <div class="card">
        <span class="k"><svg class="ico" aria-hidden="true"><use href="#i-commit"></use></svg>待提交</span>
        <strong id="pending">-</strong><em id="events"></em>
      </div>
      <div class="card">
        <span class="k"><svg class="ico" aria-hidden="true"><use href="#i-check"></use></svg>上次同步</span>
        <strong id="lastResult">-</strong><em id="lastMessage"></em>
      </div>
      <div class="card">
        <span class="k"><svg class="ico" aria-hidden="true"><use href="#i-heart"></use></svg>心跳</span>
        <strong id="heartbeat">-</strong><em id="pid"></em>
      </div>
    </div>
  </section>

  <section class="repos" id="repoList" hidden>
    <div class="repos-head">
      <svg class="ico" aria-hidden="true"><use href="#i-folder"></use></svg>仓库
      <span class="meta" id="repoCount"></span>
    </div>
    <div id="repoRows"></div>
  </section>

  <section class="flow">
    <div class="step" data-step="watching"><svg class="ico" aria-hidden="true"><use href="#i-watch"></use></svg>监听变动</div>
    <div class="step" data-step="countdown"><svg class="ico" aria-hidden="true"><use href="#i-clock"></use></svg>倒计时</div>
    <div class="step" data-step="syncing"><svg class="ico" aria-hidden="true"><use href="#i-commit"></use></svg>提交</div>
    <div class="step" data-step="syncing"><svg class="ico" aria-hidden="true"><use href="#i-push"></use></svg>推送</div>
  </section>

  <section class="strip" id="backupStrip">
    <span class="k"><svg class="ico" aria-hidden="true"><use href="#i-push"></use></svg>上次备份</span>
    <strong id="bkCounts">尚无记录</strong>
    <span class="meta" id="bkMeta">运行 stratic backup 后显示</span>
  </section>

  <footer>
    <span class="path">
      <svg class="ico" aria-hidden="true"><use href="#i-folder"></use></svg>
      <span class="mono" id="statePath">-</span>
    </span>
    <span id="updated">等待数据…</span>
  </footer>
</main>
<script>
const el = (id) => document.getElementById(id);
const CIRC = 326.7;
let deadline = 0, delaySeconds = 0, last = 0;

function pad(n){ return String(n).padStart(2, '0'); }
function fmt(sec){
  sec = Math.max(0, Math.round(sec));
  const h = Math.floor(sec / 3600), m = Math.floor((sec % 3600) / 60), s = sec % 60;
  return h > 0 ? h + ':' + pad(m) + ':' + pad(s) : pad(m) + ':' + pad(s);
}
const LABEL = { starting: '启动中', watching: '监听中', countdown: '倒计时', syncing: '同步中', reminded: '已提醒', stopped: '已停止' };

/* 主题按钮：只改 aria-pressed，实际着色全部交给 CSS 变量。 */
const themeButtons = Array.prototype.slice.call(document.querySelectorAll('[data-theme-set]'));
function paintThemeButtons(){
  const current = window.__theme ? window.__theme.get() : 'auto';
  themeButtons.forEach(function (node) {
    node.setAttribute('aria-pressed', node.dataset.themeSet === current ? 'true' : 'false');
  });
}
themeButtons.forEach(function (node) {
  node.addEventListener('click', function () {
    if (window.__theme) { window.__theme.set(node.dataset.themeSet); }
    paintThemeButtons();
  });
});
paintThemeButtons();

function ago(ts){
  const sec = Math.max(0, Math.floor(Date.now() / 1000) - ts);
  if (sec < 60) return sec + 's 前';
  if (sec < 3600) return Math.floor(sec / 60) + 'm 前';
  if (sec < 86400) return Math.floor(sec / 3600) + 'h 前';
  return Math.floor(sec / 86400) + 'd 前';
}
function humanSize(bytes){
  const units = ['B', 'KB', 'MB', 'GB'];
  let value = bytes || 0, index = 0;
  while (value >= 1024 && index < units.length - 1) { value /= 1024; index++; }
  return (index === 0 ? value : value.toFixed(1)) + ' ' + units[index];
}
function paintBackup(bk){
  const counts = el('bkCounts');
  if (!bk) {
    counts.textContent = '尚无记录';
    counts.className = '';
    el('bkMeta').textContent = '运行 stratic backup 后显示';
    el('bkMeta').title = '';
    return;
  }
  const parts = [bk.uploaded + ' 上传', bk.skipped + ' 跳过'];
  if (bk.failed) parts.push(bk.failed + ' 失败');
  counts.textContent = parts.join(' · ');
  counts.className = bk.failed ? 'bad' : (bk.uploaded ? 'ok' : '');
  const bits = [ago(bk.finishedAt), bk.remote, humanSize(bk.bytes)];
  if (bk.resumed) bits.push(bk.resumed + ' 命中续传');
  if (bk.durationSecs >= 1) bits.push('耗时 ' + bk.durationSecs + 's');
  el('bkMeta').textContent = bits.join(' · ');
  el('bkMeta').title = bk.local + ' → ' + bk.remote;
}

function paintCountdown(){
  const nowSec = Math.floor(Date.now() / 1000);
  if (!deadline) {
    el('count').textContent = '--:--';
    el('countLabel').textContent = '无倒计时';
    el('bar').style.strokeDashoffset = CIRC;
    return;
  }
  const left = Math.max(0, deadline - nowSec);
  el('count').textContent = fmt(left);
  el('countLabel').textContent = left > 0 ? '后自动提交' : '即将同步';
  const total = delaySeconds || Math.max(left, 1);
  const progress = Math.min(1, Math.max(0, 1 - left / total));
  el('bar').style.strokeDashoffset = CIRC * (1 - progress);
}

/* 多仓库列表。行内容全部用 textContent 写入：路径来自文件系统，
   拼进 innerHTML 会把 & 或 < 当成标记。 */
function repoSummary(repo, nowSec){
  const bits = [];
  if (repo.nextSyncAt) {
    bits.push('还有 ' + fmt(repo.nextSyncAt - nowSec));
  } else {
    bits.push(LABEL[repo.state] || repo.state || '-');
  }
  bits.push((repo.pendingChanges || 0) + ' 待提交');
  return bits.join(' · ');
}

function paintRepos(state){
  const list = state && state.repositories ? state.repositories : [];
  const box = el('repoList');
  if (list.length < 2) {
    box.hidden = true;
    el('repoRows').textContent = '';
    return;
  }
  box.hidden = false;
  el('repoCount').textContent = list.length + ' 个 · 各自独立配置';
  const rows = el('repoRows');
  rows.textContent = '';
  const nowSec = Math.floor(Date.now() / 1000);
  list.forEach(function (repo) {
    const row = document.createElement('div');
    row.className = 'repo-row';

    const dot = document.createElement('span');
    dot.className = 'rdot';
    dot.dataset.phase = repo.state || '';

    const main = document.createElement('div');
    main.className = 'rmain';
    const name = document.createElement('strong');
    name.textContent = repo.name || repo.path || '-';
    const path = document.createElement('em');
    path.className = 'mono';
    path.textContent = repo.path || '';
    path.title = repo.path || '';
    main.appendChild(name);
    main.appendChild(path);

    const side = document.createElement('div');
    side.className = 'rside';
    const strategy = document.createElement('span');
    strategy.className = 'pill';
    strategy.textContent = repo.strategy === 'delay' ? 'delay · ' + repo.delay : (repo.strategy || '-');
    const meta = document.createElement('span');
    meta.className = 'rmeta';
    meta.textContent = repoSummary(repo, nowSec);
    side.appendChild(strategy);
    side.appendChild(meta);

    row.appendChild(dot);
    row.appendChild(main);
    row.appendChild(side);
    rows.appendChild(row);
  });
}

function render(data){
  const st = data.state || {};
  const repos = st.repositories || [];
  document.body.dataset.running = data.running ? 'on' : 'off';
  el('status').textContent = data.running ? (LABEL[st.state] || st.state || '运行中') : '未运行';
  el('repo').textContent = st.repository || '（尚无状态文件）';
  el('repo').title = repos.length > 1 ? repos.map(function (repo) { return repo.path; }).join('\n') : (st.repository || '');

  const strategy = st.strategy === 'delay'
    ? 'delay · ' + st.delay
    : (st.strategy === 'mixed' ? '每仓独立' : (st.strategy || '-'));
  el('strategy').textContent = strategy;
  el('excluded').textContent = st.excluded && st.excluded.length ? '排除 ' + st.excluded.join(' / ') : '';
  el('pending').textContent = (st.pendingChanges || 0) + ' 个文件';
  el('events').textContent = (st.eventsSeen || 0) + ' 次变动';

  const result = (st.lastSyncResult || '').toUpperCase();
  el('lastResult').textContent = result || '-';
  /* 用 class 而不是内联 style：颜色只能来自主题变量，暗色下才不会失配。 */
  el('lastResult').className = result === 'OK' ? 'ok' : (result === 'FAILED' || result === 'PARTIAL' ? 'warn' : '');
  el('lastMessage').textContent = st.lastSyncMessage || '';
  el('lastMessage').title = st.lastSyncMessage || '';

  el('heartbeat').textContent = data.running ? data.heartbeatAgeSeconds + 's 前' : '已停止';
  el('pid').textContent = st.pid ? 'PID ' + st.pid : '';

  /* 多仓时环形只能表示最近的一个截止时间，仓库名写在数字上方。 */
  const next = data.next || null;
  el('countRepo').textContent = next && repos.length > 1 ? next.name : '';
  deadline = next ? Math.floor(Date.now() / 1000) + next.remainingSeconds : (st.nextSyncAt || 0);
  delaySeconds = next ? next.delaySeconds : (data.delaySeconds || 0);
  paintCountdown();
  paintRepos(st);

  const steps = document.querySelectorAll('.step');
  steps.forEach((node) => {
    const key = node.dataset.step;
    node.classList.toggle('on', st.state === key || (key === 'watching' && st.state === 'starting'));
  });

  paintBackup(data.lastBackup);

  el('statePath').textContent = data.statePath || '';
  el('statePath').title = data.statePath || '';
  el('updated').textContent = '更新于 ' + new Date().toLocaleTimeString();
  el('updated').classList.remove('offline');
}

async function poll(){
  try {
    const response = await fetch('/api/state', { cache: 'no-store' });
    if (!response.ok) throw new Error('HTTP ' + response.status);
    last = Date.now();
    render(await response.json());
  } catch (error) {
    el('updated').textContent = '面板已断开（' + error.message + '）';
    el('updated').classList.add('offline');
    document.body.dataset.running = 'off';
  }
}

setInterval(paintCountdown, 250);
setInterval(poll, 1000);
poll();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{now, states, RepoState};
    use tempfile::TempDir;

    fn snapshot_for(state: Option<State>) -> Snapshot {
        let dir = TempDir::new().unwrap();
        let store = StateStore::new(dir.path());
        if let Some(value) = state {
            store.save(&value).unwrap();
        }
        snapshot(&store, dir.path())
    }

    #[test]
    fn missing_state_file_is_not_running() {
        let value = snapshot_for(None);
        assert!(!value.running);
        assert_eq!(value.remaining_seconds, 0);
        assert!(value.state.is_none());
        assert!(value.last_backup.is_none());
    }

    #[test]
    fn backup_summary_is_exposed_when_present() {
        let dir = TempDir::new().unwrap();
        let summary = BackupSummary {
            finished_at: now(),
            local: "C:/src".into(),
            remote: "/backup".into(),
            uploaded: 3,
            skipped: 1,
            failed: 0,
            resumed: 2,
            bytes: 2048,
            duration_secs: 7,
        };
        summary.save(dir.path()).unwrap();

        let value = snapshot(&StateStore::new(dir.path()), dir.path());
        let exposed = value.last_backup.expect("summary should be loaded");
        assert_eq!(exposed.uploaded, 3);
        assert_eq!(exposed.remote, "/backup");
        assert_eq!(exposed.duration_secs, 7);
    }

    #[test]
    fn corrupt_backup_summary_is_ignored_instead_of_failing() {
        let dir = TempDir::new().unwrap();
        std::fs::write(BackupSummary::path(dir.path()), b"{not json").unwrap();
        let value = snapshot(&StateStore::new(dir.path()), dir.path());
        assert!(value.last_backup.is_none());
    }

    #[test]
    fn countdown_reports_remaining_and_delay() {
        let mut state = State::default();
        state.strategy = "delay".into();
        state.delay = "10m".into();
        state.state = states::COUNTDOWN.into();
        state.heartbeat_at = now();
        state.next_sync_at = now() + 600;

        let value = snapshot_for(Some(state));
        assert!(value.running);
        assert_eq!(value.delay_seconds, 600);
        assert!(value.remaining_seconds > 590 && value.remaining_seconds <= 600);
    }

    #[test]
    fn due_countdown_never_underflows() {
        let mut state = State::default();
        state.state = states::COUNTDOWN.into();
        state.heartbeat_at = now();
        state.next_sync_at = now() - 30;

        let value = snapshot_for(Some(state));
        assert_eq!(value.remaining_seconds, 0);
    }

    #[test]
    fn snapshot_is_camel_case_json() {
        let value = snapshot_for(None);
        let json = serde_json::to_string(&value).unwrap();
        assert!(json.contains("\"remainingSeconds\""));
        assert!(json.contains("\"delaySeconds\""));
        assert!(json.contains("\"statePath\""));
        assert!(json.contains("\"state\":null"));
    }

    #[test]
    fn page_carries_no_external_assets() {
        // 离线可用：不得出现 http(s) 外链脚本 / 样式；图标全部内联。
        assert!(!INDEX_HTML.contains("src=\"http"));
        assert!(!INDEX_HTML.contains("href=\"http"));
        assert!(INDEX_HTML.contains("/api/state"));
    }

    #[test]
    fn countdown_label_stacks_under_the_digits() {
        // 回归：`<small>` 是 `<span class="count">` 的兄弟节点，
        // 写成 `.count small` 匹配不到，文字会和数字挤在同一行。
        assert!(INDEX_HTML.contains("<span class=\"count\" id=\"count\">"));
        assert!(INDEX_HTML.contains("<small id=\"countLabel\">"));
        assert!(!INDEX_HTML.contains(".count small{"));
        assert!(INDEX_HTML.contains(".ring .label small{display:block"));
    }

    // ── 主题与图标：把「黑底黑字」变成可执行约束 ─────────────────────────
    //
    // 这类 bug 每次都是同一个成因：某个组件写死了颜色，暗色主题下与面板色撞车。
    // 靠肉眼 review 拦不住（页面本身在浅色下完全正常），所以用下面这些断言兜住。

    /// 取某个选择器后面的第一条声明块（`{` 到第一个 `}`）。
    fn theme_block(selector: &str) -> String {
        let start = INDEX_HTML
            .find(selector)
            .unwrap_or_else(|| panic!("样式里缺少变量块 {selector}"));
        let rest = &INDEX_HTML[start..];
        let open = rest.find('{').expect("变量块缺少 {");
        let close = rest[open..].find('}').expect("变量块缺少 }");
        rest[open + 1..open + close].to_string()
    }

    fn css_var(block: &str, name: &str) -> String {
        for declaration in block.split(';') {
            if let Some((key, value)) = declaration.split_once(':') {
                if key.trim() == name {
                    return value.trim().to_string();
                }
            }
        }
        panic!("变量块缺少 {name}");
    }

    fn channels(hex: &str) -> (f32, f32, f32) {
        let hex = hex.trim().trim_start_matches('#');
        assert_eq!(hex.len(), 6, "只支持 #rrggbb 颜色，实得 #{hex}");
        let channel = |index: usize| {
            let value = u8::from_str_radix(&hex[index..index + 2], 16).expect("不是合法十六进制颜色");
            let value = value as f32 / 255.0;
            if value <= 0.03928 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        (channel(0), channel(2), channel(4))
    }

    fn luminance(hex: &str) -> f32 {
        let (r, g, b) = channels(hex);
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    fn contrast(foreground: &str, background: &str) -> f32 {
        let (a, b) = (luminance(foreground), luminance(background));
        let (high, low) = if a > b { (a, b) } else { (b, a) };
        (high + 0.05) / (low + 0.05)
    }

    const LIGHT: &str = ":root{";
    const DARK: &str = "html[data-resolved=\"dark\"]{";

    #[test]
    fn light_theme_paints_dark_ink_on_light_surfaces() {
        let block = theme_block(LIGHT);
        let ink = css_var(&block, "--ink");
        let panel = css_var(&block, "--panel");
        let bg = css_var(&block, "--bg");

        assert!(
            luminance(&panel) > 0.75,
            "浅色主题的 --panel 必须是浅底，实得 {panel}"
        );
        assert!(
            luminance(&ink) < 0.14,
            "浅色主题的 --ink 必须是深字，实得 {ink}"
        );
        assert!(
            contrast(&ink, &panel) >= 12.0,
            "浅色主题正文对比度不足：{ink} on {panel}"
        );
        assert!(contrast(&ink, &bg) >= 12.0, "浅色主题正文在页底上对比度不足");
    }

    #[test]
    fn dark_theme_paints_light_ink_on_dark_surfaces() {
        let block = theme_block(DARK);
        let ink = css_var(&block, "--ink");
        let panel = css_var(&block, "--panel");
        let bg = css_var(&block, "--bg");

        // 这两条就是「黑底黑字」的直接拦截：暗色面板必然很暗，
        // 只要有人把 --ink 抄成深色（或把 --panel 抄成浅色）就会立刻失败。
        assert!(
            luminance(&panel) < 0.06,
            "深色主题的 --panel 必须是深底，实得 {panel}"
        );
        assert!(
            luminance(&ink) > 0.65,
            "深色主题的 --ink 必须是浅字，实得 {ink}"
        );
        assert!(
            contrast(&ink, &panel) >= 12.0,
            "深色主题正文对比度不足：{ink} on {panel}"
        );
        assert!(contrast(&ink, &bg) >= 12.0, "深色主题正文在页底上对比度不足");
    }

    #[test]
    fn both_themes_keep_secondary_text_legible() {
        for (selector, name) in [(LIGHT, "浅色"), (DARK, "深色")] {
            let block = theme_block(selector);
            let panel = css_var(&block, "--panel");
            let bg = css_var(&block, "--bg");
            for key in ["--muted", "--ok", "--warn", "--bad"] {
                let value = css_var(&block, key);
                // 4.4 而不是 4.5：留一点余量给抗锯齿，但低于这个值小字已经发灰。
                assert!(
                    contrast(&value, &panel) >= 4.4,
                    "{name}主题 {key}（{value}）在面板 {panel} 上对比度不足"
                );
                assert!(
                    contrast(&value, &bg) >= 4.4,
                    "{name}主题 {key}（{value}）在页底 {bg} 上对比度不足"
                );
            }
        }
    }

    #[test]
    fn no_literal_text_colors_outside_the_theme_blocks() {
        // 元素一旦写死 color，就不会跟随主题；这是黑底黑字最常见的入口。
        for chunk in INDEX_HTML.split([';', '{', '}']) {
            let declaration = chunk.trim();
            let Some(value) = declaration.strip_prefix("color:") else {
                continue;
            };
            let value = value.trim();
            let allowed = value.starts_with("var(--")
                || value.eq_ignore_ascii_case("currentColor")
                || value == "inherit";
            assert!(
                allowed,
                "禁止写死文字颜色：`{declaration}`；请改用主题变量或 currentColor"
            );
        }
    }

    #[test]
    fn no_literal_surface_colors() {
        // 写死白底在深色主题里会变成刺眼的亮块，同时把主题文字色吞掉。
        // 按声明扫描而不是全文匹配，注释里的反例说明才不会自己触发自己。
        for chunk in INDEX_HTML.split([';', '{', '}']) {
            let declaration = chunk.trim();
            for prefix in ["background:", "background-color:"] {
                let Some(value) = declaration.strip_prefix(prefix) else {
                    continue;
                };
                let value = value.trim().to_ascii_lowercase();
                assert!(
                    !matches!(value.as_str(), "white" | "#fff" | "#ffffff"),
                    "禁止写死面板底色：`{declaration}`；请用 var(--panel) / var(--bg)"
                );
            }
        }
    }

    #[test]
    fn every_inline_icon_paints_with_current_color() {
        // SVG 的默认填充是黑色，漏写 currentColor 会在深色主题里留下黑图标。
        let mut symbols = 0;
        for chunk in INDEX_HTML.split("<symbol").skip(1) {
            let end = chunk.find("</symbol>").unwrap_or(chunk.len());
            let symbol = &chunk[..end];
            symbols += 1;
            assert!(
                symbol.contains("stroke=\"currentColor\"") || symbol.contains("fill=\"currentColor\""),
                "图标没有跟随 currentColor：{}",
                &symbol[..symbol.len().min(80)]
            );
            assert!(
                symbol.contains("fill=\"none\""),
                "图标缺少 fill=\"none\"，会被浏览器填成实心黑"
            );
        }
        assert!(symbols >= 8, "内联图标数量异常：{symbols}");
    }

    #[test]
    fn icon_viewbox_attribute_is_spelled_correctly() {
        // tdesign-icons-svg 0.4.8 的发布产物里把属性写成了 `view-box`，
        // 直接抄进来会丢失 viewBox，图标按 300×150 渲染并被裁切。
        // 只看开标签：正文注释里会提到这个笔误，不能算命中。
        for chunk in INDEX_HTML.split('<').skip(1) {
            let tag = &chunk[..chunk.find('>').unwrap_or(0)];
            if tag.starts_with("symbol") || tag.starts_with("svg") {
                assert!(
                    !tag.contains("view-box"),
                    "viewBox 属性名写错了，抄自图标包时要修正：{tag}"
                );
            }
        }
        assert_eq!(
            INDEX_HTML.matches("viewBox=\"0 0 24 24\"").count(),
            INDEX_HTML.matches("<symbol").count(),
            "每个 symbol 都应该有 viewBox=\"0 0 24 24\""
        );
    }

    #[test]
    fn page_uses_no_emoji() {
        // 图标一律走内联 TDesign stroke 图标：emoji 是彩色字形，
        // 不跟随 currentColor，在深色主题里既突兀又无法调色。
        let found = INDEX_HTML.chars().find(|character| {
            let code = *character as u32;
            (0x1F000..=0x1FAFF).contains(&code)
                || (0x2600..=0x27BF).contains(&code)
                || (0x2B00..=0x2BFF).contains(&code)
                || code == 0xFE0F
        });
        assert!(found.is_none(), "页面里出现了 emoji：{found:?}");
    }

    #[test]
    fn theme_switch_covers_system_light_and_dark() {
        for value in ["auto", "light", "dark"] {
            assert!(
                INDEX_HTML.contains(&format!("data-theme-set=\"{value}\"")),
                "缺少 {value} 主题按钮"
            );
        }
        assert!(INDEX_HTML.contains("prefers-color-scheme: dark"));
        assert!(INDEX_HTML.contains("localStorage"));
        assert!(INDEX_HTML.contains("stratic-theme"));
        assert!(INDEX_HTML.contains("data-resolved"));
        // 禁用 JS 时也必须可读：静态默认是 light，且变量块存在。
        assert!(INDEX_HTML.contains("data-resolved=\"light\""));
    }

    #[test]
    fn color_scheme_follows_the_resolved_theme() {
        // 不声明 color-scheme，滚动条与原生控件永远按系统主题画，
        // 深色页面里会拖出一条白色滚动条。
        assert!(INDEX_HTML.contains("color-scheme: light;"));
        assert!(INDEX_HTML.contains("color-scheme: dark;"));
    }

    #[test]
    fn active_step_tint_is_mixed_with_panel_not_transparent() {
        // 与 transparent 混合会透出页底色，深色下比面板更黑，形成一块「黑洞」。
        assert!(INDEX_HTML.contains("color-mix(in srgb,var(--accent) 12%,var(--panel))"));
        assert!(!INDEX_HTML.contains("var(--accent) 8%,transparent"));
    }

    #[test]
    fn nearest_deadline_wins_across_repositories() {
        let dir = TempDir::new().unwrap();
        let store = StateStore::new(dir.path());
        let first = RepoState {
            path: "D:/src/stratic".into(),
            name: "stratic".into(),
            strategy: "delay".into(),
            delay: "10m".into(),
            state: states::COUNTDOWN.into(),
            next_sync_at: now() + 600,
            ..Default::default()
        };
        let second = RepoState {
            path: "D:/src/blog".into(),
            name: "blog".into(),
            strategy: "delay".into(),
            delay: "30s".into(),
            state: states::COUNTDOWN.into(),
            next_sync_at: now() + 20,
            ..Default::default()
        };
        let mut state = State {
            pid: 1,
            heartbeat_at: now(),
            repositories: vec![first, second],
            ..Default::default()
        };
        crate::state::aggregate(&mut state);
        store.save(&state).unwrap();

        let value = snapshot(&store, dir.path());
        let next = value.next.expect("multi-repo state should expose a deadline");
        assert_eq!(next.name, "blog", "环形进度取最近的那个仓库");
        assert_eq!(next.delay_seconds, 30, "进度环按该仓库自己的延时算比例");
        assert!(next.remaining_seconds <= 20);
        assert_eq!(value.delay_seconds, 30);
        assert_eq!(value.remaining_seconds, next.remaining_seconds);
    }

    #[test]
    fn legacy_state_without_repositories_still_reports_a_deadline() {
        // 0.4.0 写的状态文件没有 repositories，不能因此丢掉倒计时。
        let mut state = State::default();
        state.strategy = "delay".into();
        state.delay = "10m".into();
        state.state = states::COUNTDOWN.into();
        state.heartbeat_at = now();
        state.next_sync_at = now() + 120;

        let value = snapshot_for(Some(state));
        assert!(value.next.is_none());
        assert_eq!(value.delay_seconds, 600);
        assert!(value.remaining_seconds <= 120);
    }

    #[test]
    fn hidden_repository_list_actually_disappears() {
        // `[hidden]` 的 display:none 来自 UA 样式表，会被 `.repos{display:flex}`
        // 覆盖，单仓时就会留下一个只有「仓库」标题的空框。
        assert!(INDEX_HTML.contains(".repos[hidden]{display:none}"));
    }

    #[test]
    fn page_carries_the_repository_list_wiring() {
        assert!(INDEX_HTML.contains("id=\"repoList\""));
        assert!(INDEX_HTML.contains("id=\"repoRows\""));
        assert!(INDEX_HTML.contains("id=\"countRepo\""));
        assert!(INDEX_HTML.contains("function paintRepos"));
        assert!(INDEX_HTML.contains("paintRepos(st)"));
        // 列表只在多仓时出现：单仓页面的布局不该被这段改动影响。
        assert!(INDEX_HTML.contains("if (list.length < 2)"));
    }
}
