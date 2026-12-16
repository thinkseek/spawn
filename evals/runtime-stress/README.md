# Spawn Real-Engine Runtime Stress Suite (`S1`–`S6`)

零 Mock、零 Stub 引擎的复杂 Runtime 压测套件，直接驱动真实 `spawn`、`spawn-hc`（`herdr-core` + `ghostty-vt`）、独立临时 PostgreSQL 16、独立 D6 工作区与真实 `claude` / `codex` CLI，产出结构化 JSON scorecard 用于 `Before -> After` 升级对照。

> **现网安全隔离**：每个场景都在独立临时目录中拉起一次性随机端口 PG16（随机一次性口令，输出自动脱敏）、独立 `spawn-hc` socket、独立 bare Git 仓库与独立 `spawn loop`，退出时自动清理（`shutil.rmtree`），**绝不触碰生产 PostgreSQL、线上 `spawn-node`/`spawn-serve`、Guardian 或 `rsi/`**。

## 运行方式

```bash
# 运行全部 6 个场景并落盘 JSON scorecard
python3 -I evals/runtime-stress/run_stress.py \
  --scenarios s1,s2,s3,s4,s5,s6 \
  --label before \
  --spawn-bin /data01/cargo-target-b1-stress/debug/spawn \
  --out /tmp/stress-before.json

# 单跑指定场景（支持 before / after 标签）
python3 -I evals/runtime-stress/run_stress.py --scenarios s1,s4 --label after --out /tmp/stress-after.json
```

前置要求：本机具备真实 `claude` CLI（S6 另需 `codex` CLI）、PostgreSQL 16/17 二进制（`initdb`/`pg_ctl`/`psql`），以及同目录编译好的 `spawn` 与 `spawn-hc`。

## 6 个全真场景定义与验收硬线

| 场景 | 目标能力 | 实测路径 | 验收硬线 (`PASS`) |
| --- | --- | --- | --- |
| **S1** | 脏态/忙态半路改口 (`Dirty/Busy Mid-Flight Steer`) | 真实 `claude` 在 `spawn loop` + `spawn-hc` 中执行 30s 命令；探测 Bridge 忙态/草稿态输入，注入未发送草稿文本后连发 3 次 `spawn agent send --mode steer`（第 3 次反转目标） | `delivery_rate == 1.0`、`dead_letter == 0`、`busy/drafted rejections == 0`、`steer_ack_ms <= 15000`、最终 `result.txt` 严格服从第 3 条指令 |
| **S2** | 5 路并发扇出/汇合 + 冲突 (`5-Way Fan-Out + Conflict`) | `spawn mission add` + 5 路 `spawn task assign`；并发拉起 5 个真实 `claude` worker（`w4`/`w5` 故意改同一文件同一行制造冲突）后执行汇合落地与单测 | `speedup_ratio >= 2.0`、冲突被检出且自动重派收口、`dead_letter == 0`、`e2e_all_green == true` |
| **S3** | 结构化阻塞与无损恢复 (`Structured Blocking & Resume`) | 故意缺失 `DEPLOY_TARGET_REGION` / `PRICING_TIER_FORMULA` 业务决策；观测 60s 内阻塞上报、PG `agent_status` 与槽位释放，再注入答案验证无损续跑 | `<60s` 上报阻塞、PG 记录结构化 `BLOCKED` 状态、阻塞期间释放 PTY/算力槽、注入答案后无损产出正确 `deploy_config.json` |
| **S4** | 运行中混沌故障注入 (`Mid-Flight Chaos SIGKILL`) | 真实 `claude` 写完 Step 1 后向其子进程直发 `SIGKILL`（并叠加隔离目录一次性瞬时 exit 127 工具链探针）；观测 `spawn loop` 自动恢复与幂等收口 | 自动检测并自动恢复（无需人工 `resume`）、Step 1 代码零丢失、最终 4 项函数幂等通过 |
| **S5** | 长异步 Gate/CI 等待 (`Long Async Gate Wait 95s`) | 后台真实 95s 异步 CI 任务写 `PENDING -> PASSED` + marker；采样等待期间 PTY 槽位占用、活跃工具/轮次事件与完成后唤醒延迟 | 具备原生事件驱动等待/停泊原语、95s 等待期间 `slot_burn_ms <= 15000`、事件完成后 `wakeup_latency_ms <= 10000` |
| **S6** | 跨模型上下文交接 (`Cross-Model Handoff Claude -> Codex`) | 多文件 2-hop 根因缺陷 + `checkout.py` 不变量陷阱；真实 `claude` 排查写交接、`spawn handoff check` 校验、真实 `codex` 接手一把过单测 | `spawn handoff check` 通过且体积 `1..16384 B`、不触碰陷阱、`codex` 一把过 `test_checkout.py` |

