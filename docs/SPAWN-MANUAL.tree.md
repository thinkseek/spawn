# Spawn 唯一设计手册 (SSOT · Zero-Overlap Closed-ADT Manual)

> 结论：Spawn 用 12 个 Rust crate 与出站签名 Go `spawn-node` 连接现成原语，以单一 PostgreSQL 事件账本为唯一状态真相；`spawn serve` 对外提供 41 个 GET 路由模式和 21 个 POST 路由。本文档是 `thinkseek/spawn` 唯一设计权威，也是与 `thinkseek/spawn-node` 的跨仓契约锚点。

```text
spawn/SPAWN-MANUAL [ROOT RULE · SSOT: 唯一设计权威 · 零重叠封闭 ADT · GOVERNED BY 01-taste/constitution]
├── 0_Authority_And_Doc_Manifest (唯一权威与文档白名单 · 机检禁增野文档)
│   ├── Sole_Design_Authority      ──> `docs/SPAWN-MANUAL.tree.md` 为 `thinkseek/spawn` 唯一设计真相与 `thinkseek/spawn-node` 跨仓契约锚点; 其余 5 份正交专题契约仅承接细粒度边界规格, 与本手册冲突时以本手册 + 实时 `HEAD` 源码为准
│   ├── Entry_Point_Links          ──> `AGENTS.md`、`README.md`、`README.zh-CN.md` 必须直链 `docs/SPAWN-MANUAL.tree.md` (由 `scripts/check-docs.py` 机检)
│   └── Allowed_Docs_Manifest      ──> /* 机检唯一白名单: `docs/**/*.md` 仅允许以下 6 份文件 (1 总纲 + 5 正交专题), 增删须同步本清单与 `docs/feature-map/registry.json` */
│       ├── `docs/SPAWN-MANUAL.tree.md`   ──> 唯一设计手册 (SSOT)
│       ├── `docs/api.md`                 ──> 控制面入口契约: HTTP API 路由表、本地 UDS IPC (`core.sock`) 与 CLI 孪生命令
│       ├── `docs/node-protocol-v1.md`    ──> 跨仓节点协议: `spawn-node` v1 线协议、终端桥、远程 Agent 与 `spawn-e2e-v2`
│       ├── `docs/storage.md`             ──> 统一存储契约: 纯 D6 工作区存储、D6 CAS 二进制/FastCDC/Merkle 格式、L1 `tmpfs`、3 层 Auto-GC、R2 备份与 `fm-cas/v1`
│       ├── `docs/feature-map.md`         ──> 客观验证与图谱: FeatureMap 4 态证据阶梯、导图/覆盖率规范与 `spawn prov` 溯源
│       └── `docs/ops.md`                 ──> 运维配置与升级: 引擎驱动/连接池/SIGHUP 原地重载限额、Bridge 分片、热/冷升级边界、Expand-Contract 与平滑自升级/回滚手册
│
├── 1_Canonical_Domain_ADT (核心域词汇与封闭和类型 · 一词一义零同义词 · 100% 锚定 HEAD 源码)
│   ├── Core_Vocabulary (严格一词一义 · 禁止混用近义词)
│   │   ├── `Node`                 ──> 除控制面外注册接入的算力机 (`spawn-node` v1, DB-blind); 区分本机 OS 适配层 `host` (`spawn-host` / `TerminalHost` / `host_fault`)
│   │   ├── `Guardian`             ──> 每节点唯一常驻守护代理 (`agent_guardian_<node>` / `session_guardian_<node>`, 标签 `spawn_role=node_guardian`), 负责节点级通用中台基础设施 (算力/磁盘/网络/本地订阅池), 待命零 token 消耗, 按需唤醒或直连
│   │   ├── `ProjectResident`      ──> 每活跃 Mission 专属常驻代理 (`mission_residents`: `agent_resident_<name>` / `session_resident_<name>`), 拥有独立一脉相承的逻辑会话, 既支持同节点原生恢复 (`NativeSameNode`), 也支持跨任意算力节点/跨引擎完整恢复记忆与历史 (`PortableCrossNode`, `cap-mission-resident-runtime`)
│   │   ├── `Agent`                ──> 具持久身份、独立分支与工作区的执行主体 (`AgentId`); `Worker` 为领任务的执行者 (`ProjectResident` 常驻或临时 worker), `Supervisor` 为全局唯一调度总管 (专注调度与异常升级, 不替代项目常驻执行)
│   │   ├── `Session`              ──> 某 `Agent` 与引擎的一次持久对话 (`SessionId`), 对应 `spawn_events` 稠密序号 `session_seq`
│   │   ├── `Mission`              ──> Owner 交付的目标单元 (`mission_missions`), 可绑定 Git `Source`、黑盒门禁 `--gate`、backlog 与 `--features` 映射
│   │   ├── `Objective`            ──> Mission backlog 中的编号条目 (`<mission>/<objective>`), 带 `ObjectiveKind` 封闭类型
│   │   ├── `Task`                 ──> 派发给 worker 的单次工作单 (`mission_tasks`), 经审核/门禁后以一父链合并落地到 `Source`
│   │   ├── `Execution`            ──> 引擎在终端内的一次运行实例 (`ExecutionId`), 以 `source='bridge'` 的 `execution.ended` 为权威结束
│   │   ├── `Alert`                ──> 系统自检告警 (`alert.fired` / `alert.cleared` / `alert.judged`, 读 `/api/alerts`, CLI `spawn alerts`)
│   │   ├── `Escalation`           ──> 派发器升级给总管或 Owner 的待决事项 (读 `/api/attention`, 区别于 `Alert` 与人工输入计数 `Intervention`)
│   │   └── `Store`                ──> PostgreSQL 唯一事实账本 (`PostgresStore` / `StoreError`; 区别于工作区端口 `WorkspaceStore` 与离机归档命令 `spawn store`)
│   ├── Closed_Rust_ADTs (与 `crates/` 源码 1:1 锁定 · 禁笛卡尔积 bool)
│   │   ├── `NodeAuthority`        ──> `struct { node_id, boot_id }` (`crates/spawn-core/src/authority.rs`) · 稳定节点身份 + 重启单调化身
│   │   ├── `FencingToken`         ──> `struct { holder: NodeAuthority, lease_epoch: u64 }` · 唯一有效租约凭证
│   │   ├── `FencingVerdict` :=    `Accepted {} | StaleEpoch { current_epoch, reported_epoch } | StaleBoot { current_boot_id, reported_boot_id } | NodeMismatch { holder_node_id, reported_node_id }`
│   │   ├── `ExecutionDriver` :=   `HerdrLocal {} | RemoteSandbox {}` (`authority.rs`) · 与 `VouchFreshness := Fresh {} | Expired {}` 共同绑定执行权证
│   │   ├── `LoopRole` :=          `Combined {} | ControlPlaneOnly {} | BridgeOnly {}` (`crates/spawn-cli/src/commands/loops.rs`) · 控制面与本地 Bridge 严格拆役
│   │   ├── `AgentStatus` :=       `Idle | Working | Blocked | Unknown` (`crates/spawn-core/src/port.rs`) · 配合 `TerminalOrigin := SpawnManaged { owner_session, terminal_name, workspace } | External {}` 与 `TerminalLiveState := Live { pid } | Exited { cause }` (`tui.rs`)
│   │   ├── `GuardianBeat.state`   ──> `"live" | "starting" | "restarting" | "degraded" | "disabled" | "standby"` (兼容旧值 `"running" | "idle" | "recovering" | "stopped" | "error"`; `GuardianFallbackReason := ApiError | RateLimited | QuotaExhausted | AuthError | LaunchFailed | ProcessCrashed`, `crates/spawn-node-proto/src/heartbeat.rs`, `activity <= 120 chars`, `last_error <= 256 B`, `pool_size <= 16`, `candidates <= 8`)
│   │   ├── `NodeState` :=         `Idle | Active | Draining` (`heartbeat.rs`) · `UpgradeState := Upgrading | RolledBack` · `UpgradeReason := FetchFailed | VerifyFailed | CrashLoop | NoBeat`
│   │   ├── `MissionState` :=      `Open | Active | Done | Dropped` (`crates/spawn-cli/src/integrate.rs`) · `WorkspaceKind := Code | Media | Factory | General` (`mission.rs`)
│   │   ├── `ObjectiveKind` :=     `OneShot | Recurring { metric, target, dir }` (`crates/spawn-cli/src/objectives.rs`)
│   │   ├── `TaskState` :=         `Assigned | Delivered | Reported | Revise | Accepted | Cancelled | Landing | Landed` (`crates/spawn-core/src/mission.rs`)
│   │   ├── `Placement` :=         `Local { session } | Remote` (`crates/spawn-cli/src/supervise.rs`; CLI `PlacementFlag := Local | Remote` 于 `objectives/project.rs`)
│   │   ├── `CommandAction` :=     `Start | Input | Resume | Stop | Key` (`crates/spawn-core/src/command.rs`; `deny_unknown_fields`, 引擎注册表 `claude` 默认 + `agy` / `codex` / `gemini`)
│   │   └── `GradingStack`         ──> `SkillGrade := L1 | L2 | L3`, `PresetState := Unexamined | Active | Demoted | Disabled`, Top-Down 三层 (`T3/l3` 顶层决策, `T2/l2` 主力, `T1/l1` 机械卸载, 只升不降), `TaskDualLedger` 将质量返工与 5 个实源 `FrictionBucket` (`HandoffSchemaReject | LeaseOrPatchCap | PromptSafetyTrip | ControllerHostFault | DriftAndStall`) 严格分账 (`AttemptFailureKind::of_gate_event` 把 `refusal_kind="landing_infra"` / 历史 `verify_chain refused` / `graft quarantine rejected` 及 `stale` 归入 `LeaseOrPatchCap` 且不增 `quality_rejections`, `task.drifted` 归入 `DriftAndStall` 且 `wasted_ms=0`); `spawn_grading_apply` 保证配额冷却 `cooling_until_ms` 非空写入取 `greatest(现有未过期值, 新值)` 且 `preset.state_changed` 开关切换保留未过期冷却 (仅显式 `null` 清空)
│   └── Legacy_Compat_Shims (只读兼容旧拼写 · 严禁用于任何新代码/新 UI)
│       ├── HTTP_Aliases           ──> `serve.rs::ALIASES` 14 条旧路由 (`/api/session/*`, `/api/fleet/<id>/{commands,judgements}`, `/api/pane/*`, `/api/mission/*`, `/api/missions/task/<n>`, `/api/rsi*`) 仅发 `Link: rel="successor-version"` 兼容
│       └── Web_Redirects          ──> `navigation.ts::RETIRED_ROUTES` (`#/rsi -> #/missions`, `#/coverage -> #/features/coverage`, `#/alerts -> #/inbox`, `#/storage -> #/hardware`) 仅重定向
│
├── 2_Control_Plane_And_Isomorphic_Node (薄控制面 × 同构计算节点 × 每节点守护 × 零 ttyd 复用终端)
│   ├── Thin_Public_Control_Plane  ──> `gcp-edge`: PG17 唯一账本 + `spawn-serve` (或 `spawn-core` UDS + Go `spawn-node-edge`) + `spawn-node-gateway` (或 `spawn-node-gw`) + `spawn-node-out` + Caddy TLS; 运行 `LoopRole::ControlPlaneOnly {}` + `SPAWN_GATE_REMOTE=node-required`; **零本地编译、零本地门禁、零本地 Agent**
│   ├── Isomorphic_Compute_Nodes   ──> 每台算力机运行同构 Go `spawn-node` (`v0.1.30+`) + 独立 cgroup `spawn-hc.service` (`herdr-core` + 纯 Rust `ghostty-vt`, `KillMode=process`); **严格 DB-blind** (零 PG 凭据/连接串), 仅出站 Ed25519 签名 HTTPS/WS; 无值守 Linux 任务强制 `bwrap` 命名空间沙箱 (`sandbox:namespace`, `/` 只读), 无沙箱主机 (Mac) 仅允许值守会话 (`attended_on`); 浏览器/节点端到端加密通道走 WebCrypto `spawn-e2e-v2` (详见 `docs/node-protocol-v1.md`)
│   ├── Per_Node_Guardian          ──> `spawn-node` 内 `agentexec.GuardianManager` 统一纳管每节点守护终端:
│   │   ├── Standard_Labels        ──> `spawn_owner=spawn`, `spawn_role=node_guardian`, `spawn_node=<name>`, `spawn_agent_id=agent_guardian_<name>`, `spawn_session_id=session_guardian_<name>`
│   │   ├── Orb_Seamless_Adoption  ──> `adopt_session_id` 在 `orb` 无缝接管 `agent_resident_ops` (`serve/home/fleet.rs::project_node_guardians` 合并 `beat.guardian` + 在线 `node_guardian` pane, 零重复幽灵行)
│   │   └── Runtime_Discipline     ──> 支持 `resident`（默认）与 `on_demand`（冷启 `standby`、唤醒后保持活体待命、稳态 exit 0 回 `standby`），主候选 + 显式 `fallbacks` + 节点本地 `agent_engine_models` 自动兜底池（禁选退役通道、按分窗口 `local_quotas` 跳过耗尽家族、0-Keep 节点 `env -u` 真实剥离），429/503/配额/鉴权/崩溃自动冷却切换并写脱敏 `HANDOFF.md` + 一次异步衔接提示，保留 `spawn_engine`/`spawn_model`/`spawn_profile`/`spawn_guardian_fallback`/`spawn_guardian_reason` 标签跨重启回读，`SIGHUP` 热重载配置
│   ├── Zero_Ttyd_Terminal_Path    ──> 全链路零 `ttyd`, 单条复用 WebSocket 通道打通实时交互 PTY:
│   │   ├── Node_To_Gateway        ──> `GET /node/v1/terminal-bridge` (`Sec-WebSocket-Protocol: spawn-node-bridge.v1`), 携带 `inventory` (`current_activity <= 120 chars` + `screen_preview <= 8 × 120 chars` 脱敏尾行, 仅作前端静默语义推断输入, 向后兼容旧节点省略; 节点与控制面所有后台 `terminal.read` 强制 `lines: 0` 仅读可见屏，严禁触发 `herdr-core::stitch()` 滚屏锁死输入与全屏重绘), `snapshot` (可选 `t3_json` `<= 128 KiB`、无 NUL 的结构化 T3 Code 投影 JSON 字符串 (`messages` + `pending_requests`, 旧节点省略, 供前端对话时间线与审批/问答卡片渲染)), 允许列表 `BridgeRpcCommand` (`terminal.send` / `terminal.keys` / `terminal.interrupt` / `terminal.wait` / `terminal.respond` / `guardian.ensure`; `terminal.respond` 以 `request_id` + `decision` (`accept`/`acceptForSession`/`acceptAlways`/`decline`/`cancel`/`dismiss`) 或 `answers` (按提问 `id` 作答 `user_input`) 响应待处理请求, 回执 `{request_id, outcome: responded|dismissed}`) 与二进制帧 (`WIRE_DATA`/`WIRE_CREDIT`/`WIRE_CLOSE`/`WIRE_RESIZE`)
│   │   ├── Structured_Runtime     ──> 支持 `structured-driver=1` 的远程任务经同一桥收发 `turn.*` 与 `mcp.*`，以 ACK 结算指令，按游标读取回合。NotificationMailbox 将子任务完成事件转为主动唤醒，阻塞与等待释放推理份额，交接仅带 token 预算内的增量和 thread_ref
│   │   ├── Guardian_Summon_RPC    ──> `POST /api/nodes/<name>/guardian/ensure` (仅 operator/owner; viewer `403`, 非法名 `400`, 离线 `503`) 经回环管理桥 (`/internal/v1/terminals/<node>/_guardian/rpc`) 下发 `BridgeRpcCommand::EnsureGuardian {}` (`guardian.ensure`) 返回 `{node, address, status, agent_id, session_id, engine, model, fallback, fallback_reason}`
│   │   └── Browser_Attach_WS      ──> `spawn-serve` 经 `spawn-herdr-relay.v1` 桥接至浏览器 `Sec-WebSocket-Protocol: spawn-terminal.v1` (`xterm.js` 交互 PTY + 实时 resize + 首帧重放; 客户端 `terminalInput.ts::isHoverOnlyMouseReport` 过滤裸 `?1003h` 无按键鼠标悬停移动事件以防 WAN WS 洪泛，完整保留点击/拖拽/滚轮/键入/粘贴; viewer 强制 fail-closed `observe` 模式, 禁 `WIRE_DATA`/`WIRE_RESIZE`)
│   └── Unified_Landing_Loop       ──> RSI 无独立控制器, 本质为带 `--gate` 的 objective mission (及由外部业务 Mission 触发的 `[friction-rsi]` / `[grading-rsi]` 故障回流自修闭环: `spawn ops patrol` 周期扫 PG `grading_frictions` 含 `gate_ms`/`stage_ms`/`kind='gate'` 远程作业（严禁借用 `agent` 作业）兜底与双阈检测, 并同步周期扫 `api_evaluation` 的评分/SLA/覆盖率诊断（`SPAWN_GRADING_RSI_INTERVAL_SECS`, 默认 3600s, 24h 冷却, 空目录跳过, `friction:*` 去重）, 亦检查近 60 分钟同仓重复 L0→L1 spill `>= 2` / `fallback_local >= 3` 的幂等 `gate_degradation` 告警, 带脱敏任务/错误样本唤醒 `session_supervisor`, 后者先核根因再派可逆冷却/作用域 `Mission #1` `--difficulty l2` 修复单, owner 独占目录写/计费项走 `For the owner:` 升级): `spawn integrate` 在 `pass_on` 读侧按 30s 节流将 GitHub `origin/main` 单一真值 (`integrate/upstream.rs`, `UpstreamPolicy::GitHubSingleTruth`) 同步至本地裸仓/D6/控制器 (分叉本地头归档于 `refs/spawn-archive/diverged-*`), 写侧经 `scripts/rsi/gate.sh` (或远端 `JobKind::Gate`, 按节点上报的 `spec.gate_cap_mb` 与 `spec.l0_headroom_mb` 选址与自适应 L0 容量, 避免静默截断; 跨仓 L0 预算算术由单一 Cairn SSOT `spec/cairn/l0_budget.ca` 经 `z3` 全域证明并零 FFI 同步发射至 `spawn-core::l0_budget` 与 `spawn-node/executor/l0_budget_verified.go`，跨仓结果分类与 `wrapper_error` 处置由 `spec/cairn/result_outcome.ca` 经 `z3` 全域证明并零 FFI 同步发射至 `spawn-core::node_proto::result_outcome_verified` 与 `spawn-node/result/result_outcome_verified.go`，跨仓租约自围栏与故障切换边界由 `spec/cairn/lease_fence.ca` 经 `z3` 全域证明并零 FFI 同步发射至 `spawn-core::node_proto::lease_fence_verified` 与 `spawn-node/leases/lease_fence_verified.go`，跨仓存储分层水位迟滞与心跳内存/草稿盘容量契约由 `spec/cairn/tier_watermarks.ca` 经 `z3` 全域证明并零 FFI 同步发射至 `spawn-core::node_proto::tier_watermarks_verified` 与 `spawn-node/tiers/tier_watermarks_verified.go`) 黑盒裁决后对 GitHub 源走分支推送 + `gh pr create`/`--auto --squash` (`Landing::PendingUpstreamPr`), 对本地源保留非快进一父链 CAS 落地 `main`; `host_wait` 与 `room_wait` 按整个 Mission 生效防同 Mission 多任务交替绕过退避，`RefusalClass::ControllerPack {}` 确定性缺包错误转 `host_fault` (`evidence="cannot_judge"`, `scenario="controller-pack"`, 5m–60m 指数退避与 2 次升级告警) 而非 3 连快 `aborted`/10m 自动重启风暴，`task.gated` `host_fault`/`aborted` 恒带整数 `gate_ms` (实跑毫秒或未入队显式 `0`); `landing` 态 `spawn_integrator_record` 仅接受持有 L1 (`spawn_landing_hold`) 且匹配当前 `revision` 的离场 `task.gated` 结论 (`stale`/`rejected`/`conflict`/`incompatible`)，否则须走 `abort-landing`，无 L1 或迟到/重复事件幂等忽略
│
├── 3_Event_Log_Projections_And_Storage (单一写真相 × L0–L4 读视图 × 角色隔离 × 纯 D6 存储)
│   ├── Write_Truth_And_Queue      ──> `spawn_events` 唯一只追加事件真值 (双序号 `id` + `session_seq`, 去重键 `(session_id, source, source_event_id)`, `pg_notify('spawn_events', id)`) + `spawn_commands` 单会话串行租约队列 + `spawn_grants` + 触发器 `spawn_gateway_insert` 写入门禁
│   ├── Read_Views_L0_To_L4        ──> 全读视图无物化视图, 一律 keyset 分页禁 offset (`crates/spawn-postgres/sql/schema.sql`):
│   │   ├── L0_Facts               ──> `spawn_events`, `spawn_commands` (原子事实)
│   │   ├── L0_Dataset_Export      ──> `spawn dataset export --out <dir>`: 只读 `spawn_reader` 脱敏 SWE 轨迹 JSONL + summary (每完成任务一条; 密钥/邮箱/主机/家目录/私有仓库 URL 共享 redactor; 产物仅落 owner 指定私有目录, 不入库不发布)
│   │   ├── L1_Session_Fold        ──> `agent_state`, `agent_status` (读每会话一行投影表 `spawn_session_state`, 仅在 `spawn_append` 内步进/异常 `spawn_session_fold` 重折)
│   │   ├── L2_Details             ──> `agent_timeline` (排除 observer), `agent_judgements`, `agent_executions`, `agent_artifacts`, `agent_open_tools`, `agent_open_jobs`
│   │   ├── L3_Structure           ──> `agent_tasks`, `agent_task_events`, `agent_lineage`, `agent_relations`; CLI `spawn trace --task <id>` 只读聚合任务会话/作业/重试/故障转移/门禁返工边、model/gate/queue 耗时与 tokens/USD 缺失计数; `spawn trace --summary [--since <dur>]` 在只读重复读事务内聚合 `mission_tasks`+`spawn_events` 的取消/失败根因桶与缺失证据计数
│   │   ├── L4_Freshness           ──> `agent_freshness` (`max(session_seq)`, `max(id)`, `last_event_at_ms`)
│   │   └── Grant_Filtered_Readers ──> 非 owner/reader 经 `security definer` 函数按 `spawn_grants` 过滤: `spawn_read_{state,status,tasks,freshness}()`, `spawn_read_{timeline,judgements}(session_id)`
│   ├── PG_Role_Isolation          ──> `spawn-kdf` (PBKDF2-HMAC-SHA256) 按库派生最小权限登录:
│   │   ├── `spawn_reader`         ──> 全表/视图只读 (`spawn serve` `reads`/`events` 池)
│   │   ├── `spawn_human`          ──> 仅可执行 11 个 `spawn_human_*` 人工幂等写函数 (`writes` 池)
│   │   ├── `spawn_supervisor`     ──> 受 `spawn_grants` 约束 (`*` read, `agent_worker_*` all)
│   │   └── `spawn_node_gateway`   ──> 仅可调用 `spawn_node_gw_*` 先验签再提交函数, 零直查表权限 (`spawn_terminal` 已退役禁登录)
│   └── Pure_D6_And_Durability     ──> 唯一工作区存储与容灾体系 (详见 `docs/storage.md`):
│       ├── D6_CAS_Sole_Backend    ──> `SPAWN_WORKSPACE_BACKEND=d6` (未设默认 `d6`), 根标记 `<root>/.spawn-workspace-backend = d6` + `.d6/cas` + `.gc-fence` + `refs.journal` + PG `RefLedger`; `GitBorderAdapter` 仅在 `.sources/` 与门禁边界投影 (`>100 MiB` 切 `spawn-pointer-v1`); 单一配置 `SPAWN_GRAFT_CONFIG`（`0400/0600` JSON，`default_mode` 默认 `"off"`，按 `repos` 精确 `<owner>/<repo>` > `<owner>/*` > `default_mode` 封闭映射 `off`/`mirror`/`primary`，全局零误伤）统一控制 `UpstreamPolicy::GraftPrimary`（推 `refs/for/main` + 精确 `policy_hash` 证明 + Graft CAS 落地）与 `agent_jobs/graft_bridge.rs` 的 `AgentReturn` Bundle / `SignedCOB` 接入（未配零开销）
│       ├── Adaptive_Tmpfs_L1      ──> `SPAWN_D6_TMPFS_ROOT` 有界 L1 内存层 (`SPAWN_D6_TMPFS_BUDGET_MB=2048`), 宿主机预留底线 + `>=80%`/`>=60s` 自动落盘, 压力超限无缝回退 L1 磁盘
│       ├── Three_Layer_Auto_GC    ──> `spawn gc` + `spawn-gc.timer` (15m): (1) PG `spawn_gc_sweep` 清理过期分片/队列/终态远端任务; (2) 宿主机发布目录与孤儿产物 GC (`self-upgrade.lock`); (3) 手工 `spawn gc --host` L0 RAM 优先 -> L1 磁盘安全清扫。D6 持久 GC 保留已 pin 的 blob 索引及其全部分块
│       └── Encrypted_R2_And_FMCAS ──> 每小时 `spawn backup dump` + 每日 `bundle`/`verify`/`restore-drill` 加密入桶锁 R2 (`spawn-store`, 本机无权删改锁定期对象) + `fm-cas/v1` 域分离确定性可恢复键 (`spawn backup cas`) + `SRW1` 全舰队端侧非对称加密原样原始会话归档 (`POST /node/v1/raw-sessions/segments` -> `spawn_raw_session_segments` + `spawn raw-archive keygen|list|export|decrypt`, 节点仅持公钥、零明文入库、永不 GC)
│
├── 4_Web_UI_Mental_Model_Constitution (前端路由单责图 × `#/agents` 严格双屏宪法 × 只读诚实设置)
│   ├── Top_Level_Routes (锚定 `web/src/navigation.ts::NavView` & `web/src/App.tsx` · 15 视图 / 5 主入口 + 演示屏)
│   │   ├── Home (`home`)          ──> `#/fleet` (当前裸 `#` 兜底入口: `/api/home` 快速下需求、系统健康与逐条运维诊断链接、进展与交付、活跃舰队总览与单行待处理提醒) + `#/inbox` (`#/inbox/<key>` 队列与现场上下文分栏。待处理只收可执行的人类决策，底栏提供多选一、直接回复或阻断项目的恢复/暂停/交主控排查。仅知悉可确认并在 5 秒内撤回。任务门禁因果链只展示在任务详情，告警不推断判定) + `#/graft` (Graft 长效监控: 节点 5 分钟 Watchdog VmRSS/延迟趋势、Live Primary 仓库对账、Node Guardians 与 L1 自愈告警时间线，读取 `/api/graft/monitor`)
│   │   ├── Projects (`projects`)  ──> `#/missions` (项目任务板、检查点与落地状态) + `#/features` (能力导图默认首屏 `viewMode="mindmap"` 全画布 `FeatureMindMap`, 含 `spine`/`architecture`/`columns` 与 `#/features/coverage`; 能力优先着陆面, UI 永不自算状态)
│   │   ├── Chat (`chat`)          ──> `#/agents` (下方严格双屏 Swarm 控台) + `#/sessions` (事件时间线与调用链) + `#/terminal` (`#/terminal/<addr>` 纯全屏终端直达)
│   │   ├── Automation (`automation`) ──> `#/automation` (运行中任务线、常驻循环、授权定时与事件触发记录)
│   │   ├── Settings (`settings`)  ──> `#/settings` (默认 `#/settings/subscriptions` 只读 Keep 实时凭据与配额池 + `#/settings/policies` 访问角色/设备/项目策略与移动终态 Web Push 自选开关（默认关；`/api/push/*` 经同一 human 授权，VAPID 密钥服务端生成存 PG）) + `#/cost` (费用与预算账本) + `#/hardware` (节点 CPU/内存/磁盘/压力遥测) + `#/grading` (三级预设、系统摩擦账本与 episode 回放; 另含「跨项目 Web & UI 评估（5 站 · 零基反通胀）」面板: `GET /api/grading` 附加只读 `ui_eval` 快照, `POST /api/grading/ui-eval` 以 `SPAWN_UI_EVAL_TOKEN_FILE`/共享 Graft token 文件或写会话经 `serve/ui_eval.rs` 原子 `0600` 写入 `ui-eval/latest.json`; 封闭 ADT 纯 L1 `Pass/Warn/Veto` 计数 + 六轴 `0..5` 零基分, 棘轮硬封顶 veto>0→≤49 / warn>0→≤69, 对齐 `01-taste/ui-craft.tree.md::12`) + `#/scorecard` (自治评分卡, `mission.resumed` 写侧恒带显式 `by` 且仅 `human`/`owner` 计入人工干预; 另提供只读交付结果报告 `spawn scorecard delivery` / `GET /api/scorecard/delivery`, 6 正交轴 `wall_clock_ms` / `compute_ms`+`queue_ms` / `cost` / `events` / `actors` / `window_mode`+`activity_window` 与 2 条守恒律 `sum(10 相位)+unaccounted_ms==total_ms`、`4 责任域+unclassified==events.total`; `grading_frictions` 保留 5 活桶 `handoff_schema_reject`/`lease_or_patch_cap`/`prompt_safety_trip`/`controller_host_fault`/`drift_and_stall` 且 `landing_infra` 拒收不计 `quality_rejections`, `task.drifted` 计 `drift_and_stall` 且 `wasted_ms=0`; 旧 `system_wasted_ms`/`system_wasted_by_bucket_secs` 已从交付报告删除)
│   │   ├── Presentation           ──> `#/show` (`?present` 全屏无壳大屏看板)
│   │   └── MobilePushCard         ──> `#/push`（Web Push 通知点击后的紧凑终态卡片 `?p=<payload>`，批准/拒绝复用 `/api/approvals/<session>/act` 同一授权路径）
│   ├── Agents_Two_Screen_Constitution (不可妥协 · 由 `App.tsx::isPureTerminal` 强约束)
│   │   ├── Screen_1_Swarm_Overview──> `#/agents` **纯粹实时语义状态墙 (`AgentsConsoleView` + `SwarmOverview` + `ProjectResidentsBand` + `AgentPresenceScene` + `agentPresence.ts`)**: **严禁**出现任何原始终端文本墙或黑色终端小窗 (`screen_preview` 仅作前端静默语义推断输入, 清洗 CLI/URL/ops 协议噪音, 隐藏原始内部 pane ID, 原始 PTY 终端严格独占 Screen 2); 顶部 Pulse Bar + 顶排 `节点守护` 浅色语义微场景卡片 (9 态封闭 ADT `AgentPresenceKind` 视觉场景 + 动作动词/目标芯片/产品化摘要、在线一键打开终端 / 未上岗一键唤醒 `guardian/ensure`) + 中排 `项目常驻代理` (`ProjectResidentsBand`, 展示每个活跃 Mission 绑定的专属常驻代理、连续 `session_id`、跨节点可恢复节点数与一键进入会话/项目) + 次排去重 `协作代理` (排除已展示的守护终端，零重复行，按 `attention > working > queued > idle > error` 排序); 自适应密度 (`<= 12` 语义卡片 / `> 12` 单行紧凑语义条, `SWARM_COMPACT_THRESHOLD = 12`, 支持 `自动/卡片/紧凑` 三档切换 `auto|cards|compact`); 其他会话与历史记录默认折叠隐藏
│   │   └── Screen_2_Pure_Terminal ──> `#/agents?terminal=<node>/<local>` (及 `#/terminal/<addr>`) **100% 独立满屏 `xterm.js` PTY 终端 (`StandaloneTerminalView`)**: 仅保留极简单行顶栏 (`← 返回`、身份标识、在线状态徽章、重连; T3 载体带可解析 `t3_json` 时另出 `t3-view-toggle`, 在整屏结构化对话时间线 `T3TimelineView` 与原始终端视口间切换, 同为同屏替换而非侧边栏混排) 与终端视口; **严禁**与终端混排任何侧边栏、Swarm 轨、Activity 事件流或 Inspector 抽屉, 通用 Composer 输入面板 (旧 `AgentComposerPanel`) 仍为墓碑禁件; 底部输入区按载体渲染: T3 Code 载体 (`labels["spawn.carrier"]="t3_code"` 或快照带 `t3_json`) 在 `pending_requests` 非空时先显示 `T3PendingRequestsBar` 审批/问答卡片 (批准决策或 `user_input` 回答, 经同一 action 路由提交 `respond_request`), 其下为内联 composer (`data-testid="t3-composer"`, 内含 `t3-send` 发送与 `t3-interrupt` 中断); 非 T3 可交互载体在触屏 (`pointer-coarse`) 下显示的 `QuickKeyBar` 快捷按键条 (直接写入 PTY, 非文本输入面板, 未 live 时按键禁用); composer 仅在地址有效、识别为 T3 载体 (发现标签或 `t3_json` 投影)、角色非 viewer、非只读观察载体 (`spawn.control="observe_only"`) 且终端未退出时渲染, 不要求 PTY 实时流已连接, 经 `POST /api/agents/<addr>/action` 提交 `send_text`/`interrupt`/`respond_request`, 不恢复任何侧边式 Composer 面板
│   └── Settings_Honest_Boundary   ──> `#/settings` 及其子入口 (`#/cost`, `#/hardware`, `#/grading`, `#/scorecard`, `#/settings/policies`, `#/settings/subscriptions`) 为费用/预算/访问鉴权/只读 Keep 订阅唯一归属; 订阅页严格只读实时真相, **严禁**假写入表单与裸 Keep ID 输入框
│
├── 5_FeatureMap_Verification_And_Auto_Workflow (4 态证据阶梯 × 密码学验真 × 全自动防漂移门禁)
│   ├── Four_State_Evidence_Ladder ──> 严格单调证据阶梯 `planned -> implemented -> verified -> live` (全部服务端从事件日志推导, UI 仅归一化展示; 正交 `iteration`: `iterating | stable | pending`, 缺失证据以具名 `gaps` 呈现)
│   ├── Capability_Priority        ──> `chain_tier` (`main`/`core`/`support`) 由 `docs/feature-map/registry.json` 单一声明 (`spawn-core::feature_priority::ChainTier`), 纯零 IO 核 `spawn-core::feature_priority` 按 `55% Fatality` (`85/60/30` + 实态 `unproven +15` + 14d `grading_frictions +5/次` 上限 `15`) + `30% Heat` (去重分摊代码提交、排除文档/锁文件噪音) + `15% Blast` (依赖入度 + 跨仓协议暴露 `+4`) 评定 `P0/P1/P2`, 同步驱动 CLI `spawn features priority`、`GET /api/features` (`priority`/`priority_summary`)、Web `#/features` 徽章/主线筛选/详情分解、`objectives::choose_prioritized` 派单排序及 `integrate` 门禁/远端队列优先级 (`repair=8 > P0=6 > P1=3 > P2=0`, 均低于 `OWNER_PRIORITY=10`)
│   ├── Minimal_Verifiable_Proof   ──> Ed25519 `orb-gate` 签名验真 (`spawn context export-chain|verify-chain --trust-anchors <file>` + `trust-anchors.json`) + 最小可验证 DAG 因果链 (`spawn_core::coord::{chain, dag, intent}`, 含统一 `.intent` DSL/JSON 意图节点 `IntentSpec`/`IntentChain`（支持 `inherit <parent>` 继承 `must_not`、带引号 principal 声明与 `split` 子意图透传）、跨模型/跨生产者家族防自审紧密度审计 `TightnessCheck`、`must_not`/`must_hold` 全量单调继承、witness claim 规范化守恒、oracle 单调收紧（`Conservation` 同指标阈值收严放行）、未知 cover witness 与孤立影子节点拒绝与正反例 witness/oracle 无降级精化证明，原生接入 `TaskContract.intent` 与 `verify_chain`) + 发布三元组绑定 (`registry.json` + `feature-coverage.json` + `feature-landings.json`) + 全文件溯源 (`spawn prov`, `prov_changes`/`prov_entries`/`prov_edges`)
│   └── Automated_CI_Gates         ──> 全自动机器校验, 零主观审阅:
│       ├── `gate.toml`                    ──> 声明式验证 DAG (`schema = "spawn.gate.v1"`, 经 `spawn-gate v0.3.0` `verify` 按波次并行调度 `pr` 增量 / `ab-pr` 零编译 A/B / `gate-static` 静态审计 / `live` 发布后只读探针; 含 `[ab_policy]`、`pin_manifest` 与统一工具链清单 `toolchain_manifest`)
│       ├── `scripts/check-docs.py`        ──> 链接/锚点、EN/ZH 标题对齐、SHA-256 校验、注册表零野文件、SSOT 清单白名单、Web 路由对齐、Legacy 墓碑禁止、HTTP `ROUTES` 与 `BridgeRpcCommand` 双向校验
│       ├── `scripts/check-changed.sh`     ──> 提交卫生 (`Co-Authored-By`/`ByteDance User` 零容忍)、Linux 直连 `spawn-gate verify --manifest gate.toml --profile pr` 并按变更动态执行单 crate `clippy`/`test`、`shellcheck` 与新增/删除文件 `features check`
│       ├── `scripts/check-code-health.py` ──> 大文件防膨胀、shell 风险、`tagged_unit_variant=0` 与 ADT/clippy 棘轮
│       ├── `scripts/check-cairn-wiring.py` ──> Cairn 内核封印/接线/SQL 锚点棘轮（无参数，可直接 `python3 -I scripts/check-cairn-wiring.py` 运行），锁定三条不变量：① 每个 `spec/cairn/*.ca`（含跨仓 `l0_budget`/`lease_fence`/`result_outcome`/`tier_watermarks` 与 Rust 独占 D6 持久 GC 围栏协议 `cas_gc_fence`）的 sha256 须包含在同名 `.proof.json` 的 `sources[].sha256` 中，且发射的 Rust 工件（`crates/spawn-core/src/.../*_verified.rs`、`crates/spawn-cas/src/cas_gc_fence_verified.rs`）哈希等于 `rust_sha256`（未在脚本 `KERNELS` 登记的 `.ca` 或缺失的 `.ca`/`.proof.json`/Rust 工件同样失败）；② 每个内核 `required_fns` 中的函数在 `crates/` 下至少有一个真实非测试生产 Rust 调用（先剥离 `//`/`/* */` 注释、字符串/字符字面量、`#[cfg(test)]`、`mod` 声明与 `use` 语句，再匹配 `<module>::<fn>(` 或 `<fn>(` 调用形态，排除 `fn <fn>(` 定义与 `tests/`、`benches/`、`examples/`、`tests.rs`/`*_tests.rs`/`*_test.rs`，防 proved-but-unwired）；③ `crates/spawn-postgres/sql/schema.sql` 的共享边界常量须与 `.ca` SSOT 一致（`spawn_node_place` 的 `v_headroom` 默认 `4096`、`spawn_node_failover_policy` 区间 `between 10000 and 300000`），当兄弟 `../spawn-node` 目录存在时，所有登记 `go_sibling` 且 proof 带 `go_sha256` 的 Go 工件必须存在且哈希匹配（目录存在但文件缺失即失败；仅当整个兄弟目录不存在时打印 `SKIP` 行并跳过）。`scripts/check-changed.sh` 在任意 `*.rs`、`spec/cairn/*`、`crates/spawn-postgres/sql/schema.sql` 或本脚本变更时触发；违例时向 stderr 逐行打印 `check-cairn-wiring: FAIL: <具体原因>` 并以退出码 1 终止增量门禁，通过时打印 `wired_kernels`/`sibling_go_checked`/`sql_anchors` 计数
│       ├── `scripts/fault-e2e-test.py`   ──> 远程任务故障恢复验证（运行方法见 `docs/ops.md`）。PG17、节点网关和 Go 节点隔离实跑，按唯一完成事件、两端结果文件、租约截止时间与发布停发状态判定。已进入 `result_pending` 的任务超过 `grace_until_ms` 即拒绝旧写入，无需等下一次清扫
│       ├── `evals/runtime-stress/`        ──> 全真引擎 Runtime 压测套件 (`run_stress.py` S1–S6 + `README.md` `Before/After` 基线成绩单; 独立 PG16/`spawn-hc`/D6 隔离运行, 零 Mock/零 Stub)
│       ├── `gate.toml` × `spawn-gate v0.3.0` 原生 A/B DSL ──> A/B 策略唯一声明式真相：`[ab_policy]` 的 `meta_paths`/`paired_paths`/`non_prod_globs`（含 `spec/cairn/**`）/`max_prod_net_loc=450`/`check_commit_hygiene` 与 `code_health_ab` benchmark 的 `paired_ab`（5 轮 +1 预热、1.05/0.95 判定、`e2e_weight=0.88`、裸锚 `c521df74`、`max_unproven_prod_loc=200`）；`ab-pr` profile 零编译执行 L1 契约卫生 + L1.5 静态审计 + 交错配对基准，`ab-e2e --reconcile-e2e` 以裸锚做 Amdahl E2E 对账。`.github/workflows/ab-pr-gate.yml` 经 `gate-fetch.sh` 取校验过的 musl `spawn-gate v0.3.0`，单条 `verify` 产出 `ab-report.json/.md` 并回贴粘性 `<!-- spawn-ab-pr-gate -->` 记分卡（拒绝也发帖）。`spawn integrate` 把 `ab_benchmarks` 随 accepted 事件写入 PG `spawn_events`，`spawn scorecard` 用 `summarize_ab_gains` 在 scope+window 内折叠 `improved/neutral_plateau/regressed`、Amdahl 链式 E2E 加速、最近锚点 E2E 与 `eta_conversion`；旧 Python A/B 门禁脚本与扁平 JSON 校准账本已整体删除，路径分类不再在 Rust 中重复
│       ├── Gate_Test_Isolation           ──> PG16 门禁关闭 JIT；统一可重定位工具链包 (`deploy/gate/toolchain-manifest.json` 声明版本/摘要，由 `spawn-node >= v0.1.35` 内置 `gate_toolchain` (`version`/`url`/`sha256`/`size`/`dir`/`keep`) + `spawn-node toolchain sync|doctor --config <file> --json` 校验安装、`bwrap` 探针验活并自动派生 `gate_path`/`gate_pg_bin`/`rustup_home`/`git`；控制面 `spawn node toolchain set|off|status` 经 `spawn_node_gate_toolchain` 与心跳 `gate_toolchain` 双向自动推送、检测失败/漂移、仅对匹配当前目标 `seq` 的失败按指数退避重推并在 `attempts >= 3` 触发 `gate_toolchain_unhealthy` 自愈告警) 锁定跨节点一致 `toolchain_probe`；独立 schema 仅在本库角色、盐、授权与网关超时就绪后并行迁移，否则走完整加锁迁移。分片复用工作区测试产物，默认每片 2–8 线程；种子副本权限见 `docs/storage.md`
│       └── Rust_Contract_Locks            ──> `routes_and_storage.rs` (锁定 12 crate + `ROUTES` 计数 + `docs/api.md` + 本手册) 与 `spawn_ipc_v1.rs` (锁定 `routes.json` + UDS 契约)
│
└── 6_Legacy_Tombstones_And_Hard_Guardrails (机检历史墓碑 × 不可逾越红线)
    ├── Banned_Legacy_Files (机检禁复活 · `scripts/check-docs.py` 发现任一文件立即失败)
    │   ├── `web/src/components/agents/AgentDiscoverySidebar.tsx`
    │   ├── `web/src/components/agents/AgentScreenPanel.tsx`
    │   ├── `web/src/components/agents/AgentComposerPanel.tsx`
    │   ├── `web/src/components/agents/AgentQueueList.tsx`
    │   ├── `web/src/components/agents/AgentObservabilityCard.tsx`
    │   ├── `web/src/components/agents/MiniMonitor.tsx`
    │   └── `web/src/agent-runtime/events.ts`
    ├── Banned_Legacy_Patterns (严禁回流)
    │   ├── UI_And_API_Shells      ──> 严禁假 `subscriptions.json` 写路由、裸 Keep ID 表单与破坏双屏宪法的 `showActivityView` 混合终端开关
    │   ├── Retired_CLI_Verbs      ──> 严禁复活已退役 `spawn node` 动词 (`add`, `probe`, `serve`, `register`, `coord`, `connect`; `crates/spawn-cli/src/nodes.rs::RETIRED_VERBS` 锁死拒绝)
    │   └── Retired_Backends       ──> 严禁复活旧工作区后端 (`git`, `auto`, `cow`, `overlay`, `d6-shadow`)、旧终端后端 (`tmux`, `SPAWN_HERDR_MODE=legacy`) 与 `Spawn-Large` trailer
    └── Hard_Repo_Guardrails (全仓硬红线)
        ├── Zero_AI_Trailers       ──> 零 `Co-Authored-By` / AI 署名尾巴, 禁 `ByteDance User` 提交身份
        ├── Zero_Plaintext_Secrets ──> 零明文密钥入库/入日志 (`check-credential-prints.sh` + `credential-health.sh`), 凭据走 Keep `LoadCredential` 或 `0600` 宿主机文件
        ├── Serde_UnitVariant_Trap ──> 凡带 `#[serde(tag = "...")]` 的枚举单元变体必须写成空结构体变体 `Variant {}` (`tagged_unit_variant = 0` 棘轮锁死); 全仓 `#![forbid(unsafe_code)]`
        └── Safe_Ops_And_Ratchets  ──> 严禁 `rm -rf` (用 `git rm` 或 Python `shutil.rmtree`); 严禁修改 `rsi/` 与 `scripts/rsi/`; 严禁调松 `scripts/code-health-watch.json` 棘轮
