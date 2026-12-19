# Changelog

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
