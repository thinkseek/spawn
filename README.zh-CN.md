<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./docs/assets/spawn-banner-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="./docs/assets/spawn-banner-light.png">
    <img alt="Spawn" src="./docs/assets/spawn-banner-dark.png" width="760">
  </picture>
</p>

<div align="center">

以**链式验证体系**（12 突变体反向校准漏放率 `100% → 0%`；`302` 次现网 `task.gated` 事件中实质性交付进 `main` 前实拦 `64.9%`（`74/114`）缺陷）、**纯 Rust 且完全兼容 Git 的自建内容寻址代码管理器（D6）**（`O(1)` 瞬时分叉、工作区零 `git` 子进程），以及**单一防崩溃 PostgreSQL 事件日志**为底座的自主编码 Agent 系统。

[English](./README.md) · 简体中文 · [验证基准报告](./evals/verify-bench/REPORT.md) · [唯一设计手册 (SSOT)](./docs/SPAWN-MANUAL.tree.md) · [API](./docs/api.md) · [运维配置](./docs/ops.md) · [零密钥本地体验](#零密钥本地体验无需-llm-api-key)

</div>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./docs/assets/spawn-ui-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="./docs/assets/spawn-ui-light.png">
    <img alt="Spawn 驾驶舱控制台（桌面端，自适应深浅色主题）" src="./docs/assets/spawn-ui-dark.png" width="710">
  </picture>
  &nbsp;
  <img alt="Spawn 驾驶舱控制台（移动端 390×844）" src="./docs/assets/spawn-ui-mobile.png" width="185">
</p>

Spawn 在隔离的 **D6 工作区**中编排多引擎编码 Agent 舰队（`claude`、`codex`、`agy`、`gemini`），将每条 transcript、终端屏幕、任务契约、门禁裁决与落地提交写入同一个 PostgreSQL 事件日志。任何控制面进程崩溃重启都能无损重建视图，且任何变更都必须穿过 Spawn 的确定性验证链才能合入 `main`。

## 为什么是 Spawn

大多数 Agent 框架只是给 LLM 套一层 `git worktree` 外加一个 0/1 测试脚本。一进入真实工程规模，这套做法立刻在三处失守：Agent 写肥代码并把隐蔽的安全/性能退化混过快乐路径测试；高并发 `git` worktree 在大仓上引发索引锁争用与包膨胀；控制面崩溃后半拉子合并态散落多机。

Spawn 从系统层一次性根治这三类问题：

| 核心优势支柱 | 替代的传统痛点 | 可核验的工程保证 |
| --- | --- | --- |
| **链式与级联验证体系**（`spawn-gate v0.3.0` + `verify-chain`） | 粗糙的 0/1 终点冒烟测试 | 四层正交漏斗（`L1` LOC/卫生红线 → `L1.5` 静态 ADT/膨胀棘轮 → `L2` `bwrap`+PG16 对抗不变量 → `L2.5` 交错 `paired_ab`）+ `ProgressDelta` 梯度返工 + Ed25519/Merkle 密码学链证明（[完整报告](./evals/verify-bench/REPORT.md)） |
| **D6 自建内容寻址代码管理器**（`crates/spawn-cas` + `D6Workspace` + `GraftPrimary`） | 逐 Agent `.git` 检出与包膨胀 | 纯 Rust（`#![forbid(unsafe_code)]`）SHA-256 Merkle 树、工作区路径零 `git` 子进程、`O(1)` 瞬时分叉、`FICLONE` COW 写时复制、FastCDC 大文件分块、有界 `tmpfs` L1 内存层、**100% 双向兼容 Git 边界**并支持直接替代 Git 上游（[`docs/storage.md`](./docs/storage.md#d6-cas-v1)） |
| **防崩溃单一真相日志与同构舰队**（`spawn-postgres` + `spawn-hc` + `spawn-node`） | 脆弱的内存态编排器 | PostgreSQL 单一真相（`spawn_events`）、零 DB 凭据 Herdr 终端隔离（`spawn-hc`）、只出站 Go `spawn-node` 节点舰队、FeatureMap 密码学四态真相（[`docs/SPAWN-MANUAL.tree.md`](./docs/SPAWN-MANUAL.tree.md)） |

## 非目标（何时不该用 Spawn）

Spawn 面向需要确定性落地门禁与防崩溃舰队状态的多 Agent 工程团队。如果您的诉求如下，**不建议使用 Spawn**：

- **单机单轮对话助手或 IDE Copilot 壳**：若只在本地跑一个交互式终端会话，直接使用 `claude`、`codex` 或 `gemini` 更轻便。
- **零数据库轻量脚本工具**：Spawn 依赖 PostgreSQL 16+ 承载只追加事件日志、命令队列与 `RefLedger`，不提供 SQLite 或纯内存回退模式。
- **托管式 SaaS 或主观打分榜**：控制面与只出站 `spawn-node` 节点全部运行在自有宿主机；合入裁决严格依赖确定性构建、静态棘轮、沙箱对抗不变量与交错 `paired_ab` 基准，而非主观 LLM 打分。
- **跨 SVN/Mercurial/Perforce 的通用 VCS 抽象层**：D6 为内容寻址存储，仅在 Git 与 Graft 边界保持 100% 双向兼容。

## 链式验证体系与实测基准

### 级联与链式验证架构

Spawn 严格区分 **Evaluate（观测指标）** 与 **Verify（确定性保真证明）**——不仅测模型得分，更要求验证器本身在反向对抗校准下实现零漏放、零误杀：

```text
候选变更
  ├─ L1   (<50 ms)   契约预检、受保护路径守卫、max_prod_net_loc 代码膨胀红线
  ├─ L1.5 (~80 ms)   check-code-health.py 零容忍棘轮（dead_code=0、tagged_unit_variant=0、bool_cartesian_struct=0）+ 文档检查
  ├─ L2   (0.2–60 s) 增量构建、clippy -D warnings、bwrap + tmpfs + PG16 沙箱黑盒与对抗不变量
  ├─ L2.5 (交错采样)  spawn-gate 原生 paired_ab（预热 + 5 轮）：Improved (>=1.05x) | NeutralPlateau | Regressed (<0.95x)
  └─ L3   (链式锁定)  GateStageProgress (10..100) + ProgressDelta 梯度止损 + Ed25519/Merkle verify-chain
```

### 可追溯实测成绩单

以下所有实证数据均已按 SHA-256 链式锁定在 [`evals/verify-bench/data/CHAIN-MANIFEST.json`](./evals/verify-bench/data/CHAIN-MANIFEST.json)（`head_hash = sha256:6a5828852c043f42eb093c42c2152ad8ca2146dabacc5aa47018f3f322a2b611`），可离线 `<50 ms` 一键验真。完整方法论、分模型明细与诚实边界见 [`evals/verify-bench/REPORT.md`](./evals/verify-bench/REPORT.md)。

| 证据链环节 | 实验范围 | 基线（`No-Verify` / `Binary-End`） | Spawn Verify（`Cascaded` / `Chained`） | 实测提升 |
| --- | --- | --- | --- | --- |
| [**Link 1** · 生产 PG](./evals/verify-bench/data/link1_prod_gate_audit.json) | `302` 次现网 `task.gated`（`114` 次实质裁决） | 无门禁直出合入 | 拦下 `74/114` 次缺陷交付；`9/35` 经门禁反馈修复落地 | 进 `main` 前实拦 **`64.9%`** 缺陷 |
| [**Link 2** · 4 模型对照](./evals/verify-bench/data/link2_desktop_4model_68.jsonl) | `68` 组受控实验（`gpt-6.2-sol`、`claude-fable-5-2`、`glm-5-4`、`deepseek-v4-1-flash`） | 干净落地率（`Holdout ∧ Health ∧ 0-Clippy`）：`no_verify` 与 `binary_end` 均仅 `55.0%`（`11/20`）；`binary_end` 反而堆出 `17` 条 clippy 告警与 `T1` `290 LOC` | `spawn_cascaded` 干净落地 **`75.0%`**、`4` 条 clippy、`T1` 仅 `217 LOC`；`chained_modular` **`100%`（`8/8`）** Holdout 通过且 `0` 健康违规 | 干净落地 **`+20 pp`** · clippy **`-76%`** · `T1` 行数 **`-26%`** |
| [**Link 2** · 热路径 `paired_ab`](./evals/verify-bench/data/link2_desktop_4model_68.jsonl) | Python Rust 词法扫描热路径（`T3`，真实 `spawn-gate` `paired_ab`） | `no_verify` 中位 `1.27×`（`3/4` 加速）；`binary_end` 中位 `1.35×`（`2/4` 以 `1.00×` 未优化基线直接混过） | `spawn_cascaded` 中位 **`1.56×`**，**`4/4`（`100%`）** 达成真实加速 | 中位提速 **`+23%`** · `1.0×` 混过率 **`0%`** |
| [**Link 3** · 反向 Verify](./evals/verify-bench/data/link3_negative_verify_12.json) | 5 阶段通用 API Gateway（`~750 LOC`）：`1` 份正确参考 + `12` 个可编译预制对抗突变体 | `No-Verify` 漏放率 **`12/12`（`100%`）**；`Binary-Smoke` 漏放率 **`12/12`（`100%`）** | `Spawn-Cascaded` 漏放率 **`0/12`（`0.0%`）**、参考实现放行 **`1/1`（`100%`）**（`L1.5` `76–81 ms` 独占拦 `M09–M11`、`L2` `157–233 ms` 拦 `M01–M08`、`L2.5` 独占拦 `14.3×` 性能退化 `M12`） | 漏放率 **`100% → 0%`** · 精确率 **`100%`** |
| [**Link 4** · 5 阶段网关](./evals/verify-bench/data/link4_n252_gateway_seed_24.json) | `24` 组 N252 纯 CCR 弱模型（`Seed Lite` + `Seed Dev`）5 模块 ~1,000 LOC 网关实跑 | `Seed Lite` `no_verify` / `binary_end` 对抗盲测均 `8/12`（`66.7%`），`1,079–1,139 LOC`，耗时 `132.1 s` | `Seed Lite` 5 链节 `chained_modular`：**`12/12`（`100%`）** 全绿、仅 **`960 LOC`**、耗时 **`125.6 s`** | 通过率 **`+33 pp`** · 代码 **`-16%`** · 比单体重试更快 |

```bash
# 离线校验 4 环节 SHA-256 证据链（<50 ms）
python3 -I evals/verify-bench/verify_chain.py
# 重跑 12 突变体反向 Verify 校准（约 50 s，零 LLM 调用）
python3 -u evals/verify-bench/gateway_bench.py --mode negative_verify --work-root /tmp/verify-calib
```

## D6：自建内容寻址代码管理器（完全兼容 Git、可直接替代 Git）

### 为什么用 D6 替代逐 Agent 的 Git Worktree

当数十个编码 Agent 并发操作同一大型代码库时，传统 `git worktree` 会立刻遭遇索引锁争用、重复 `.git` 元数据占用、每轮慢速全树快照，以及大文件/构建产物撑爆 packfile 等问题。

Spawn 自建了纯 Rust 内容寻址代码管理器 **D6**（[`crates/spawn-cas/`](./crates/spawn-cas/) + [`crates/spawn-host/src/d6_workspace.rs`](./crates/spawn-host/src/d6_workspace.rs)），从零为高并发 Agent 舰队设计，满足 `#![forbid(unsafe_code)]` 且**工作区路径零 `git` 子进程调用**：

- **不可变 SHA-256 Merkle CAS（`d6-cas-v1` / `commit-v2`）**：每棵目录树（`spawn-tree-v1`）与每次快照（`spawn-snapshot-v1`）都内容寻址落盘在 `<root>/.d6/cas`，分支引用由 PostgreSQL `RefLedger`（`spawn_refs`）与 `fsync` 持久化的 `refs.journal` 事务化协同管理。
- **`O(1)` 瞬时分叉与 COW 物化**：从任意 Agent 分支或快照分叉新工作区（`start {from}`）仅推进一条不可变引用，不拷贝对象包；工作区通过内核 `FICLONE` 写时复制（`clone_or_copy`）秒级物化，不向 CAS 建硬链，且工作区内零 `.git` 目录。
- **Stat 缓存增量 Checkpoint 与纯 Rust 三路 Merkle 合并**：每个 Agent 轮次结束按 stat 元数据增量扫描提交不可变快照（`artifact.committed`），未改文件零重复哈希；`merkle_merge::merge_snapshots` 直接在 Merkle 树上执行遵循 `.gitattributes` 的三路合并。
- **FastCDC v1 大文件分块（`256 KiB–4 MiB`）**：超过 `4 MiB` 的权重、数据集与二进制自动按内容切块（`spawn-chunks-v1`）去重存储，彻底告别 Git pack 膨胀。
- **可选有界 L1 `tmpfs` 内存层**：配置 `SPAWN_D6_TMPFS_ROOT` 即可将活跃 Agent 工作区置于受预算保护的 RAM 层（`SPAWN_D6_TMPFS_BUDGET_MB`），用量达 `>= 80%` 或满 `60 s` 自动落盘，内存紧张时无缝回退磁盘。

### 100% Git 双向兼容与 Graft 主干替代

D6 在语义与对象边界上**与 Git 完全一致**，既可无缝衔接现有 Git/GitHub 生态，也可直接作为 Git 上游的**平滑替代方案**：

- **精确 Git OID 双向投影（`crates/spawn-cas/src/git_oid.rs` + `GitBorderAdapter`）**：所有 `<= 100 MiB` 的 blob 精确映射为原生 Git SHA-1 OID（`> 100 MiB` 切换为 `spawn-pointer-v1`），并在 `spawn_commit_map` 中保持一一对应。
- **所有标准 Git 工具链零改造直通**：`GitBorderAdapter` 导出通过 `git fsck --full --strict` 校验的标准 bundle 与干净的 first-parent 落地提交，因此 `git log --first-parent main`、`git bisect --first-parent`、`git revert -m 1` 与 GitHub PR 流程完全一致。
- **直接替代 Git 上游（`UpstreamPolicy::GraftPrimary`）**：通过作用域安全的 `SPAWN_GRAFT_CONFIG`（按 `<owner>/<repo>` 或 `<owner>/*` 封闭配置 `off` / `mirror` / `primary`），Spawn 可将落地主干直接切至自建 Graft CAS（`refs/for/main` + 密码学 `policy_hash` 证明），未启用时零额外开销。

完整的冻结二进制格式、跨语言黄金测试向量、GC 栅栏与崩溃恢复契约见 [`docs/storage.md#d6-cas-v1`](./docs/storage.md#d6-cas-v1)。

## Spawn 生态

| 仓库 | 角色 |
| --- | --- |
| [`thinkseek/spawn`](https://github.com/thinkseek/spawn)（本仓库） | Rust 核心：`spawn` CLI、D6 CAS 代码管理器、事件日志、Bridge/Observer、mission、落地门禁、看板与 HTTP API |
| [`thinkseek/spawn-node`](https://github.com/thinkseek/spawn-node) | Go `spawn-node`：工作节点守护进程，以及不接触数据库的 edge、节点网关、出站前端，经本地 socket 连接 `spawn serve --ipc` |
| [`thinkseek/spawn-android`](https://github.com/thinkseek/spawn-android) | 看板 API 的 Android 客户端：简报、Feature Map、节点、只读 agent 视图 |
| [`thinkseek/spawn-gate`](https://github.com/thinkseek/spawn-gate) [`v0.3.0`](https://github.com/thinkseek/spawn-gate/releases/tag/v0.3.0) | 独立声明式验证 DAG 与交错 A/B 运行器：`spawn-gate` 与 `spawn-check`，由提交 `ca45fbf026bb5eb2c70bd2e63b9a6fa81bb69ae6` 编译为 Linux x86_64 与 aarch64 静态 musl 二进制 |

上述独立仓库与本工作区之间没有任何 Cargo path/git 依赖或 submodule 耦合。`scripts/rsi/gate-fetch.sh spawn-gate`（或 `spawn-check`）依据 [`deploy/gate/pin-manifest.json`](./deploy/gate/pin-manifest.json) 解析宿主机二进制：严格校验精确字节数与 SHA-256，已校验缓存可离线复用，下载产物以非符号链接 `0755` 原子安装。

## 工作原理

![Spawn 系统架构概览](./docs/assets/spawn-architecture.png)

- **命令队列：** 调用方向 PostgreSQL 队列提交类型化命令（`start`、`input`、`resume`、`stop`）。
- **Bridge 与终端隔离：** **Bridge**（`spawn tick` / `spawn loop`）领取命令、物化 D6 工作区，并在内置 Herdr 终端（`spawn-hc` / `herdr-core`）中启动引擎，agent 终端不持有任何数据库凭据。
- **类型化事件日志与 Observer：** transcript、终端屏幕与退出状态转为类型化事件；**Observer** 判定每个会话的状态（可输入、运行中、阻塞、失败）并写回日志。
- **Mission 与统一落地门禁：** mission 将目标拆分给 worker，由 `spawn integrate` 经 `spawn-gate` 与 `scripts/rsi/gate.sh` 校验后 compare-and-swap 合并推送。
- **共享上下文层：** `spawn_core::coord` 将任务契约、owner/supervisor 决策与封存的 worker 交接存为内容寻址记录，复制到 D6 的 `context` 命名空间并打包为远端 Git 上下文包。
- **可验证链、DAG 计划与漂移检测：** `spawn_core::coord::{chain, dag}`（`spawn context export-chain|verify-chain|plan-waves|verify-dag`）校验因果验收链与波次计划，镜像型 backlog 与 FeatureMap 直接从 `main` 读取，并在进门禁前即时拦下漂移。

## 核心能力

| 领域 | Spawn 提供什么 |
| --- | --- |
| 引擎 | `claude`（`DEFAULT`，未设 `SPAWN_ENGINES` 时默认仅启用它）；`agy`、`codex` 与 `gemini` 均已在 `crates/spawn-core/src/driver.rs` 注册（`command.rs` 接受全部四者），可通过 `SPAWN_ENGINES` 启用 |
| 沙箱 | `agy`、`codex` 与 `gemini` 在 `bwrap` 文件系统视图中运行（`SPAWN_ENGINE_VIEW=required`）；`SPAWN_CLAUDE_SANDBOX=1` 让 Claude Code 同样隔离运行 |
| 工作区 | 纯 Rust `d6`（`D6Workspace`：SHA-256 CAS Merkle 树、FastCDC 分块、PG `RefLedger`、可选有界 `tmpfs` L1、双向 `GitBorderAdapter`、可选 `GraftPrimary`，见[存储后端](#存储后端)） |
| 验证与落地 | 声明式 [`gate.toml`](./gate.toml)（`spawn-gate v0.3.0`）、`scripts/check-code-health.py --enforce`、`GateStageProgress` + `ProgressDelta` 梯度返工、交错 `paired_ab` 基准、`spawn integrate`（`scripts/rsi/gate.sh`）及可追溯 [`evals/verify-bench/`](./evals/verify-bench/REPORT.md) |
| 上下文层 | 契约（`spawn task assign --contract-file` / `spawn task contract`）经 `.spawn/context/` 下发，超过 `6144` B 的远端任务简报外置到 ContextPack 的 `brief.md` 以保持 grant `<= 8 KiB`，并通过 `.spawn/handoff.json` 封存交接与可迁移驻留记忆；`spawn decide` / `spawn context` 检校因果链与 DAG |
| 任务分级 | 三级（`l1`/`l2`/`l3`）：按难度路由至性价比最优 preset，屡次返工自动升级（[docs/SPAWN-MANUAL.tree.md](./docs/SPAWN-MANUAL.tree.md)） |
| Feature Map | `spawn features` 同步 `docs/feature-map/registry.json`，以 Rust/TS/Python/Go 代码图检查依赖（`check --deps enforce`），并构建自底向上密码学证明汇总（`spawn features verify`） |
| 节点 | 只出站 Go `spawn-node` v1 worker 通过 `spawn node enroll-token` 注册，支持排空/吊销/逐台自动升级（`spawn node release`）、每节点守护终端（`guardian.ensure`），并承担远端门禁（`SPAWN_GATE_REMOTE=node` 或 `node-required`）与实时远端 agent（`spawn-node-bridge.v1`；[docs/node-protocol-v1.md](./docs/node-protocol-v1.md)） |
| 看板与 API | `spawn serve` 提供中英双语 PWA 控制台与 HTTP API（[docs/api.md](./docs/api.md)）；`--ipc` 通过 `0600` Unix socket 向 `spawn-node front` 暴露同一 API |
| 网页 UI | 五主入口控制台：驾驶舱总览（`#/fleet`）、项目（`#/missions` 与 `#/features` 能力导图 / 主干 / 架构 / 四态列 / 覆盖率）、严格双屏 Agents Swarm 控制台（`#/agents` 总览；`#/agents?terminal=<node>/<local>` 独立满屏 `xterm.js` PTY）、会话（`#/sessions`）、自动化（`#/automation`）与设置（`#/settings` 只读 Keep 真相、`#/cost`、`#/hardware`、`#/grading`、`#/scorecard`） |
| 访问控制 | 非回环地址必须配置 `SPAWN_SERVE_TOKEN`；`spawn serve viewer-token` 签发短期只读 token；`spawn serve device-token` 或控制台签发可吊销的单设备持久 cookie（`/api/auth/*`） |

## 依赖

| 工具 | 版本 | 用途 |
| --- | --- | --- |
| Rust | 1.95 | 编译（`rust-toolchain.toml`） |
| PostgreSQL | 16+ | 事件日志、命令队列、`RefLedger`、视图 |
| git | 2.43+（启动时检查） | Git 边界投影、外部镜像、落地提交 |
| Claude Code | 当前版本 | 默认引擎 |
| `agy`、`codex`、`gemini`、`bwrap` | 可选 | 备选引擎与沙箱视图 |

## 安装

```bash
cargo install --path crates/spawn-cli   # spawn
cargo install --path crates/spawn-hc    # spawn-hc，安装在 spawn 同目录
```

## 快速开始

### 零密钥本地体验（无需 LLM API Key）

只需本地 **PostgreSQL 16+**（已预建 `spawn` 角色与数据库）加 **Node.js + pnpm**（一次性编译前端资源）即可完整体验数据库初始化、宿主机体检、CLI 状态视图与实时 Web 控制台——回环地址无需任何 LLM API Key、远端节点或 `SPAWN_SERVE_TOKEN`：

```bash
# 1. 指向本地 PostgreSQL 16+ 数据库（必须带密码，受限角色密码由其派生）
export SPAWN_DATABASE_URL=postgres://spawn:demo_local_pass@127.0.0.1:5432/spawn

# 2. 初始化事件日志与 mission 表结构、探测宿主机能力、查看实时状态
spawn init-db
spawn doctor
spawn status

# 3. 编译一次前端静态资源并在回环地址启动本地控制台
(cd web && pnpm install --frozen-lockfile && pnpm build)
spawn serve --address 127.0.0.1:8787 --web web/dist
# 在浏览器打开 http://127.0.0.1:8787/#/fleet
```

### 启动首个 Agent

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
| `SPAWN_ENGINES` | `claude` | 启用的引擎列表（逗号分隔）；已注册驱动为 `claude`（默认）、`agy`、`codex` 与 `gemini`（`crates/spawn-core/src/driver.rs`） |
| `SPAWN_AGY_MODEL` | 不设 | agy 的模型；不设时拒绝启动 agy |
| `SPAWN_ENGINE_VIEW` | `required` | 沙箱策略：`required`、`container` 或 `off` |
| `SPAWN_WORKSPACE_BACKEND` | `d6` | 仅接受 `d6`（或未设/空串）；已退役值（`git`、`auto`、`cow`、`overlay`、`d6-shadow`）fail-closed 拒绝 |
| `SPAWN_GRAFT_CONFIG` | 不设 | 可选 `0400`/`0600` JSON，按仓库启用 `GraftPrimary` / `mirror` 上游路由（未配零开销） |
| `SPAWN_HERDR_MODE` | `core` | 仅支持 `core`（同级内置 `spawn-hc`；`legacy` 已退役） |
| `SPAWN_JUDGE_URL` | 不设 | 可选判定服务；不设时只用规则判定 |
| `SPAWN_SERVE_ADDRESS` | `127.0.0.1:8787` | `spawn serve` 绑定地址 |
| `SPAWN_SERVE_TOKEN` | 不设 | Bearer token；非回环地址必填 |

`SPAWN_TERMINAL_BACKEND` 只接受 `herdr`，`tmux` 会被拒绝。SIGHUP 重载会重新读取 `SPAWN_RELOAD_FILE`（由各 unit 设置）指向的文件，只改 [docs/ops.md](./docs/ops.md) 列出的限额（“Limits a SIGHUP reload changes in place”）；改动其他设置会使整次重载被拒绝。各模块专属变量归属对应契约文档（[docs/ops.md](./docs/ops.md)、[docs/storage.md](./docs/storage.md)、[docs/node-protocol-v1.md](./docs/node-protocol-v1.md) 与 [docs/SPAWN-MANUAL.tree.md](./docs/SPAWN-MANUAL.tree.md)）。

## 存储后端

| 后端 | 说明 |
| --- | --- |
| `d6`（默认且唯一） | 纯 Rust 自建内容寻址代码管理器：SHA-256 对象、大文件 FastCDC 分块（`256 KiB–4 MiB`）、Merkle 树、ref 存于 PostgreSQL `RefLedger` + `.gc-fence`、可选有界 `tmpfs` L1（`SPAWN_D6_TMPFS_ROOT`）、存放协调记录的 `context` 命名空间、双向 Git 边界投影（`GitBorderAdapter`）及可选 `GraftPrimary` 上游替代（[docs/storage.md#d6-cas-v1](./docs/storage.md#d6-cas-v1)） |

工作区根目录在首次启动时写入 `<root>/.spawn-workspace-backend`（`d6`）；已退役的后端取值或标记（`git`、`auto`、`cow`、`overlay`、`d6-shadow`）以及未标记的遗留根目录会 fail-closed 拒绝（[docs/ops.md#deploying](./docs/ops.md#deploying)）。可选项：`SPAWN_SHARED_BUILD_CACHES=1` 让各工作区共享 npm、pip、uv、Go、ccache、sccache 与 zig 缓存。

`spawn loop` 每分钟检查工作区根目录、`TMPDIR`、根盘及每块数据盘的剩余空间。`spawn storage disks [--json]` 显示内存（L0 层）、各盘类别及放置建议。`spawn gc` 清理数据库与旧发布；`spawn gc --host` 清扫本机临时目录，内存优先（`--all`：两者都做），不加 `--apply` 时只演练（[docs/storage.md](./docs/storage.md)，“Disk room”与“Systemic Auto-GC”）。

## 命令

`spawn --help` 列出全部命令；`spawn <命令> --help` 打印该命令的动词与参数，不打开数据库。

| 分组 | 命令 |
| --- | --- |
| 安装与体检 | `init-db`、`config`、`doctor`、`auth`、`version`、`ops`（`upgrade`、`watchdog`、`controller`、`maintenance`、`patrol`、`credential-health`、`relay`） |
| 运行舰队 | `tick`、`loop`、`integrate`、`serve [--ipc]`（及 `serve viewer-token`、`serve device-token`）；`run` 由 Bridge 在终端中启动 |
| 与 agent 交互 | `submit`、`say`、`ack`、`agent`（Herdr 终端：`ls`、`snapshot`、`events`、`send`、`keys`、`interrupt`、`wait`、`queue`） |
| 查看 | `status`、`fleet`、`tail`、`alerts`、`alert`、`scorecard` |
| Mission 与上下文 | `mission`、`task`（含 `commits`、`diff`、`land`、`contract`、`remote`）、`resident`、`project`（`project up`）、`objective`、`verify`、`follow-up`、`decide`、`context`（`show`、`export-chain`、`verify-chain`、`plan-waves`、`verify-dag`、`preflight`） |
| 分级与代码图 | `grade`、`features`（含 `graph`、`plan-waves`、`verify`）、`prov` |
| 节点与存储 | `node`（含 `enroll-token`、`release`、`drain`、`revoke`）、`remote-agent`（`enqueue`、`status`、`recover`）、`storage`（含 `disks`、`reconcile`、`gc`、`verify-bundle`）、`gc`（`--host`、`--all`）、`backup`、`store`、`source`、`scratch`、`commit-map`、`mask`、`mask-hook` |

节点发布：`spawn node release <tag>` / `spawn node release off` 经心跳协议阶段化推进逐台舰队自动升级（`#464`）；`scripts/fleet-build-manifest.sh` 打包 `spawn-node`（或完整 Spawn）构建并写出带 checksum 的 `release.manifest`；`scripts/fleet-sync-node.sh --manifest <file|url>` 把它拉到节点上：校验 checksum、替换二进制、重启 unit，健康检查失败时回滚。`spawn node list` 显示每个节点上报的版本与构建 SHA（`--json`：`node_version`、`build_sha`）。

## 开发

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace            # PostgreSQL 测试需要 SPAWN_TEST_DATABASE_URL
spawn features check --purity enforce --deps enforce
python3 -I scripts/check-docs.py  # 文档链接、锚点、中英文一致、校验和与注册表门禁
python3 -I scripts/check-code-health.py --enforce
python3 -I evals/verify-bench/verify_chain.py
```

落地门禁对一棵树跑全部检查：`scripts/rsi/gate.sh $PWD/.git HEAD HEAD $PWD/rsi/scenarios`（构建、clippy、测试、`scripts/e2e.sh`、黑盒场景、web 构建），增量 PR 检查通过 `spawn-gate verify --manifest gate.toml --profile ab-pr --git-base origin/main` 运行。

## 文档

[`docs/SPAWN-MANUAL.tree.md`](./docs/SPAWN-MANUAL.tree.md) 是 `thinkseek/spawn` **唯一设计权威（SSOT）**，配 5 份正交专题契约文档并由 `scripts/check-docs.py` 全自动防漂移机检（编码代理入口规范见 [`AGENTS.md`](./AGENTS.md)）。

| 文档 | 内容 |
| --- | --- |
| [docs/SPAWN-MANUAL.tree.md](./docs/SPAWN-MANUAL.tree.md) | **唯一设计手册（SSOT）**：核心域封闭 ADT、薄控制面与同构节点、每节点守护、L0–L4 事件视图、Web 双屏宪法、历史墓碑与 12 crate 边界 |
| [evals/verify-bench/REPORT.md](./evals/verify-bench/REPORT.md) | **链式验证体系实证报告**：4 环节 SHA-256 可追溯数据集（`302` 次生产 PG 门禁、`68` 组 4 模型对照、`12` 突变体反向 Verify 校准、`24` 组 5 阶段 API Gateway 实测） |
| [evals/runtime-stress/README.md](./evals/runtime-stress/README.md) | 零 Mock 端到端 Runtime 压测套件（`S1–S6`），直连真实 `spawn`、`spawn-hc`、PG16 与 D6 工作区 |
| [docs/api.md](./docs/api.md) | 控制面入口契约：全部 HTTP 路由（`37` GET + `15` POST + 表外端点）、本地 UDS IPC（`core.sock`、`spawn-ipc-v1`）静态路由 → PG 角色 → 连接池矩阵及 CLI 孪生命令（英文） |
| [docs/node-protocol-v1.md](./docs/node-protocol-v1.md) | `spawn-node` v1 签名线协议、`GuardianBeat`、`spawn-node-bridge.v1` 终端桥（`guardian.ensure`）、远端 `JobKind::Agent`（AR-5B/5C）及 `spawn-e2e-v2` / PKCS#8 Ed25519 矩阵（英文） |
| [docs/storage.md](./docs/storage.md) | 统一存储契约：纯 D6 自建内容寻址代码管理器、D6 CAS 二进制 / Merkle / FastCDC v1 格式与有界 L1 `tmpfs`（`#d6-cas-v1`）、盘空间守卫、3 层 Auto-GC（`spawn gc`）、R2 加密备份与 `fm-cas/v1` 可恢复键（英文） |
| [docs/feature-map.md](./docs/feature-map.md) | FeatureMap 4 态证据阶梯、能力导图布局引擎、覆盖率/野文件边界与 `spawn prov` 全文件溯源（英文） |
| [docs/ops.md](./docs/ops.md) | 运维配置与升级契约：引擎配置（`claude`/`agy`/`codex`/`gemini`）、模型槽固定、连接池、SIGHUP 原地重载限额、Bridge 分片、热/冷升级边界、Expand-Contract 兼容性、平滑自升级与回滚手册（英文） |
| [deploy/systemd/README.md](./deploy/systemd/README.md) | systemd user unit、socket 激活、Keep 凭据迁移、排空与重载、部署（英文） |
| [deploy/backup/README.md](./deploy/backup/README.md) | 离机 PostgreSQL 备份、加密归档包、Cloudflare R2 对象锁与恢复演练（英文） |

## 许可证

Apache-2.0
