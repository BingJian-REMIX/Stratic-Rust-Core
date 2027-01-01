# Changelog

## v0.8.0 — 2027-01-01

**RLRS-Protocol v1.0 + Pumice 接入（`rlrs.stratic`）**：核心库新增 `protocol` 模块（纯 std 阻塞实现，不引入异步运行时）。

- `protocol::messages`：信封 / 响应 / 事件 / announce 解析，12 个错误码、14 个固定 `app_id`、`PeerDirectory`（30s TTL）。
- `protocol::auth`：`TokenAuthority`（`base64url(json).base64url(HMAC-SHA256)`，与 C# `DefaultTokenAuthority` 字节兼容）与 `TrustPolicy`（L0 放行；L1/L2 需信任名单 + 用户确认，headless 默认拒绝 → `E_AUTH_REQUIRED`；`AutoGrant` 时 L1 授权缓存 7 天、L2 逐次）。
- `protocol::ws`：RFC 6455 服务端 / 客户端（`GET /rlrs`，单帧 ≤ 1 MiB，ping/pong/close，分片重组）。
- `protocol::discovery`：UDP 47624 `announce` 广播（10s 间隔 / 30s TTL，`SO_REUSEADDR` 与其他应用共存）。
- `protocol::pumice`：loopback HTTP 控制面客户端，注册 / 注销 `rlrs.stratic → 控制面端口` 路由（5s 重试）。
- `protocol::ProtocolHost`：`/rlrs` 会话与 UUID v4 幂等缓存、鉴权管线；实现 `stratic.commitPush`（L2）、`stratic.syncArtifact`（L1，Alist 上传）、`stratic.triggerSync`（L1，按仓库名或子路径定位）；`notify_change` 向已识别会话广播 `stratic.notifyChange`（L0 事件）。
- `Engine::set_change_hook` + `ChangeHook`：watcher 事件路径（相对仓库根）回调，协议层据此推送变动通知。
- `Options::render_commit_message_for(secs, repo)`：`{repo}` 可显式传仓库名（协议动作按配置名渲染）。
- 新增依赖：`sha1`、`sha2`、`base64`、`uuid`、`socket2`。
- 测试：单元 59 → 80（+21），新增 `tests/protocol.rs` 端到端 7 个；版本 `0.7.0` → `0.8.0`。

## v0.7.0 — 2026-12-19

**拆分**：本仓变为纯核心库，命令行与看板迁至 `Stratic-CLI`。

- 包名 `stratic` → `stratic-core`，库名保持 `stratic`；`[lib] name = "stratic"`。
- 移除 `clap` 与 `ctrlc` 依赖：`Strategy` / `ConflictPolicy` 改为实现 `FromStr`，不再 derive `ValueEnum`。
- `ui` 模块、`main.rs`、`tests/` 移出到 `Stratic-CLI`；本仓保留 59 个单元测试。
- 版本 `0.6.0` → `0.7.0`。

## v0.6.0 — 2026-11-21

- 改名 `Aether` → `Stratic`：crate、二进制、`AETHER_*` → `STRATIC_*`、`~/.aether` → `~/.stratic`、默认提交模板 `Stratic Auto-Sync`。
- 旧名兼容：`AETHER_HOME` 与 `~/.aether` 兜底读取并告警一次，`AETHER_ALIST_*` 兜底。
- 多仓配置增强：`defaults` 块、每仓 `branch` / `remote` / `commit_message`、正则 `include_patterns` / `exclude_patterns`、配置热重载（轮询文件内容）。
- 新增 `FEATURES.md` 功能基线清单。

## v0.5.0 — 2026-11-15

- 多仓库配置：`~/.aether/config.{yml,yaml,toml}`，每仓独立的 `strategy` / `delay_time` / `exclude_dirs`，`deny_unknown_fields`。

## v0.4.0 及更早

- 文件监听自动同步三策略（immediate / delay / never）、Alist 备份与三种冲突策略、任务级断点续传、本地状态看板、`status --watch`。