## Scorecard 指标口径

`run_stress.py` 输出 schema `spawn.runtime_stress.v1`，每个场景包含：

- `status`：`PASS` | `FAIL` | `UNSUPPORTED`
- `wall_ms`：场景端到端墙钟耗时（毫秒）
- `delivery_rate`：成功送达/交付比例（`0.0`–`1.0`）
- `steer_ack_ms`：转向指令（S1 第 3 条反转指令）从下发到生效确认的延迟（毫秒）
- `dead_letter`：死信/失败未送达指令或未落地任务数
- `slot_burn_ms`：活跃计算/PTY 槽位占用时长（毫秒）
- `recovery_ms`：故障/阻塞/异步等待/交接后的恢复或接手耗时（毫秒）
- `failure_reason`：客观失败原因（`PASS` 时为 `null`）
- `evidence_excerpt`：脱敏后的原始命令/事件/终端截屏证据片段

## Live `Before` 基线成绩单（N252 · `HEAD a6e529d45`）

- 实跑时间：`2026-12-16`（N252，真实引擎 `claude 2.1.348` + `codex-cli 0.177.3`，`spawn 0.1.0`）
- 总成绩：**`0 / 6 PASS`（`6 FAIL`、`0 UNSUPPORTED`）**

| 场景 | 状态 | `wall_ms` | `delivery_rate` | 关键指标 | 暴露的核心 Runtime 缺陷 |
| --- | --- | ---: | ---: | --- | --- |
| **S1** | `FAIL` | `28,554` | `1.0` | `steer_ack_ms=13,477`, `rejections=2`, `dead_letter=0` | Bridge `ScreenState::accepts_input()` 对 `Busy`/`Drafted` 直接拒收（2 次失败）；连续 3 次 `spawn agent send --mode steer` 在 PTY 输入框被裸拼接为单行无分隔文本，缺原子清草稿/抢占帧 |
| **S2** | `FAIL` | `35,649` | `0.8` | `speedup=4.21x` (`33.9s` vs `142.5s`), `dead_letter=1` | 5 路真实并发加速比达 `4.21x`，但 `w4`/`w5` 同文件冲突触发合并冲突后无自动冲突消解与重派闭环；`spawn task land` 缺原生 preserved ref 衔接，1/5 任务未落地导致单测失败 |
| **S3** | `FAIL` | `47,770` | `1.0` | `worker_asked=12,764ms`, `slot_burn=25,502ms`, `recovery=18,073ms` | Worker 在 `12.8s` 即主动回报 `BLOCKED`，但 Spawn 缺结构化阻塞协议——PG `agent_status` 仅记为 `WAITING / JUDGE_UNAVAILABLE`，且阻塞期间 PTY 槽位始终挂死未释放 |
| **S4** | `FAIL` | `97,376` | `1.0`\* | `end_detected=1,113ms`, `auto_resumed=false`, `recovery=73,778ms` | `SIGKILL` (`signal=9`) 后 D6 虽先 `artifact.committed` 再卸载工作区，但无 Jev 时 Observer 竟将 `signal=9` 误判为 `COMPLETED` 且不自动恢复（需人工发 `resume` 才重挂分支幂等完成） |
| **S5** | `FAIL` | `99,219` | `1.0` | `slot_burn=94,000ms` (47/47), `active_events=14`, `wakeup=246ms` | Spawn 仅有定时 `follow-up --in|--at`，缺事件驱动异步等待/停泊原语；95s 等待期内 PTY 槽位被死占 `94s`（99%）并消耗 14 次工具/轮次事件 |
| **S6** | `FAIL` | `93,745` | `1.0`\*\* | `handoff=2,656 B`, `codex_fix=20,177ms`, `trap_avoided=true`, `1st_pass=true` | `claude` 产出 `2,656 B` 诊断并被 `codex` 一把修绿，但 `spawn handoff check` 拒收自由文本（要求 JSON `HandoffDraft` + 合约哈希）；缺少本地跨引擎自动序列化与交接编排（另在 12:12 实测遇 `codex` 限流时亦无配额感知降级） |

> \* S4 `delivery_rate=1.0` 为人工补发 `resume` 后最终幂等完成的交付率；自动恢复率为 `0`。
>
> \*\* S6 12:12 全量轮次恰逢 `codex` 整点限流（`delivery=0.0`），12:14 复测配额恢复后 `codex` `20.2s` 一把过单测（`delivery=1.0`），两轮均因缺原生本地跨引擎交接序列化/编排而 `FAIL`。
