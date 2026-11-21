# Stratic — Git 自动同步引擎

跨平台命令行工具。监听 Git 仓库工作区的文件变动，按策略自动执行 `git add .` → `git commit -m "Stratic Auto-Sync"` → `git push`。

- 监听库：`notify`（Windows ReadDirectoryChangesW / Linux inotify / macOS FSEvents）
- Git 层：`git` CLI 封装
- Alist 备份：`reqwest::blocking` + `serde_json` + `urlencoding`
- 配置解析：`serde_yaml_ng`（YAML）+ `toml`，两种格式共用同一份 serde 结构
- 语言：Rust 2021；CLI / 同步引擎不暴露异步生命周期（HTTP 用阻塞式 API），无 unsafe
- 仓库根：本目录（`Stratic-Rust-Core/`），crate 直接位于根下

## 远端

| 角色 | 地址 | 本地远端名 |
| --- | --- | --- |
| **主仓**（以此为准） | `https://cnb.cool/RLRS-Studio/Stratic-Rust-Core` | `origin` |
| 镜像（只读同步） | `https://github.com/BingJian-REMIX/Stratic-Rust-Core` | `github` |

`main` 跟踪 `origin/main`。发布、Issues、Release 都在主仓；GitHub 侧只做代码镜像（分支 + tag 保持一致），不接受独立改动。

## 环境要求

- Rust ≥ 1.88（`rustup` + `cargo`；依赖树中 `icu_normalizer 2.4` / `clap 4.6` 的 MSRV 决定）
- `git` 在 PATH 中（已配置好 credential / remote 的仓库）
- 本机安装的是 `stable-x86_64-pc-windows-gnu` 工具链（无 MSVC / Windows SDK 时的选择）
- HTTPS 备份依赖系统 TLS：Windows 用 SChannel、Linux/macOS 用 OpenSSL（通过 `reqwest` 的 `native-tls`）；纯 HTTP 无额外要求

### 本机 windows-gnu 的额外配置（已完成）

rustup 的 minimal gnu 发行版自带 GNU `dlltool.exe`，但不含它生成导入库所需的 `as.exe`。`windows-sys >= 0.61` 的 raw-dll 链接会触发 rustc 调用 dlltool，缺 `as.exe` 时报错 `dlltool.exe: CreateProcess`。本机已补齐：

- Rust：`rustup-init.exe -y --default-host x86_64-pc-windows-gnu --default-toolchain stable --profile minimal --no-modify-path`，走 `RUSTUP_DIST_SERVER=https://rsproxy.cn` 镜像（版本 `rustc 1.99.1`）。
- `as.exe`：取自 MSYS2 `mingw-w64-x86_64-binutils`，已放到 `%USERPROFILE%\.cargo\bin\as.exe` 和工具链的 `...\bin\self-contained\as.exe`。
- 因安装时用了 `--no-modify-path`，构建前把 cargo bin 加入 PATH（dlltool 通过 PATH 找到 `as.exe`）：

```bash
# Git Bash
export PATH="$USERPROFILE/.cargo/bin:$PATH"
# PowerShell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
```

MSVC 工具链或已装完整 MinGW 的机器无此限制；升级 Rust 工具链后若 `as.exe` 被覆盖，重新复制一次即可。

## 构建

```bash
cd Stratic-Rust-Core
cargo build --release          # target/release/stratic(.exe)
cargo test                     # 单元 + 端到端测试
cargo run -- start --strategy delay
```

加入 PATH（示例）：

```bash
# Windows PowerShell
$env:PATH += ";$PWD\target\release"
# Linux / macOS
export PATH="$PWD/target/release:$PATH"
```

## 命令

```
stratic start [--strategy immediate|delay|never] [--delay <duration>] [--path <dir>] [--config <file>]
stratic status [--json] [--watch [--interval <duration>]]
stratic ui [--port <port>] [--open]
stratic backup --local <file|dir> --remote <dir> [--on-conflict skip|overwrite|rename] [--resume] [--reset-resume] [--json] [--url <url>] [--token <token>]
```

