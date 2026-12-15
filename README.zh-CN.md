<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./docs/assets/spawn-banner-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="./docs/assets/spawn-banner-light.png">
    <img alt="Spawn" src="./docs/assets/spawn-banner-dark.png" width="760">
  </picture>
</p>

<div align="center">

运行在隔离工作区中的自主编码 agent，以单一防崩溃 PostgreSQL 事件日志为唯一真相。

[English](./README.md) · 简体中文 · [唯一设计手册 (SSOT)](./docs/SPAWN-MANUAL.tree.md) · [API](./docs/api.md) · [配置](./docs/config.md) · [快速开始](#快速开始)

</div>

Spawn 在隔离的 D6 工作区中运行编码 agent，并将每条 transcript、终端屏幕、决策与落地结果记录到同一个 PostgreSQL 事件日志。由于日志是唯一的状态真相，任何控制面进程崩溃重启后都能完整重建视图，不丢失任何状态。系统内置三个引擎驱动——`claude`（默认，未设置 `SPAWN_ENGINES` 时仅启用它）、`agy`（Antigravity CLI）与 `codex`（OpenAI Codex CLI）——可通过 `SPAWN_ENGINES` 按需启用。

## Spawn 生态

| 仓库 | 角色 |
| --- | --- |
| [`thinkseek/spawn`](https://github.com/thinkseek/spawn)（本仓库） | Rust 核心：`spawn` CLI、事件日志、Bridge/Observer、mission、落地门禁、看板与 HTTP API |
| [`thinkseek/spawn-node`](https://github.com/thinkseek/spawn-node) | Go `spawn-node`：工作节点守护进程，以及不接触数据库的 edge、节点网关、出站前端，经本地 socket 连接 `spawn serve --ipc` |
| [`thinkseek/spawn-android`](https://github.com/thinkseek/spawn-android) | 看板 API 的 Android 客户端：简报、Feature Map、节点、只读 agent 视图 |
| [`thinkseek/spawn-gate`](https://github.com/thinkseek/spawn-gate) [`v0.1.1`](https://github.com/thinkseek/spawn-gate/releases/tag/v0.1.1) | 独立门禁与静态分析工具：`spawn-gate` 与 `spawn-check`，由提交 `a7ed7202c44538d7b07eef2c6751f139f8ea12c4` 编译为 Linux x86_64 与 aarch64 静态 musl 二进制 |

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
| 引擎 | `claude`（`DEFAULT`，未设 `SPAWN_ENGINES` 时默认仅启用它）；`agy`、`codex` 与 `gemini` 均已在 `crates/spawn-core/src/driver.rs` 注册（`command.rs` 接受全部四者），可通过 `SPAWN_ENGINES` 启用 |
| 沙箱 | `agy`、`codex` 与 `gemini` 在 `bwrap` 文件系统视图中运行（`SPAWN_ENGINE_VIEW=required`）；`SPAWN_CLAUDE_SANDBOX=1` 让 Claude Code 同样隔离运行 |
| 工作区 | 纯 Rust `d6`（`D6Workspace`：CAS Merkle 树、PG `RefLedger`、可选有界 `tmpfs` L1，见[存储后端](#存储后端)） |
| Mission 与落地 | `spawn project up` 按 FeatureMap 域创建驻留与带门禁目标 mission（`local\|remote` 放置）；`spawn follow-up` 安排 Wake-on-Record 提醒；`spawn integrate` 运行 `scripts/rsi/gate.sh`、卡顿看门狗、`main_red` 修复账本及门禁中止退避/有界自动恢复，最后 compare-and-swap 推送落地 |
| 上下文层 | 契约（`spawn task assign --contract-file` / `spawn task contract`）经 `.spawn/context/` 下发，超过 `6144` B 的远端任务简报外置到 ContextPack 的 `brief.md` 以保持 grant `<= 8 KiB`，并通过 `.spawn/handoff.json` 封存交接与可迁移驻留记忆；`spawn decide` / `spawn context` 检校因果链与 DAG，`session.compacted` 后自动重注入协调视图 |
| 任务分级 | 三级（`l1`/`l2`/`l3`）：按难度路由至性价比最优 preset，屡次返工自动升级（[docs/SPAWN-MANUAL.tree.md](./docs/SPAWN-MANUAL.tree.md)） |
| Feature Map | `spawn features` 同步 `docs/feature-map/registry.json` 并用 Rust/TS/Python/Go 代码图检查依赖（`check --deps enforce`）；`implemented` 从 `main` 第一父链推导，镜像型 mission 读取 `main` 注册表，`/api/features` 附带 `iteration` 标签（`iterating`/`stable`/`pending`） |
| 节点 | 只出站 Go `spawn-node` v1 worker 通过 `spawn node enroll-token` 注册，支持排空/吊销/逐台自动升级（`spawn node release`）、每节点守护终端（`guardian.ensure` / `POST /api/nodes/<name>/guardian/ensure`），并承担远端门禁（`SPAWN_GATE_REMOTE=node` 或 fail-closed `node-required`）与实时远端 agent（`spawn task remote`、`spawn remote-agent`、D6 CAS 同步、排空退还次数与自动恢复、`spawn-node-bridge.v1` 终端桥；[docs/node-protocol-v1.md](./docs/node-protocol-v1.md)） |
| 看板与 API | `spawn serve` 提供中英双语 PWA 控制台与 HTTP API（[docs/api.md](./docs/api.md)）；`--ipc` 通过 `0600` Unix socket 向 `spawn-node front` 暴露同一 API |
| 网页 UI | 五主入口控制台：驾驶舱总览（`#/fleet`）、项目（`#/missions` 与 `#/features` 能力导图 / 主干 / 架构 / 四态列 / 覆盖率）、严格双屏 Agents Swarm 控制台（`#/agents` 纯实时 Swarm 与每节点守护总览；`#/agents?terminal=<node>/<local>` 与 `#/terminal/<addr>` 独立满屏 `xterm.js` PTY 零混排）、会话（`#/sessions`）、自动化（`#/automation`）与设置（`#/settings` 只读 Keep 实时订阅与策略、`#/cost`、`#/hardware`、`#/grading`、`#/scorecard`） |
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

`SPAWN_TERMINAL_BACKEND` 只接受 `herdr`，`tmux` 会被拒绝。SIGHUP 重载会重新读取 `SPAWN_RELOAD_FILE`（由各 unit 设置）指向的文件，只改 [docs/config.md](./docs/config.md) 列出的限额（“Limits a SIGHUP reload changes in place”）；改动其他设置会使整次重载被拒绝。其余变量见 [docs/config.md](./docs/config.md)、[docs/SPAWN-MANUAL.tree.md](./docs/SPAWN-MANUAL.tree.md)、[docs/storage.md](./docs/storage.md) 与 [docs/upgrading.md](./docs/upgrading.md)。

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

落地门禁对一棵树跑全部检查：`scripts/rsi/gate.sh $PWD/.git HEAD HEAD $PWD/rsi/scenarios`（构建、clippy、测试、`scripts/e2e.sh`、黑盒场景、web 构建）。

## 文档

[`docs/SPAWN-MANUAL.tree.md`](./docs/SPAWN-MANUAL.tree.md) 是 `thinkseek/spawn` **唯一设计权威（SSOT）**，配 8 份严格零重叠的专题契约文档并由 `scripts/check-docs.py` 全自动防漂移机检（编码代理入口规范见 [`AGENTS.md`](./AGENTS.md)）。

| 文档 | 内容 |
| --- | --- |
| [docs/SPAWN-MANUAL.tree.md](./docs/SPAWN-MANUAL.tree.md) | **唯一设计手册（SSOT）**：核心域封闭 ADT、薄控制面与同构节点、每节点守护、L0–L4 事件视图、Web 双屏宪法、历史墓碑与 12 crate 边界 |
| [docs/api.md](./docs/api.md) | 全部 HTTP 路由（`37` GET + `15` POST + 表外端点）及 CLI 孪生命令（英文） |
| [docs/node-protocol-v1.md](./docs/node-protocol-v1.md) | `spawn-node` v1 签名线协议、`GuardianBeat`、`spawn-node-bridge.v1` 终端桥（`guardian.ensure`）、远端 `JobKind::Agent`（AR-5B/5C）及 `spawn-e2e-v2` / PKCS#8 Ed25519 矩阵（英文） |
| [docs/spawn-ipc-v1.md](./docs/spawn-ipc-v1.md) | 本地 UDS IPC（`core.sock`）契约与静态路由 → PG 角色 → 连接池矩阵（英文） |
| [docs/config.md](./docs/config.md) | 引擎配置（`claude`/`agy`/`codex`/`gemini`）、模型槽固定、连接池、SIGHUP 原地重载限额与 Bridge 分片（英文） |
| [docs/storage.md](./docs/storage.md) | D6 工作区存储、盘空间守卫、3 层 Auto-GC（`spawn gc`）、R2 加密备份与 `fm-cas/v1` 可恢复键（英文） |
| [docs/d6-cas-v1.md](./docs/d6-cas-v1.md) | D6 CAS 二进制 / Merkle / FastCDC v1 格式与有界 L1 `tmpfs` 契约（英文） |
| [docs/upgrading.md](./docs/upgrading.md) | 热/冷升级边界、Expand-Contract 兼容性、平滑自升级与回滚手册（英文） |
| [docs/feature-map.md](./docs/feature-map.md) | FeatureMap 4 态证据阶梯、能力导图布局引擎、覆盖率/野文件边界与 `spawn prov` 全文件溯源（英文） |
| [deploy/systemd/README.md](./deploy/systemd/README.md) | systemd user unit、socket 激活、Keep 凭据迁移、排空与重载、部署（英文） |
| [deploy/backup/README.md](./deploy/backup/README.md) | 离机 PostgreSQL 备份、加密归档包、Cloudflare R2 对象锁与恢复演练（英文） |

## 许可证

Apache-2.0
