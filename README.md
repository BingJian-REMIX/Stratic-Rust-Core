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
| `protocol` | RLRS-Protocol v1.0 + Pumice 接入（`rlrs.stratic`）：`/rlrs` WebSocket 控制面、鉴权与信任策略、UDP 47624 发现、Pumice 服务注册、`stratic.*` 动作与 `stratic.notifyChange` 事件 |

## 依赖

```toml
[dependencies]
stratic-core = { git = "https://cnb.cool/RLRS-Studio/Stratic-Rust-Core.git", tag = "v0.8.0" }
```

库本身不带 `clap`、不带 HTTP server、不带终端 UI。`reqwest` 为阻塞式 + `native-tls`（Windows SChannel / 其余 OpenSSL），无 async 运行时。

## RLRS-Protocol / Pumice（`protocol` 模块）

| 项 | 值 |
| --- | --- |
| `app_id` | `rlrs.stratic` |
| 声明的 action（SPEC §5.3，无预声明） | `stratic.commitPush`（L2）、`stratic.syncArtifact`（L1）、`stratic.triggerSync`（L1） |
| 对外事件 | `stratic.notifyChange`（L0，仓库 / 变更路径列表） |
| 控制面 | `ws://127.0.0.1:<port>/rlrs`（默认端口 0 = 自动分配），UTF-8 JSON，单帧 ≤ 1 MiB，心跳 15s × 3 |
| 发现 | UDP 47624 `type=announce`，10s 广播 / 30s TTL，忽略自身实例，`SO_REUSEADDR` 与其他应用共存 |
| Pumice 桥 | loopback HTTP 控制面（默认 `127.0.0.1:47626`），`POST /v1/services` 注册 `rlrs.stratic → 控制面端口`，停止时注销 |

鉴权与信任（`protocol::auth`）：

- 令牌格式 `base64url(json).base64url(HMAC-SHA256(key, payload))`，payload `{app_id, device_id, capabilities, level, exp, nonce}`，与 C# SDK `DefaultTokenAuthority` 字节兼容。
- `TrustPolicy`：L0 放行；L1/L2 必须带 `device_id`、验令牌身份 / 级别 / 能力范围、在信任名单内，并通过用户确认。**headless 默认拒绝（`E_AUTH_REQUIRED`）**；`ConsentMode::AutoGrant` 时 L1 授权缓存 7 天、L2 逐次确认。
- 状态目录（默认 `~/.stratic/protocol/`，可覆盖）：`device_id`、`token.key`（32 字节，本机自持；Lithic 接管前的过渡模型）、`trust.json`（`{"trusted":["<device>|<app>"]}`）、`artifacts/`。
- 字节流边界：Pumice 只传字节流与服务路由；信封、权限、能力、动作语义都在本模块。

## 约定

- **配置目录**：`STRATIC_HOME` → `AETHER_HOME`（旧名，告警一次）→ `~/.stratic` → `~/.aether`（仅当新目录不存在，告警一次）。
- **状态**：`~/.stratic/state.json`，临时文件 + 原子替换；`state != stopped` 且心跳 15s 内视为运行中。
- **.git 永远排除**：否则提交本身会触发下一轮，形成自循环。
- **提交模板**：默认 `Stratic Auto-Sync`。

## 测试

```bash
cargo test
```

80 个单元测试（状态机、模板渲染、配置解析校验、断点清单、状态聚合、过滤规则，以及协议信封 / 令牌 / 信任策略 / WebSocket / 发现 / Pumice 客户端）。

端到端测试在 `tests/protocol.rs`（7 个，真实 git 仓库 + bare 远端 + mock Alist / Pumice，覆盖 PING/DISCOVER/鉴权逐级拒绝/幂等、`commitPush` 与 `triggerSync`、`syncArtifact`、`notifyChange` 事件、`ChangeHook`、Pumice 注册、控制面定向）；CLI 侧测试另见 `Stratic-CLI` 仓库的 `tests/`（44 个端到端 + 23 个看板单元测试）。

## 远端

| 角色 | 地址 |
| --- | --- |
| 主仓 | `https://cnb.cool/RLRS-Studio/Stratic-Rust-Core` |
| 镜像 | `https://github.com/BingJian-REMIX/Stratic-Rust-Core` |

版本记录见 [CHANGELOG.md](CHANGELOG.md)。