| 命令 | 说明 |
| --- | --- |
| `stratic start` | 前台监听，Ctrl+C 优雅退出；自动定位 `git rev-parse --show-toplevel` 作为监听根。有 `~/.stratic/config.yml` 时按配置文件盯多个仓库（见「多仓库配置」），`--path` 显式指定则回到单目录模式 |
| `stratic status` | 查看监听状态；进程存活返回 0，未运行返回 1 |
| `stratic status --json` | 输出完整状态 JSON，便于脚本集成 |
| `stratic status --watch` | 终端原地刷新（默认 1s，`--interval 500ms` 可调），Ctrl+C 退出 |
| `stratic ui` | 本地状态面板：`http://127.0.0.1:7878`，浏览器看倒计时，`--open` 自动打开 |
| `stratic backup` | 阻塞式上传文件或整个目录树到 Alist，默认跳过云端冲突，`--resume` 支持断点续跑（详见下方章节），不依赖监听进程 |

`--delay` 支持 `10m`、`30s`、`2h`、`500ms`、`1d`；纯数字按分钟。默认 `10m`。

## 多仓库配置

`stratic start` 默认只盯一个目录。写配置文件就能同时盯多个仓库，并且**每个仓库用自己的策略与延时**：

`~/.stratic/config.yml`（也认 `config.yaml` / `config.toml`，仓库根下的 `config.example.yml` 可直接复制过去改）：

```yaml
repositories:
  - path: D:/src/stratic                   # 绝对路径 / ~/code/xxx / 相对本文件所在目录
    strategy: delay                       # immediate | delay | never，默认 delay
    delay_time: 10m                       # 只对 delay 有意义，默认 10m
    exclude_dirs: [target, node_modules]  # 默认 .git / bin / obj
  - path: D:/src/blog
    strategy: immediate
  - path: ~/notes
    strategy: never
```

TOML 是同一份结构：

```toml
[[repositories]]
path = "D:/src/stratic"
strategy = "delay"
delay_time = "30s"
exclude_dirs = ["target", "node_modules"]

[[repositories]]
path = "~/notes"
strategy = "never"
```

| 规则 | 说明 |
| --- | --- |
| 优先级 | `--path` > `--config <file>` / 自动探测 `~/.stratic/config.{yml,yaml,toml}` > CLI 单目录 `.` |
| 探测顺序 | `config.yml` → `config.yaml` → `config.toml`，同时存在取靠前的；显式 `--config` 指向不存在的文件直接报错（退出码 2） |
| 省略字段 | `strategy` = delay、`delay_time` = 10m、`exclude_dirs` = `.git bin obj` |
| `path` 解析 | `~` 展开到用户目录；相对路径以**配置文件所在目录**为基准（不是进程 cwd），再由 `git rev-parse` 解析出真正的仓库根 |
| `.git` | 始终排除，写不写都一样（否则提交本身会触发下一轮同步） |
| 字段拼错 | 直接报错并列出合法字段名，`exclude_dir` 少个 s 不会被静默忽略 |
| 重复仓库 | 两条记录解析到同一个仓库根时启动失败，避免两个引擎抢同一个仓库 |
| 校验时机 | 先把所有仓库校验完（路径存在 / 是 git 仓库）再起线程，任一失败整体退出码 2，不会留下半个引擎 |

运行时的行为：

- 每个仓库一个线程 + 独立 watcher + 独立倒计时：`immediate` 的仓库不会等 `delay` 的仓库。
- 日志每行带仓库目录名前缀：`[17:23:41Z] [blog] sync OK: ...`。
- 状态文件里 `repositories` 是数组，顶层字段是它的聚合视图：单仓时与原来逐字段相等，多仓时 `repository` = `"3 个仓库"`、`strategy` = `mixed`、`nextSyncAt` 取最近的一个、`pendingChanges` 求和。
- 任一仓库的引擎出错即整体退出（一个进程一个生命周期），不留「只有部分仓库在同步」的半死状态。

## 三种策略

| 策略 | 行为 |
| --- | --- |
| `immediate` | 变动后等待 **2s 静默窗口** 立即同步（合并一次保存产生的多个事件） |
| `delay` | 变动后启动 **10m 倒计时**；期间有新变动则**重置**倒计时，等人停手再提交 |
| `never` | 完全不碰 git，仅打印提醒并用 `git status --porcelain` 记录待提交文件数（提醒节流 10s） |

示例：

```bash
stratic start --strategy immediate
stratic start --strategy delay --delay 10m     # 默认
stratic start --strategy delay --delay 30s
stratic start --strategy never
stratic status
```

同步结果记录在状态里：`ok`（已 push）/ `skipped`（`git add .` 后无改动）/ `partial`（本地提交成功、push 失败）/ `failed`。

## 排除规则

监听时排除路径中任意层级的 `.git`、`bin`、`obj` 目录（多仓库时每个仓库可用自己的 `exclude_dirs`，`.git` 始终排除）。排除 `.git` 是关键：git 自身提交/推送会大量写 `.git`，不过滤会造成无限自我触发循环。

