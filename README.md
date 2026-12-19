# Stratic-Core — Stratic 核心库

Git 自动同步引擎、多仓库配置、Alist 备份的核心逻辑。**不含命令行、不含看板**——CLI 在 [`Stratic-CLI`](https://cnb.cool/RLRS-Studio/Stratic-CLI)，它依赖本库。

> 包名 `stratic-core`，库名 `stratic`：依赖方写 `stratic-core = { git = ... }`，代码里 `use stratic::engine::Engine`。

## 模块

| 模块 | 职责 |
| --- | --- |
| `engine` | 监听 → 静默窗/倒计时 → `git add .` → `commit` → `push` 的状态机，每仓一个线程 |
| `watcher` | `notify` 封装：递归监听工作区、事件计数、排除 `.git`/`bin`/`obj` |
| `filter` | 相对路径到「触发 / 不触发」的判定：排除目录 + 正则白黑名单 |
| `git` | `git` CLI 封装：仓库根解析、当前分支、add/commit/push |
| `options` | 策略枚举、时长解析与格式化、`Options`、提交信息模板渲染（`{repo}`/`{date}`/`{time}`/`{iso}`/`{timestamp}`） |
| `config` | `~/.stratic/config.{yml,yaml,toml}` 探测与解析：`defaults` 块、每仓字段覆盖、`deny_unknown_fields` |
| `state` | 状态文件：原子写、心跳、聚合视图、旧形状兼容；`default_home()` 解析配置目录（含 `AETHER_*` 旧名回退） |
| `alist` | 阻塞 HTTP 客户端：`PUT /api/fs/put`、路径编码、冲突探测 |
| `backup` | 批量备份编排：目录递归、三种冲突策略、`BatchReport` / `BackupSummary` |
| `resume` | 任务级断点续传清单：`~/.stratic/backups/<job>.json` 原子读写、指纹失效、位置保护 |

## 依赖

```toml
[dependencies]
stratic-core = { git = "https://cnb.cool/RLRS-Studio/Stratic-Rust-Core.git", tag = "v0.7.0" }
```

库本身不带 `clap`、不带 HTTP server、不带终端 UI。`reqwest` 为阻塞式 + `native-tls`（Windows SChannel / 其余 OpenSSL），无 async 运行时。

## 约定

- **配置目录**：`STRATIC_HOME` → `AETHER_HOME`（旧名，告警一次）→ `~/.stratic` → `~/.aether`（仅当新目录不存在，告警一次）。
- **状态**：`~/.stratic/state.json`，临时文件 + 原子替换；`state != stopped` 且心跳 15s 内视为运行中。
- **.git 永远排除**：否则提交本身会触发下一轮，形成自循环。
- **提交模板**：默认 `Stratic Auto-Sync`。

## 测试

```bash
cargo test
```

59 个单元测试（状态机、模板渲染、配置解析校验、断点清单、状态聚合、过滤规则）。

端到端测试（真仓库、真二进制、mock Alist、看板 HTTP）在 `Stratic-CLI` 仓库的 `tests/` 下，共 64 个。

## 远端

| 角色 | 地址 |
| --- | --- |
| 主仓 | `https://cnb.cool/RLRS-Studio/Stratic-Rust-Core` |
| 镜像 | `https://github.com/BingJian-REMIX/Stratic-Rust-Core` |

版本记录见 [CHANGELOG.md](CHANGELOG.md)。
