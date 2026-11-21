# Stratic 功能现状（v0.6.0 基线）

> 这份清单是「已经跑的代码」，不是规划。新增 TODO 直接往下接，别改上面这些描述的行为，除非明确写「替换」。

## 一句话

监听 Git 仓库工作区，按策略自动 `add → commit → push`；顺带把文件/目录备份到 Alist。GUI 只有一个本地只读看板。

## 1. CLI（4 个子命令）

| 命令 | 关键参数 | 行为 |
| --- | --- | --- |
| `stratic start` | `--strategy immediate\|delay\|never`、`--delay 10m`、`--path`、`--config` | 前台常驻，Ctrl+C 优雅退出；`--path` 显式传入即禁用配置文件（回到单目录模式） |
| `stratic status` | `--json`、`--watch`、`--interval 1s` | 读状态文件；进程活返回 0，未跑返回 1；`--watch` 原地刷新而不是每秒新起进程 |
| `stratic ui` | `--port 7878`、`--open` | 起 `127.0.0.1` 单页看板（`0` = 随机空闲端口），零前端构建、离线可用 |
| `stratic backup` | `--local`、`--remote`(必填)、`--url`/`--token`、`--on-conflict skip\|overwrite\|rename`、`--json`、`--resume`、`--reset-resume` | 单文件或整棵目录树 PUT 到 Alist；不依赖 `start`，可与引擎进程并存 |

时长解析统一：`10m` / `30s` / `2h` / `500ms` / `1.5m`，裸数字按分钟。

## 2. 同步引擎

- **三种策略**：`immediate`（2s 静默窗后立刻同步，避免一次保存拆成多个提交）、`delay`（默认 10m 倒计时，新事件重置）、`never`（只登记待提交数并每 10s 提醒一次）。
- **排除**：路径中任意层级的默认排除 `.git` / `bin` / `obj`；`.git` 永远排除（否则提交本身触发下一轮，形成自循环）。排除只影响触发，`git add .` 仍按 `.gitignore`。
- **多仓库**：配置文件里每个仓库一条线程，各自独立策略 / 延时 / 排除项；状态文件里按数组聚合。
- **提交**：`git add .` → `git commit` → `git push`，提交信息来自模板（`{repo}` / `{date}` / `{time}` / `{iso}` / `{timestamp}`），默认 `Stratic Auto-Sync`。
- **配置热重载**：配置文件内容变化 → 当前轮 worker 结束 → 主循环重建仓库列表，不用重启进程（仅在配置文件模式下生效，`--path` 模式不监听配置）。

## 3. 配置文件（`~/.stratic/config.{yml,yaml,toml}`）

顶层 `defaults` 提供公共缺省，单仓字段覆盖它；都没有则回退 CLI 硬编码默认（`delay` / `10m` / `.git bin obj`）。

| 字段 | 层级 | 说明 |
| --- | --- | --- |
| `path` | 仓库 | 必填；`~` 展开，相对路径按配置文件所在目录补全 |
| `strategy` / `delay_time` | 双向 | `immediate` / `delay` / `never`，时长串 |
| `exclude_dirs` | 双向 | 目录名列表 |
| `branch` / `remote` | 双向 | 指定推送目标；省略则沿用 upstream / 当前分支 |
| `commit_message` | 双向 | 模板，支持 5 个占位符 |
| `include_patterns` / `exclude_patterns` | 双向 | 正则，匹配相对路径；`include` 非空时变成白名单 |

`deny_unknown_fields` 是刻意的：手写配置写错字段名（如 `exclude_dir` 少个 s）必须报错，不能静默忽略。

## 4. 状态与可观测