> 排除**只影响触发**，`git add .` 仍按仓库 `.gitignore` 执行。若不希望 `bin/`、`obj/` 被提交，请在仓库 `.gitignore` 中加入它们。

## 状态文件

默认 `~/.stratic/state.json`（可用 `STRATIC_HOME` 覆盖）。**绝不能放在被监听目录内**，否则写入状态会自我触发。

> **从 Aether 迁移**：`STRATIC_HOME` → `AETHER_HOME` → `~/.stratic` → `~/.aether`，前三个都不存在而 `~/.aether` 存在时沿用旧目录并在 stderr 告警一次；`AETHER_ALIST_URL` / `AETHER_ALIST_TOKEN` 同样作为兜底保留。想彻底切换就 `mv ~/.aether ~/.stratic`，之后旧名不再被读取。

- 引擎每 5s 写一次心跳；`status` 判定 `state != stopped` 且心跳在 15s 内即视为运行中。进程被强杀后最多 15s 自动显示未运行，无需平台相关的进程查询 API。
- 状态写入采用临时文件 + 原子替换，`status` 不会读到半截 JSON。
- 倒计时显示基于状态中的 `nextSyncAt`（Unix 秒），无需引擎持续刷新。
- `repositories` 是仓库数组（`path` / `name` / `strategy` / `delay` / `excluded` / `state` / `nextSyncAt` / `lastSync*` / `pendingChanges`），顶层同名字段是它的聚合视图；0.4.0 之前写出的没有该字段的状态文件仍能读，按单仓解释。

另有一个 `~/.stratic/last-backup.json`，由 `stratic backup` 结束时原子写入：本地路径、远端目录、上传 / 跳过 / 失败 / 命中续传数、总字节、耗时、完成时间。**单独一个文件而不是塞进 `state.json`**——备份是独立命令，可能和 `start` 的引擎进程同时存在，写同一份状态会互相覆盖（引擎每 5s 心跳写一次）。文件缺失或损坏只当作「没有备份记录」，不影响看板其余部分。

`stratic status` 输出字段：PID、启动/心跳时间、仓库路径、策略、排除项、状态、事件计数、待提交数、下次同步倒计时、上次同步结果、状态文件路径。

## 状态面板（ui）

不装托盘、不引 GUI 框架，起来就是一个网页看板——解决「普通用户看不见倒计时」这件事：

```bash
stratic start --strategy delay &     # 引擎照常跑
stratic ui --open                    # http://127.0.0.1:7878
```

- 大环倒计时（按 `nextSyncAt` 每秒插值，浏览器和服务端时钟偏差由 `/api/state` 的 `remainingSeconds` 校准）
- 策略、排除项、待提交文件数、变更事件数、心跳、上次同步结果与消息
- **多仓库列表**：`repositories` 超过 1 个时出现，逐行显示仓库名、路径、策略、状态点、待提交数与下一个倒计时；环形倒计时只显示**最近**的那个仓库并把仓库名标在数字上方（单仓时不渲染这块，页面与 0.4.0 一致）
- 流程指示：监听变动 → 倒计时 → 提交 → 推送
- 底部「上次备份」一行：直接读 `~/.stratic/last-backup.json`，显示上传 / 跳过 / 失败数、距今时间、远端目录、总字节、耗时；失败数 > 0 时标红。从来没有备份过就显示「尚无记录」
- **三态配色**：跟随系统 / 浅色 / 深色，右上角切换，选择存 `localStorage`；系统切换时只有「跟随系统」会跟着变。也可用 `?theme=light|dark` 强制（不写回存储，方便截图与分享链接）
- 图标全部内联 TDesign stroke 图标（MIT），没有 emoji、没有外部字体 / 脚本 / CDN，断网也能看
- 面板与引擎**进程解耦**：读的是 `~/.stratic/state.json`，引擎被强杀后页面会显示「未运行」

### 配色只走变量（改样式前必读）

页面所有颜色都来自 `:root` 与 `html[data-resolved="dark"]` 两个变量块。写死颜色必然在某个主题下翻车，最典型的就是**黑底黑字**：深色主题的 `--panel` 接近纯黑，此时残留一句 `color:#101620` 就会让整块文字读不出来；反之写死 `background:#fff` 则变成白底白字。

这类问题在浅色下完全看不出来，所以用测试兜住（`src/ui.rs` 的 `tests`）：