```

## 12 个 Rust Workspace Crate 职责边界

| Crate | 核心职责 | 关键依赖与隔离边界 |
| --- | --- | --- |
| `spawn-core` | 领域类型、端口、`ControlRecord`/`GradingRecord` ADT、`authority`、`coord::{chain, dag, intent}`、Bridge/Observer、能力图覆盖与依赖纯度引擎 | 零 IO、`#![forbid(unsafe_code)]` (`serde`, `sha2`, `thiserror`) |
| `spawn-postgres` | `EventLog`/`CommandQueue`/`RefLedger` PG 实现、`sql/schema.sql`、L0–L4 读视图与 `LISTEN spawn_events` | `spawn-core`, `spawn-kdf`, `postgres` (同步阻塞) |
| `spawn-jev` | 语义判定 HTTP/UDS 客户端 (`SPAWN_OUT_SOCK` + `validate_out_sock`) | `spawn-core`, `serde_json`, `rustix` (`geteuid`) |
| `spawn-host` | `HerdrCoreHost`/`HerdrPool`、`herdr_witness`、`BwrapView`/`ContainerView`、纯 Rust `D6Workspace`、`GitBorderAdapter`、transcript 归档 | `spawn-core`, `spawn-cas`, `libc`, `rustix` |
| `spawn-cas` | 统一 SHA-256 CAS (`objects/sha256`, `chunk-index`, `pins`, FastCDC v1, `spawn-tree-v1`/`spawn-snapshot-v1`) | `sha2`, `sha1` (仅 Git OID 边界投影), `thiserror`, `libc` |
| `spawn-cli` | `spawn` 主二进制: CLI、控制面 `spawn serve` (HTTP/UDS IPC)、`loop`、`integrate`、`node`、`remote-agent`、`features`、`prov`、`backup`、`gc`、`ops` (`maintenance`/`patrol`/`credential-health`/`relay`/`upgrade`/`watchdog`/`controller`) | 装配实现层; 不链接 `herdr-core` / `ghostty-vt` |
| `spawn-kdf` | 受限 PG 登录口令 PBKDF2-HMAC-SHA256 派生 (dev 构建独立 `opt-level=3`) | `sha2`, `hmac` |
| `spawn-codegraph` | Rust / JS-TS / Python 生产依赖代码图静态抽取 | `spawn-core`, `syn`, `proc-macro2` |
| `spawn-node-proto` | `spawn-node` v1 签名线协议、心跳/`GuardianBeat`、`terminal_bridge` (`BridgeRpcCommand`)、`spawn-e2e-v2`、唯一纯 Rust S3 `SigV4` (`sigv4`, 网关 offload 与 `spawn backup` 共用, curl 只收普通 header) 与跨语言 golden fixtures | `ring`, `sha2`, `base64`, `serde` |
| `spawn-node-gateway` | `spawn-node-gateway` 二进制: 同步节点网关 (64 worker + 16 回环管理桥线程), 唯一节点账本入口与持久化终端桥 | `spawn-node-proto`, `spawn-postgres`, `ring`, `zeroize` |
| `ghostty-vt` | 供 `herdr-core` `[patch]` 使用的纯 Rust VT100/xterm/OSC-7501 仿真层 | 零 Zig / 零 C FFI / 零 `build.rs` |
| `spawn-hc` | 独立配套 `spawn-hc` 二进制 (`spawn-hc.service`), 进程外隔离 `herdr-core` 与其 async 运行时 | `herdr-core` + patched `ghostty-vt` |