- `~/.stratic/state.json`：引擎每 5s 心跳；临时文件 + 原子替换，`status` 不会读到半截 JSON。顶层字段是 `repositories` 的聚合视图，为兼容 0.4.0 之前的状态文件保留。
- `State`：`pid` / `process_name` / `started_at` / `heartbeat_at` / `repository` / `strategy` / `delay` / `excluded` / `state` / `events_seen` / `last_change_at` / `next_sync_at` / `last_sync_*` / `pending_changes` / `repositories[]` / `config_path`。
- `~/.stratic/last-backup.json`：`backup` 结束时原子写入（本地路径、远端目录、上传/跳过/失败/续传命中数、总字节、耗时、完成时间）。独立文件，避免和引擎心跳互相覆盖。
- 看板：大环倒计时 + 策略 / 待提交 / 心跳 / 上次同步 + 流程指示；多仓时逐行列表（单仓不渲染列表）；底部「上次备份」一行，失败数标红；`/api/state` 供外部复用。引擎被强杀后最多 15s 显示未运行。
- 判定「运行中」不靠平台进程 API：`state != stopped` 且心跳在 15s 内。

## 5. Alist 备份

- 阻塞式 `reqwest`，`PUT /api/fs/put`，headers：`Authorization: {token}`（不加 `Bearer`）、`File-Path: {URL 编码}`、`Content-Type: application/octet-stream`、`Content-Length`。Body 是文件流，不整文件读内存。
- 目录模式保留相对结构，跳过构建目录；上传前拒绝路径穿越与缺失文件。
- 冲突：`skip`（默认，云端不一致绝不覆盖）/ `overwrite` / `rename`（本地加时间戳另存，两方都留）。
- **任务级断点续传**：成功后逐项落盘到 `~/.stratic/backups/<job>.json`，中断重跑自动跳过已完成项（连云端探测都不发）；`--reset-resume` 强制全量；整批成功后清单自清。清单落在被备份树内会直接报错退出（码 2）。字节级续传不可行——Alist 接口是整文件 PUT。
- 环境变量：`STRATIC_ALIST_URL` / `STRATIC_ALIST_TOKEN`，旧名 `AETHER_ALIST_*` 与 `ALIST_*` 依次兜底。

## 6. 改名兼容（本次新增）

`STRATIC_HOME` → `AETHER_HOME`（告警一次）→ `~/.stratic` → `~/.aether`（仅当新目录不存在，告警一次）。`mv ~/.aether ~/.stratic` 即完成迁移。

## 7. 测试基线

`cargo test`：**123 passed / 0 failed**。

| 套件 | 数量 | 覆盖 |
| --- | --- | --- |
| 单元测试（lib） | 82 | 策略状态机、提交模板渲染、配置解析与校验、断点清单、状态聚合、UI 渲染 |
| `tests/alist.rs` | 22 | 真起 mock Alist：PUT 头部编码、冲突三策略、批量结构、JSON 报告、续传跳过、MSYS 路径拦截 |
| `tests/integration.rs` | 6 | 真仓库 + bare 远端：三种策略端到端、提交信息模板、静默窗 |
| `tests/multi_repo.rs` | 5 | 真跑 `start`：双仓并行、各自策略、退出码与状态残留 |
| `tests/ui.rs` | 5 | 看板渲染与端点 |
| `tests/compat.rs` | 3 | 旧环境变量 / 旧目录 / 新名优先 |

## 8. 已知限制（现在的边界，新 TODO 可以从这里挑）

1. 看板**只读**：不能暂停 / 切策略 / 立即触发；无鉴权，只监听 `127.0.0.1`；无原生托盘。
2. 备份单文件中断要整文件重传（Alist 无分片接口）。
3. 看板已接 `BatchReport` 汇总，但**逐项冲突明细**未展示。
4. 无系统服务/开机自启：靠前台 `start` 或用户自己的守护方式。
5. 冲突/失败只写日志与看板，没有通知通道（邮件 / Webhook / 桌面通知）。
6. `status --json` 是唯一脚本接口，没有 Prometheus 之类的指标出口。
7. 不支持 Git LFS 指针特殊处理、不支持多 remote 同时推送（每仓一个 `remote`）。

## 9. 版本与产物

- crate / 二进制：`stratic`，`0.6.0`（改名属破坏性变更，从 0.5.0 起二进制名与 crate 名一起换）。
- 产物：`dist/stratic-v0.6.0-windows-x86_64.exe`（`cargo build --release`，strip）。
- 远端：CNB `RLRS-Studio/Stratic-Rust-Core`（主仓）+ GitHub `BingJian-REMIX/Stratic-Rust-Core`（镜像），分支与 tag 保持同 SHA。