| 断言 | 拦截的问题 |
| --- | --- |
| `light_theme_paints_dark_ink_on_light_surfaces` / `dark_theme_paints_light_ink_on_dark_surfaces` | `--ink` 与 `--panel` 亮度没反过来、正文对比度 < 12:1 |
| `both_themes_keep_secondary_text_legible` | `--muted` / `--ok` / `--warn` / `--bad` 在面板与页底上对比度 < 4.4:1 |
| `no_literal_text_colors_outside_the_theme_blocks` | 组件里出现字面 `color:#xxx`（只允许 `var(--*)` / `currentColor` / `inherit`） |
| `no_literal_surface_colors` | 写死 `background:#fff` / `white` |
| `every_inline_icon_paints_with_current_color` | 内联 SVG 漏写 `stroke="currentColor"`，在深色下变成黑图标 |
| `icon_viewbox_attribute_is_spelled_correctly` | 抄图标包时把 `viewBox` 写成 `view-box`，图标按 300×150 渲染 |
| `page_uses_no_emoji` | 混入 emoji（彩色字形，不跟随 `currentColor`） |
| `color_scheme_follows_the_resolved_theme` | 漏声明 `color-scheme`，深色页面里拖出白色滚动条 |

> 另一个同类坑：分段控件的轨道与选中块必须是「深轨道 + 浅选中」。若轨道用 `--panel-soft`、选中用 `--panel`，深色主题下两者亮度会反过来，选中态看着像凹陷。所以单独有 `--sunken`。


接口（可被未来的原生托盘直接复用）：

| 路径 | 说明 |
| --- | --- |
| `GET /` | 单页看板（内嵌 HTML，无外链资源） |
| `GET /api/state` | 结构化快照：`running` / `now` / `remainingSeconds` / `delaySeconds` / `heartbeatAgeSeconds` / `statePath` / `state`（原始状态，未启动时为 `null`）/ `lastBackup`（最近一次备份摘要，从未备份为 `null`） |
| `GET /healthz` | `ok`，用于探活 |

实现只用 `std::net`：非阻塞 accept + 连接线程，`Content-Length` + `Connection: close`，单请求头上限 8 KiB。**只绑定 `127.0.0.1`**——面板没有鉴权，绑 `0.0.0.0` 等于把仓库路径和提交信息广播到局域网。

> Windows 上 `accept` 出来的 socket 会**继承监听 socket 的非阻塞属性**，必须在每个连接上 `set_nonblocking(false)`，否则读请求头会随机 `WouldBlock` 直接丢连接。这个坑在 UI 服务和测试 mock server 里都踩过一次。

## Alist 备份（backup）

直连 Alist 网盘聚合平台，用阻塞 HTTP 把本地文件 `PUT` 到 `/api/fs/put`。不需要先启动 `start`，也不写入 Stratic 状态文件。

```bash
export STRATIC_ALIST_URL="https://alist.example.com"
export STRATIC_ALIST_TOKEN="alist-xxxxxxxx"   # 建议用环境变量，避免 token 进入 shell history / 进程列表
stratic backup --local ./report.pdf --remote /backup/2026

# 也可显式传参（优先级高于环境变量）
stratic backup --local ./报告.pdf --remote /备份 文档 \
  --url http://127.0.0.1:5244 --token alist-xxxxxxxx
```

| 配置 | 取值优先级（高 → 低） |
| --- | --- |
| Alist 站点根 | `--url` → `STRATIC_ALIST_URL` → `AETHER_ALIST_URL`（旧名） → `ALIST_URL` |
| 访问令牌 | `--token` → `STRATIC_ALIST_TOKEN` → `AETHER_ALIST_TOKEN`（旧名） → `ALIST_TOKEN` |

URL 传**站点根**（末尾斜杠自动去掉），模块自行拼 `/api/fs/put`；token 是 Alist 控制台生成的原始值，**不加 `Bearer` 前缀**。未提供 token 时仍尝试匿名上传（需 Alist 开启游客写权限）。

请求细节：

- `PUT`，headers：`Authorization: {token}`、`File-Path: {URL 编码后的远程绝对路径}`、`Content-Type: application/octet-stream`、`Content-Length: {文件大小}`。
- Body 直接是文件流 `reqwest::blocking::Body::from(File)`，不把整文件读进内存；CLI 的进度版用 `Body::sized` 包一层带计数的 Reader（其余语义完全一致）。
- 中文 / 空格按**路径段**编码并保留 `/` 分隔。`urlencoding` 会把空格写成 `+`，但 Alist 服务端用 Go 的 `url.PathUnescape` 解码，`+` 不会被还原，因此统一替换为 `%20`。
- 响应解析为 JSON，只有 `code == 200` 视为成功；非 200、非 JSON、网络错误都会带上 HTTP 状态与服务端 message 报错。
- 单次请求总超时 300s（`alist::UPLOAD_TIMEOUT`）。

