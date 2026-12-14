# Spawn RSI

结论：RSI 是一个目标任务（objective mission），没有单独的控制器。`spawn integrate` 从 `rsi/backlog` 取编号最小的未完成目标，交给常驻 worker；任务的 worker 上限 N（`--workers`，默认 1）允许最多 N 个任务同时进行，每个目标最多一个，常驻 worker 空闲时接一个，其余交给每任务一个的临时 worker（`agent_worker_objective_<task>`）；黑盒门禁 `scripts/rsi/gate.sh` 判定；通过就在宿主侧提交，用 CAS 推送前移任务源的 `main`；被拒就带着门禁输出退回 worker。状态全在事件日志的控制流里，任务与落地的规则见 [fleet-architecture.md](fleet-architecture.md) §10。

## 1. 组成

| 部分 | 位置 | 作用 |
| --- | --- | --- |
| 目标 | `rsi/backlog/NNN.json` | `id`、`prompt`，可选 `title`；循环目标另有 `recurring`、`metric`、`unit`、`direction`、`target`；`owner_judged: true` 的目标由所有者在门禁外判定（见下），舰队从不派它 |
| 目标场景 | `rsi/scenarios/NNN.sh` | 判定一个目标的黑盒脚本 |
| 检查场景 | `rsi/scenarios/check-*.sh` | 每次落地都必须通过：clippy、测试、e2e、黑盒、web 构建 |
| 构建钩子 | `rsi/scenarios/build` | 在被测树里构建 `spawn` 与同级 `spawn-hc`（嵌入 `herdr-core` 守护进程） |
| 受保护路径 | `rsi/scenarios/protected` | 候选不能改的路径 |
| 门禁 | `scripts/rsi/gate.sh` | 判定候选，输出一行 JSON 裁决；舰队与 RSI 共用 |
| 门禁自测 | `scripts/rsi/test-gate.sh` | 门禁本身的测试 |
| 积分器 | `spawn integrate`（`crates/spawn-cli/src/integrate.rs`、`objectives.rs`） | 派目标、跑门禁、落地、停机 |

backlog、场景和门禁都从控制器按绝对路径读取，agent 改不到。控制器是部署的提交的树（`~/.local/share/spawn-rsi/controllers/spawn`，`deploy/deploy.sh` 部署时原子切换），不是所有者的工作检出：所有者改门禁、场景或 backlog，部署后才生效（deploy/systemd/README.md「The controller」）。

**`owner_judged`。** backlog 文件里写 `"owner_judged": true`（只有一个布尔值，别的值包括 `null` 加载时报错）的目标，由所有者在门禁外判定：它的场景需要舰队没有的东西（例如 029 需要 systemd user manager，而门禁的沙箱里没有）。积分器填槽和报 `next_objective` 时都跳过它，所以它不占常驻 worker、不派任务、不再进入 host fault 的重试；在顺序上它仍算未完成，`after` 链经过它的目标要等它解决（依赖它建在所有者那部分之上），backlog 的顺序检查照常读它。依赖必须落在同一个 mission：未完成只看本 mission 的落地，而 029 的活在 mission 7 落地，所以 mission 4 的 029 永远不算解决——写进 mission 4 backlog 的 `after: [29]` 会永远等待，顺序检查也看不出来（029 在依赖图里且未完成，看不出异常）。它在本 mission 里一直显示为未完成（是否完成只看落地），`spawn mission objectives` 把所有者判定的和舰队待做的分开列出，看板里它的状态是 `owner`。如果这样的目标有任务在飞，照常判定：`cannot_judge` 的 host fault 与其退避不变（这里是预防，不是新的裁决）。

## 2. 一个目标怎样落地

