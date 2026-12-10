# Spawn 技术方案与接口契约

结论：Spawn 用 12 个 Rust crate（见 [architecture.md](./architecture.md) §2）与同仓 Go `spawn-node` 控制面单元连接现成组件：`spawn-core` 不碰 IO，只定义类型、端口与编排逻辑；实现层分别是 PostgreSQL、HTTP/UDS 判定（`spawn-jev`）、Herdr（`spawn-hc` 内置 `herdr-core`）与纯 Rust D6 CAS 工作区、`BwrapView`/`ContainerView` 沙箱视图（`spawn-host`）；`spawn-cli` 做装配，配套二进制 `spawn-hc` 将 `herdr-core` 的异步运行时进程外隔离（Spawn 自身源码同步阻塞，不写 `async`）。本文描述 crate 边界、ADT、端口契约、SQL 对象与验收口径。

## 1. 模块边界

| crate | 职责 | 不允许 |
| --- | --- | --- |
| `spawn-core` | ADT、端口、控制流 episode 回放、分级路由、能力图纯度校验、事件归一、Bridge、Observer、内存实现、一致性套件 | 文件、网络、进程 IO；依赖驱动 |
| `spawn-postgres` | `EventLog` 与 `CommandQueue` 实现、`schema.sql` | 编排逻辑、投影规则 |
| `spawn-jev` | 判定 HTTP 客户端（直连或 `SPAWN_OUT_SOCK` UDS） | 持有会话状态 |
| `spawn-host` | 嵌入式 `herdr-core`（独立 `spawn-hc.service`）/ `HerdrPool`（legacy `herdr` 与 `tmux` 均已移除并 fail-closed 拒绝）、`herdr_witness`、`BwrapView`/`ContainerView`（`inherit_host=auto`）、纯 Rust `d6`（`D6Workspace`）工作区、extent 克隆与互斥拷贝（`reflink.rs`）与 transcript 归档适配 | 解释事件内容 |
| `spawn-cas` / `spawn-kdf` / `spawn-codegraph` / `spawn-node-proto` / `spawn-node-gateway` / `ghostty-vt` / `spawn-hc` | CAS/Merkle 存储、KDF、代码图、v1 线协议与签名网关、VT 仿真、进程外 `herdr-core` 守护进程（完整 12 crate 清单见 [architecture.md](./architecture.md) §2） | 越权跨越控制核或持有主库直连（`spawn-node-gateway` 仅限受限网关角色） |
| `spawn-cli` | 子命令、本地 IPC / 控制面服务端与配置装配 | 越过 `spawn-core` 端口边界解释内部业务规则 |

依赖单向（`spawn-hc` 仅链接 `herdr-core` 与 `ghostty-vt`，与 `spawn` 二进制完全进程外隔离）：

```text
spawn-core
  ├─ spawn-postgres (──> spawn-kdf)
  ├─ spawn-jev
  ├─ spawn-host (──> spawn-cas)
  └─ spawn-codegraph
        ↑ 只有 spawn-cli 依赖上述全部同步实现层及 spawn-node-proto
```

`spawn-core` 共 31 个公开模块（29 个常驻模块 + 2 个位于 `testing` feature 下的 `contract` 与 `memory`，以 `crates/spawn-core/src/lib.rs` 的 `pub mod` 清单为权威）：`agent_events`、`agent_queue`、`bridge`、`command`、`control`、`coord`（含 `coord::chain` 与 `coord::dag`）、`driver`、`driver_codex`、`event`、`feature_coverage`、`feature_deps`、`follow_up`、`grading`、`id`、`ingest`、`mask`、`message`、`mission`、`node_proto`、`observation`、`observe`、`port`、`redact`、`screen`、`server_error`、`shell`、`time`、`transcripts`、`tui`。

## 2. 身份与 ID

事件流是映射的唯一来源。Bridge 每绑定一个原生对象就追加一条事件，恢复时折叠得到当前映射。

| ADT | 前缀 | 说明 |
| --- | --- | --- |
| `AgentId` | `agent_` | 长期逻辑身份 |
| `SessionId` | `session_` | 连续历史，跨引擎与终端存活 |
| `ExecutionId` | `exec_` | 一次计算，绑定一个终端与工作区 |
| `TerminalName` | `spawn-` | Herdr 终端名（`spawn-hc` / `herdr`），由 `ExecutionId` 派生 |
| `CommandId` | 数字 | 命令序号，PG 自增 |
| `Principal`、`IdempotencyKey`、`BranchName`、`CommitId` | 无 | 外部原文包装 |
| `WorkspaceId` | 无 | 必须形如 `<sandbox>:/<path>` |

Session 与 Agent 一一对应：一个 Agent 只有一个 Session，一个 Session 只属于一个 Agent。`session_id` 只作为日志的列保留（日志不可改，各组件照旧传它），不是独立的实体。PostgreSQL 用 `spawn_agent_sessions(agent_id 主键, session_id 唯一)` 记下每个 Agent 首次写入的 Session，`spawn_append_trusted`（所有追加与提交都经过它）拒绝任何其他配对（`42501`）；靠的是两个唯一键，所以两个并发的首次写入不会都成功。迁移从已有日志回填，违反规则的配对以 warning 报出，保留各自的首个配对，日志不动。

校验规则：

| 规则 | 实现 |
| --- | --- |
| 前缀与字符集 | `label!` 宏统一校验：1–256 字节、无控制字符；带前缀的 ID 在前缀后只允许 `[A-Za-z0-9_-]+` |
| 工作区形态 | `check_workspace`：必须含 `:`，冒号前非空，路径以 `/` 开头 |
| 无前缀类型 | 两参形式转调三参形式，传入 `|_raw| Ok(())` |
| 失败处理 | 返回错误，不 panic |

时间统一 `bigint` 毫秒。`Timestamp(i64)` 提供 `plus` 与 `since`；`Clock` 是 trait，`SystemClock` 与 `ManualClock` 实现，测试注入固定时钟。

## 3. 事件协议

信封 `NewEvent { agent_id, session_id, execution_id, source, source_event_id, kind }`，写入返回 `EventRecord { position, session_seq, recorded_at, event }` 与 `Appended { record, inserted }`。

`Source`：Claude、Bridge、Observer、Gateway、Control。读日志时，来源是本版本不认识的名字（已删除的写入方，例如 `layerfs`、`codex`）的记录被跳过，每个名字警告一次，读取不中断；`timeline` 照原样显示来源。

| 事件名 | 产生方 | 载荷 |
| --- | --- | --- |
| `session.native_started` | Bridge（新会话由它命名，引擎启动前记，不带版本）；会话记录（每个执行读到的第一行带 `version` 的会话记录行，键 `<exec>:engine_version`，恢复也记） | engine、native_session_id、transcript_path；可选 engine_version（引擎版本，取自 Claude Code 写在会话记录行上的 `version`；旧记录没有它照样能读，未设时不写） |
| `session.native_ended` | 无；保留它以读取日志里已有的行 | reason |
| `session.linked` | Bridge | parent_session_id |
| `message.received` | 会话记录（transcript） | 无 |
| `message.typed` | Bridge（它打字的文本末尾带该命令的标记 `[spawn message #<id>]` 时，暂存之后、`typing` 之前记一次，键 `cmd_<id>:message`；旧版本 Spawn 打的字没有它） | command_id |
| `message.taken` | 会话记录（不是工具结果的用户行里有某命令的标记：该消息被引擎接收；每个标记一条，键 `<行 uuid>:taken:<id>`） | command_id |
| `notice.typed` | 无；保留它以读取日志里已有的行（主线不再合入运行中的工作区） | through |
| `notice.received` | 无；保留它以读取日志里已有的行 | 无 |
| `notification.received` | 无；保留它以读取日志里已有的行 | notification_type |
| `tool.started` | 会话记录 | tool_name、tool_use_id、summary（可选：调用的关键输入，只留不可能是凭证的词：Bash 去掉 `cd X &&` 与 `NAME=value` 前置后的前几个词，至多 4 个，遇到 `-` 开头的参数、含 `@ : = ' " ` $ \` 的词、8 字符以上且字母数字混合的词或命令结束即停，余下记作 `…`；`echo`、`printf`、`read`、`sudo`、`su`、`sshpass`、`passwd`、`export`、`eval`、`set`、`env` 只留程序名；路径与主机逐段检查，段内字母数字混合的上限为 16 字符；按设计仍会保留的：前几个位置参数里不足 8 字符、或纯字母、或纯数字的词；Grep 的模式整体合格才留；WebFetch 只记主机；其上仍经脱敏，至多 160 字符）、summary_whole（可选，默认 false：summary 即调用的全部输入，没有省掉任何词或前置、未被脱敏或截断，界面只折叠这样的重复调用） |
| `tool.completed` | 会话记录 | tool_use_id、duration_ms |
| `tool.failed` | 会话记录 | tool_use_id、error |
| `turn.stopped` | 会话记录（`turn_duration`、中断） | input_tokens、output_tokens |
| `turn.failed` | 会话记录（API 错误行） | error |
| `job.started` | 会话记录：启动后台任务的工具结果（Bash 的 `toolUseResult.backgroundTaskId`，含超时或为送达消息被移到后台的命令；Monitor 的 `taskId`；后台 Agent 的 `agentId`，`isAsync` 且 `status` 为 `async_launched`，或派生到后台的 Skill，`status` 为 `forked`、`background`）；`SendMessage` 恢复已结束的 Agent（结果带 `resumedAgentId`）是同一 id 的又一次运行；键 `job:<id>:started:<tool_use_id>`，每次运行一条 | job_id、kind（`bash`、`monitor`、`agent`）；开始时间即记录时间 |
| `job.ended` | 会话记录：引擎的 `<task-notification>`（头部带 `<status>`，或 Monitor 的 `[Monitor expired …]` 事件），以引擎交给代理的那份为准：`queued_command` 附件或用户行（`queue-operation` 不读：它也排着子代理任务的通知，并可能早于启动该任务的工具结果写下）；Agent 的通知若说 `is waiting on its own background work`（暂停，自己的后台工作还在跑，会再通知）不算结束；成功的 `TaskStop` 结果；键 `job:<id>:ended:<通知摘要>`（两处副本字节相同，记一条；同一 Agent 下一次运行的通知不同，另记一条），`TaskStop` 为 `job:<id>:stopped:<tool_use_id>` | job_id、how（`completed`、`failed`、`killed`、`stopped`、`expired`，不认识的状态为 `ended`） |
| `execution.started` | Bridge | engine、workspace、command_id（终端总是 `spawn-<execution>`，由执行推出，不记录；旧记录里的 terminal 照常读入）；本次启动新建了分支时另有 fork（from：`main` 或启动的 `from`，跨主机删除之前的旧记录里还可能是 `spawn/<agent>`；commit：分支起点） |
| `execution.ended` | Bridge | cause、exit_code；Bridge 结束一个已无自己的 runner 在跑的执行时另带 evidence（主机看到了什么、哪条命令发现的） |
| `execution.unmounting` | Bridge（结束流程过了最后一次 checkpoint 与 terminate、卸载之前；键 `<exec>:unmounting`） | — |
| `command.step` | Bridge（命令处理的一步，键 `cmd_<id>:<step>`） | command_id、step（`mounted`、`mount_released`、`typing`、`typed`）、workspace（`mounted`/`mount_released` 带） |
| `execution.end_stalled` | Bridge（最后一次 checkpoint 连续失败 20 次，每个执行一次） | cause、exit_code、failures、error |
| `artifact.committed` | Bridge；`spawn-cli` 的 `main_merge.rs`（集成器的冲突裁决与投递前把 `main` 合入闲置工作区，source 记为 bridge） | reason（`tool_completed`、`turn_stopped`、`execution_ended`、`base_merged`）、artifact；`base_merged` 另带 files |
| `merge.conflicted` | Bridge（启动或恢复时合入 `main` 冲突，marked 为 false：分支不动）；`main_merge.rs`（把 `main` 合入闲置工作区冲突，内容冲突处写下冲突标记时 marked 为 true） | files、marked |
| `command.accepted` | Gateway 事务 | command_id |
| `command.finished` | Worker | command_id、succeeded、error |
| `screen.observed` | Bridge | state、evidence |
| `observation.recorded` | Observer | observation |
| `control.recorded` | 控制流（任务函数） | record（`{type, ...}`，见 fleet-architecture.md §10.1） |

`turn.stopped` 只表示模型本轮停止，不等于任务完成。任务完成只由 `SemanticState::Completed` 表达。

去重：`(session_id, source, source_event_id)` 唯一。Bridge 重读同一会话记录行返回既有记录，`inserted = false`。

脱敏：日志保存的自由文本（`tool.failed`、`turn.failed`、`execution.end_stalled`、`command.finished` 的 error，`screen.observed` 的 evidence，`tool.started` 的 summary，`observation.recorded` 里 observation 的 human_question、attention_reason 与 evidence 中的字符串）在追加前经 `spawn_core::redact::redact_event` 处理：`sk-…`、`ghp_…`（及 GitHub 其他 `gh?_` token）、`github_pat_…`、`AKIA…` 形状的密钥，`Bearer <token>` 的 token，凭证类请求头的值（`Authorization:`、`Proxy-Authorization:` 不论 scheme，`Basic`、`token` 等 scheme 词保留；`Cookie:`；名字以 `-token`、`-key`、`-secret`、`-password` 结尾的头，如 `x-api-key`、`PRIVATE-TOKEN`、`X-Auth-Token`），URL userinfo 里的密码（`scheme://user:[redacted]@`，密码可含 `@` 或 `/`，取查询串之前最后一个 `@`），名字以 `TOKEN`、`SECRET`、`KEY`、`AUTH`、`CREDENTIALS`、`COOKIE` 结尾或含 `PASS`（故含 `PASSWORD`、`PASSWD`）、`PWD`（不分大小写）的赋值的值与同名 JSON 键的字符串值，命令行的凭证参数（`-u`/`--user user:pass` 的密码、`--password v`、`sshpass -p v`、`mysql`/`mariadb` 行上的 `-pv`），以及 PEM 私钥（`-----BEGIN … PRIVATE KEY-----` 到 `-----END …-----` 的整块；只见一个标记时，连同它旁边的 base64 行；没有标记时，单独成行、60 个字符以上且大小写兼有的 base64 行；行的两侧可有终端画的边栏：空格、`│ ┃ ║ |`、`⎿`，以及后跟 `→`、`:` 或边栏字符的行号），都换成 `[redacted]`。脱敏改动了的 `tool.started` summary 不再算完整（`summary_whole` 置为 false）。两个存储（PostgreSQL 与内存实现）都在 `append` 与 `finish` 里做，任何写入方都绕不过去；标识符、路径和 `control.recorded`（任务源 URL、提示词会被折叠读回）不动。

