<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./docs/assets/spawn-banner-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="./docs/assets/spawn-banner-light.png">
    <img alt="Spawn" src="./docs/assets/spawn-banner-dark.png" width="760">
  </picture>
</p>

<div align="center">

运行在隔离工作区中的自主编码 agent，以单一防崩溃 PostgreSQL 事件日志为唯一真相。

[English](./README.md) · 简体中文 · [架构总览](./docs/architecture.md) · [API](./docs/api.md) · [配置](./docs/config.md) · [快速开始](#快速开始)

</div>

Spawn 在隔离的 D6 工作区中运行编码 agent，并将每条 transcript、终端屏幕、决策与落地结果记录到同一个 PostgreSQL 事件日志。由于日志是唯一的状态真相，任何控制面进程崩溃重启后都能完整重建视图，不丢失任何状态。系统内置三个引擎驱动——`claude`（默认，未设置 `SPAWN_ENGINES` 时仅启用它）、`agy`（Antigravity CLI）与 `codex`（OpenAI Codex CLI）——可通过 `SPAWN_ENGINES` 按需启用。

## Spawn 生态

| 仓库 | 角色 |
| --- | --- |
| [`thinkseek/spawn`](https://github.com/thinkseek/spawn)（本仓库） | Rust 核心：`spawn` CLI、事件日志、Bridge/Observer、mission、落地门禁、看板与 HTTP API |
| [`thinkseek/spawn-node`](https://github.com/thinkseek/spawn-node) | Go `spawn-node`：工作节点守护进程，以及不接触数据库的 edge、节点网关、出站前端，经本地 socket 连接 `spawn serve --ipc` |
| [`thinkseek/spawn-android`](https://github.com/thinkseek/spawn-android) | 看板 API 的 Android 客户端：简报、Feature Map、节点、只读 agent 视图 |
| [`thinkseek/spawn-gate`](https://github.com/thinkseek/spawn-gate) [`v0.1.0`](https://github.com/thinkseek/spawn-gate/releases/tag/v0.1.0) | 独立门禁与静态分析工具：`spawn-gate` 与 `spawn-check`，由提交 `46fd90466cc9c50ba9d4f02e169d48f1237c7f7c` 编译为 Linux x86_64 与 aarch64 静态 musl 二进制 |
| [`thinkseek/spawn-dsl`](https://github.com/thinkseek/spawn-dsl) [`v0.1.1`](https://github.com/thinkseek/spawn-dsl/releases/tag/v0.1.1) | 独立 DSL 发布，提供 Linux x86_64 与 aarch64 静态 musl 二进制 |

上述独立仓库与本工作区之间没有任何 Cargo path/git 依赖或 submodule 耦合。`scripts/rsi/gate-fetch.sh spawn-gate`（或 `spawn-check`）依据 [`deploy/gate/pin-manifest.json`](./deploy/gate/pin-manifest.json) 解析宿主机二进制：严格校验精确字节数与 SHA-256，已校验缓存可离线复用，下载产物以非符号链接 `0755` 原子安装。

## 工作原理

![Spawn 系统架构概览](./docs/assets/spawn-architecture.png)

- **命令队列：** 调用方向 PostgreSQL 队列提交类型化命令（`start`、`input`、`resume`、`stop`）。
- **Bridge 与终端隔离：** **Bridge**（`spawn tick` / `spawn loop`）领取命令、物化 D6 工作区，并在内置 Herdr 终端（`spawn-hc` / `herdr-core`）中启动引擎，agent 终端不持有任何数据库凭据。
- **类型化事件日志与 Observer：** transcript、终端屏幕与退出状态转为类型化事件；**Observer** 判定每个会话的状态（可输入、运行中、阻塞、失败）并写回日志。
- **Mission 与统一落地门禁：** mission 将目标拆分给 worker，由 `spawn integrate` 经同一门禁校验后合并推送。
- **共享上下文层：** `spawn_core::coord` 将任务契约、owner/supervisor 决策与封存的 worker 交接存为内容寻址记录，复制到 D6 的 `context` 命名空间并打包为远端 Git 上下文包。
- **可验证链、DAG 计划与漂移检测：** `spawn_core::coord::{chain, dag}`（`spawn context export-chain|verify-chain|plan-waves|verify-dag`）校验因果验收链与波次计划，镜像型 backlog 与 FeatureMap 直接从 mission 源的 `main` 镜像读取，并在 `main` 或同级任务变动时当场判定漂移。

## 核心能力

| 领域 | Spawn 提供什么 |
| --- | --- |
| 引擎 | `claude`（`DEFAULT`，未设 `SPAWN_ENGINES` 时默认仅启用它）；`agy` 与 `codex`（`crates/spawn-core/src/driver_codex.rs`）在 `crates/spawn-core/src/driver.rs` 注册（`command.rs` 接受全部三者），可通过 `SPAWN_ENGINES` 启用 |
| 沙箱 | 自身没有拒绝规则的引擎（agy）仅在 `bwrap` 文件系统视图中运行（`SPAWN_ENGINE_VIEW=required`）；`SPAWN_CLAUDE_SANDBOX=1` 让 Claude Code 同样隔离运行 |
| 工作区 | 纯 Rust `d6`（`D6Workspace`：CAS Merkle 树、PG `RefLedger`、可选有界 `tmpfs` L1，见[存储后端](#存储后端)） |
| Mission 与落地 | `spawn project up` 按 FeatureMap 域创建驻留与带门禁目标 mission（`local\|remote` 放置）；`spawn follow-up` 安排 Wake-on-Record 提醒；`spawn integrate` 运行 `scripts/rsi/gate.sh`、卡顿看门狗、`main_red` 修复账本及门禁中止退避/有界自动恢复，最后 compare-and-swap 推送落地 |
| 上下文层 | 契约（`spawn task assign --contract-file` / `spawn task contract`）经 `.spawn/context/` 下发，超过 `6144` B 的远端任务简报外置到 ContextPack 的 `brief.md` 以保持 grant `<= 8 KiB`，并通过 `.spawn/handoff.json` 封存交接与可迁移驻留记忆；`spawn decide` / `spawn context` 检校因果链与 DAG，`session.compacted` 后自动重注入协调视图 |
| 任务分级 | 三级（`l1`/`l2`/`l3`）：按难度路由至性价比最优 preset，屡次返工自动升级（[docs/agent-grading.md](./docs/agent-grading.md)） |
| Feature Map | `spawn features` 同步 `docs/feature-map/registry.json` 并用 Rust/TS/Python/Go 代码图检查依赖（`check --deps enforce`）；`implemented` 从 `main` 第一父链推导，镜像型 mission 读取 `main` 注册表，`/api/features` 附带 `iteration` 标签（`iterating`/`stable`/`pending`） |
| 节点 | 只出站 Go `spawn-node` v1 worker 通过 `spawn node enroll-token` 注册，支持排空/吊销/逐台自动升级（`spawn node release`），承担远端门禁（`SPAWN_GATE_REMOTE=node` 或 fail-closed `node-required`）与实时远端 agent（`spawn task remote`、`spawn remote-agent`、D6 CAS 同步、排空退还次数与自动恢复、`terminal-bridge`；[docs/ar-5b-remote-agent-contract.md](./docs/ar-5b-remote-agent-contract.md)） |
| 看板与 API | `spawn serve` 提供中英双语 PWA 控制台与 HTTP API（[docs/api.md](./docs/api.md)）；`--ipc` 通过 `0600` Unix socket 向 `spawn-node front` 暴露同一 API |
| 网页 UI | 驾驶舱 Overview（`/api/home`、链路遥测与瞬时缓存、真实 supervisor 注意力、最短语义名称）、Missions、Agents（面向本地与跨节点可控终端的 ttyd 风格原生 `@xterm` 实时交互/IME/自适应尺寸与快捷按键条、viewer 只读观测降级、移动端 Fit/1:1 缩放）、独立 `#/terminal/<addr>`、Features（思维导图、依赖图、States、覆盖率）、Cost、Hardware（`/api/hardware`）、Diagnostics 与 Sessions |
| 访问控制 | 非回环地址必须配置 `SPAWN_SERVE_TOKEN`；`spawn serve viewer-token` 签发短期只读 token；`spawn serve device-token` 或控制台签发可吊销的单设备持久 cookie（`/api/auth/*`） |

## 依赖

| 工具 | 版本 | 用途 |
| --- | --- | --- |
| Rust | 1.95 | 编译（`rust-toolchain.toml`） |
| PostgreSQL | 16+ | 事件日志、命令队列、视图 |
| git | 2.43+（启动时检查） | 合并 main、落地、mission 源仓库 |
| Claude Code | 当前版本 | 默认引擎 |
| `agy`、`codex`、`bwrap` | 可选 | 备选引擎与沙箱视图 |

## 安装

```bash
cargo install --path crates/spawn-cli   # spawn
cargo install --path crates/spawn-hc    # spawn-hc，安装在 spawn 同目录
```

## 快速开始

```bash
# 必须带密码：受限登录的密码由它派生。
export SPAWN_DATABASE_URL=postgres://spawn:PASSWORD@localhost/spawn
spawn init-db

spawn submit --agent agent_demo --session session_demo --key demo-1 \
  --action '{"type":"start","engine":"claude","prompt":"say hello"}'
spawn tick --repo /data/spawn/repo.git --root /data/spawn/ws   # 一轮 Bridge + Observer
spawn status                                                   # 会话、未完成任务、告警
spawn say agent_demo "please also add a test"                  # 向运行中的会话输入
```

生产环境使用常驻服务代替单次 `tick`：

- **`spawn-hc.service`**（[`deploy/systemd/spawn-hc.service`](./deploy/systemd/spawn-hc.service)）：独立的 `herdr-core` 终端宿主，重启 `spawn-loop` 不中断在线 agent PTY。
- **`spawn loop`**：运行 Bridge、Observer、派发器，以及（设置 `SPAWN_SUPERVISOR=1` 时）supervisor。
- **`spawn integrate`**：运行门禁并落地已验收工作。
- **`spawn serve`**：提供 Web UI 与 HTTP/IPC API。
- **systemd user unit：** 配套 unit 位于 [`deploy/systemd/`](./deploy/systemd/)；启用可选 `.socket` unit 后，重启不断开监听端口、收到 SIGTERM 优雅排空，并支持通过 `systemctl --user reload` 原地重载部分限额（[deploy/systemd/README.md](./deploy/systemd/README.md)，“Socket activation, drain and reload”）。

## 配置

配置以环境变量为先。`spawn.toml` 可提供同样的设置：`spawn config init --data-dir <dir>` 生成，`spawn config check` 校验，`spawn --config spawn.toml <命令>`（或 `SPAWN_CONFIG`）应用。其中的密钥必须写成 `{ from_env = "..." }` 或 `{ from_file = "..." }`。`spawn doctor` 探测主机（内核、git、herdr、bwrap 等）与配置。

| 变量 | 默认值 | 含义 |
| --- | --- | --- |
| `SPAWN_DATABASE_URL` | 必填 | PostgreSQL 连接串 |
| `SPAWN_GIT_REPO` | 必填 | 不属于任何 mission 的 agent 用的裸仓库 |
| `SPAWN_WORKSPACE_ROOT` | 必填 | 工作区根目录（`--root` 覆盖） |
| `SPAWN_ENGINES` | `claude` | 启用的引擎列表（逗号分隔）；已注册驱动为 `claude`（默认）、`agy` 与 `codex`（`crates/spawn-core/src/driver_codex.rs`） |
| `SPAWN_AGY_MODEL` | 不设 | agy 的模型；不设时拒绝启动 agy |
| `SPAWN_ENGINE_VIEW` | `required` | 沙箱策略：`required`、`container` 或 `off` |
| `SPAWN_WORKSPACE_BACKEND` | `d6` | 仅接受 `d6`（或未设/空串）；已退役值（`git`、`auto`、`cow`、`overlay`、`d6-shadow`）fail-closed 拒绝 |
| `SPAWN_HERDR_MODE` | `core` | 仅支持 `core`（同级内置 `spawn-hc`；`legacy` 已退役） |
| `SPAWN_JUDGE_URL` | 不设 | 可选判定服务；不设时只用规则判定 |
| `SPAWN_SERVE_ADDRESS` | `127.0.0.1:8787` | `spawn serve` 绑定地址 |
| `SPAWN_SERVE_TOKEN` | 不设 | Bearer token；非回环地址必填 |

`SPAWN_TERMINAL_BACKEND` 只接受 `herdr`，`tmux` 会被拒绝。SIGHUP 重载会重新读取 `SPAWN_RELOAD_FILE`（由各 unit 设置）指向的文件，只改 [docs/config.md](./docs/config.md) 列出的限额（“Limits a SIGHUP reload changes in place”）；改动其他设置会使整次重载被拒绝。其余变量在读取它们的文档中说明：[docs/config.md](./docs/config.md)、[docs/fleet-architecture.md](./docs/fleet-architecture.md)、[docs/storage.md](./docs/storage.md)、[docs/upgrading.md](./docs/upgrading.md)。

## 存储后端

| 后端 | 说明 |
| --- | --- |
| `d6`（默认且唯一） | 内容寻址存储：SHA-256 对象、大文件 FastCDC 分块、Merkle 树、ref 存于 PostgreSQL + `.gc-fence`、可选有界 `tmpfs` 层（`SPAWN_D6_TMPFS_ROOT`）、存放协调记录的 `context` 命名空间及外部 Git 边界投影（[docs/d6-cas-v1.md](./docs/d6-cas-v1.md)） |

工作区根目录在首次启动时写入 `<root>/.spawn-workspace-backend`（`d6`）；已退役的后端取值或标记（`git`、`auto`、`cow`、`overlay`、`d6-shadow`）以及未标记的遗留根目录会 fail-closed 拒绝（[docs/upgrading.md](./docs/upgrading.md)）。可选项：`SPAWN_SHARED_BUILD_CACHES=1` 让各工作区共享 npm、pip、uv、Go、ccache、sccache 与 zig 缓存。

`spawn loop` 每分钟检查工作区根目录、`TMPDIR`、根盘及每块数据盘的剩余空间。`spawn storage disks [--json]` 显示内存（L0 层）、每块盘属于根盘还是数据盘，以及放置建议：重负载路径在根盘上而某块数据盘宽裕得多，或临时路径在磁盘上而内存闲置。`spawn gc` 清理数据库与旧发布；`spawn gc --host` 清扫本机临时目录，内存优先（`--all`：两者都做），不加 `--apply` 时只演练（[docs/storage.md](./docs/storage.md)，“Disk room”与“Systemic Auto-GC”）。

## 命令

`spawn --help` 列出全部命令；`spawn <命令> --help` 打印该命令的动词与参数，不打开数据库。

| 分组 | 命令 |
| --- | --- |
| 安装与体检 | `init-db`、`config`、`doctor`、`auth`、`version` |
| 运行舰队 | `tick`、`loop`、`integrate`、`serve [--ipc]`（及 `serve viewer-token`、`serve device-token`）；`run` 由 Bridge 在终端中启动 |
| 与 agent 交互 | `submit`、`say`、`ack`、`agent`（Herdr 终端：`ls`、`snapshot`、`events`、`send`、`keys`、`interrupt`、`wait`、`queue`） |
| 查看 | `status`、`fleet`、`tail`、`alerts`、`alert`、`scorecard` |
| Mission 与上下文 | `mission`、`task`（含 `commits`、`diff`、`land`、`contract`、`remote`）、`resident`、`project`（`project up`）、`objective`、`verify`、`follow-up`、`decide`、`context`（`show`、`export-chain`、`verify-chain`、`plan-waves`、`verify-dag`、`preflight`） |
| 分级与代码图 | `grade`、`features`（含 `graph`、`plan-waves`）、`prov` |
| 节点与存储 | `node`（含 `enroll-token`、`release`、`drain`、`revoke`）、`remote-agent`（`enqueue`、`status`、`recover`）、`storage`（含 `disks`、`reconcile`、`gc`、`verify-bundle`）、`gc`（`--host`、`--all`）、`backup`、`store`、`source`、`scratch`、`commit-map`、`mask`、`mask-hook` |

节点发布：`spawn node release <tag>` / `spawn node release off` 经心跳协议阶段化推进逐台舰队自动升级（`#464`）；`scripts/fleet-build-manifest.sh` 打包 `spawn-node`（或完整 Spawn）构建并写出带 checksum 的 `release.manifest`；`scripts/fleet-sync-node.sh --manifest <file|url>` 把它拉到节点上：校验 checksum、替换二进制、重启 unit，健康检查失败时回滚。`spawn node list` 显示每个节点上报的版本与构建 SHA（`--json`：`node_version`、`build_sha`）。

## 开发

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace            # PostgreSQL 测试需要 SPAWN_TEST_DATABASE_URL
spawn features check --deps enforce
python3 -I scripts/check-docs.py  # 文档链接、锚点、中英文一致、校验和与注册表门禁
```

落地门禁对一棵树跑全部检查：`scripts/rsi/gate.sh $PWD/.git HEAD HEAD $PWD/rsi/scenarios`（构建、clippy、测试、`scripts/e2e.sh`、黑盒场景、web 构建）；[`scripts/rsi/layer2-e2e/`](./scripts/rsi/layer2-e2e/README.md) 运行 Layer-2 端到端验收套件。

## 文档

| 文档 | 内容 |
| --- | --- |
| [docs/architecture.md](./docs/architecture.md)、[docs/design.md](./docs/design.md) | 架构与技术方案 |
| [docs/fleet-architecture.md](./docs/fleet-architecture.md) | 判定、控制、mission、落地、节点、告警（英文） |
| [docs/api.md](./docs/api.md) | 每个 HTTP 路由及其对应的 CLI 命令（英文） |
| [docs/config.md](./docs/config.md) | 引擎配置（模型槽固定、默认隔离的 Claude Code 目录 `SPAWN_CLAUDE_CONFIG_DIR`）、连接池、SIGHUP 重载可改的限额、Bridge 吞吐（英文） |
| [docs/storage.md](./docs/storage.md)、[docs/d6-cas-v1.md](./docs/d6-cas-v1.md) | 存储、工作区后端、CAS 格式（英文） |
| [docs/agent-grading.md](./docs/agent-grading.md) | 任务分级与路由（英文） |
| [docs/feature-map.md](./docs/feature-map.md)、[docs/provenance.md](./docs/provenance.md) | Feature 注册表与依赖检查；文件溯源（`spawn prov`）（英文） |
| [docs/node-protocol-v1.md](./docs/node-protocol-v1.md)、[docs/spawn-ipc-v1.md](./docs/spawn-ipc-v1.md) | `spawn-node` 线协议与本地 IPC 契约（英文） |
| [docs/ar-5b-remote-agent-contract.md](./docs/ar-5b-remote-agent-contract.md) | 远程 `JobKind::Agent` 契约（`AR-5B` 第一阶段契约与 `AR-5C` / Phase 2A / Phase 3A 已落地能力）（英文） |
| [deploy/systemd/README.md](./deploy/systemd/README.md) | user unit、socket 激活、排空与重载、部署（英文） |
| [docs/rsi.md](./docs/rsi.md)、[docs/upgrading.md](./docs/upgrading.md)、[docs/glossary.md](./docs/glossary.md) | 自我迭代循环、升级与共享词汇（后两者英文） |

## 文档索引

上表收录核心契约文档；本索引补充 Web 控制台与视图层、存储与基准、observe3 在场、加密端到端通道以及 Feature Map 的专题指南。所有链接均为相对链接，两个语言版本的链接集合完全一致。

| 文档 | 内容 |
| --- | --- |
| [docs/ui-blueprint.md](./docs/ui-blueprint.md) | Web 控制台蓝图：信息架构、每个 UI 变更都要对照的四层约定，以及九个无头 Chromium 浏览器旅程（`J-UI-01`–`J-UI-09`） |
| [docs/view-architecture.md](./docs/view-architecture.md) | 视图层（读模型）设计（中文）：SQL 读视图的 L0–L4 分层、粒度、主键、排序键与新鲜度 |
| [docs/storage-benchmark.md](./docs/storage-benchmark.md) | 存储基准：端到端 checkpoint/CAS 主机适配器演练，以及大规模真实 agent 舰队黄金基准 |
| [docs/recoverable-storage-keys.md](./docs/recoverable-storage-keys.md) | `fm-cas/v1` 可恢复内容寻址存储与确定性键规范，经 `spawn backup cas` 暴露 |
| [docs/always-on-benchmark.md](./docs/always-on-benchmark.md) | Always-On 生产基准套件与 Go/No-Go 记分卡：在 1 CPU / 1 GiB / PostgreSQL 16 的受限包络下运行 |
| [docs/observe3-agent-presence.md](./docs/observe3-agent-presence.md) | observe3 agent 在场导出器：从本地页面服务生成脱敏的舰队在场文档，供只读查看器使用 |
| [docs/observe3-presence-upload.md](./docs/observe3-presence-upload.md) | observe3 在场上报：仅出站 HTTPS 投递在场文档，默认关闭并带严格的配置与令牌门槛 |
| [docs/spawn-e2e-v2.md](./docs/spawn-e2e-v2.md) | `spawn-e2e-v2` 端到端加密浏览器/节点通道与 PKCS#8 Ed25519 密钥格式矩阵（Phase 0 冻结契约） |
| [docs/feature-map-mindmap.md](./docs/feature-map-mindmap.md) | Feature Map 思维导图：交互式能力图谱、纯图/布局引擎与 React 画布分层 |
| [docs/feature-map/coverage-spec.md](./docs/feature-map/coverage-spec.md) | Feature 注册表覆盖率规范：野文件统计、兄弟注册表对齐与发布三元组绑定 |
| [deploy/backup/README.md](./deploy/backup/README.md) | 离机 PostgreSQL 备份、加密归档包、Cloudflare R2 对象锁与恢复演练 |
| [scripts/rsi/layer2-e2e/README.md](./scripts/rsi/layer2-e2e/README.md) | Layer-2 端到端验收测试套、遥测契约与五重门禁判定口径 |

## 许可证

Apache-2.0