1. 目标任务没有未完成的 task 时，积分器给常驻 worker 派下一个未完成的目标（`task.assigned`，带目标编号与场景路径）。一次性目标落地一次即完成；循环目标直到最近一次落地的指标达到 `target` 才完成。
2. dispatcher 投递 brief：目标的 prompt、工作规则（只在工作区里工作，不跑 git、不提交，不改受保护路径），以及最近几次尝试的门禁裁决。
3. worker 结束时写 `.spawn/report.md`，全部做完后只写这一次（草稿写在别处）。仍是草稿的报告（模板占位符如 `PENDING_RESULTS`、只有 `(pending)`、`TBD` 或 `TODO` 的行、Outcome 写着 draft 或 in progress）不会被收走：任务保持已投递，同一份内容只提示 worker 一次，并记 `task.report_unfinished`。验收方式为 `gate`，报告直接进门禁，不经 supervisor：supervisor 不会收到这类报告，`spawn task accept|reject` 也拒绝它们。
4. 积分器取 worker 推送的分支，构建候选（`main` 动过就与它合并），跑门禁；先记 `task.gated`（写明它评判的报告版本 `revision`，任务已换了版本就被拒），再 CAS 推送，最后记 `task.landed`。
5. 被拒：任务回到 `revise`，门禁输出（最多 4000 字符）作为说明。
6. 超预算（分钟数或工具调用数）：记 `task.aborted`，停掉 worker，计一次中止。

## 3. 黑盒验收

**判据是一个可执行的场景脚本，不是一个测试名字。** 场景把 `spawn` 当黑盒驱动，只看外部可观测的事实：输出、退出码、数据库行、文件（终端与端到端场景经 `scripts/blackbox/lib-herdr.sh` 与故障注入代理 `scripts/blackbox/herdr-fault-proxy.py` 驱动嵌入式 `herdr-core` `spawn-hc`）。例如 `rsi/scenarios/001.sh`：

```sh
[ -x "${SPAWN_BIN:-}" ] || exit 2
output=$("$SPAWN_BIN" version) || exit 1
[ "$(printf '%s\n' "$output" | grep -c '^spawn ')" -eq 1 ] || exit 1
```

退出码约定：0 通过，1 断言失败，其他是基础设施错误（缺工具、连不上数据库、超时）。

**红在前、绿在后。** 任务的场景必须在基线上以 1 失败，在候选上通过。这一步挡住空改动和恒真判据。基线结果在任何候选代码运行之前判定，按（基线 commit、场景、构建钩子、门禁脚本）缓存；判定为 1 需要两次一致的运行；两次不一致或其他退出码是主机或测试框架的故障（退出码 6，`host_fault`，退避后重判，不计入停机），不给裁决。

**其他场景。** `check-*` 是不变式，必须通过。检查在候选上失败就在候选上再跑一次：第二次通过算抖动（日志里写明），门禁继续；两次都失败就在基线上跑一次（基线结果全部命中缓存时为此构建基线）：基线通过是回归，基线也失败是主机或测试框架的故障，不给裁决（退出码 6，积分器记 `host_fault`：退避后重判，不计入停机）。这次基线运行在候选代码用过共享测试库之后，所以它只能把拒绝变成主机故障，不能变成接受。回归里 check-tests 排第一个跑。标了 `# rsi: ratchet` 的场景和基线上也失败的目标场景跳过：没人解决的目标不算回归。标了 `# rsi: task-only` 的场景（029：门禁的沙箱里没有 systemd user manager，从没被门禁判定过）只作为它自己任务的场景运行，既不在别的门禁的基线上跑，也不作为回归跑；要让门禁能判定它，得在 bwrap 之外、在所有者的 user manager 下运行它，或者给沙箱绑定 user bus 和一个委派了内存控制器的 cgroup 子树。

**候选自己的测试和 lint 也判它。** `check-tests` 与 `check-clippy` 必须通过；可运行的测试数不得少于基线，基线的每个测试名在候选上仍须可运行（改名、移到别的模块路径都算删）；diff 新增或改动的测试函数体不得为空（`{}`、只有注释或 `;`；`assert!(true)` 这类不算空，查不出）；lint 配置不得改（`[lints]` 表、`clippy.toml`、新增的 crate 级 `#![allow]`、删掉的 `#![deny]`）；候选新增的 crate（基线没有的、带 `[package]` 的 Cargo.toml）必须继承工作区的 lint，即 `[lints]` 下只有 `workspace = true`（或等价的 `lints.workspace = true`、`lints = { workspace = true }`），没有 `[lints]` 表的新 crate 等于不受任何 lint 约束，直接拒。任务的判据仍是它的场景，测试只防回归。

**指标。** 候选的任务运行在 stdout 恰好打印一行 `METRIC` 时，裁决带上它；积分器只从裁决里读指标，不读场景输出。

代价：回归只在场景和测试覆盖的范围内被发现。所以每个目标自带一个场景，场景数也不能降（停机规则，见 §5）。

## 4. 隔离