`--remote` 会规范化成绝对路径：`backup`、`/backup/`、`a//b` 分别归一为 `/backup`、`/backup`、`/a/b`；含 `..` 的路径会被拒绝以防越权写入。单文件模式上传到 `/remote/<文件名>`；目录模式保留相对目录结构（`src/main.rs` → `/backup/src/main.rs`）。`--remote` 请传**原始路径**，模块内部负责编码（传入已编码字符串会被二次编码）。

> **Git Bash / MSYS2 注意**：MSYS 会把以 `/` 开头的命令行参数自动转换成 Windows 路径，`--remote /backup` 可能实际变成 `/D:/.../backup`。Stratic 检测到这种转换会直接报错退出（码 2），不会静默上传到错误目录。请加前缀 `MSYS_NO_PATHCONV=1 stratic backup ...`，或改用 PowerShell / CMD。

终端会输出文件数、总大小、目标路径、上传百分比（每 120ms 采样、只在百分比变化时刷新）、逐项结果与汇总。退出码：`0` 全部成功（含跳过），`1` 有文件失败，`2` 缺少 URL、本地路径不存在或路径非法。

### 批量备份与冲突校验

`--local` 传**目录**即递归上传整个目录树，复用 watcher 的排除规则（任意层级的 `.git` / `bin` / `obj`），符号链接不跟随。整批复用同一个 HTTP Client；单文件失败不中断，末尾汇总 `N uploaded, M skipped, K failed`。进度按整体字节数统计，跳过的文件也计入「已处理」。

上传前逐个校验：

1. **本地占用**：`File::open` 预检（Windows 独占写锁会直接失败）；上传前后比对 `len + modified`，期间被外部改写则标记失败并提示云端副本可能不一致。
2. **云端冲突**：`POST /api/fs/get` 探测同名文件。云端不存在 → 上传；存在且 `size` 与本地相同 → 跳过（视为已是最新）；`size` 不同 → 冲突。
3. **探测失败**（鉴权 / 网络 / 非预期响应）一律记失败且**不上传**，绝不把错误当成「云端无文件」而覆盖。

`--on-conflict` 决定冲突处理，默认 `skip`：

| 策略 | 行为 |
| --- | --- |
| `skip`（默认） | 跳过，detail 记录云端 / 本地 size 与云端 modified，绝不覆盖 |
| `overwrite` | 覆盖云端同名文件，detail 明确记录 |
| `rename` | 上传为 `<name>-conflict-<unix秒>.<ext>`，两边都保留；新名已存在则记失败 |

`--json` 输出结构化 `BatchReport`（每项含 `local` / `remote` / `outcome` / `detail`）。冲突原因就在 `detail` 里，**后续 UI 消息中心可直接消费该结构**，无需额外事件总线。

> 冲突判定目前基于「云端是否存在 + size」，未做内容 hash 或时间戳大小比较。风险：本地与云端同时改动但字节数恰好相同时会被当作「已是最新」而跳过。
>
> 目录模式假定 Alist `PUT` 会创建缺失的父目录；若目标服务端不自动建目录，需补 `/api/fs/mkdir`（尚未实机验证，见 TODO #1）。

### 任务级断点续传

`--resume` 启用断点清单：每个文件上传成功后立刻写入 `~/.stratic/backups/<job>.json`（`STRATIC_HOME` 可覆盖），进程被 Ctrl+C / 断网 / 崩溃中断后，重跑同一条命令会自动跳过已完成项，**连云端探测请求都不再发**。

```bash
stratic backup --local ./project --remote /backup --resume
# 中断后重跑同一条命令即可续传
stratic backup --local ./project --remote /backup --resume
# 云端被清空 / 想强制全量重传
stratic backup --local ./project --remote /backup --resume --reset-resume
```