## 4. 端口契约

`spawn-core::port` 定义六个 trait 与错误类型。

| trait | 方法 | 语义 |
| --- | --- | --- |
| `EventLog` | `append` | 追加一条事件，去重返回既有记录 |
| | `read_global(after, limit)` | `position > after` 的全部事件，位置可见性单调 |
| `CommandQueue` | `submit(principal, submission)` | 幂等提交，同时写 `command.accepted` |
| | `claim(worker, ttl)` | 领取最老且无活跃租约的会话首条命令 |
| | `finish(claimed, outcome)` | 记录结果并写 `command.finished` |
| `WorkspaceStore` | `ensure_branch(branch, from)`、`mount`、`commit`、`unmount` | 工作区的四个动作；`ensure_branch` 返回 `Existing` 或 `Created(Fork)`，新分支建在 `from`（另一个 agent 的分支头或完整 commit id，`ForkFrom::parse` 校验）或基线，已有分支忽略 `from`；`commit` 返回 `Created(CommitId)` 或 `Unchanged` |
| | `merge_base(workspace)` | 把基线（源的 `main`）合进已挂载、处于两轮之间空闲的工作区的分支（Bridge 不调用；集成器判 `conflict` 时、调度器给活着的 worker 键入任务前调用，见 spawn-cli 的 `main_merge`）：`Current`、`Merged{commit,files}` 或 `Conflicted{files,marked}`；内容冲突把带冲突标记的合并写进目录（`marked`），等标记解决后的 checkpoint 提交合并；目录与分支不符、或标记表达不了的冲突什么都不改。默认实现返回 `Current`（内存实现可配置结果） |
| `TerminalHost` | `start`、`stage_text`、`submit_staged`、`submit_text`、`send_keys`、`is_alive`、`runner`、`capture_tail`、`read_from`、`write_new`、`terminate`、`terminate_waits` | 终端生命周期、两阶段输入（`stage_text` / `submit_staged`）、屏尾读取与读写引擎文件（`write_new` 只建不改：路径上已有东西时返回 false，文件整体出现或不出现；`terminate_waits` 为真的实现（`HerdrCoreHost` / `HerdrPool`）其 `terminate` 交由后台线程等待进程退出，不占串行循环）；`start` 之后每个方法都再传一次 `WorkspaceId`，实现层不在进程间保存状态 |
| `TranscriptArchive` | `copies`、`read`、`append(copy, at, bytes)`、`put_progress`、`progress` | 原生会话记录的存档（见 [storage.md](./storage.md#the-transcript-archive)）：每个 agent 的每个原生会话有编号的副本，副本只增长，`at` 不等于副本当前长度的追加被拒，已存的字节从不改写；每个原生会话一条进度记录（归档到哪、何时读过、缺的第一行的时间），本地实现在 `<root>/.transcripts`，进度记录在 `<root>/.transcripts-progress` |

错误类型：

| 类型 | 取值 |
| --- | --- |
| `StoreError` | `LeaseLost{command,attempt}`、`Rejected`、`Corrupt`、`Backend` |
| `WorkspaceError` | `Refused{code,message}`、`Unavailable` |
| `TerminalError` | 单字段消息 |
| `ArchiveError` | 单字段消息 |

并发规则：`append` 串行化；PG 实现用 `pg_advisory_xact_lock` 保证同库写入顺序，并用唯一索引兜底。

## 5. Agent Bridge

Bridge 做四件事：领取命令、启动与恢复执行、投递文本、提交工作区。

| 命令 | 行为 |
| --- | --- |
| `Start{engine,prompt,parent_session_id,from,model,charter}`（`charter` 是 supervisor 新原生会话所给章程的哈希，只供控制层记录，Bridge 不读） | 检查会话是否已有执行 → 开分支（`ensure_branch(branch, from)`；分支已存在时 `from` 被忽略并在 tick 报告里警告，`from` 解析不到 commit 时命令失败）→ 干净时把 `main` 合入分支（`merge_main_clean`，冲突时分支不动并记 `merge.conflicted`）→ mount，写 `command.step{mounted}` → 写 `execution.started`（新分支带 fork；这之前的追加失败时卸载并记 `mount_released`）→ 启动终端 → Claude 走屏尾等待投递。终端启动失败走结束流程，原因记为 `Lost` |
| `Input{text}` | Ready 才 `send-keys`；键入前写 `command.step{typing}`，成功后写 `{typed}`。屏尾非 Ready（或终端还活着、抓屏一直失败）时：人和 supervisor 的输入等轮次——写一次 `command.step{waiting}`（键 `<command>:waiting`），命令不结束，等下一次 Ready 读数再键入；循环自己的输入（principal 为 `spawn-dispatch`、`spawn-integrate`、`spawn-liveness`）照旧立即拒绝（`pane state <state> does not accept input`），排在等待中的输入之后的也立即拒绝。会话没有执行时立即失败 |
| `Stop` | 走结束流程，原因记为 `Stopped`；最后一次 checkpoint 失败时工作区不卸载 |
| `Discard` | 同 `Stop`，但最后一次 checkpoint 失败也卸载工作区，未提交的内容丢失；只由人或 supervisor 在 `execution.end_stalled` 之后发出 |
| `Resume{prompt,model}` | 复用最近的原生会话 id，新 Execution，逻辑 Session 不变 |

引擎注册表有三个驱动（`crates/spawn-core/src/driver.rs` 的 `DRIVERS`）：`claude`（默认，`event::ENGINE` = `"claude"`）、`agy`（Antigravity CLI，`AgyDriver`）与 `codex`（`crates/spawn-core/src/driver_codex.rs` 的 `CodexDriver`）。`Start` 的 `engine` 可省略，省略时取默认 `claude`；命令反序列化器（`command.rs` 里名为 `claude_only` 的函数，名字是历史遗留）接受任何已注册驱动 id（`claude`、`agy`、`codex`；`command.rs` 测试直接反序列化 `engine: "agy"`），只有未知引擎名才解析失败，错误信息列出全部已注册 id。`execution.started` 与 `session.native_started` 仍带 `engine` 字段，供 `agent_executions` 视图展示，代码不按它分支；读旧记录时 `driver_or_default` 把未知引擎名回落到 `claude`，记录照样能读。主机实际启用哪些引擎由 `SPAWN_ENGINES`（`runtime.rs::engines_for`，默认 `claude`，只对未知名字报错）或 `spawn.toml` 的 `[engines]` 决定：TOML 面只建模 `claude` 与 `agy`——`claude` 默认启用，`agy` 需 `[engines.agy] enabled = true`（`spawn init` 探测到 agy 程序或 `~/.gemini/antigravity-cli` 时生成该启用块）；`codex` 经驱动注册表与 `SPAWN_ENGINES` 可用。各引擎的启动参数由各自驱动生成：

| 引擎 | 启动参数要点（构造函数见源码） |
| --- | --- |
| Claude（`claude`，默认） | `claude_arguments`：`--ax-screen-reader --allow-dangerously-skip-permissions --settings <内联 JSON> (--session-id <uuid> \| --resume <uuid>)` |
| Agy（`agy`） | `agy_arguments(model, cwd, resume)`：恢复时 `--conversation <id>`；恒带 `--model <model>`、`--dangerously-skip-permissions`、`--settings <内联 JSON>`（`{"trustedWorkspaces":[<cwd>],"toolPermission":"always-proceed"}`） |
| Codex（`codex`） | `codex_arguments(model, cwd, resume)`：恢复时以 `resume <id>` 开头；可选 `--model <label>`、`--cd <dir>`；恒带 `--dangerously-bypass-approvals-and-sandbox --no-alt-screen --no-daemon`，恢复 id 作为末尾位置参数 |

引擎模型（[fleet-architecture.md §3.3](fleet-architecture.md#33-engine-models)）：`Start`/`Resume` 的可选 `model` 是模型档位，`default` 或 `cheap`；不写就沿用该会话上一次执行的档位（从 `execution.started` 的 `model` 折叠，默认档位不写进记录），从没跑过的会话用 `default`。内联 `--settings` 由 `claude_settings(relay, profile)` 生成：Claude Code 把它合并在用户 settings 之上，键以内联为准，`env` 按名字逐个合并（2.1.318 实测：内联 `env` 只写基址和 haiku 槽位时，主模型和 `ANTHROPIC_AUTH_TOKEN` 仍来自 `~/.claude/settings.json`），所以网关 token 不经过 Spawn。配置了模型中继（`SPAWN_MODEL_RELAY`，跑 `spawn-model-relay` 的主机设为 `http://127.0.0.1:8791`；不设或 `off` 即不用中继，两档都不写 `env`，`cheap` 启动失败）时 `env` 写 `ANTHROPIC_BASE_URL` 指向中继、`ANTHROPIC_DEFAULT_HAIKU_MODEL` 为小模型（`SPAWN_SMALL_MODEL`，默认 `deepseek-flash`）；`cheap` 另把 `ANTHROPIC_MODEL` 与 opus、sonnet 槽位设为 `SPAWN_CHEAP_MODEL`（默认 `deepseek-flash`）。每次启动前 Bridge 先连一下中继：连不上时 `default` 不写 `env`、照 Claude Code 自己的设置跑并在 tick 报告里警告，`cheap` 直接失败。

凭证：引擎以主机用户身份运行、处于 bypass 模式，内联 settings 的 `permissions.deny` 写入 `CREDENTIAL_DENY`（`bridge.rs`，2026-11-08 起：一个 fleet worker 读过 loop 的环境文件）。文件：`~/.local/share/spawn-rsi/*.env*`、`env.sh`、`backups/`、`fleet-pg/`，`~/.config/spawn/**`、`~/.config/cloudflare/**`、`~/.hermes/**`、整个 `~/.claude/**`（设置、登录、以及记录了会话打印过的一切的转录）和 `~/.claude.json`、`~/.ssh/**`、`~/.gnupg/**`、`/data/tmp/ccd/**`、`/data/tmp/ccd-pg/**`、`/var/tmp/spawn/**/*.sh`，各有 `Read(…)`、`Edit(…)` 规则；另有 `Bash(*…*)` 规则拒绝命令文本里写出这些路径或文件名的调用，以及替调用者读取凭证的程序（owner 在 `/var/tmp/spawn` 的辅助脚本——那里也是 fleet 的 `TMPDIR`，所以只拒 `*.sh`——以及任何 Spawn 检出里的 `deploy/hold.sh`、`deploy/deploy.sh`、`test-deploy.sh`、`cutover-controller.sh`、`deploy/backup`），，别的进程的环境（`*/environ*`、`ps …e`），以及按名字或模式杀进程（`pkill`、`killall`、`kill $(pgrep …)`、`pgrep … | kill`：会杀到别的 agent 和 gate 的进程，2026-11-08 一个 resident 的 `pkill -f 'cargo test'` 杀了一个 ccd 的测试；`kill <pid>` 保留，用来停自己的后台任务）。Claude Code 2.1.319 实测：deny 规则在 bypass 模式下照样生效；`Read` 规则拦住 Read/Grep/Glob 工具和 cat、head、tail、grep、sed、awk、cp、base64、od、`<` 重定向，拦不住 `source`、`.`、`less`、`xargs cat`、`bash -c`、python 的 `open()`，这些由 `Bash(*…*)` 规则拦住；`~/.claude/**` 全部拒绝时，引擎照常工作、写转录、读全局指令、`--resume` 照常（这些是它的内部读写，不是工具调用）。`spawn loop`、`spawn integrate`、`spawn serve` 启动时调用 `prctl(PR_SET_DUMPABLE, 0)`（`spawn_host::undumpable`）：同一用户的进程读不到它们的 `/proc/<pid>/environ`；它们 exec 的程序（引擎、gate、git）从 exec 起重新可转储。因此 `deploy.sh` 不再读集成器的 environ，改读集成器启动时写的 `~/.config/spawn/gate-env`（`SPAWN_GATE_ENV_FILE`，0600，首条记录是它的 pid）。仍然拦不住的：不写出路径的命令（变量拼接、通配、先 `cd` 再相对路径交给解释器）、读取命令没写出的文件的程序、gate 进程的环境（gate 由 exec 启动，可转储，带 gate 共用测试库的 URL），以及引擎自身环境里的变量（网关的 `ANTHROPIC_*` 来自用户 settings）。这是规则，不是边界；系统边界靠 `BwrapView`（无内置 deny 规则的引擎默认启用，Claude Code 可通过 `SPAWN_CLAUDE_SANDBOX=1` 启用，Linux 上需要 `bwrap`）与 `ContainerView`（容器内通过 `SPAWN_ENGINE_VIEW=container` 启用，在裸宿主机 fail-closed 拒绝且 `bwrap` 缺失时绝不静默降级），默认 `SPAWN_SANDBOX_INHERIT_HOST=auto`（`[sandbox].inherit_host = "auto"`）安全只读白名单继承宿主工具链。

不注入 hook。新会话由 Bridge 用 `--session-id <uuid>` 命名并先记 `session.native_started`，恢复用 `--resume <uuid>`；Bridge 监视 `<Claude projects 目录>/<工作目录转义>/<uuid>.jsonl`（`SPAWN_CLAUDE_PROJECTS`）和 runner 的退出文件，文件变了才读新增整行，以引擎自带的 `uuid`、`tool_use_id` 作键去重。runner 把退出码写到 `SPAWN_EXIT_FILE`；终端里没有数据库登录。测试库例外：loop 设了 `SPAWN_FLEET_TEST_DATABASE_URL`（fleet 自己的测试服务器，`deploy/fleet-test-db.sh`、`spawn-fleet-test-db` 单元）时，引擎的环境里 `SPAWN_TEST_DATABASE_URL` 就是它，但只在核对通过之后（`BridgeConfig.launch_environment`，每次启动时询问）：fleet 的服务器和配置的其他服务器（loop 自己的 `SPAWN_TEST_DATABASE_URL`，即 gate 共用的测试服务器，以及 `SPAWN_DATABASE_URL`）都读得到 `system_identifier`，且 fleet 的与每个都不同。失败即关闭：读不到、写法相同或身份相同，这次启动就不给，原因在 loop 日志里每种说一次，下次启动再查；通过之后不再查。不设就没有测试库，绝不给 gate 的。每个任务的提示（`task_prompt` 和新任务的输入）在 brief 之后带 `CREDENTIALS_LINE` 和 `PROCESSES_LINE`（"Never kill a process you did not start; stop your own background jobs by their id."）两行，`CREDENTIALS_LINE`："Your test database is $SPAWN_TEST_DATABASE_URL; never read any credential file, never put a URL on a command line."

**Bridge 读什么，什么时候读。** 监视走 `FileWatch` 端口：Linux 上是 inotify（`spawn_host::InotifyWatch`），一个描述符、每个文件一条目录监视；路径还不存在时监视它上面最深的已存在目录，目录随引擎出现时监视跟着往下走（transcript 在 `<projects>/<工作目录转义>/`，退出文件在 `<工作区>/.spawn/`，两者都由引擎稍后创建）。设不了监视的执行（系统调用出错、文件系统不支持、`max_user_watches` 到顶）退回每个 pass 都读，并在循环输出里告警一次。读的偏移规则不变：只读整行，读到一半的行留到下一次变化或下一个 pass，绝不丢；一次 checkpoint 没提交的行同样留到下一个 pass。

一个 pass 对空闲的 agent 不花钱。没有命令在飞（Bridge 拿着在等，`held`）、transcript 没有变化、屏幕知道得够新的执行，这个 pass 不抓屏、不读任何文件、也不为它单独问一次 runner。屏幕只在能改变决定时抓：

| 何时 | 出处 |
| --- | --- |
| 会话上有命令在飞（Bridge 领取了还没完成；同一个 pass 领到的也算） | 投递等着它的读数 |
| transcript 自上次增长以来静止满 `SPAWN_SCREEN_QUIET_MS`（默认 500 ms）而屏幕此后还没读过，之后的 pass 接着读，直到连续两次读数一致 | transcript 说不了的事：提示符回来了 |
| 距上次抓屏满 `screen_refresh`（30 s）的兜底 | transcript 不动而屏幕变了：对话框、掉回 shell |
| transcript 里刚读到一轮的结束（`turn.stopped`、`turn.failed`），而屏幕还没回到提示符：之后的 pass 接着读，直到某次读数接受输入（提示符回来了），或距这一轮的结束满 `screen_refresh` | 引擎在结束这一轮的那一行之后才画提示符；那份读数正是投递在等的，不能留给兜底 |

忙碌的屏幕仍每 30 秒重记一次。兜底抓屏一个 pass 最多 `BACKSTOPS_PER_PASS` （代码默认 `8`，`crates/spawn-core/src/bridge/config.rs`；可用 `SPAWN_BACKSTOPS_PER_PASS` 在 `1..=256` 内覆盖）个，同时到期的屏幕分摊到后面几个 pass：一个 pass 抓完整个舰队会把下一条命令挡在后面。“引擎还在不在”不靠每个执行的 `runner`：有监视时，`TerminalHost::runners` 一个 pass 问一次终端守护进程（`spawn-hc` / `herdr` 单次列表查询整个会话），终端不在或不再托管本主机的 runner 的执行，下一个 pass 就按 `lost` 结束，和以前一样快；没有监视时（`spawn tick`、测试）仍然逐个问。引擎自己退出照旧由退出文件的变化在半秒级发现。因果（§14）：屏幕状态只从抓屏来、一轮的结束只从 transcript 的行来；没抓屏、transcript 没变化都不算状态，transcript 静止只说明什么时候该再看屏幕。

启动参数超过 7 个时按 `Run { engine, native, prompt }` 结构体传引用，保持签名可读。

checkpoint 规则：工作区有改动才 commit，成功后写 `artifact.committed`，`source_event_id` 使用 CommitId；`Unchanged` 不产生事件。commit 失败（`Unavailable`、`Refused`）时告警，这次 checkpoint 仍然待做，下一个 tick 重试，直到提交成功（或得到 `Unchanged`）；闲着的 worker 不会再产生新的 checkpoint 事件，清掉它就等于丢掉这一轮的工作。

合入基线：只在执行启动或恢复时、挂载之前，Bridge 调用 `merge_main_clean`：`main` 能干净合入时分支按比较交换移到合并提交，写 `artifact.committed`（reason `base_merged`，带改动的 `files`）；有任何冲突时分支不动，执行照常在原分支上启动，写一次 `merge.conflicted{files, marked: false}`（键由分支头与文件决定，重试的启动只记一次），并在 tick 报告里告警。Bridge 从不合入运行中的执行；闲置在提示符的工作区由 `main_merge.rs` 在集成器的冲突裁决和投递任务之前合入，投递的任务文本说明合并做了什么（storage.md，“Main into a workspace”）。结束流程里最后一次 checkpoint 失败时不 terminate、不 unmount，执行保持活跃，下一个 tick 以同一原因重试（`Stop` 也是）；连续失败 20 次（`END_ATTEMPTS`）后结束进入停滞：杀掉终端、工作区保持挂载、写一次 `execution.end_stalled` 并大声告警一次，之后按 Bridge 的时钟每 30 秒（`END_RETRY_MS`）重试，重启后照旧，直到提交成功；Observer 把会话判为 BLOCKED，attention 原因 `end_stalled`。只有 `Discard` 会在 checkpoint 失败时卸载。

结束流程 `end`：最后一次 checkpoint → `terminate` → `unmount` → 写 Bridge 来源的 `execution.ended`，键 `<exec>:ended`。`terminate` 之后、`unmount` 之前写 `execution.unmounting`；恢复出的结束若已有这条记录，就跳过 checkpoint，只再 terminate、unmount（工作区不在不算失败）并写 `execution.ended`。

命令是日志里记账的幂等步骤：重试的命令（租约过期或 `finish` 失败）与重启后的 Bridge 都按日志续做，不重复副作用。`Start`/`Resume` 重试时若 `execution.started` 已是本命令的执行，就续做：终端不在、或不托管本主机启动的 runner 则失败（下个 tick 按 `Lost` 结束），绝不往这样的终端里键入，提示词已有 `typed`、或 `typing` 之后转录里已有这次执行的提示，则成功；只有 `typing` 而无从判断时不再键入，结束这次执行并失败（提示词可能已到引擎，所以不按 discard 结束：最后一次 checkpoint 失败时工作区不卸载，结束像 `Stop` 一样留待下个 tick 重试；键入失败时同理，只有日志表明从未开始键入的启动才按 discard 卸载）；没有 `typing` 才键入。本命令的执行已结束则失败，不再启动。`Input` 同理：有 `typed` 即成功，只有 `typing` 时失败且不再键入（至多一次，错误含 `MAY_HAVE_TYPED`）。等待中的输入也是这样：等待记在日志里（`waiting`），重启后的 Bridge 接着等；一次 Ready 读数只给一次键入用，下一条输入要等上一条 `typed` 之后的新 Ready 读数（或那次键入开始的轮次已结束）；同一会话的等待输入按 id 从旧到新键入，前面还有在等的就不键入后面的。等待的输入不挡 `Stop`、`Discard`、`Resume`：`spawn_claim` 跳过有 Bridge `waiting` 记录的未完成命令，把它后面的命令发出来（后面的输入也会发出来，以便记下自己的 `waiting`）；没有 `waiting` 记录的未完成命令仍挡住后面的一切。等待本身没有超时：Bridge 在本 tick 的领取循环结束前一直拿着它的租约，然后用 `spawn_release` 放开，`input_wait_retry`（1 秒）后可再领。执行结束时（同一 tick 或下一 tick），它的等待输入失败：`Stop`/`Discard` 结束的报 “the session was stopped before the input was typed”，其他结束报 “the session's execution ended (<cause>) before the input was typed”；`Resume` 不会让它们复活。`waiting` 不算活动：停滞层（`stall_facts` 的会话最新事实）和调度器的判定新鲜度（`dispatch_facts` 的 `evidence_seq`）都不计它，Observer 把它当普通命令步骤，之后的判定覆盖它。启动时 Bridge 重放日志后，对记了 `mounted`、没有对应 `execution.started` 也没有 `mount_released`、且没有活跃执行在用的工作区，卸载并补记 `mount_released`；日志仍认为这条命令的执行（或用同一工作区的执行）未结束时不算孤儿，保留挂载并重新跟踪该执行。`terminate` 失败时不写事件，执行保持活跃，下一次 tick 重试。工作区只在最后一次 checkpoint 提交成功后卸载，或由 `Discard` 卸载。

结束的三个来源：

| 来源 | 触发 | `cause` |
| --- | --- | --- |
| `Stop`、`Discard` 命令 | 用户、supervisor | `Stopped`（已在结束中的执行保留原来的原因） |
| `spawn run` | 引擎退出，runner 把退出码写进 `SPAWN_EXIT_FILE`，Bridge 下一个 tick 读到后走结束流程 | `Exited`，带退出码 |
| tick 发现终端不在 | 进程崩溃或终端被外部杀掉 | `Lost` |

折叠时只有 Bridge 来源的 `execution.ended` 清除活跃执行。其他来源的同名事件只是退出报告（`agent_executions.exit_reported`），现在已无人写：runner 把退出码写进 `SPAWN_EXIT_FILE`，所以只有那之前的旧执行可能为真。

每会话一个活跃执行由日志保证，不只靠 Bridge 的内存：`Start`/`Resume` 先追上日志再查内存，日志的追加再查一次（`spawn_append_trusted`，内存实现同样）：会话最近一次执行还没有 Bridge 写的结束时拒绝 `execution.started`。被拒的启动以日志给的原因失败，卸载自己刚挂的工作区（那正是另一个执行的工作区时不卸载），不启动终端。runner 的退出报告不算结束；丢失的执行由下一个 tick 写 `execution.ended`（cause `lost`）后，会话即可再启动或恢复。

“丢失”指没有 Bridge 自己启动的 runner 在跑它（issue #15）：`TerminalHost::runner` 回答 `Running`（终端活着，且由本主机的启动拉起：`HerdrCoreHost` 结合守护进程终端列表、宿主机私有记录与启动命令行中的环境文件名 `spawn-launch-<终端>-` 核验归属）、`Gone`（终端不在）或 `Untracked`（终端在，但不托管那个 runner：窗格已死，或重启后同会话里未关联当前启动记录与 leader PID）。只有 `Running` 算在运行；其余先再读一次退出文件，没有就按 `lost` 结束，`evidence` 记下主机所见。`Start`、`Resume`、`Input` 动手前先处理会话里这样的执行（`Bridge::settle`，走正常的结束流程），而不是因为它失败、等以后的 tick：start/resume 接着做，input 失败一次（需要运行中的引擎），之后照常 resume；`Stop` 写下日志在等的结束（`stopped`，同样带 evidence）。Bridge 的视图只随折叠日志改变（它写的结束被读回后，执行才离开视图）；视图里会话没有执行时，命令向日志查询（`EventLog::open_execution`，与守卫同一规则：最近一次 `execution.started` 之后没有 Bridge 写的结束），查到就重新跟踪并警告。重启时，视图没读到其启动、但日志仍认为未结束的执行所用的挂载不算孤儿，不卸载。不受跟踪的引擎从不被静默收编：它被结束，终端被杀。

恢复：每次 `spawn tick` 是新进程，从位置 0 折叠全部事件得到活跃执行、原生会话 id 与待提交的 checkpoint。`Resume` 复用最新原生会话 id，新开 Execution 与 mount，优先 `--resume`；逻辑 Session 不变。

会话记录存档（`spawn_core::transcripts`）：执行活着时，Bridge 每一轮读到 transcript 变长（或复制曾失败）就复制一次，没新增就什么都不复制；结束流程里 `terminate` 之后 `unmount` 之前，Bridge 把会话记录自上次复制以来新增的字节追加进 `TranscriptArchive`，并写下进度记录；复制失败时警告（失败原因变了才再警告），下一轮再试，执行结束后也一样，重启后从进度记录接着试；最后复制的 4 KiB 与文件同一位置不一致（被截短、改写或替换）时整份复制成下一个副本，旧副本不动。`Resume` 在 mount 之后、启动终端之前检查会话记录：缺失时从最新副本恢复（tick 报告里警告）；缺失且没有副本、而日志里有从它读出的事件时，恢复失败并卸载，不在旧 id 下空白启动。日志不存会话记录内容，也不记复制。

## 6. 屏尾判定

Claude 以 `--ax-screen-reader` 运行，屏幕是唯一可靠的完成信号来源。会话记录给结构化事件；屏尾只判两件事：能否输入、是否被阻塞。Bridge 不是每个 tick 都读屏（§5）：会话上有命令在飞、transcript 静止满 `SPAWN_SCREEN_QUIET_MS`、transcript 刚读到一轮的结束而屏幕还没回到提示符（读到接受输入为止，最长 `screen_refresh`）、或距上次抓屏满 30 秒的兜底时才读，两次读数一致才记录；兜底读到的与已记录的一样时不重复记录，忙碌状态每 30 秒重记一次。一轮的结束先由 transcript 的行确定，提示符后由屏尾确认：两者都不是推断，各是自己的证据（§14）。

| 常量 | 值 | 含义 |
| --- | --- | --- |
| `TAIL_LINES` | 40 | 屏底保留的判定窗口行数（`screen.rs`） |
| `ACTIVITY_LINES` | 3 | 状态行上方活动区最多回看行数（`screen.rs`；代码中没有 `BODY_WINDOW` 常量） |
| `PROMPTS` | `❯`、`$` | 输入提示符标记：盒式布局用 `❯`，屏读布局画 `$` 且标记不一定在末行（`screen.rs`） |
| spinner 集合 | `✻ ✽ ✳ ✢ ✶ ✷ ✸ ✹` | 运行中的旋转符 |
| `FINISHED` | `· done` | 本轮结束标记 |

`ScreenState`：`Ready`、`Drafted`、`Busy`、`Permission`、`Error`、`Unknown`。只有 `Ready` 允许输入。

解析顺序：

1. 去掉 ANSI 转义。
2. 丢弃尾部空白行，再取最后 40 行。空屏底部留白不得挤掉真实文本。
3. 取窗口内最低的 `❯` 行作为提示符行。
4. 提示符行带选项编号判 `Permission`；提示符后为空判 `Ready`，有文本判 `Drafted`。
5. 正文窗口内自下而上匹配权限行、运行中行、`esc to interrupt`、报错行。
6. 都不匹配判 `Unknown`。

严格尾匹配的含义：窗口外的旧 spinner、旧报错、旧提示符不参与判定。判定结果与决定它的原始行一起写入 `screen.observed`。

## 7. Observer 与判定

`Observation { state, reason, based_on_seq, confidence, judge }`。`SemanticState` 取值 `Working`、`Waiting`、`Blocked`、`Completed`、`Unknown`，序列化为 `SCREAMING_SNAKE_CASE`，`ALL` 数组即声明顺序。

`JudgeInput` 字段：`agent_id`、`session_id`、`engine`、`execution_active`、`stalled_end`、`last_end`、`open_tools`、`open_jobs`、`oldest_job_ms`、`last_tool`、`permission_pending`、`screen`、`turn`、`last_error`、`evidence_seq`。`stalled_end` 来自当前执行的 `execution.end_stalled`（到 `execution.ended` 为止）：规则直接判 BLOCKED，attention 原因 `end_stalled`，不问判定器。`open_jobs` 是当前执行里最近一次 `job.started` 之后没有 `job.ended` 的后台任务数（执行结束或新执行开始时清零；没有时不写进证据）：回合停在提示符（`turn.stopped` 或 Ready 屏）而 `open_jobs > 0` 时规则直接判 WORKING，原因 `WAITING_FOR_BACKGROUND_JOB`，不问判定器（[fleet-architecture.md](fleet-architecture.md) §2.2）；任务开了多久不改变这个结论，上限由调度器管（`SPAWN_STALL_JOB_SECS`）。

Observer 每次 tick：

1. 从游标读取增量，折叠成会话快照；控制流不进快照。
2. 规则（`rules`）先判：事实能定的状态直接成为结论，`judge = rules`。
3. 事实定不了的情形（`Ambiguity`）交给 `StateJudge`，附上歧义种类与规则的猜测；同一份证据（按指纹）不问第二次。
4. 规则的结论在状态或原因变化时才追加 `observation.recorded`；判定器的每次回答都追加，带证据与指纹。`based_on_seq` 记录依据。
5. `source = Observer` 的事件不进入快照；`observation.recorded` 只恢复上一次结论、`based_on_seq` 与指纹，新进程不重复写同一结论。

快照规则：引擎事件（工具、消息、回合）比屏尾读数新，到达时清空 `screen` 与 `permission_pending`。

判定实现：

| 实现 | 用途 |
| --- | --- |
| `JevJudge` | HTTP，见第 8 节。`name()` 返回 `jev` |

判定错误时写规则的猜测，原因 `JudgeUnavailable`、置信度 0、要求关注；不标记 Agent 死亡，按退避重试。没有 Jev 地址（`SPAWN_JUDGE_URL`、`--judge-url`）时 Observer 只用规则（`Observer::new` 不带 `with_judge`）：规则定不了的情形照判定器不可用处理，记下歧义与规则的猜测，`judge` 为 `none`（`NO_JUDGE`），要求关注，由 dispatcher 上报而不是催促。日志里 `judge` 为 `heuristic`（已删除的判定器）的判定照常读取和显示。

## 8. Jev HTTP 契约

请求 `POST <base>/v1/systemone`，请求体：

```json
{"state": <任意 JSON>, "questions": {"semantic_state": {"type": "choice", "instructions": "...", "criteria": {"WORKING": "...", ...}}}}
```

`criteria` 必须编码为保序对象，键是 `SemanticState::ALL` 的枚举名。服务端把数组元素整体当选项名，二元组数组会被字符串化成错误键。

响应读取 `answers.semantic_state`：`choice` 缺失时回退概率最大项，此时 `confidence` 记为 `Confidence::ZERO`。

| 情况 | 处理 |
| --- | --- |
| 空 `answers` | `JudgeError::Unavailable` |
| 非 2xx 且带 body | 错误信息同时含状态码与 body |
| 连接失败 | `Unavailable` |
| `Transfer-Encoding: chunked` | 分块解码 |
| base 尾部有斜杠 | 规范化后再拼接 |

客户端由标准库 socket 手写 HTTP/1.1，不引入 HTTP 库。

## 9. PostgreSQL schema

表：

| 表 | 关键列 |
| --- | --- |
| `spawn_events` | `id`、`agent_id`、`session_id`、`execution_id`、`source`、`source_event_id`、`kind`、`session_seq`、`recorded_at_ms`、生成列 `event_name`、`commit_xid`（`xid8`） |
| `spawn_commands` | `principal`、`idempotency_key`、`state`、`lease_until_ms`、`lease_attempt` |
| `spawn_grants` | 授权 principal |
| `spawn_agent_sessions` | `agent_id` 主键、`session_id` 唯一：Agent 与 Session 一一对应（§2） |

函数：

| 函数 | 返回 | 说明 |
| --- | --- | --- |
| `spawn_now_ms()` | `bigint` | 单一时间源 |
| `spawn_append(...)` | `out_id`、`out_seq`、`out_at`、`out_inserted` | 事务内取序号并插入，按严格单调四层锁体系 `L1(1399957337) -> L0(1399957400, per-schema 迁移锁) -> L2(1399957402) -> L3(1399957401, hashtext(p_session))` 串行化单会话并记录 `commit_xid = pg_current_xact_id()`；全局读经 fail-closed schema 作用域 `xid8` 提交水位线按 `(commit_xid, id)` 推进游标；会话最近一次 `execution.started` 之后还没有 Bridge 写的同一执行的 `execution.ended` 时，再一条 `execution.started` 被拒（`23P01`，`StoreError::Rejected`），同键重放照旧返回既有记录 |
| `spawn_submit(...)` | `out_id` | 幂等插入并写 `command.accepted` |
| `spawn_claim(worker, ttl_ms)` | `out_id`、`out_attempt`、`out_agent`、`out_session`、`out_principal`、`out_action` | `for update skip locked`，单会话串行（有 Bridge `waiting` 记录的未完成输入不挡后面的命令），过期租约 attempt+1 |
| `spawn_release(command, attempt, ms)` | `boolean` | 不结束命令，把租约改为 `ms` 毫秒后到期；旧 attempt 或已结束的命令不动 |
| `spawn_finish(command, attempt, succeeded, error)` | `done`、`already`、`stale`、`missing` | 旧 attempt 结束被拒 |

权限：视图只归 owner，public 只有 `agent_commands` 的 insert（不能 select，连 `id` 列也不能，否则能列出所有命令 id；提交方从 `spawn_gateway_submit(agent, session, key, action)` 拿回自己那条命令的 id）；其他角色读 `security definer` 函数 `spawn_read_<视图>()`（state、status、tasks、freshness）与 `spawn_read_<视图>(session_id)`（timeline、judgements），按 `spawn_grants` 过滤 `session_user`，固定 `search_path`；`spawn_events`、`spawn_commands`、`spawn_grants`、`spawn_session_state` 撤销 public 全部权限；写函数（含 `spawn_release`）撤销 public 执行权。`spawn_gateway_insert` 固定 `search_path = <schema>, pg_temp`，调用方无法用临时表替换 `spawn_grants`。

投影：`spawn_session_state` 每会话一行（最后序号、最后 id、事件数、最新 observation），由 `spawn_append` 在同一事务内更新，`session_seq` 守卫：行恰好落后一个事件时步进，否则从日志重折；迁移持 append 锁重折不一致的会话。会话归属取首个事件的 agent。

视图：`agent_state`（读投影，每会话最新 observation，带 `event_id`）、`agent_status`（判定加最近一次执行，`live` 标记未结束）、`agent_timeline`（不含 Observer 事件）、`agent_judgements`（只含 observation）、`agent_open_tools`、`agent_freshness`、`agent_lineage`（祖先链，深度上限 64）、`agent_task_events`（命令到事件）、`agent_tasks`（带 `prompt`）、`agent_executions`（只以 Bridge 的 `execution.ended` 为结束，`exit_reported` 标记旧 runner 以事件报告过退出（现在不再写，新执行总为假），带 `duration_ms`、`command_id`）、`agent_artifacts`、`agent_relations`、`agent_commands`。不用物化视图与 CDC：状态类视图读投影表，其余视图读时折叠。

`agent_commands` 上挂 `instead of insert` 触发器 `spawn_gateway_insert`，`security definer`，查 `spawn_grants`，无授权 raise `42501`。

## 10. Herdr（spawn-hc）与 D6 工作区契约

Herdr（唯一终端后端，PR #150 已彻底移除 `tmux` 并显式拒绝 `SPAWN_TERMINAL_BACKEND=tmux` 与 `spawn.toml` `[terminal].backend = "tmux"`）：

| 部件 / 模式 | 要点 |
| --- | --- |
| 唯一嵌入式 `herdr-core`（`HerdrCoreHost` + `spawn-hc`） | 仅支持嵌入式模式（`SPAWN_HERDR_MODE=core`/未设）驱动同级二进制 `spawn-hc`（独立进程外守护进程，UDS JSON-RPC 2.0，校验 `EXPECTED_GENERATION = 1`），宿主机侧 `herdr_witness` 检测 agent 状态；`spawn-hc serve` / `hold` 脱离 `spawn-loop` 存活 |
| 分片与已退役模式 | `SPAWN_HERDR_SHARDS=1..=64`（`HerdrPool` 按终端名确定性路由到 `<session>-s0..N`）；legacy 外置 `herdr`（`SPAWN_HERDR_MODE=legacy`）已在 `AR-4B2` 退役并显式拒绝 |
| 两阶段输入与生命周期 | `stage_text`（暂存未打字前失败可安全重试）+ `submit_staged`（真按 Enter）、`send_keys`、`capture_tail`、`terminate`（`terminate_waits() == true`，交由后台线程 wait 进程组退出）；共享进程与私钥文件辅助在 `terminal_support` |
| 沙箱视图（`engine_view`） | `BwrapView`（默认）与容器运行时专用的 `ContainerView`（`SPAWN_ENGINE_VIEW=container`，裸宿主机 fail-closed、`bwrap` 缺失绝不静默降级）；默认 `SPAWN_SANDBOX_INHERIT_HOST=auto`（`[sandbox].inherit_host = "auto"`）安全只读继承宿主工具链 |

纯 Rust D6（`D6Workspace`）：工作区状态存储在宿主 `.d6/cas` Merkle CAS（+ `.gc-fence` / `refs.journal`）与 PostgreSQL `RefLedger` 中，每个挂载分支在工作目录下物化纯文件工作树（**不含 `.git`**，引擎读不到历史、其他分支与控制器 ref）。外部项目基线仍在 `.sources/<name>.git` 维护，通过 `GitBorderAdapter` 在集成/交付边境进行只读/推拉投影（见 [d6-cas-v1.md](./d6-cas-v1.md)）。

`WorkspaceId` 是 `<branch>:<绝对目录>`；分支在冒号前，任何进程只凭标识符就能重建映射。

| 方法 | D6 实现机制 |
| --- | --- |
| `ensure_branch` | 确保项目 `main` 快照已建基（`ensure_base_seeded`）；分支 ref 已存在返回 `Existing`；否则解析 `from` 或 `main` 的快照并经 CAS 更新 `RefLedger` 与 `refs.journal` 建分支（只建不改，拒绝保留名 `main`） |
| `mount` | 分支快照含已墓碑化的 `Spawn-Large` trailer 时 fail-closed 拒绝（`FilesOutsideGit`）；否则经 CAS Layer 0 暖层（`ensure_warm_layer` + `clone_or_copy`）或有界 L1 `tmpfs`（`SPAWN_D6_TMPFS_ROOT`，受预算放行与回落）物化纯文件目录 |
| `commit` | 经工作区扫描过滤（排除超过 `SPAWN_MAX_FILE_MB` 的文件，除非 `main` 树已有；超限路径记在 `<root>/.oversized/<b>` 并经 `notices`/`notices_told` 告知 agent）构建增量 `spawn-tree-v1`；树未变返回 `Unchanged`，否则原子提交 `spawn-commit-v2` / 快照并 CAS 前移分支 ref。待定合并存在且冲突文件中的完整标记块已全部清除时提交双父合并快照并删除 `.merge/<b>` |
| `unmount` | 回收目录（必要时经 `keep_stale_locked` 保留 stale 现场到 `wip/stale/<b>`）并释放 L1 `tmpfs` 配额 |
| `merge_base` | 若 `main` 已是分支祖先则直接返回 `Current`；否则用纯 Rust 三路 Merkle 归并（`merkle_merge`，按 `main` 树 `.gitattributes` 取 `conflict-marker-size` 等规则）。仅有内容冲突时写入冲突标记并将 `main` 摘要与冲突路径原子写入 `<root>/.merge/<b>`；含不可标示冲突（如增删/类型冲突）时复制 `main` 版本到 `.spawn/main/` 并返回清单；干净时验证工作区无阻塞改动/未跟踪挡路文件后更新目录、提交双父合并快照并 CAS 前移分支 ref |

积分器（integrator）在评判前拒绝带待定合并（`<root>/.merge/<agent>`）或改动文件里有完整标记块（`D6Workspace::conflict_markers`）的分支：记 `conflict`，附「先解决冲突标记」的说明。推上来的分支与 `main` 冲突时，积分器先经 `MissionWorkspaces::merge_base` 把 `main` 合进该 agent 空闲的工作区（内容冲突写标记、`main` 待定），再记 `conflict`，说明里点名带标记的文件；标记表达不了的冲突把 `main` 的版本复制到工作区的 `.spawn/main/`，说明逐个文件该怎么做。调度器给活着的 worker 键入任务前也这样合并一次，任务文本写明合并结果。

语义冲突：gate 拒绝了 C，而 C 是真正的合并（推上来的分支头不含 `main`）时，积分器在记任何裁决之前，用同一个 gate、同样的场景单独评判分支头：base 为 `git merge-base <head> <main>`（`head_base`），candidate 为分支头本身。分支头通过：记 `incompatible`，像 `conflict` 一样把任务送回（`revise`，修订数加一），不计入三次拒绝的停机；记录写明 `candidate`、`head`、`head_base`、`head_verdict`、`main_commits`（`head_base..base` 的 `main` 首父提交）和引用 gate 输出、列出这些提交的说明。分支头也不通过：`rejected`，照旧计数。分支头的评判没有裁决：`aborted`。判定只凭两次记录在案、针对具名提交的 gate 裁决（§14），从不读理由的文字。

落地提交：每次落地都让 `main` 恰好多一个新提交 C，`git commit-tree <树> -p <base> -p <推上来的分支头> -m <说明>`，作者与提交者都是 `spawn-integrate`，不签名；`main` 是分支头的祖先时也一样，从不快进到 worker 的提交。树：`main` 是分支头的祖先时取分支头的树，否则取 `--attr-source=<main> merge-tree --write-tree <main> <head>` 的合并树（冲突仍记 `conflict`）。C 在 gate 之前造好：gate 评判的就是它，`task.gated` 的 `candidate`、推送目标和 `task.landed` 的 `to` 都是它；`--force-with-lease=<main>:<base>` 不变，`main` 动过仍记 `stale`。说明只取自记录（任务的 brief 与 report），从不读工作区：首行为目标标题、目标号与任务号（`<标题> (objective <id>, task <id>)`；无目标的任务为 brief 第一行非空文本加 `(task <id>)`），空一行后是 report 的 `## What changed` 一节（没有这一节则取整份 report，至多 3000 字符；其中以 `Spawn-` 开头的行缩进，不会变成 trailer，`Spawn-Large` 也就不会让 `main` 无法挂载），最后是 `Spawn-Task`、`Spawn-Objective`、`Spawn-Head` trailer。于是 `git log --first-parent main` 每行一个落地的任务，`git bisect start --first-parent`（git 2.29+）只停在经过 gate 的落地上（普通 bisect 可能停在未经 gate 的 checkpoint 上，这是保留历史的代价），`git revert -m 1 <C>` 恰好撤销一个任务；worker 的 checkpoint 经第二父提交仍可从 `main` 到达，所以被撤销的目标以新任务从当前 `main` 重来（或撤销那次撤销），而不是再合并同一分支。用合并提交而不用 squash：历史不需要另一个 ref 来保留，分支头在 `main` 里，下一次把 `main` 合进该分支时干净。

任务源（`spawn-cli` 的 `MissionWorkspaces`）在 git 存储外再包一层：每个任务源一个主机本地镜像 `<root>/.sources/<name>.git`。新分支前强制刷新镜像的 `main`，`merge_base` 前最多每 30 秒刷新一次。每次 checkpoint 产生新提交、合并或建分支后，分支被标记待推：后台线程把 `refs/heads/<agent>` 推到源的 `refs/heads/spawn/<agent>`，每个分支最多每 5 秒一次（推的是当时的分支头，中间丢的推送无所谓），从不强推（被拒说明分支被改写：警告，不覆盖），只推给本机目录形式的源（远端可能公开，推了每个提交都会离开本机），失败按指数退避重试，存储被丢弃时（`spawn tick` 退出）同步推完。推上去的 `spawn/<agent>` 供集成器落地。分支只在本机：启动时除 `main` 外不从源取任何东西，不从别的主机接手分支（所有者的决定：Spawn 只在一台主机上跑）。

不用 FUSE，也不用 overlay：D6 CAS 树与 extent/reflink 拷贝（`clone_or_copy`，可选有界 L1 `tmpfs`）在 macOS 和 Linux 上行为一致，无需 `SYS_ADMIN`。

## 11. 编译与磁盘策略

| 手段 | 配置 |
| --- | --- |
| 依赖最小化 | 无 async 运行时、无 chrono/uuid/rand、无 HTTP 客户端库 |
| 驱动隔离 | `postgres` 只在 `spawn-postgres`，HTTP 只在 `spawn-jev` |
| 工具链 | edition 2024，`rust-version` 1.95 |
| 调试信息 | dev `debug="line-tables-only"`、`split-debuginfo="packed"`；release `lto="thin"`、`codegen-units=32`、`strip="symbols"` |
| 编译缓存 | 开发时可用 kache；门禁沙箱清空环境，`deploy/deploy.sh` 置空 `RUSTC_WRAPPER`，二者都不用它 |
| 登录开销 | dev profile 对 `sha2`、`hmac`、`postgres-protocol` 开 `opt-level = 3`，SCRAM 登录从约 50 ms 降到约 6 ms |
| 目标目录 | 门禁的构建钩子把 `CARGO_TARGET_DIR` 固定在被测树内，两棵树不共用 |

## 12. 测试策略

库 crate 只测公开 API：断言位于各 crate 的 `tests/`（`api.rs` 等），库内不写 `#[cfg(test)]`。`spawn-cli` 是二进制，它的单元测试写在模块里。

| crate | 覆盖 |
| --- | --- |
| `spawn-core` | ID 校验、事件往返、去重、双序号、租约过期、屏尾六态、Bridge 事件序、每 tick 新进程折叠下的 Start→Stop→Start→Lost、Observer 跨进程不重复写 |
| `spawn-host` | 纯 D6（`CasMerkleStore` + `D6Workspace` + 事务型 `RefLedger`）工作区及只读外部 Git 边界（`GitBorderAdapter`）、嵌入式 `herdr-core`（`spawn-hc`）生命周期与跨进程恢复、`herdr_witness`、`BwrapView` / `ContainerView`（`inherit_host=auto`）、transcript 归档与 `inotify` |
| `spawn-jev` | 请求体结构与 criteria 顺序、真实响应往返、缺失字段回退、错误降级、chunked |
| `spawn-postgres` | schema 首次执行、幂等、稠密序号、单会话串行、租约重取、视图与读方法（列集快照、投影等于日志折叠、状态、时间线分页、判定、执行时长、未闭合工具、新鲜度、祖先链、命令事件、任务）、`spawn_finish` 四态、授权拒绝、非 owner 直查视图被拒、有授权写入与读函数过滤、共享一致性套件 |

共享一致性套件在 `spawn-core::contract`：`event_log`、`command_queue`、`workspace_store`、`terminal` 四个函数，任一实现都必须通过。

门禁：

| 步骤 | 命令 |
| --- | --- |
| 唯一门禁 | `scripts/rsi/gate.sh <repo> <base> <candidate> rsi/scenarios`：`rsi/scenarios/build` 构建，`check-clippy`、`check-tests`（需 `SPAWN_TEST_DATABASE_URL`）、`check-e2e`、`check-blackbox`、`check-web` 逐个必过 |
| 端到端 | `scripts/e2e.sh`（真 PG、真 git、嵌入式 `herdr-core` 与脚本化引擎） |
| 黑盒 | `scripts/blackbox/run-scenarios.sh`：CLI 契约、工作区导出（不含 `.git`）、提示落屏、视图与授权；`python3 -I scripts/check-docs.py`（文档一致性与注册表门禁）；`module_boundary_guard`（`spawn-cli` 层隔离与纯核 DAG 静态检查） |

缺少 `SPAWN_TEST_DATABASE_URL` 时 PG 测试显式 panic，不静默跳过。

门禁在 base 上的 objective 结果（solved，或两次一致的 unsolved）缓存在沙箱看不到的 `~/.cache/spawn/gate-base`，键恰好是这些：base commit；场景文件的 blob；`gate.sh` 与它引入的 `pg-url.sh` 的 blob；场景目录里除场景（`*.sh`）、`protected`、`retired-tests` 以外的文件（构建钩子、`bind` 列表的文本、场景旁的帮助脚本）；`bind` 列表里每个目录的指纹（有 `.modules.yaml` 或 `.pnpm/lock.yaml` 时取它们的 blob，否则取目录下全部条目的路径、类型、大小、修改时间与链接目标，不跟随符号链接）；场景代码行（不含注释）点名的文件及它们再点名的文件（控制器的 `scripts/...`、同目录的 `<name>.sh`；经变量或 `cd` 间接进入 `scripts/` 时取整个 `scripts/`）；沙箱里在 base 树内通过 `rsi/scenarios/build` 构建 `spawn` 与同级 `spawn-hc`（二者二进制哈希共同参与缓存键），并采集工具链版本（如 `rustc -vV`、`cargo -V`、`node --version`、`psql -V`、`git --version`、`python3 -V`、`jq --version` 等，完整探针清单见 `scripts/rsi/gate.sh`；运行时已移除 `tmux`）与测试服务器的 `server_version_num`。不在键里的：有安装记录的目录里未经安装的单个文件改动；候选代码留在共享测试服务器上的状态（角色、库、设置）——每个门禁一个一次性测试服务器是 GitHub issue #6，在那之前集成器一次只跑一个门禁。只有门禁在一次完整的 base 运行后写条目；读不出的条目算未命中；候选的运行从不缓存；命中会 touch 条目，`spawn-maintenance` 删除 14 天没用过的条目。

## 13. 已知限制

| 项 | 限制 | 改法 |
| --- | --- | --- |
| 启动折叠（已销项 #379 Goal 3，2026-12-06） | ~~`spawn tick` 每次、`spawn loop` 每次启动都从位置 0 折叠全部事件；耗时随事件数线性增长~~ | 已实现按会话折叠快照：`spawn_session_fold_snapshots` 表为每个会话存紧凑的 `SessionView` 折叠（版本化 + sha256 摘要信封 `spawn-session-fold-snapshot v`）、`last_event_id` 水位与 `fold_version`（`FOLD_SNAPSHOT_VERSION`）。冷启动 `Bridge::recover_beside` 先载入版本兼容且摘要完好的快照，恢复视图后只折叠该会话 `id > last_event_id` 的尾事件（全局日志仍从 0 读一遍，Observer 经 `beside` 同批折叠）；快照缺失、损坏、版本不符或会话不符时丢弃快照、从事件 0 全量折叠，并在恢复末覆写愈合。恢复末与一次性 `tick` 末立即刷写水位前进的会话，常驻 `loop` 的 `work` 按 `SPAWN_FOLD_SNAPSHOT_FLUSH_MS`（默认 10000 ms，钳 1 s–1 h）节流周期刷；`SPAWN_FOLD_SNAPSHOTS=0` 关闭整条缓存路径。PG upsert 用 `on conflict ... where excluded.last_event_id >= spawn_session_fold_snapshots.last_event_id` 做比较并交换，并发/幂等写不丢行、不回退水位；表为 owner-only，reader 矩阵把它列入 `READER_HIDDEN`（reader 仍可读 `spawn_events` 原账）。等价性由 spawn-core 桥测试（快照+尾 == 全量指纹）与 spawn-postgres 真实 PG16 测试（a/b/c 三契约）钉死 |
| 租约续期（已销项 #381，2026-12-06） | ~~Bridge 不续租；单条命令超过 `lease_ttl`（2 分钟）会被别的 worker 重取~~ | 已在 tick 处理每条认领命令前经 `CommandQueue::renew_lease` / `spawn_lease_renew` 按同一 attempt 续租一个 `lease_ttl`；attempt 已被后来的认领移动时返回 `LeaseLost`，pass fail-closed |
| 重试上限（已销项 #381，2026-12-06） | ~~`spawn_claim` 无最大 attempt，坏命令会被反复领取~~ | `spawn_claim` / `spawn_claim_shard` 新增 `p_max_attempts`，认领前由 `spawn_claim_dead_letter` 把超过上限且可再认领的非等待命令置 `failed` 并记 `command.finished`；带 `cmd_<id>:waiting` 的合法退避重领豁免；Rust 生产路径传 `CLAIM_MAX_ATTEMPTS=32`，PG16 契约测试覆盖 |
| schema 版本 | `migrate` 每次整体执行 `schema.sql`，无版本表 | 编号迁移文件与版本表 |
| 子进程超时（已销项 #381/#483，2026-12-06） | ~~`git` 子进程调用没有统一超时（Herdr RPC 已按 `CALL_LIMIT` / `CAPTURE_LIMIT` / `SEND_LIMIT` 限时）~~ | 所有控制器 git 边界统一走共享的有界进程组运行器：中央 `sources::git` 经 `push::git_bounded` 加 `GIT_BORDER_TIMEOUT`（60 s）硬超时，超时杀整个进程组并回收、管道未 EOF fail-closed；push/fetch/clone/远程合并各自已有更短/1 min 界与进程组 kill（`remote_main_sync::run_command_within`），均带故障注入测试 |
| 屏尾报错（已迁移 #381，2026-12-06） | ~~`Error` 状态靠关键字匹配，误判可能~~ | 权威失败事实只用会话记录的 `turn.failed`：Claude transcript 的 `isApiErrorMessage` 行解析为 `EventKind::TurnFailed`（带 status/error_kind），Observer 快照据此给 `TurnFact::Failed`，恢复分类读结构化 `Turn`；屏尾 `API Error`/`hook error` 关键字（`screen::error_line`）只保留为 `ScreenObserved{Error}` 次级见证，供无 transcript 事实的中继中断兜底，不再单独宣告回合失败；契约测试见 `bridge/tests/turn_failed_facts.rs` |
| 视图读取 | 状态与新鲜度读投影表，其余视图读时折叠；迁移每次按会话聚合全量日志 | 日志很大时加迁移版本号，只跑一次，见 [view-architecture.md](./view-architecture.md) |
| 订阅（已缓解） | `LISTEN/NOTIFY`（`pg_notify('spawn_events', <id>)`）已接入 `spawn loop` 与 `GET /api/stream`，长连接中断时自动轮询兜底 | 见 §14 与 [architecture.md](./architecture.md) §6 |
| 写入串行 | `spawn_append` 用一把全局 advisory lock | 按会话分锁 |
| 判定入参 | `JudgeInput` 的 serde 输出与真实服务入参是否语义等价未验证 | 用真实服务做契约测试 |
| 大文件 | 超过 `SPAWN_MAX_FILE_MB`（默认 100）的文件不进 checkpoint，卸载即丢 | 需要时再加外部存储（见 [storage.md](./storage.md)） |
| mount 泄漏（已清扫 #381，2026-12-06） | ~~mount 与 `execution.started` 之间崩溃会遗留一个 mount~~ | 启动 `Bridge::recover` 的 `release_orphan_mounts` 按日志折叠出的 `CommandStep::Mounted`（无 open execution、命令未完成、无活动工作区）清扫：先 `open_execution` 复核，再 unmount 并记 `MountReleased`；unmount 失败保留到下次重启。故障注入/回归见 `bridge/tests/orphan_sweep.rs` 与 `mount_release.rs` |

## 14. 跨循环的因果不变式

Bridge、Observer、调度器（`deliver.rs`、`dispatch.rs`）、集成器（`integrate.rs`）与 supervisor 各自按节拍运行，只经同一个 PostgreSQL 日志协作。它们之间只有一条规则：

**一个循环不凭时间、缺席或“最新状态”推断另一个循环的进度；它只依据一条写明自己覆盖了什么的记录行动（一个 commit、一个会话位置、一个命令 id）。每个副作用（命令、合并、checkpoint、投递、停止、推送）都有自己记下的结果，消费方检查结果：打算做不等于做了。**

违反它的五种形状，以及审计（2026-11-05，`REPORT.md` 在分支 `causality-audit`）找到的例子：

| 形状 | 例子 |
| --- | --- |
| 打算当作做了 | `last_delivery` 把失败的投递算作工人收到的最后一个任务，挡住它自己的重试；失败的 `continue` 被当成“催了也没用”；取消的任务，工人从未被告知；集成器的预算中止只提交 Stop 不看结果；推送意图只在进程内存里，进程重启即丢，集成器之后一直判 `stale` |
| 最新状态当作另一件事的证据 | 报告在它那一轮的 checkpoint 之前被收取，于是对着更早的 commit 判成“没有改动”；门禁结论落到任务当前的报告上，而不是它评判的那一版；`task.landed` 不看 `from` 就移动其他任务的基线；镜像拉取失败时把旧的 `main` 当成源的 `main` |
| 缺席当作状态 | Observer 只在结论变化时写，后来的事实让调度器没有当前判定；超限文件提示在打进任何提示词之前就记成“已告知” |
| 循环之间假设先后 | 所有者推送与它的 `mission moved` 之间跑了一趟集成器，误判停摆（已修复：所有者用 `spawn mission push` 落地，见下文）；落地推送成功而 `task.landed` 未记时，同源的其他任务据 `main` 行动 |
| 生产者已删，消费者还在等 | 注释承诺“轮次结束时合入 main”，而闲置自动合入早已删除（冲突死锁）；跨主机推送删掉后，远程源上带门禁的任务永远 `stale` |

审计第 1、2、3、9、16、23 条已修复（分支 `audit-stops`）：失败的 Stop，不论谁发的，调度器都从命令队列读出当前执行的 Stop 及其结果，换新键重发、等待加倍，三次后升级给 supervisor（`dispatch/stops.rs`）；集成器先提交中止的 Stop 再记 `task.aborted`；没打进去的 nudge 不算催过；人发的命令完成后才算消息，失败的照实说；`done-<episode>` 看记下的 `end_cause`；`dispatched` 保留当前回合的 nudge 与当前执行的 resume，关闭的临时任务在工人仍在跑时留在投递行里，批准与人的消息直到告知为止都算消息：不再凭 24 小时窗口判断“没发过”或“不是消息”。

用尽的投递也按这条规则处理（objective 19，`deliver.rs`）：首次投递的重试用尽、且没有一次尝试可能打进去（错误里没有 `MAY_HAVE_TYPED`）时，调度器在最后一次尝试结束 `SPAWN_REISSUE_AFTER_SECS` 之后（数据库时钟）重发它，依据是记下的每次尝试及其结果，而不是“一直没送到”或单纯的时间；重发本身是记录：同一事务里的 `task.cancelled`（`by`、`reissued_as`、`attempts`）与 `task.assigned`（`reissue_of`）互相指名。重发的任务不再重发，它的投递也用尽时才升级给 supervisor。部署后的那次补试依据一条记下的 `source.moved`（`spawn mission moved` 每次部署都记，哪怕没有任务组的基线移动），它是一条有自己键（`deliver-<task>-<revision>-moved-<事件 id>`）的命令，结果照常检查；失败就保持原状，等下一条 `source.moved`。

所有者的改动同样受它约束：线上的门禁脚本、场景、objective backlog 与维护脚本都来自控制器 `~/.local/share/spawn-rsi/controllers/<name>`（部署的那个提交的树，部署时原子切换，`deploy/controller.sh`），从不来自所有者的工作检出。否则检出里每次保存都立即生效，门禁还没评判过（曾经：改 gate.sh 改变了一个正在运行的门禁；提交到 `rsi/backlog` 的 objective 在部署前几秒内就被分派）。运行的东西必须是被评判过的东西的记录：**所有者的改动部署后才生效**。

后台任务同样守这条规则（[fleet-architecture.md](fleet-architecture.md) §2.2）：工人是否在等自己的后台任务，只依据 Bridge 从会话记录读出的 `job.started` 与 `job.ended`（以及结束它所在执行的 `execution.ended`），从不依据屏幕上的 “N shells still running” 或 “N monitors still running”：屏尾只作为 Jev 看到的证据。停止任务要看 `TaskStop` 的结果说它停了，不看发出的调用（打算不等于做了）；任务开了多久用数据库的时钟（`spawn_now_ms()` 对 `job.started` 的 `recorded_at_ms`）。

所有者部署时暂停落地，同样是记录，它的结束也是（objective 34，[fleet-architecture.md](fleet-architecture.md) §10.3 “Landing: the owner's hold”）。`spawn mission hold --source <源>` 在集成器的落地锁下读源的 `main`（已开始推送的落地先记下结果），记 `source.held`（`main`、`by`、`bound_s`、`reason`，存储写入 `expires_ms` = 记录自己的时间 + `bound_s` × 1000）；结束它的只有一条记录：所有者的 `source.released`，或集成器在数据库时钟（`spawn_now_ms()`）到达 `expires_ms` 之后、每一轮开始时记下的 `source.hold_expired`（存储在此之前、或对已不是当前的暂停一律拒绝，先记下的释放或续期胜出）。集成器的 `land()` 在落地锁下、推送之前从存储读暂停，从不凭内存或时间：被暂停的源上不推送，每个任务每个暂停记一次 `task.held`，任务仍是 `landing`；它的门禁照跑并记下结论，它所在任务组的这一步照常做完基线检查与目标分派，这个源不算“动过”；别的源、停机、预算与 `mission moved` 照常。过了 `expires_ms` 而还没有过期记录时什么也不落地：结束暂停的是记录，不是时钟。没有哪一步依赖哪个循环先跑。所有者的门禁前先暂停 Spawn 源（`deploy/hold.sh`），`deploy/deploy.sh` 在每条退出路径上释放（没有暂停时释放什么也不记），不再为整个门禁停掉 `spawn-integrate`。

所有者推到任务组来源上的改动也是一条记录（objective 21，[fleet-architecture.md](fleet-architecture.md) §10.3 “The owner's landings”）。从前的做法是停掉 spawn-integrate、推送、`spawn mission moved`、再启动：停集成器会杀掉所有任务组、所有来源上正在跑的门禁（2026-11-06 任务 48 因此丢了一个 40 分钟的门禁）；不停就推，集成器的一轮可能在 `mission moved` 记下之前读到新的 `main`，把任务组判成停摆（上表“循环之间假设先后”的例子）。所有者的落地对集成器来说只是一种缺席，不是它能据以行动的记录。现在所有者只跑一条命令 `spawn mission push --source <来源> --commit <commit>`：它把 commit 放进来源的 `refs/spawn-owner/<hash>`（不动任何分支），记下 `source.push_requested`，打印这条请求的事件 id。集成器从不为此停下：每一轮在走任何任务组的步骤之前（第 0 步），按先后应用每条还没有结果记录的请求，持着落地锁（`spawn_landing_hold` 的锁，任务落地的推送与它的记录从不被所有者的落地隔开），从来源本身（不是镜像）读 `main`，快进或合并后用比较并交换移动 `main`，并在同一把锁里记下点名这条请求的 `source.moved`（基线随之移动）；冲突、来源里没有这个 commit、比较并交换连续失败两次，记 `source.push_refused`，什么都不动，也不停摆。所以本轮的基线检查从不会看到所有者移动过却没有记录的 `main`；一轮发现某来源还有未决的请求时（它的落地可能在记录之前就移动了 `main`），这个来源上按基线的停摆一律暂缓，直到请求被应用或拒绝；完全没有记录的移动（绕过 Spawn 的推送）照样停摆。别的任务组、别的来源的门禁照常跑完、照常落地；同一来源上有门禁在跑时，请求等它（只说一次），收回这个门禁的那一轮在任何新门禁开始之前应用它，所以门禁的结论针对的是它跑时的 `main`，从不因所有者而 `stale`（design-owner-push-between-gates.md，D1；2026-11-09/10 Supply PA 有七个门禁因所有者的推送而作废）。加 `--gated` 的请求先评判、后落地：它是来源上的一次评判，排在该来源下一个任务之前（从不顶替正在跑的评判），任务组的门禁用候选自己的场景目录（`protected` 清空）对着 `main` M 评判候选（所有者的 commit，或它在 M 上的落地合并）；新契约的场景在 M 上未解，是还没人解决的目标，回归规则不适用于它们。通过则在落地锁下以比较并交换推上 `main`，`source.moved` 写明 `verdict`；`main` 已红的检查在 M 上同样未解：所有者的门禁带 `SPAWN_GATE_RED_UNSOLVED=1` 运行，说明这一点后接着评其余的，所以红着的 `main` 期间的推送不会因它没造成的红而被扣住或拒绝（否则只能不经门禁推送）。未解的只是 `main` 挂掉的那些测试：候选在这个检查里新挂的测试，或一次没报出任何挂掉测试的运行，都算推送自己的回归。拒绝（或候选里没有任务组的场景目录，`no_scenarios`），记 `source.push_refused`（带 `verdict` 和日志），不计入任何任务组；没有结论（主机故障、中止即运行框架出错、空间不足），什么都不记，按主机故障的退避再评一次；空间不足和门禁没能启动只是等待，不算原因，连续多少次都照旧退避重评，从不因此被拒绝；门禁跑完仍没有结论、且原因与这条请求上一条 `source.push_no_verdict` 记录的 `reason` 相同（同一类失败、同一场景；按库里的记录判断，集成器重启也不影响），就不再评第三次，记 `source.push_refused`（`verdict` 为 `no_verdict`，理由写明该原因，请所有者先判断是候选的问题、测试的缺陷还是基础设施），来源继续往下走（2026-11-11 请求 131083 因同一个确定性故障被评了三次，后面的请求全被挡住）。加 `--urgent`（修红的 `main` 用）的请求不等同一来源上正在跑的任务评判：那次评判被停下（杀掉门禁的进程组），记为被这条请求作废（`task.gated` `stale`，`found` `discarded`，带请求和所有者的理由），不计入任何地方，任务对着新的 `main` 重新评判；所有者自己的评判从不因此被停下。所有者可以用 `spawn mission push --withdraw <请求>` 撤回一条还没有结果的请求（在等、在退避、正在评判都可以）：在落地锁下记 `source.push_refused`，理由为 “withdrawn by the owner”；落地在移动 `main` 之前持同一把锁确认请求仍未决，所以被撤回的请求绝不会落地，正在跑的评判在集成器下一轮被停下，它的结论（包括通过）作废。请求已有结果或不存在时报错，什么都不记；`main` 已经含有这条请求的 commit（落地已推出、记录还没写）时也报错，由下一轮补记落地；`--withdraw` 与推送的其他参数同时给出也报错。请求在前、点名它的结果在后，集成器只依据这两条记录行动，结果与哪个循环先跑无关。所有者的暂停（objective 34）只停任务的落地，不停所有者自己的：暂停中的源上的请求同样被应用，正如 `mission moved` 照常记下。

停滞的升级（`dispatch/stall.rs`，[fleet-architecture.md](fleet-architecture.md) §3 “Stalls”）同样守这条规则：每个未结任务所处的一步都从开始它的那条记录量起（控制记录的 id，或会话事实的 `session_seq`），年龄只用数据库的时钟（`spawn_now_ms()` 对 `recorded_at_ms`），从不凭“集成器最近没跑”之类的缺席推断；条目写明它量自哪条记录，标签里带着这条记录，所以每次停滞只升级一次，重启的 loop 算出同样的结果。

`spawn loop` 的每一趟同样只依据记录与记录写明的时间（objective 23，[fleet-architecture.md](fleet-architecture.md) §3 “When the dispatcher's pass runs”）。每一趟读一次日志的水位线（`max(spawn_events.id)`，对主键的 index-only 读）；调度器的一步（dispatch facts、任务行、停滞事实、门禁与暂停记录、每个 resident 与 supervisor 的存活）只在水位线自上次运行以来移动过、或它自己的某个计时到点时运行，其余每一趟只有那一次水位线读。它的每一个计时都来自它读到的记录，不由循环数出来：投递的重试（`attempts()`：被拒后 `NOT_READY_RETRY_MS`，失败后 `retry_wait_ms()`）、停滞的界（从它站着的那条记录量起）、失败的 Stop 的重试、后台任务的界、取消通知与未写完报告的便条；算不出时间的计时就是现在，绝不更晚；已经到点的时间是这一步现在要做的，不是要等的。两趟之间它等 `LISTEN spawn_events`（`spawn_append_trusted` 已经在每次 append 时通知），超时取通过间隔与下一个到点时间的较早者：**通知只是提示，水位线才是记录**——一条通知结束等待，让变化比今天更早被处理；一条通知丢了最多多等一个间隔，因为下一趟照样读水位线，而没收到通知从不被读成“什么都没发生”。各步至多每个间隔跑一次（loop 一直以来的分辨率），所以一个间隔内的一串 append 是一趟的活；Bridge 对已提交命令的认领不被这个间隔挡住。Bridge 读每台引擎的屏幕与 transcript 不在这个时间表上：它们不由 append 宣告，所以每趟都读（§5）。

集成器的门禁按任务组并发（每个任务组、每个来源同一时刻至多一个判定，全局至多 `--gates` 个用共享测试库的判定，默认 1；场景目录里有 `no-test-database` 的任务组拿不到测试库地址，不占名额）。每个判定在自己的线程里跑完取分支、门禁与落地，各自记下 `task.gated`、`task.landed`；主循环不读线程的返回值，只读日志。结束的线程只在一轮开始、读任务组之前回收，所以一轮看到的任务组快照不会早于任何已结束判定的记录；每一轮都给每个任务组走完停机、预算、落地与目标分派，不因别的任务组的门禁而等；只有落地会让同一来源的其余任务组等下一轮（落地移动了 main 与它们的基线）。在途判定的来源不做镜像上的事（落地、拉取、判定）。空出的门禁给等得最久的就绪任务：从它报告时起，或从它所在任务组上一次判定结束时起，取较晚者；任务组编号不决定先后。进程重启时门禁随进程一起被杀，没有记录，下一个集成器重新判定。

门禁的主机故障同样守这条规则（objective 20，[fleet-architecture.md](fleet-architecture.md) §10.3）：check-tests.sh 在候选上失败时，集成器只依据记下的门禁输出里每条失败及其消息（记录的 `failures`），以及测试数据库日志里落在它自己量出的门禁时间窗内（前后各 1 秒）的崩溃行（记录的 `crash`），判定是主机的故障（`host_fault`）还是工作的（`rejected`），从不只凭拒绝理由的文字；之后的等待只依据记录里的 `due_ms`（记录自己的 `recorded_at_ms` 加退避，由存储写入），不凭进程内存或没有记录的时间。主机故障不计入任何停机规则，连续两次升级给 supervisor 一次。

基线自己与自己不一致同样是主机的故障（objective 033，[fleet-architecture.md](fleet-architecture.md) §10.3）：门禁在跑任何候选代码之前先在基线上评判每个 objective 场景，未解决的结果要两次一致的运行；第一次退出 1、第二次退出 0，候选代码一行还没跑，基线是已经落地的代码，这说的是主机太忙或太不稳定，不是工作的问题。集成器只依据门禁记下的退出状态（4）和它自己写在 stdout 末尾的那一对行（记录里的 `scenario` 与 `exits`）判定，从不凭理由的文字、时间或场景名：记 `host_fault`（objective 020 的结论）加证据 `base_disagrees`，任务原地不动，两种证据共用同一条连续计数与退避；之后再判只依据记录里的 `due_ms`。它不升级（020 的第二条才升级），连续三条的第三条在记录里带 `alert`，由调度器的 digest 送给 supervisor 一次（`host gate-base-disagrees-<事件 id>`），任何数量都不停机。

门禁之前先量主机，不靠门禁崩溃才知道主机没有余量（objective 018）：每次判定在候选构建之后、门禁启动之前，集成器按序量门禁 `TMPDIR` 的剩余空间（`SPAWN_GATE_MIN_FREE_GB`）、`MemAvailable`（`SPAWN_GATE_MIN_FREE_MEMORY_MB`）与测试数据库（连接，再跑一条强制并行的查询，各 10 秒内），第一项不够就不启动门禁，记 `no_room` 并写明 `check`、`measured` 与 `threshold`。判断只凭判定当时的测量和它的阈值；一次跑了 25 分钟、因测试库 `/dev/shm` 不足而崩溃的门禁，不再被读成候选的回归。

执行的每一种结束同样受它约束（objective 28，[fleet-architecture.md](fleet-architecture.md) §3 “The recovery”）：一次 interruption（执行的结束、模型失败的一轮、执行活过来的一次数据库中断）的 cause 全部从记下的事实读出——runner 写在退出文件旁的信号（`9` 是 SIGKILL）、`execution.ended` 的退出码、transcript 里 API error 行的 event id 及其 `apiErrorStatus`/`error`、结束它的那条 Stop 的 command id、环境包络与磁盘读数、恢复时终端服务器的状态、loop 自己数出的失败轮次与窗口——每一条都写进记录的 `evidence`；优先级固定（stopped、budget、memory_limit、host_restart、disk_full、database_unavailable、model_auth、model_unavailable、context_exhausted、crashed、exited），同一个事实只记一次（记录写明它依据的 log 事件 id，重起的 loop 因此既不会重记也不会重发）。每条记录是一次性的控制记录 `execution.interrupted`（owner 写，`spawn_host_record`），它的 `attempt` 是该执行的第几次 interruption，于是 `recover-<execution>-<attempt>` 只指向这一次；revive 是一条命令，不早于 `due_ms` 发出，结果从命令队列读回。wait 只在观测到时解除，从不凭时间：重试的一轮得到模型回答、凭据文件变化、loop 第一次连上数据库、磁盘读数回到 floor——解除本身是一条 `execution.cleared` 记录，然后才是 revive。loop 不因数据库不可达而退出：只有“连不上”的失败不计入 `MAX_FAILURES`，引擎照跑，第一个成功的轮次补记 outage 的 interruption 并让 Bridge 补 checkpoint 引擎在这段时间写下的东西。

Work stealing obeys it too (objective 239, [fleet-architecture.md](fleet-architecture.md) §3.2 "Work stealing"): a queued task moves to an idle resident of the same pool only by a `task.stolen` record that the store appends under the control stream's append lock after checking every rule against the folded tables (the task `assigned`, never typed: no `deliver-<task>-…` command; not pinned; its mission open, not paused, not halted; the taker approved, in the pool, with no open task). The owner is the folded record, never a guess from timing: two takers of one task cannot both win, a delivery whose command exists wins over a move, `spawn_task_delivered` refuses a command into a session that is no longer the task's worker, and a restarted loop or a refold of the log computes the same owner. A started task never moves.

写新代码时的检查：读另一个循环的产物时，问它覆盖的是哪一个 commit、哪一个会话位置、哪一个命令 id；读 `spawn_commands` 时区分成功、失败与尚未运行；超时只决定何时再看，不证明任何事；删掉一个生产者时，搜出它的每个读者。

## 15. 记分卡（`spawn scorecard`）

所有者的目标（2026-11-06）是 Spawn 在每个维度上同时优秀，处在帕累托前沿上：没有哪个维度靠另一个维度退步来变好。`spawn scorecard [--mission N] [--since <time>] [--until <time>] [--json] [--root <dir>]` 一次量出全部八个维度，只读记录：`session_control` 的控制记录（它们的 `recorded_at_ms`）、`spawn_commands` 的行，以及 `$SPAWN_WORKSPACE_ROOT/.transcripts`（或 `--root` 下的 `.transcripts`）里归档的 transcript。没有新增手工维护的计数器、表或列：读同一份记录的人得到同样的数，给出 `--until` 之后同样的参数得到逐字节相同的 JSON（窗口已 settled 之后）。成本只读归档，Bridge 在每一轮发现 transcript 变长时就把它复制进归档（不只在回合结束时），所以运行中回合的模型调用在一轮之内就被计入；JSON 的 `settling` 为 true 表示归档可能还缺窗口结束（`until`）之前的某次调用：依据 `<root>/.transcripts-progress` 里每个原生会话的进度记录判断（某条 `until` 之前写的行还没归档，或执行在 `until` 时还活着而 Spawn 自那之后没读过它的 transcript），不按时间长短；归档追上之后为 false，此后数字不再变。文本形式在首行写 settling，看板在窗口下方显示 `web/src/settling.ts` 的提示（docs/storage.md「The transcript archive」）。看板的 Scorecard 视图（`web/src/components/scorecard/`）读 `GET /api/scorecard?mission=&since=&until=`，它回答的正是 `spawn scorecard --json` 同样参数的 JSON；`spawn serve` 以 reader 登录读库，从它自己的 `SPAWN_WORKSPACE_ROOT` 读 transcript。代码在 `crates/spawn-cli/src/scorecard.rs`（`history` 折叠记录，`measure` 计数，`transcripts` 读 token，`time` 读写时间），事实的查询在 `crates/spawn-postgres/src/scorecard.rs`。

**窗口。** `<time>` 是 RFC 3339（`2026-10-02T00:00:00Z`）或往回的一段时长（`36h`、`7d`）。`--until` 默认是现在（数据库的时钟 `spawn_now_ms()`，一段时长从现在往回数）；`--since` 默认 `7d`，一段时长从窗口的终点往回数，所以给定 `--until` 就固定了窗口。窗口是 [since, until)，至多 400 天；前一个窗口是紧挨在它前面、同样长的一段。不带 `--mission`：先是全队（fleet），然后按 id 列出每个在任一窗口里有任务在开、落地或有任何计入记录的任务（在 `until` 之前指派）的 mission；带 `--mission N`：只有那个 mission（没有记录提到它就拒绝）。事实在一个快照里读：`until` 之前的每条记录，之后的一条都不读。

**定义**（照目标原文）：

Times are a record's `recorded_at_ms`; an event belongs to a window or day when since <= t < until. Days are UTC dates; `days` lists every UTC day the window covers, oldest first, each computed as a window of its own (clipped to the window). A task is *landed* at its `task.landed`, or, on a mission without a gate, at its `task.reviewed` with `accepted` true; it is *closed* at its landing or its `task.cancelled` (or `task.aborted`, or `task.over_budget`, the integrator's stop of a task bigger than its budget), whichever comes first; it is *open* from its `task.assigned` until it is closed (or until the window's end). A task's mission is its `mission_id`. A command belongs to the mission of the task its key names (`deliver-<task>-...`), else of the task open on its session when it was created, else to the fleet only.

- **throughput**: landings in the window divided by the open hours, where the open hours are the length of the union of the scope's open-task intervals clipped to the window. Higher is better. Parts: `landed`, `open_hours`.
- **lead time**: for each landing in the window, its landing time minus its assignment time; for a task with an objective, the assignment of the earliest task of the same mission and objective that was cancelled at or before this task's assignment (the objective's first try, so a re-issue does not hide the wait). `value` is the median, `p90` the 90th percentile, both by nearest rank (the value at rank ceil(p/100 x n) of the sorted list), in whole ms. Lower is better.
- **report to live** (`report_to_live`; objective 081, the performance north star): for each landing in the window, from its task's last `task.reported` before it landed to the first `deploy.finished` with `ok` true at or after the landing (a failed deploy ships nothing). A deploy is known only by when it finished, so a landing made while a deploy ran counts as shipped by it: optimistic by at most one deploy's run. `value` is the median and `p90` the 90th percentile by nearest rank over the live landings, in whole ms; `n` is how many are live, `not_live` how many have no such deploy yet (left out of the figures), and a landing whose task never reported counts in neither. Enough at `min_n` live landings. Lower is better. The Scorecard page shows it beside lead time: "1.0 h from report to live (4 landings; 1 not live yet)". Monitoring only: no gate, integrator or deploy step reads it. Only `<live>/missions/spawn.git` is deployed (deploy/on-landing.sh), so a landing of a mission with a source and none ending in `/missions/spawn.git` (spawn-postgres `scorecard_undeployed_missions`, read beside the facts) is live when it lands: its wait runs to its landing, and `live_at_landing` counts such live landings; a mission with no source keeps waiting for a deploy (objective 159). This corrects the figure, not the work.
- **first-pass quality**: the share of the window's landings whose task never had a send-back. Higher is better. Part: `first_pass`.
- **rework**: send-backs in the window per landing in the window. A send-back is a `task.gated` with verdict `rejected`, `conflict` or `incompatible`, or a `task.reviewed` with `accepted` false. Lower is better. Parts: `send_backs`, `by_verdict` {`rejected`, `conflict`, `incompatible`, `reviewed`}.
- **autonomy**: owner interventions in the window per landing. An intervention is (a) an intent of a person: a command whose principal is `human` or `spawn` (the board's and the CLI's: Spawn's loops have principals of their own), sent again after a refusal counted once (it continues the intent of the latest earlier command of the same principal, session and action when that one finished failed at or before it was created, at most 60 minutes before; objective 049, `spawn_human_intents`), at its first command's creation; (b) a `mission.resumed` (only a human resumes); (c) an owner task: a `task.assigned` with `created_by` `human` on a mission whose `accept` is `review`; (d) a cancel-and-reassign: a `task.cancelled` whose `by` is absent or `human`, followed in its mission by a `task.assigned` for the same objective (or, without one, the same brief), counted at that assignment. A cancellation by one of Spawn's loops (`by` `spawn-dispatch`, objective 019) is not an intervention. Lower is better. Parts: `interventions`, `by_kind` {`command`, `resume`, `owner_task`, `cancel_reassign`}, `retries` (the commands of the window's intents beyond each one's first: not interventions). The experience view `spawn_interventions` holds exactly these, one row each (docs/fleet-architecture.md §4).
- **reliability**: failures of the machinery in the window per landing: every command finished with `succeeded` false (at its finish: a result recorded after the window's end is not in the window's facts, so a command still running at `--until` is unfinished in that window whenever it is asked); every spent delivery, judged as deliver.rs `attempts()` judges it (no attempt succeeded, none open, none `MAY_HAVE_TYPED`, more than `DELIVERY_RETRIES` failures past the first `NOT_READY_FREE` refusals for a pane not ready), at its last attempt's finish; every stall, a distinct `stall-<task>-<step>-<n>` tag in a `spawn-dispatch` input's `tags`, counted once whatever the number of digests that carried it, at the first; and every infrastructure gate outcome, a `task.gated` with verdict `aborted`, `no_room` or `host_fault` (objective 020). Lower is better. Parts: `events`, `by_kind` {`failed_command`, `spent_delivery`, `stall`, `gate_infrastructure`}.
- **cost**: model tokens in the window per landing. A transcript's assistant line with a `message.usage` counts once per (agent, `message.id`), across every copy file, at its `timestamp`: input + cache creation + cache read + output tokens, under its `message.model`. A mission's tokens are those of its tasks' agents between each task's first `task.delivered` and its close (the window's end when open); the fleet's are every agent's, the supervisor's included. Also the gate's machine time: the sum of the gate runs' wall clock in the window (below). Lower is better. Parts: `tokens`, `by_model` {<model>: {`tokens`, `per_landed`}}, `gate_ms`, `gate_ms_per_landed`.
- **gate time**: the median (nearest rank) wall clock of the gate runs in the window, in ms. A gate run is a task's gating or an owner's judging that names its wall clock: a `task.gated` by its `gate_ms` when present, else the last `| stage gate <result> <ms>ms total` line of its `log`, counted for the task's mission; an owner judging (`source.moved` after a gated request, `source.push_refused` when the gate refused it; objective 061) by its `gate_ms`, counted for the mission named by its `mission` (the one whose gate judged it), never for the missions the landing moved (`missions`). A record with neither ran no measured gate and is not counted (an owner judging recorded before objective 061 names no `gate_ms`). Both count for the fleet. Lower is better. Parts: `runs`, `task_runs` and `owner_runs` (`runs` = `task_runs` + `owner_runs`); the Scorecard page says how many of the runs were the owner's. Also `total_ms`, the runs' gate times summed, and `undecided_ms` and `undecided_runs`, the same for the runs whose verdict decided nothing (`aborted`, `no_room`, `host_fault` or `stale`; objective 067). Only judged runs count, each by its record's gate time: a `stale` with no gate run behind it adds nothing, and a judging that ended with no record (a restart killed it) is in no figure, so the line is what the gate spent on judgings that decided nothing, not all of the waste. The Scorecard page reads it under the fleet's and each mission's gate time: "35m of 1.1 h gate time decided nothing (54%)". The card's `owner_runs_from_ms` is the time of the log's earliest owner judging that carries `gate_ms`, whatever the window (null when none does; objective 076): the integrator has written `gate_ms` only since a deploy, so a window that starts before that time does not hold every owner judging it covers, and the page says beside the owner's runs "Owner judgings counted from <time> only: earlier ones carry no gate time." (or "Owner judgings not counted yet: none carries a gate time."), and nothing once the window starts at or after it.

**答案。** 每个维度，对每个范围、每一天，都是一个带 `value`、`n`、`enough`、`better`（`higher` 或 `lower`）、`previous`、`trend` 和它各部分的对象。`n` 是落地数（门禁耗时是门禁运行数）。最小 n 是 3（JSON 里的 `min_n`）：低于它，`value` 和每个按落地平均的部分（`p90`、`per_landed`、`gate_ms_per_landed`）都是 null，`enough` 为 false，文本形式写 `not enough data`（带 n 和最小值）而不写数。`previous` 是前一个窗口的值（那里不够时为 null）；`trend` 按维度的方向比较四舍五入后的值，给出 `better`、`worse` 或 `same`，任一为 null 时为 null；每一天的 `previous` 和 `trend` 都是 null。比值四舍五入到 3 位小数（一半时远离零，用整数算，不经浮点舍入）；毫秒和 token 数是整数。部分总在（没有值时为 null），从不省略。JSON 是 `{since_ms, until_ms, previous_since_ms, min_n, scopes: [{scope: "fleet"|"mission", mission: null|id, dimensions: {throughput, lead_time, first_pass, rework, autonomy, reliability, cost, gate_time, report_to_live}, system_friction: {...}, days: [{day: "YYYY-MM-DD", dimensions: {...}}]}]}`；不带 `--json` 的文本形式给出同样的数，每个维度一行，带方向和趋势（系统摩擦另起一行 `system`），再加每天一行的表。

**系统摩擦账**（objective 680，`system_friction`）：与九个维度并列、绝不混入其中。范围里在窗口内关闭的任务各有一本正交双账（`spawn_core::grading::TaskDualLedger`）：Agent 能力账（`AgentTaskVerdict`，只数真正的质量拒收）与系统摩擦账（0..N 条 `FrictionIncident`）。归因只读记录本身：`task.gated` 的 `host_fault`/`no_room`/`aborted` 记 `controller_host_fault`，`conflict`/`incompatible` 记 `lease_or_patch_cap`，`task.reviewed` 带 `quality: false`（仅因交接草稿被拒）记 `handoff_schema_reject`，`rejected` 与判定性的退回只进 Agent 账，`accepted`/`stale` 两边都不进。对象是 `{incidents, affected_tasks, judged_affected_tasks, wasted_secs, judged_tasks, tax, top: [{bucket, incidents, affected_tasks, wasted_secs}]}`：`tax` 是「遇到摩擦的已判定任务 / 已判定任务」，整数千分比（无已判定任务时为 null）；`top` 至多 `FRICTION_TOP_N` 个桶，按次数降序、同数按桶序。一个任务同一窗口里既撞了系统摩擦又首次通过门禁，仍是 `FirstPass {}` 且保留它的摩擦；纯因基础设施取消、从未被判定过的任务是 `Unjudged {}`，不进任何分母。

**定义没说死的地方，这样读：**

- 一个任务只落地一次（第一条落地记录）；关闭之后的记录不再落地、不再关闭它。`task.aborted`（超预算中止，折叠成 `cancelled`）也是一次取消：它关闭任务，也算重试链里“取消过的一次尝试”，但它是集成器的，不是人的干预。
- 重新指派的前导时间：一个目标在本 mission 里上一次落地之前的尝试属于那次落地，不属于这一次（循环的目标每轮从自己的第一次尝试量起）。
- 一个会话上同时开着几个任务时（常驻工人的队列），命令归最早指派的那个（投递按最早的先送）。
- 取消再指派：每个人的取消，配它之后（按流的顺序）在同一 mission 里第一个同目标（或无目标时同 brief）的指派，各算一次。
- token：一个消息算在它最早一行的 `timestamp`，用它各行里最大的用量（实际上各行相同）；不是 assistant 的行、没有用量、没有消息 id 或时间读不出的行不算。最后写入早于前一个窗口起点一天以上的 transcript 文件不读：一行在它的消息写出时写入，这样的文件里没有窗口内的行（一天的余量吸收主机与数据库时钟的偏差）。一个消息同时落在几个 mission 的任务里时，每个 mission 各算一次，全队只算一次。
- 门禁日志的 stage 行在数据库里读出（只取整行 `| stage gate <result> <ms>ms total`，允许前后空白），日志本身不离开数据库；brief 只以 md5 比较。

**记录。** `task.cancelled` 写明 `by`（调用者）：所有者登录（CLI、人的关闭或退休）是 `human`，supervisor 是 `spawn_supervisor`，循环写自己的名字（集成器 `spawn-integrate`，调度器 `spawn-dispatch`，迁移补的记录 `spawn-migrate`）。更早的记录没有它，算人的取消；不回填。

**因果（§14）。** 每个数都读自一条写明自己覆盖了什么的记录：一条记录自己的时间和它点名的任务或 mission，一个命令的键、会话和时间，一行 transcript 的消息 id 和时间戳。没有任何东西凭缺席推断（任务直到一条记录关闭它之前都开着；投递只有它的尝试这么说时才算用尽，判断和 `deliver.rs` 的 `attempts()` 是同一段代码），也不凭循环运行的先后。