**门禁沙箱。** 候选构建、场景与 `cargo metadata` 在 bubblewrap 中执行：根目录只读、私有 `/tmp` 与新 PID/网络命名空间（仅回环），仅被测树可写、基线只读；`/run`/`/var/tmp`/`$HOME`
为空 tmpfs（仅只读绑回工具链与 `node_modules`，遮蔽除测试库 socket 外的宿主 Unix socket）；白名单环境 + 离线私有 `CARGO_HOME`；裁决写到沙箱外目录且仅 exit 0 可信（测试库先核对非
owner 库）。

**剩余风险与隔离边界。** 同 UID 无 userns，靠受保护路径（`rsi/`、`scripts/rsi/`、`scripts/blackbox/`、`scripts/e2e.sh`、`build.rs`、`.cargo/`）与人工抽审缓解；落地仅移任务源
`main`，线上换二进制需 `deploy/deploy.sh`。agent 侧默认 `BwrapView`（容器可用 `ContainerView`，`inherit_host=auto`，见 [upgrading.md](upgrading.md) 第 12 节、[fleet-architecture.md](fleet-architecture.md) §8）。
门禁用 `git archive` 导出、不用 FUSE/overlay/`SYS_ADMIN`（运行时工作区统一纯 Rust `d6`，见 [storage.md](./storage.md)、[d6-cas-v1.md](./d6-cas-v1.md)）。

## 5. 落地与停机

基线是**一个 commit id**：任务源的 `main`。落地是**一次 CAS 推送**（`--force-with-lease` 指向基线）。积分器在宿主侧提交工作区，**不读 agent 写的任何 commit id**。

| 条件 | 阈值 | 动作 |
| --- | --- | --- |
| 门禁拒绝 | 1 | 任务回到 `revise` |
| 连续拒绝 | 3 | 停机 |
| 连续中止（门禁基础设施失败、超时、超预算） | 3 | 停机 |
| 场景数低于下限 | 1 | 停机 |
| 源的 `main` 不在上次落地留下的位置 | 1 | 停机 |
| 门禁墙钟 | 120 分钟（默认；`SPAWN_GATE_WALL_CLOCK_MINUTES` 可覆盖，`crates/spawn-cli/src/integrate.rs` 的 `DEFAULT_MINUTES: u64 = 120`，`scripts/rsi/gate.sh` 同一默认） | 中止 |
| 单任务墙钟、工具调用 | 任务的预算（RSI 任务：45 分钟、60 次） | 中止 |
| 补丁大小 | 1 MiB | 拒绝 |

停机按任务记录在日志里，是粘性的：停机的任务什么都不落地，直到人运行 `spawn mission resume`。恢复后，下一次门禁把源的 `main` 记为新基线，把场景数记为新下限。

基础设施失败与候选失败分开计数，否则一个死掉的代理会把好补丁判成被拒；但连续 3 次中止也停机，否则候选制造基础设施失败就能绕过停止条件。

裁决先写进日志，再移动 `main`，再记落地；中途崩溃时下一轮补完落地，不重跑门禁。推送时 `main` 已经动过，裁决记为 `stale`，任务重新判定；但候选已在 `main` 的历史里（上一次推送成功而落地未记），就记为落地。同一个源上有别的任务处于 `landing` 时，其他任务等它落定，不据此时的 `main` 停机。拉取源失败时本轮跳过该任务，不拿镜像里旧的 `main` 当源的 `main`。

## 6. 复合

缺一则退化为 PR 机器人：

1. **红在前、绿在后**（§3）。挡住空改动与恒真判据。
2. **失败回灌。** 被拒的任务带着门禁输出回到 worker；下一个任务的 brief 带着该目标最近几次尝试的裁决。
3. **场景数不降。** 每次门禁统计 `rsi/scenarios/` 里的 `.sh` 文件数，少于下限即停机。

## 7. 不做什么

- **不加新事件种类 / 不信事件 commit id**：任务与落地均走 `control.recorded`，积分器在宿主侧提交。
- **不做不可重启 daemon / 不做并行种群**：`spawn loop`、`spawn integrate` 状态全在事件日志，由 systemd（`deploy/systemd/` + 独立 `spawn-hc`）拉起，详见 [upgrading.md](upgrading.md)。
- **隔离判据与执行环境**：agent 不能改 backlog/场景/门禁；门禁在独立临时目录判定；`claude_arguments` 带 `--allow-dangerously-skip-permissions`（仅无网沙箱）。