| 规则 | 说明 |
| --- | --- |
| 任务身份 | `站点根 + 规范化远程目录 + 本地绝对路径` 的 FNV-1a 哈希；换任一参数即换清单，不会串任务 |
| 完成判定 | `size + mtime` 指纹；本地文件改动后该条记录自动失效并重新上传 |
| 记账范围 | **只有上传成功才记完成**；冲突跳过 / 失败项下次仍会重新探测，绝不把「没传上去」记成已完成 |
| 清理 | 整批无失败（含按策略跳过）时自动删除清单；有失败则保留供续跑 |
| 位置保护 | 默认 `~/.stratic/backups/`；**目录模式**下若 `STRATIC_HOME` 落在被备份目录树内，直接报错退出（码 2），避免 watcher 自我触发。单文件模式不限制（备份 `~/report.pdf` 时清单在 `~/.stratic` 属正常） |
| 可观测 | `--json` 报告含 `resumed` 字段；续跑项 `outcome` 为 `skipped`、`detail` 以 `resumed:` 开头，UI 可直接渲染 |

> **为什么不是字节级续传**：Alist 官方 `/api/fs/put` 是整文件 PUT，没有 Range / 分片合并接口（`Content-Range` 只存在于第三方 OpenList_Chunk fork；服务端 Chunker 驱动对客户端透明，也不提供断点）。因此**单个大文件中断后仍需整文件重传**，本功能保证的是「已完成的文件不重复传、已完成的进度不丢」。

库 API（供后续功能复用）：

```rust
stratic::alist::upload_to_alist(url, token, local_path, remote_dir) -> Result<String, String>
```

成功返回**可读的远程路径**（如 `/backup/报告.pdf`）；`upload_to_alist_with_progress` 额外接收 `Arc<AtomicU64>`，供 GUI / daemon 显示真实进度。签名与行为保持不变。

批量编排在 `stratic::backup`：`plan(local, remote_dir)` 产出待传文件清单（含相对目录结构），`run_backup(&client, local, remote_dir, &BackupOptions, sent, Option<&mut ResumeStore>)` 顺序执行并返回 `BatchReport`；`alist::new_client()` / `alist::fs_get()` / `alist::upload_file_to_path()` 是可单独复用的网络层入口，断点清单在 `stratic::resume`（`ResumeStore::open` / `is_done` / `record` / `reset`）。

## 设计权衡

**为什么用 git CLI 而不是 libgit2 / git2-rs**：CLI 自动继承用户的 credential helper、SSH agent、git hooks、GPG 签名、LFS 过滤器、代理配置和 `insteadOf` 重写；libgit2 在这些场景常出现「能 commit 但 push 失败」。封装层 `src/git.rs` 仍提供库式 API（`add_all` / `check_staged` / `commit` / `push`），后续若需替换后端只需改这一个模块。命令通过 `ArgumentList` 式的 `args()` 传参，无 shell 拼接注入风险，并设 `GIT_TERMINAL_PROMPT=0` 避免后台同步卡在交互输入。

**为什么 delay 会重置倒计时**：一次编辑往往产生多次文件写入，固定 10m 会在编辑中途提交。重置语义保证只在静默后提交。

## 模块结构（便于后续迭代）

| 文件 | 职责 |
| --- | --- |
| `src/main.rs` | CLI 解析、仓库来源决策（`--path` / 配置文件 / 单目录）、启动校验与多仓线程编排、`status` 渲染与 `--watch`、`backup` 批量进度 / 汇总 / `--json` 与环境变量 |
| `src/config.rs` | `~/.stratic/config.{yml,yaml,toml}` 探测与解析：多仓数组、每仓 strategy / delay_time / exclude_dirs、路径展开与字段级校验 |
| `src/options.rs` | 策略枚举（含配置文件里的字符串解析）、时长解析、窗口常量 |
| `src/filter.rs` | 路径段排除规则 |
| `src/watcher.rs` | `notify` 递归监听 → mpsc 事件流 |
| `src/git.rs` | git 命令封装 |
| `src/engine.rs` | 单仓库的三策略状态机、倒计时、心跳、同步执行；日志带仓库名前缀 |
| `src/state.rs` | 状态模型（含 `repositories` 多仓数组与聚合规则）、按槽位写入、原子持久化、心跳判定 |
| `src/alist.rs` | Alist `/api/fs/put` / `/api/fs/get` 阻塞请求、路径编码、响应判定、进度计数 |
| `src/backup.rs` | 目录递归枚举、冲突策略、本地占用检测、断点接入、结构化 `BatchReport` |
| `src/resume.rs` | 任务身份哈希、断点清单持久化与指纹失效、清单位置保护 |
| `src/ui.rs` | 零依赖 HTTP 状态面板：`/` 单页看板（三态主题 + 内联 TDesign 图标）、`/api/state` 快照、`/healthz`；`UiServer` 可嵌入式启动 |
| `tests/integration.rs` | 真实临时仓库 + bare remote 端到端测试 |
| `tests/multi_repo.rs` | 真跑 `stratic start`：配置文件驱动的双仓并行同步（各自策略 / 排除项）、无配置时的 CLI 单目录模式、配置缺失 / 字段非法 / 路径不存在时的退出码与状态文件残留 |
| `tests/alist.rs` | 本地多请求 TCP mock server，验证 PUT/POST 请求形状、批量、排除、三策略与 CLI 退出码 |
| `tests/ui.rs` | 真实 TCP 请求验证面板：首页 / JSON / 404 / 405 / 并发 / 无状态文件 / 心跳过期 |
| `src/ui.rs` 内 `tests` | 配色与图标回归：两套主题的对比度、字面色拦截、`currentColor` 与 `viewBox` 拼写、无 emoji |

## 已知限制

- 单实例：同一用户目录下只允许一个进程（`start` 检测到运行中会退出，码 3）。多仓库是**同一进程内的多个仓库**，不是多个进程。
- `git push` 依赖已有 remote；首次推送自动 `push -u origin <branch>`，无 remote 时标记为 `partial`。
- `never` 策略的提醒输出到启动终端，不写系统通知。
- 配置文件修改后需要重启 `stratic start` 才生效（没有热重载）；每个仓库的 remote / 分支仍由该仓库自身的 git 配置决定，不支持在配置文件里指定。
- `backup` 的断点续传是**任务级**：已完成的文件不重传；但 Alist 没有 Range / 分片接口，单个大文件中断后仍需整文件重传。冲突判定只看云端存在性 + size，未做 hash / 时间戳比对。
- 批量为顺序上传、未并发；大目录耗时较长。目录模式依赖 Alist 自动创建父目录，尚未实机验证。
- `backup` 尚未接入 `start` 的自动同步流程（不会在 commit 后自动备份），两者相互独立。
- `stratic ui` 是**只读**面板：能看状态，不能暂停 / 切策略 / 立即同步；也没有鉴权，只监听 `127.0.0.1`。
- 看板的「上次备份」只有汇总数字和远端目录；逐项结果（哪个文件冲突、冲突原因）仍在终端输出和 `--json` 里，尚未做可展开的明细。
- 尚未提供原生系统托盘（会引入 GUI 框架依赖，跨平台构建成本高）；面板的 `/api/state` 已按托盘所需字段设计，后续接托盘不用改状态层。

## 测试覆盖

`cargo test` 包含时长解析、路径过滤、状态原子读写/心跳、git add-commit-push 全链路、delay 倒计时重置只产生一次提交、never 不产生提交、`.git`/`bin`/`obj` 不触发、immediate 快速同步。集成测试使用真实临时 Git 仓库和 bare remote，不联网、不改动用户仓库。

多仓配置部分覆盖：YAML / TOML 两种格式解析同一份结构、相对路径以配置文件目录为基准、`.git` 强制补回、未知字段（`exclude_dir`）与未知策略 / 非法时长报错到 `repositories[i].field`、空数组 / 空 path 拒绝、探测顺序（yml 优先于 toml）、显式 `--config` 必须存在；状态侧覆盖单仓镜像、多仓聚合（最近倒计时 / 最忙阶段 / 求和）、按槽位写入不串仓、未知槽位不 panic、旧版无 `repositories` 的状态文件仍可读。端到端用真实二进制跑两个仓库：各自策略与排除项生效、两边都产生第 2 次提交、无配置文件时退回 CLI 单目录、坏配置退出码 2 且不留下「启动中」状态。

Alist 部分另外覆盖：远程路径归一化与 `..` 拒绝、中文/空格路径编码（`%20` 且无 `+`）、`AlistResponse` / `RemoteFile` 解析、以及用**本地多请求 TCP mock server** 接住真实 HTTP 请求，断言 `PUT /api/fs/put`、`POST /api/fs/get`、`Authorization`、编码后的 `File-Path`、`Content-Length`、原始文件字节流、`code != 200` / 非 JSON 的报错。

批量与冲突部分覆盖：单文件兼容、目录递归保留相对结构、`.git`/`bin`/`obj` 排除、单文件失败后继续、`skip`（不覆盖）/ `overwrite` / `rename`（新名带时间戳）三种策略、云端同 size 跳过、探测失败保守不上传、`--json` 结构化报告、`upload_to_alist` 原签名行为不变。全程不访问真实 Alist 服务。

断点续传部分覆盖：任务 key 对站点 / 远程目录 / 本地路径三者敏感且稳定、清单原子读写与往返、损坏或跨任务清单自愈、`size`/`mtime` 变化即失效、`clear` 幂等且不影响其他任务、拒绝 `STRATIC_HOME` 落在被备份树内；CLI 侧用同一个 mock server 连跑两次，验证「中断后只补传失败项、已完成项零请求」、本地文件改动后重新上传、不带 `--resume` 行为不变、整批成功后清单自动清理、`--reset-resume` 强制全量、`--json` 的 `resumed` 与 `detail` 可被 UI 消费。

UI 部分覆盖：快照 JSON 的 camelCase 字段与 `state: null`、倒计时剩余秒数（含已过期不下溢为负数）、无状态文件 / 心跳过期判定、首页内嵌页面不含任何外链资源、备份摘要能进快照且损坏的 `last-backup.json` 只被忽略而不报错、倒计时文案与数字的分层（回归：选择器写成子代会让两行挤成一行）；集成测试起真实 `UiServer`（端口 0）后用原始 TCP 发请求，断言 `GET /` 200 + `text/html`、`/api/state` 的 `running` / `remainingSeconds` / `delaySeconds`、未知路径 404、`POST` 405、`/healthz` 200、以及 8 线程并发请求全部成功。

备份摘要覆盖：`BatchReport` → `BackupSummary` 的计数映射、落盘 / 读回往返、文件不存在时返回 `None`；另用本地假 Alist 实跑 `backup`，验证成功后摘要写入 `~/.stratic/last-backup.json`、失败时 `failed` 计数正确（逐项失败不中断整批）。

## 后续路线（TODO）

状态：**#1、#2、#3 已实现**；#4 已完成网页看板（原生托盘仍待办）。

| # | 待办 | 状态 | 关键约束 / 落点 |
| --- | --- | --- | --- |
| 1 | 目录递归与批量备份 | ✅ 已实现 | `src/backup.rs::plan` 递归枚举，排除 `.git` / `bin` / `obj`，失败继续并汇总，进度按整体字节。**遗留**：Alist `PUT` 是否自动创建多级父目录尚未用真实服务端验证，若不支持需补 `/api/fs/mkdir`。 |
| 2 | 断点续传与分片 | ✅ 已实现（任务级） | **字节级续传不可行**：Alist `/api/fs/put` 是整文件 PUT，官方无分片合并 / Range 接口（`Content-Range` 仅第三方 OpenList_Chunk fork）。已实现任务级断点：`src/resume.rs` 持久化已完成文件指纹到 `~/.stratic/backups/`，逐项落盘、失败保留、成功后自清理，`--resume` / `--reset-resume` 控制。**遗留**：单文件中断仍需整文件重传。 |
| 3 | 同步防冲突校验 | ✅ 已实现 | `POST /api/fs/get` 探测 + size 比对，默认 `skip`，另有 `overwrite` / `rename`；本地占用用 open 预检 + 上传前后 metadata 一致性。**遗留**：未做 hash / 时间戳大小比对；`--json` 的 `BatchReport.detail` 已结构化保留冲突原因，待 #4 的 UI 消息中心直接消费。 |
| 4 | 系统托盘 / UI | ✅ 已实现（网页看板） | `src/ui.rs`：`stratic ui` 起 `127.0.0.1:7878` 单页看板（大环倒计时 + 策略 / 待提交 / 心跳 / 上次同步 + 流程指示），`status --watch` 提供终端等价物，`/api/state` 供托盘复用。零新依赖、离线可用、引擎被杀也能显示未运行。**遗留**：只读（不能暂停 / 切策略 / 立即触发）、无鉴权故不对外监听、原生托盘未做；`BatchReport` 已接入看板（汇总数量 / 远端目录 / 字节 / 耗时，失败标红），但逐项冲突明细仍未展示。 |
| 5 | 多仓库配置 | ✅ 已实现 | `src/config.rs` 读 `~/.stratic/config.{yml,yaml,toml}`，每仓独立 strategy / delay_time / exclude_dirs，无配置时退回 CLI 单目录；`src/main.rs` 每仓一线程，`state.repositories` 承载多仓快照。**遗留**：配置无热重载，改完要重启；不支持在配置里指定 remote / 分支。 |

关联现状：`backup` 已支持目录批量，但仍未接入 `start` 的 commit 后自动同步流程；详见「已知限制」。
