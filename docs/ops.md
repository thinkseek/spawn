# Operations, Configuration & Upgrading (`ops`)

Operator configuration (engine isolation, model-slot pinning, PostgreSQL pool bounds, SIGHUP-reloadable limits, Bridge sharding, watchdog thresholds, and engine drivers) plus hot/cold upgrade boundaries, Expand-Contract compatibility, and smooth self-upgrade/rollback runbooks.

Module-specific wire or storage variables remain co-located with their owning contracts ([`docs/api.md`](./api.md), [`docs/node-protocol-v1.md`](./node-protocol-v1.md), [`docs/storage.md`](./storage.md)); this sheet owns host-wide runtime configuration and deployment lifecycle.

---

## Part I · Runtime Configuration & Engine Drivers

Claude Code merges inline `--settings` over `~/.claude/settings.json`; omitted keys inherit host edits (issue #79). Spawn defends via model-slot pinning and config-dir isolation.

`SPAWN_ENGINES` defaults to `claude` (`driver.rs::DEFAULT`); registered drivers (`agy`, `codex`, `gemini`) run only when listed. See [Gemini CLI driver](#gemini-cli-driver-issue-383) for `gemini`.

### 1. Model-slot pinning when a relay is configured

With `SPAWN_MODEL_RELAY` set, inline `env` pins `ANTHROPIC_BASE_URL` and all six slots:

| Slot | Cheap profile | Default profile |
| --- | --- | --- |
| `ANTHROPIC_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_DEFAULT_MODEL`, else empty |
| `ANTHROPIC_DEFAULT_OPUS_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_OPUS_MODEL`, else `SPAWN_DEFAULT_MODEL`, else empty |
| `ANTHROPIC_DEFAULT_SONNET_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_SONNET_MODEL`, else `SPAWN_DEFAULT_MODEL`, else empty |
| `CLAUDE_CODE_SUBAGENT_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_SUBAGENT_MODEL`, else `SPAWN_DEFAULT_MODEL`, else empty |
| `ANTHROPIC_DEFAULT_HAIKU_MODEL` | `SPAWN_SMALL_MODEL` | `SPAWN_SMALL_MODEL` |
| `ANTHROPIC_SMALL_FAST_MODEL` | `SPAWN_SMALL_MODEL` | `SPAWN_SMALL_MODEL` |

Empty slots and empty `"model"` fall back to Claude Code's built-in model, never host `~/.claude/settings.json`. Spawn never sets credentials (`ANTHROPIC_AUTH_TOKEN` stays in the config dir); without a relay, no model keys are set. `spawn doctor --json` reports `model_endpoints.pinned_slots`.

### 2. Default-isolated Claude Code directory (with `inherit` opt-out)

By default Spawn isolates engines from host `~/.claude` (relative paths fail `spawn loop`):

1. `SPAWN_CLAUDE_CONFIG_DIR=/abs/path` or `spawn.toml` `[engines.claude].config_dir = "~/.claude-spawn"`.
2. Unset/empty (and ambient `CLAUDE_CONFIG_DIR` unset or `~/.claude`): `$SPAWN_CLAUDE_DATA_DIR/config`, else `$XDG_STATE_HOME/spawn/claude-config`, else `$HOME/.local/state/spawn/claude-config`.
3. `SPAWN_CLAUDE_CONFIG_DIR=inherit` (or `host`): opts out to host `~/.claude` (`doctor` warns).

On first `spawn loop` start, the managed dir (`0700`) performs a one-time noclobber bootstrap from `~/.claude/settings.json` (`0600`), copying only auth keys (`apiKeyHelper`, `env.ANTHROPIC_AUTH_TOKEN`, `env.ANTHROPIC_API_KEY`, plus `env.ANTHROPIC_BASE_URL` when relay unset) and `.credentials.json` — never model slots or plugins. Engines receive `CLAUDE_CONFIG_DIR`, `BwrapView` (`SPAWN_CLAUDE_SANDBOX=1`) bind-mounts settings/creds/plugins RO, non-Claude engines mask managed dirs, deny rules guard sensitive files, transcripts default to `<dir>/projects`.

`spawn doctor` prints metadata only (`claude_config: source=..., path=..., isolated=..., settings_json=...`). `BwrapView` defaults to `Blacklist` `$HOME` isolation; set `SPAWN_SANDBOX_HOME_ISOLATION=whitelist` with `SPAWN_SANDBOX_CANONICAL_WORKSPACE` for strict allowlist isolation.

### 3. Control-plane PostgreSQL connection pools (1C/1G safe defaults)

`spawn serve` and `spawn-node-gateway` bound PG pools at startup to **<= 22 connections** (below 1C/1G `max_connections = 30`):

| Variable | Default | Component | Role / purpose |
| --- | --- | --- | --- |
| `SPAWN_SERVE_READS_POOL` | `6` | `spawn serve` (TCP & `--ipc`) | `spawn_reader` read queries |
| `SPAWN_SERVE_WRITES_POOL` | `2` | `spawn serve` (TCP & `--ipc`) | `spawn_human` UI/API mutations |
| `SPAWN_SERVE_NODE_POOL` | `6` | `spawn serve --ipc` | `spawn_node_gateway` / CAS IPC calls |
| `SPAWN_SERVE_EVENTS_POOL` | `2` | `spawn serve` (TCP & `--ipc`) | Bounded shared event-hub `LISTEN spawn_events` pool (isolated from `READS_POOL`; releases connections when idle) |
| `SPAWN_SERVE_POOL_WAIT_MS` | `10000` | `spawn serve` (TCP & `--ipc`) | Max milliseconds a request waits for a free pooled connection before the bounded pool answers `503 busy`; whole number `1..=600000` (issue #553) |
| `SPAWN_NODE_GATEWAY_WORKERS` | `64` | `spawn-node-gateway` | Synchronous HTTP worker threads sharing the bounded `SPAWN_NODE_GATEWAY_DB_POOL` connections |
| `SPAWN_NODE_GATEWAY_DB_POOL` | `6` | `spawn-node-gateway` | Maximum live connections in the shared gateway pool (HTTP workers and the loopback admin bridge); pre-connected before serving — acquisition retries and the shared 15 s acquire budget are described in the note below |
| `SPAWN_NODE_GATEWAY_DB_ACQUIRE_MS` | `5000` | `spawn-node-gateway` | Per-attempt wait in milliseconds for a free connection under checked-out saturation before the retryable `busy` timeout (up to 2 busy retries); connector-establishment failures additionally get up to 2 retries with jittered backoff, and saturation waits, connector attempts and backoffs share a fixed 15 s acquire budget; cold-connect settle waits are capped separately at 15 s and are not retried — see note below; positive whole number |

Pool sizes must be integers `>= 1` (`SPAWN_SERVE_POOL_WAIT_MS` in `1..=600000`; `SPAWN_NODE_GATEWAY_DB_ACQUIRE_MS` a whole number of milliseconds `>= 1`); invalid values fail closed before binding sockets.

**Gateway pool warm-up and cold-connect wait.** After taking/binding its listener and before accepting requests, `spawn-node-gateway` concurrently pre-connects up to `SPAWN_NODE_GATEWAY_DB_POOL` slots within a fixed **20 s** budget (the connector's own libpq `connect_timeout` is 5 s). If zero connections establish, it exits `1` so systemd (`Restart=always`) retries; a partial warm-up logs `spawn-node-gateway: db pool warm-up: <established>/<capacity> connection(s) ready before serving` and continues, connecting the remaining slots lazily. When the pool is full and connectors are still in flight, overflow requests wait for those connectors to settle for at most **15 s** without spending the `SPAWN_NODE_GATEWAY_DB_ACQUIRE_MS` budget; that cap expiry is a non-busy `connect: database pool connector did not settle…` error (not busy-retried). The per-attempt `SPAWN_NODE_GATEWAY_DB_ACQUIRE_MS` (default **5000 ms**) budget applies only once every slot is checked out. Connector establishment failures (refused, connect timeout, startup failure) are retried up to **2** additional attempts with jittered backoff; together with the up-to-2 busy retries, saturation waits, connector attempts and backoffs share a fixed **15 s** acquire budget (the budget bounds retry scheduling and caps saturation waits to the remaining time; an in-flight connector keeps its own 5 s libpq `connect_timeout` and a settle wait its 15 s cap, so either can overrun the deadline by that cap, and the settle class is not retried). On the heartbeat path, statement/lock-timeout cancellations (`57014` / `55P03`; the gateway login role sets `statement_timeout = 5s` and `lock_timeout = 4s`) are retried up to **2** times on the same checked-out connection within that same 15 s budget; a timeout still failing after the retries answers `503` with `X-Spawn-Unavailable-Reason: query_timeout`, while other ledger/query failures use `query_error` (see [node-protocol-v1.md](./node-protocol-v1.md) §2.4 and §3.2).

#### PostgreSQL sizing for high-concurrency dashboards (issue #553)

- `max_connections`: sum of `READS + WRITES + NODE + EVENTS` per `spawn serve` replica + `SPAWN_NODE_GATEWAY_DB_POOL` per gateway + ~20 headroom (defaults: 16 serve + 6 gateway = 22 conns; `reads=16` needs ~26 serve conns).
- `shared_buffers`: ~25% of dedicated DB RAM (e.g. `512MB` on 2 GiB, `2–4 GB` on 16 GiB).
- Hot SQL runs `<= 3 ms`; single-flight `answers::ANSWERS` (1 s window, ETag/gzip) + `TtlCache` absorb herds (500-client N252 runs: 0 errors, p99 ≈ 0.58 s at `reads=6`). Raise `READS_POOL` only when `503 busy` or `pg_stat_activity` queueing appears.

#### Limits a SIGHUP reload changes in place

`systemctl --user reload <unit>` re-reads `SPAWN_RELOAD_FILE` and swaps only these limits; any other edit refuses the reload (`deploy/systemd/README.md`).

| Variable | Default | Component | Role / purpose |
| --- | --- | --- | --- |
| `SPAWN_SSE_MAX_SLOTS` | `64` | `spawn serve` | Canonical startup cap on concurrent `/api/stream` SSE streams per process (whole number `1..=4096`; `0`, negative, non-integer or `>4096` fail closed at start). The effective value is logged as `sse_slots=`/`sse_per_peer=` in the startup line. The 65th concurrent stream past the cap gets the fixed `503 busy: too many streams at once` contract; admitted streams lose no frames and clients reconnect. |
| `SPAWN_SERVE_SSE_SLOTS` | `64` | `spawn serve` | SIGHUP-reload file key for the same cap (`1..=4096`); accepted at startup as a backward-compatible alias of `SPAWN_SSE_MAX_SLOTS`. When both are set, `SPAWN_SSE_MAX_SLOTS` wins. |
| `SPAWN_SERVE_STREAMS_PER_PEER` | `16` | `spawn serve` | Streams from one address that is not loopback (1 to the slots) |
| `SPAWN_NODE_GATEWAY_API_PER_WINDOW` | `20` | `spawn-node-gateway` | API requests per 10 s, per source address and per node |
| `SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW` | `200` | `spawn-node-gateway` | Artifact and manifest GETs per 10 s |
| `SPAWN_RELOAD_FILE` | unset | all three | The environment file a SIGHUP reads again; unset, a reload fails and changes nothing |

`SPAWN_SSE_MAX_SLOTS` is **per-process** (no cross-process counter); scale via `N` replicas or raise up to `4096`. Overflow returns `503` with zero frame loss on admitted streams.

### 4. Bridge throughput, session scanning, and horizontal sharding

Read once at startup; bad bounds/whitespace/booleans, mixed shard totals (`All` vs `N/M`), or duplicate live shard slots (PG advisory locks) fail closed (`StoreError::Rejected`):

| Variable | Default | Bounds / values | Purpose & notes |
| --- | --- | --- | --- |
| `SPAWN_MAX_COMMANDS_PER_TICK` | `64` | `1..=1024` | Max commands claimed per Bridge `work()` tick |
| `SPAWN_BACKSTOPS_PER_PASS` | `8` | `1..=256` | Max idle session screen/transcript backstops per tick |
| `SPAWN_MAX_CONCURRENT_MOUNTS` | `16` | `1..=256` | Max workspace mounts allowed in flight concurrently |
| `SPAWN_MAX_CONCURRENT_CHECKPOINTS` | `16` | `1..=256` | Max turn checkpoints allowed in flight concurrently |
| `SPAWN_LIST_DIRS_LIMIT` | `4096` | `1..=16384` | Max directory entries scanned when discovering reported-binding sessions via `TerminalHost::list_dirs_up_to`; parse default `spawn_core::port::DEFAULT_SESSION_SCAN_LIMIT = 4096` |
| `SPAWN_BRIDGE_SHARD` | unset (`All`) | `<index>/<total>` (`0 <= index < total <= 65535`) | Horizontal partition (`64`-bit FNV-1a of `session_id`); auto-sets default `SPAWN_WORKER` to `spawn-worker-shard-<index>-of-<total>` when unset |
| `SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS` | `false` | `true`/`1`/`yes`/`on` or `false`/`0`/`no`/`off` | When `false` (`RequireComplete`), sharded `Bridge::work` refuses to run with `total > 1` until all `[0..total)` partition workers hold live registrations |

### 5. Watchdog alerts, server-error spool & gateway admin bridge

| Variable | Default | Component | Purpose & notes |
| --- | --- | --- | --- |
| `SPAWN_ALERT_SERVER_ERROR_QUIET_SECS` | `1800` | `spawn loop` alerts | Quiet seconds without new HTTP `>=500` / caught-panic spool entries before an open `server_error:*` alert auto-clears |
| `SPAWN_NODE_GATEWAY_ADMIN_URL` | unset | `spawn serve` / `integrate` | Loopback admin base URL (`http://127.0.0.1:<port>` or `http://[::1]:<port>`) for the gateway's persistent terminal bridge ([node-protocol-v1.md](./node-protocol-v1.md) §3.8) |
| `SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE` | unset | `spawn serve` / `spawn-node-gateway` | Mode `0400`/`0600` bearer-token file (>= 16 bytes) shared between `spawn serve` and `spawn-node-gateway`'s loopback admin bridge |
| `SPAWN_GRAFT_CONFIG` | unset | `spawn integrate` | Single opt-in Graft integration config file (`0400`/`0600` regular JSON, `<=16 KiB`, `O_NOFOLLOW`, `deny_unknown_fields`, generated by `graftd init` at `<GRAFT_HOME>/config/spawn-graft.json`). Schema: `{"url": "http://127.0.0.1:8420", "token"?: "...", "signing_key"?: "<64-hex>", "default_mode"?: "off"\|"mirror"\|"primary", "repos"?: {"<owner>/<repo>"\|"<owner>/*": "off"\|"mirror"\|"primary"}}`. Precedence: exact `<owner>/<repo>` > `<owner>/*` > `default_mode` (default `"off"`, so global export has zero blast radius on unlisted repos). `off` = untouched; `mirror` = `agent_jobs` bundle/`SignedCOB` ingest only (`integrate/upstream` stays `GitHubSingleTruth`/`LocalOnly`); `primary` = both `agent_jobs` mirror and `UpstreamPolicy::GraftPrimary` (push `refs/for/main`, exact `(base_oid, head_oid, policy_hash)` `spawn-gate` attestation, Graft CAS land) |

### 6. Self-healing dispatch, gate recovery & node compatibility

| Variable | Default | Component | Purpose & notes |
| --- | --- | --- | --- |
| `SPAWN_GATE_ABORT_BACKOFF_SECS` | `15,60,180` | `spawn integrate` | Comma-separated backoff delays (seconds, `0` allowed) between repeated infrastructure gate aborts (`exit 3`) before tripping a mission halt |
| `SPAWN_MISSION_AUTO_RESUME_MAX` | `3` | `spawn integrate` / `loop` | Maximum automatic `mission.resumed(by='auto-recovery')` recoveries permitted per human-reset episode after an abort-streak halt (values `< 1` keep default) |
| `SPAWN_MISSION_AUTO_RESUME_COOLDOWN_SECS` | `600` | `spawn integrate` / `loop` | Minimum cooldown (seconds, default 10 min) between consecutive automatic mission resumes |
| `SPAWN_NODE_DEGRADED_COOLDOWN_SECS` | `900` | `spawn loop` / `integrate` | Healthy-beat cooldown (seconds, default 15 min) before `spawn_node_auto_undegrade` clears a degraded node whose `build_sha`/`spec_sha256` is unchanged (a changed build/spec recovers immediately without waiting) |
| `SPAWN_REMOTE_GATE_NEW_ENV` | unset | `spawn integrate` | Rollout compatibility switch for newer gate env hints: unset strips `SPAWN_GATE_IMPACTED_CRATES` from remote grants so older `spawn-node` allowlists do not refuse; `1` enables forwarding |
| `SPAWN_EXTERNAL_MAIN_POLL_SECS` | `15` | `spawn loop` | Independent cadence (seconds, `1..=3600`) for polling external mission `main` updates outside the `control.recorded`-gated dispatch planner pass; set `off` (`disabled`/`none`, case-insensitive) to disable `loop-main-poll` on mirrored `ControlPlaneOnly` hosts where an authoritative integrator host already tracks `refs/heads/main` |
| `SPAWN_IDLE_REMINDER_SECS` | `300` | `spawn loop` dispatch | Base delay (seconds) after the supervisor has been idle with an empty pending digest while unresolved non-news items remain in `plan.told` (or a finished ephemeral worker still holds a live idle session): the default "finish or durably record" idle-drain reminder (`dispatch-idle-reminder-<obs_id>-<bucket>-<attempt>`). Each later bucket doubles the base (`base * 2^bucket`; doublings capped at 6 and ceiling at 1 h, though an explicit base above 1 h is honored as the floor); the bucket is read back from queued reminder commands so restarts compute the same schedule with no in-memory state. `0` disables cleanly; invalid values keep 300 s. Suppresses itself while supervisor is busy/stopping, backlog is clean, finished workers have already exited, or items reach terminal state / durable `follow_up`. |
| `SPAWN_DOCTOR_CMD` | unset | `spawn loop` `self_heal` | Optional host executable invoked detached (single-flight, `0600` redacted JSON bundle path in `$SPAWN_STATE_DIR/self-heal-doctor/` as `$1`) when native Rust `self_heal` escalates an unrecovered `mission_halted` incident (also accepts legacy `SPAWN_STUCK_DOCTOR_CMD`). Unset logs `[self-heal] doctor_needed` and records `self_heal.triggered` in PG. Layer 1 (deterministic `WORKING` `quiet_live` `agent_resident_ops` `Escape` interrupt + evidence-rich `session_supervisor` wake carrying the latest `task.gated` reason & log tail + zombie `blocked` task cancellation) runs natively inside `Housekeeping` with zero subprocesses. |
| `SPAWN_DOCTOR_DWELL_MS` | `180000` | `spawn loop` `self_heal` | Milliseconds (default 3 min) an unpaused `mission_halted` alert dwells before triggering the on-demand doctor (exhausted `SPAWN_MISSION_AUTO_RESUME_MAX` triggers immediately; also accepts legacy `SPAWN_STUCK_DOCTOR_DWELL_MS`) |
| `SPAWN_DOCTOR_COOLDOWN_MS` | `3600000` | `spawn loop` `self_heal` | Minimum cooldown (ms, default 1 h) per incident fingerprint persisted via `self_heal.triggered` control records in PostgreSQL so restarts never spam (also accepts legacy `SPAWN_STUCK_DOCTOR_COOLDOWN_MS`) |
| `SPAWN_UPSTREAM_SYNC` | `1` | `spawn integrate` | Enables upstream SSOT read/write loop (`GitHubSingleTruth` by default, or `GraftPrimary` for repos scoped to `"primary"` in `SPAWN_GRAFT_CONFIG`; `0` forces `LocalOnly`) |
| `SPAWN_UPSTREAM_AUTO_MERGE` | `1` | `spawn integrate` | Enables best-effort `gh pr merge --auto --squash --delete-branch` when opening an upstream landing PR (`0` switches to `PullRequestManual`) |
| `SPAWN_UPSTREAM_SYNC_INTERVAL_SECS` | `30` | `spawn integrate` | Minimum per-source read-sync and per-PR poll interval (seconds) for GitHub `origin/main` SSOT synchronization |
| `SPAWN_PRESET_SOFT_CAP` | `3` | `spawn task assign` / `integrate` | Per-preset in-flight concurrency soft cap (`assigned`/`revise`/`delivered`) before automatic grading routing spills overflow tasks to the next-cheapest eligible preset of the same grade (`0` disables spreading) |
| `SPAWN_POOL_MAX_CONCURRENCY` | `3` | `spawn integrate` | AIMD ceiling for one quota pool's automatic recovery dispatches (`1..=64`). A 429/quota cooldown halves the current admitted ceiling (floor `1`), admissions from the pool are spaced 10 s apart, and each successful result restores one slot until this cap; invalid or `0` values keep the default |

### 远程任务故障恢复验证

[故障脚本](../scripts/fault-e2e-test.py) 用真实签名的 `gate` 任务验证恢复。每例限时 90 秒，必须收到 ACK，且 PG 只有一条对应的 `remote_job.completed`，任务行、节点与网关的元数据和日志摘要一致。允许重新执行，唯一生效的范围是 Spawn 账本中的结果。脚本只执行确定性 shell，不启动模型。

在非 root 的 Linux amd64 算力机运行。需要可嵌套的用户命名空间、`bwrap`、系统 Python 3.7+ 与 Git，PATH 中有 PG17、Go 1.26 和仓库 Rust 工具链。将干净的 `thinkseek/spawn-node` 检出放在下列目录，或用 `--node-src` 指定已有源码。

```sh
export CARGO_TARGET_DIR=/data01/r5-fault-target TMPDIR=/data01/tmp
mkdir -p /data01/r5-fault "$TMPDIR"
git -C /data01/t3-repos/spawn-node fetch origin main
git -C /data01/t3-repos/spawn-node worktree add --detach /data01/r5-fault/spawn-node origin/main
cargo build --locked --bin spawn --bin spawn-node-gateway
python3 -I scripts/fault-e2e-test.py --fault stale --repeat 1
python3 -I scripts/fault-e2e-test.py --repeat 30 --jobs 16 > /data01/r5-fault/matrix.json
```

| `--fault` | 注入与必须看到的证据 |
| --- | --- |
| `node` | 从节点磁盘确认脚本已运行，SIGKILL 节点后重启，新 epoch 完成 |
| `pending` | 截住已落盘的首次 POST 后杀节点，新 boot 重传原字节 |
| `ack` | 首次 POST 返回 200 后断开并暂阻心跳代确认，重传成功且 PG 行版本不变 |
| `stale` | SIGSTOP 跨过 15 秒租约和 5 秒宽限期，SIGCONT 后在清扫前后各回放一次旧签名结果，均须 409 且无旧结果落盘到网关 |
| `duplicate` | 重放已成功的签名 POST，仍返回 200，PG 行版本不变 |
| `gateway` | SIGKILL 控制面的 `spawn-node-gateway`，确认上报断连，再启用原密钥恢复 |
| `pg` | PG 停机期间上报收到 503，重启后确认结果，再以 immediate 停库检验 WAL 恢复 |
| `partition` | 回环 TCP 代理阻断请求，首次上报失败后再隔离 2 秒，恢复后结果一致 |
| `upgrade` | 本地发布不同构建标识的真实节点，在试用版首次心跳前连续杀进程三次。第 4 次启动恢复旧二进制，移走本机回滚标记再重启，PG 仍停发，另一台同平台节点也收不到该 seq |

每例独占 `bwrap --unshare-all` 的网络、PID、挂载和 IPC 空间，仅挂入工具和新建的私有工作目录。PG 数据与专用 Unix socket 位于私有 `/dev/shm`，节点使用 `namespace` 执行器，Herdr 与 Keep 显式指向不存在的路径。宿主机的生产 socket、HOME 和 PG 配置不会传入。脚本直接调用 PG 入队和清扫函数，覆盖节点网关链路，未运行 Web、完整 Integrator 循环或付费引擎。

`--fault` 可重复，省略时跑全部，默认每种 1 次，`--jobs` 默认 4。标准输出为单个 JSON，`passed` 按故障计数，`seconds` 为总墙钟时间，`runs` 记录每次耗时、epoch、节点上报次数、结果摘要或失败原因。任一用例失败退出码为 1。每次改动 Rust 或 SQL 后先重建两个控制面二进制。

### 7. Gemini CLI driver (issue #383)

<a id="gemini-cli-driver-issue-383"></a>

The native `gemini` driver (`crates/spawn-core/src/driver_gemini.rs`, registered as the fourth driver in `crates/spawn-core/src/driver.rs`) adapts Google's Gemini CLI to the same 3-hook `AgentDriver` seam as Claude Code, agy and Codex. It is selected by `engine: "gemini"` on a start command (the `CommandAction::Start` engine allowlist is the driver registry) and enabled on a host with `SPAWN_ENGINES` naming it.

| Variable | Default | Purpose |
| --- | --- | --- |
| `SPAWN_ENGINES` | `claude` | Comma-separated engine list; add `gemini` to enable the driver (`SPAWN_ENGINES=claude,gemini`). |
| `SPAWN_GEMINI_PROGRAM` | `gemini` | The Gemini CLI executable the Bridge launches. |
| `SPAWN_GEMINI_HOME` | `$HOME/.gemini` | The Gemini global directory (upstream `Storage::getGlobalGeminiDir`; Gemini has no `GEMINI_HOME` override). Holds `settings.json`, `oauth_creds.json` and the `tmp/<project>/chats/` session tree. |
| `SPAWN_GEMINI_MODEL` | unset | The engine's own model label passed as `gemini --model <label>` (a start's `model_label` overrides it). Without one, Gemini uses its own default model. |

Launch arguments are `gemini [--resume <session-uuid>] [--model <label>] --approval-mode yolo --skip-trust`: the fixed flags skip Gemini's own tool-approval and workspace-trust gates for the session, because Spawn's filesystem view is the security boundary — the driver declares `Guard::Sandbox` and, like agy/Codex, runs only inside the host `bwrap` view (or is refused `engine_unavailable` when `SPAWN_ENGINE_VIEW=required`, the default, and no view exists; `SPAWN_ENGINE_VIEW=off` runs it on the host as is). Only a non-secret environment allowlist (`HOME`, `PATH`, `TERM`, `LANG`, `LC_ALL`, `NO_COLOR`, `TMPDIR`) is forwarded through the driver's filter; `GEMINI_API_KEY`/`GOOGLE_API_KEY` and OAuth material are never passed by the driver and stay in the configured Gemini home behind the view.

Session binding is `Reported`: Gemini chooses the session UUID (the `init` stream event and the chat metadata record name it; plain `Session id:` / `gemini --resume <id>` lines are also read), and transcripts are the append-only JSONL chat logs under `<SPAWN_GEMINI_HOME>/tmp/<project>/chats/` (`session-<timestamp>-<first-8-of-uuid>.jsonl` for main sessions, `<uuid>.jsonl` for subagents). `gemini_line` parses both the `--output-format stream-json` event vocabulary (`init/message/tool_use/tool_result/error/result`) and the chat `MessageRecord`/`$patch` records into canonical `Normalized` events, reusing shared redaction, bounded-summary, marker and UTC helpers; upstream tool names are canonicalized (`run_shell_command`→`Bash`, `replace`→`Edit`, `glob`→`Glob`, `google_web_search`→`WebSearch`).

The declarative `GEMINI_DIALOG_RULES` (`folder_trust`, `tool_confirmation`, `permission_prompt`, `loop_detection`) and `GEMINI_HARD_BLOCK_RULES` (login/expiry/rate/quota/update needles including `gemini_api_key`, `api_key_invalid`, `invalid_grant`, `resource has been exhausted`) are fail-closed: every unverified dialog escalates to a person, and the screen classifier recognizes real TUI states while returning `Unknown` for anything it cannot read. Offline contract tests live in `crates/spawn-core/tests/gemini_driver.rs`.

### 8. Cross-subdomain device cookie (`SPAWN_COOKIE_DOMAIN`)

`spawn serve` signs in with the persistent `HttpOnly; Secure; SameSite=Lax` device cookie (`spawn_device_token`). Unset or empty, the cookie stays strictly host-only (default; zero behavior change). Set `SPAWN_COOKIE_DOMAIN` to a lower-case dotted domain (e.g. `chenllm.com` or `.chenllm.com`; the optional leading dot is normalized away) to emit `Domain=chenllm.com` (canonical RFC 6265, matches the apex and every subdomain) **only on HTTPS requests whose `Host` is that domain or a strict dot-boundary subdomain** — so `https://spawn.chenllm.com/` shares the cookie with `https://graft.chenllm.com/` while `app.flora.chat`, loopback hosts and plain-HTTP requests keep host-only cookies.

Existing browsers that already hold the legacy host-only `spawn.chenllm.com` cookie are upgraded with zero clicks and no re-login: a direct browser `GET /api/auth/session` (and the `GET /api/auth/sso-bounce` endpoint below) on a matching HTTPS host answers with two `Set-Cookie` headers in order — one clearing the host-only cookie (`Max-Age=0`, no `Domain`) and one re-issuing the identical token with `Domain=chenllm.com; Secure; HttpOnly; SameSite=Lax; Max-Age=315360000`. The upgrade is skipped for Caddy `forward_auth` subrequests (identified by `X-Forwarded-Uri`), non-matching hosts and plain HTTP, and never fires for bearer-token auth.

Sibling sites (`pa.chenllm.com`, `graft.chenllm.com`) start an SSO handoff by sending the browser to `https://spawn.chenllm.com/api/auth/sso-bounce?next=<encoded https URL>`. The endpoint always returns `302 Found` (`Cache-Control: no-store`, empty body): authenticated cookies receive the upgrade pair and redirect to `next` only when it is an absolute `https://` URL whose authority is exactly the configured domain or a strict dot-boundary subdomain; otherwise (and for unauthenticated or invalid-cookie visitors) it redirects to `/`, clearing stale cookies for an invalid cookie. This keeps the handoff a same-site redirect — no JSON `401` is ever shown to a browser and open-redirect / header-injection targets such as `http://`, `//evil.example`, `https://evilchenllm.com/` or `https://pa.chenllm.com@evil.example/` are rejected.

| Variable | Default | Component | Purpose & notes |
| --- | --- | --- | --- |
| `SPAWN_COOKIE_DOMAIN` | unset (host-only) | `spawn serve` | Optional cookie scope. Must contain at least one dot and only ASCII lower-case letters/digits/`-`/`.`; single labels (`com`, `localhost`), IP literals (`127.0.0.1`, `::1`), `..`, trailing dots, whitespace, semicolons and control characters refuse startup with a clear error (same fail-closed posture as an invalid `SPAWN_SERVE_TOKEN`). Matching enforces a dot boundary (`evilchenllm.com` does not match `chenllm.com`). Logout / invalid-cookie responses clear both the domain-scoped and any legacy host-only cookie on matching hosts. CSRF/Origin enforcement stays exact-host: only `https://spawn.chenllm.com` can mutate `spawn-serve`; sibling subdomains such as `graft.chenllm.com` only read `GET /api/auth/session` (Caddy `forward_auth`). The `GET /api/auth/sso-bounce?next=…` endpoint performs the zero-click host-only→domain upgrade and a validated sibling redirect for SSO; it is registered in `ROUTES`/the IPC route contract but answered before the normal access refusal. |

---

## Part II · Upgrading a Running Spawn

Which Spawn components replace hot without interrupting live engines, which require stopping executions, and how releases roll out and roll back safely.

### Processes

| Process | Started by | Lifetime | In-memory state |
| --- | --- | --- | --- |
| Engine | `spawn run` in `spawn-hc` terminal | 1 execution | Native session context |
| Terminal host | `spawn-hc serve` (`spawn-hc.service`) | Host (survives `spawn-loop` restarts; `KillMode=process` + holder adoption) | Open PTYs |
| Runner | Bridge `launch` | Engine parent; writes exit file | None |
| Bridge / Observer | `spawn tick` / `spawn loop` | Tick / loop | Rebuilt from `spawn_events` |
| Dispatcher / Liveness / Integrator | `spawn loop` / `spawn integrate` | Process | None (idempotent log state) |
| UI server / Model relay | `spawn serve` (or `spawn-core` + `spawn-node-edge`) / `spawn-model-relay` | Process | None (SSE resumes via `Last-Event-ID`; relay restart drops in-flight streams) |

### Hot: replace and restart

- **Bridge, Observer, Dispatcher, Liveness**: `recover()` replays `spawn_events` and reattaches live `spawn-hc` executions; idempotency keys prevent duplicate commands.
- **Integrator**: stateless over control stream; verdicts record before git push.
- **UI server**: stateless (`spawn_human_*` idempotent; SSE reconnects via `Last-Event-ID`).
- **Model relay**: `spawn-model-relay` runs compiled `spawn ops relay model` (embedding `scripts/model-relay.py`); deploy updated `spawn` binary and `systemctl --user restart spawn-model-relay` (cuts in-flight streams, retried by Claude; `default` falls back while down, `cheap` retries). Changing `SPAWN_{MODEL_RELAY,CHEAP_MODEL,SMALL_MODEL}` needs a `spawn-loop` restart for subsequent starts.
- **Routine ops timers**: `spawn-maintenance` (`spawn ops maintenance`), `spawn-ops-patrol` (`spawn ops patrol`), `spawn-credential-health` (`spawn ops credential-health`), and `spawn-jev-relay` (`spawn ops relay jev`) all execute directly from the signed `spawn` binary (`~/.local/share/spawn-rsi/bin/spawn`) with zero runtime dependency on controller `.sh`/`.py` copies.

### Cold: needs the execution to end

- **Engine, runner, and engine models**: binary/parent/model slots are fixed per execution; new engine binary or model profile requires stop + `CommandAction::Resume` (preserves transcript, drops in-flight turn).

### Version-coupled boundaries

1. **`EventKind` forward tolerance (`row.rs` `decode_event_kind`)**: closed enum on write; PG reader skips unknown syntactically valid dotted ASCII names (`[a-z0-9_]+(\.[a-z0-9_]+)+`, incl. `RETIRED_EVENTS`) once with warning (`Ok(None)`), while failing closed (`StoreError::Corrupt`) on malformed rows or undecodable known variants. Unknown `source` skips with warning; additive fields use `serde(default)`. Forward-only: rolling back to pre-tolerance binaries or pre-`session.compacted` builds fails on newer events (see [Deploying](#deploying)).
2. **Schema**: `migrate()` is additive (`create or replace`); `spawn loop` picks up changes on next connection. Never drop/rename live columns in-place.
3. **SQL functions**: preserve ordering/guard contracts (`spawn_append` rejects concurrent `execution.started` → `StoreError::Rejected`).
4. **Runner files**: `.spawn/exit-<execution>` path/format and `HerdrCoreHost` launch-file attribution (`spawn-launch-<terminal>-...`) must stay compatible.
5. **Engine transcripts**: `claude_line` and `agy_line` (`transcript_full.jsonl`) skip unknown line types; renamed fields silently drop events.
6. **Commands (`deny_unknown_fields`)**: `CommandAction` rejects unknown fields (`model`, `model_label`, `discard`); drain queued commands carrying new fields before rolling back to older Bridges (`select id from spawn_commands where state <> 'finished' and action ? 'model_label'`).
7. **Hooks, prompt contract & native Claude TUI**: Spawn configures no Claude hooks; `.spawn/report.md` is plain text (hot for dispatcher, cold for in-flight turn). Claude launches use native TUI over `spawn-hc` (`--ax-screen-reader` dropped), while `screen.rs` preserves backward-compatible screen-reader markers for already-running panes.
8. **Herdr (`spawn-hc`)**: `SPAWN_HERDR_MODE=core` (default; `legacy` retired/refused), `EXPECTED_GENERATION = 1`, host-side `herdr_witness`, surfaced on `GET /api/capabilities`. Incompatible generation upgrades require stopping executions. `NodeTerminalSummary.screen_preview` (`v0.1.31+`) is additive (`#[serde(default)]`) so pre-`v0.1.31` nodes continue connecting without screen previews. Node `guardian` config keys (`mode`, `profile`, `fallbacks`, `auto_pool`, `engine_order`, `failover_cooldown_{min,max}_ms`) hot-reload on `SIGHUP`; because `BridgeRpcResult` uses `deny_unknown_fields`, roll out `spawn` control-plane/gateway updates before OTA-rolling `spawn-node` builds carrying `EnsureGuardian` failover fields.
9. **`agy` versions**: `major.minor` outside `AGY_TESTED` (`driver.rs`) emits `agy_version_untested` without refusing starts.
10. **Engine filesystem views (`BwrapView`/`ContainerView`)**: `SPAWN_ENGINE_VIEW=required` (default for `agy`; opt-in Claude via `SPAWN_CLAUDE_SANDBOX=1`), `container` (container-only fallback, never on bare host or missing `bwrap`), `off` (explicit opt-out). Host toolchain inheritance defaults to `SPAWN_SANDBOX_INHERIT_HOST=auto`. Resolved per launch.

### Self-improvement guardrails

- **Loop may improve by itself**: Integrator, dispatcher, Observer/judge thresholds, UI, and documentation.
- **Candidate must not change**: `EventKind` variants (until every reader decodes them); destructive changes to `crates/spawn-postgres/sql/schema.sql`; replacing installed engine screen-reader markers (extending is safe).

## Deploying

### Single-Herdr migration (`tmux` removal)

`tmux` is removed (PR #150); `SPAWN_TERMINAL_BACKEND=tmux` / `[terminal].backend = "tmux"` and `SPAWN_HERDR_MODE=legacy` fail closed. Before upgrading: strip legacy tmux/herdr-legacy settings, stop tmux executions, and install sibling `spawn-hc` (`SPAWN_HERDR_SHARDS=1..=64`).

### Phase 2 opt-in UDS + Go front cutover (`SPAWN_DEPLOY_EDGE_MODE=go-uds`) & rollback

`deploy/deploy.sh` defaults to `legacy` (see [deploy/systemd/README.md](../deploy/systemd/README.md#deploying)):

1. **Preflight (read-only)**: `bash deploy/deploy.sh --check-phase2-cutover [<units-dir>]` verifies `spawn-node`, all 4 units (`spawn-core`, `spawn-node-{edge,gw,out}`), zero `spawn.env`/`*DATABASE_URL*` in Go units/drop-ins, and `LoadCredential` + `RestartPreventExitStatus=243 78` on `spawn-node-out`.
2. **Cutover**: `SPAWN_DEPLOY_EDGE_MODE=go-uds bash deploy/deploy.sh <verdict|--main|--landed>` waits up to `SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS` (`15`, `1..=300`) for `GET /ipc/v1/hello` on `${XDG_RUNTIME_DIR}/spawn/core.sock` before stopping legacy units (`spawn-serve`, `spawn-node-gateway`, `spawn-jev-relay` + sockets/paths); aborts fail-closed without stopping legacy if core fails. Verify with `systemctl --user status` and `scripts/keep/credential-health.sh`; disable legacy units for boot persistence.
3. **Rollback**: `SPAWN_DEPLOY_EDGE_MODE=legacy bash deploy/deploy.sh <verdict|--main>` stops Phase 2 units (incl. `.path`/`.socket`) before restarting legacy units (avoids `:8787`/`:18096` collisions; `phase2-rollback.pending` tracks retries). Manual fast rollback:
   ```sh
   systemctl --user stop spawn-node-edge spawn-node-edge.path spawn-node-gw spawn-node-out spawn-core spawn-core.socket
   systemctl --user restart spawn-loop spawn-integrate spawn-serve spawn-node-gateway spawn-jev-relay.path spawn-jev-relay
   ```

### Pure-D6 workspace backend (`SPAWN_WORKSPACE_BACKEND=d6`)

- **Default & only backend**: `d6` (unset/empty). Claims `.spawn-workspace-backend` (`d6`), initializes `.d6/cas`, binds `.gc-fence`. Optional overrides: `SPAWN_D6_CAS_DIR`, `SPAWN_D6_TMPFS_ROOT`, `SPAWN_D6_TMPFS_BUDGET_MB=2048` (full format and L1 `tmpfs` policy in [`docs/storage.md#d6-cas-v1`](./storage.md#d6-cas-v1)).
- **Fail-closed rejections**: retired backend names/markers (`git`, `auto`, `cow`, `overlay`, `d6-shadow`), unmarked legacy `.cow/`/`.overlay/`/`.d6-shadow/` or per-agent `.git` dirs, and removed `spawn.toml` keys (`[storage].cas_dedup`, `[storage.d6].strict_fail_closed`). Legacy env vars `SPAWN_D6_STRICT_FAIL_CLOSED` and `SPAWN_CAS_DEDUP` are ignored.
- **Migration paths** (see [storage.md#d6-cas-v1](./storage.md#d6-cas-v1)):
  1. *Fresh root (recommended)*: point `SPAWN_WORKSPACE_ROOT` at a clean dir (preserving `.sources/` and `.transcripts/` only), start `spawn`, verify with `spawn storage {reconcile,gc,verify-bundle} --json`.
  2. *Two-step historical bridge (`5fc1aeaa`)*: run `spawn storage cutover --to d6` then `--verify` on `5fc1aeaa`, manually remove leftover legacy dirs (`.d6-shadow/`, `.cow/`, `.overlay/`, per-agent `.git`), then upgrade to Pure-D6 and verify.
- **Standard deploy (`deploy/deploy.sh <verdict>`)**: verifies accepted gate verdict for `HEAD` over `main`, runs `pg_dump`, builds release, swaps `spawn` (`spawn.prev` kept), stops `spawn-integrate`, migrates schema, advances `main` (optional non-forced `SPAWN_DEPLOY_MIRROR` push, credential-free URL), and restarts services.
- **Roll-forward-only notes**: `session.compacted` (`EventKind::SessionCompacted`) breaks pre-PR-3 / pre-tolerance binaries on first compaction — upgrade all log readers first and roll forward. Rolling back from unit-isolated gates requires stopping `spawn-gate-*` and clearing `$SPAWN_WORKSPACE_ROOT/judgings/` with `spawn-integrate` stopped.

## AI-era smooth self-upgrade (`spawn ops upgrade`, `watchdog` & `controller`)

Promotes immutable releases (`$SPAWN_RSI_DIR/releases/<tag>/` with `SHA256SUMS` + binaries + `web/dist/` or `web.tar.gz`) via native Rust `spawn ops`:

1. **Fail-closed verification**: `spawn ops upgrade --role <control-plane|worker-node|unified> --version <tag> [--download]` takes `self-upgrade.lock` (`O_CLOEXEC`, never inherited by child processes), verifies complete `SHA256SUMS` coverage (rejects traversal, escaping symlinks, unlisted files, setuid/setgid, bad `web.tar.gz` members), extracts web safely to `web-extracted/<tag>`, snapshots legacy non-symlink layouts to `releases/pre-upgrade-<ts>/`, targets only currently active units (`--job-mode=ignore-requirements` so owner-stopped units stay down; zero active fails unless `--allow-no-active-units`), and redacts all URLs/tokens/secrets from logs and state files.
2. **DB-blind canary (`--role worker-node --db-blind`)**: fails closed if any target unit's `ExecStartPre` invokes `init-db`; upgrade stateless edge/worker nodes first.
3. **Control-plane (`--role control-plane`)**: runs pre-backup hook, flips `current`/`previous`/`bin`/`web` symlinks atomically, syncs feature snapshot drop-ins, runs `spawn init-db`, restarts `spawn-node-gateway` + `spawn-serve`, probes unit health (`NRestarts == 0`) & HTTP/feature-contract readiness, records `spawn mission deployed`, prunes old releases (keeping `current`, `previous`, and newest 3), and rolls back automatically on failure (exit `3`).
4. **Fleet-loop worker (`--role worker-node`)**: drains `spawn-integrate --drain` before switching (never kills `spawn-hc` PTYs; `spawn-loop` runs `init-db`), enforces `--worker-settle-secs` (`5` s) stability window, and syncs `controllers/spawn` in-process via `spawn ops controller`.
5. **Post-upgrade watchdog (`spawn ops watchdog`)**: driven by `spawn-upgrade-watchdog.{service,timer}` (`ExecStart=%h/.local/share/spawn-rsi/bin/spawn ops watchdog --rsi-dir %h/.local/share/spawn-rsi`). Within `watch_window_until`, polls every 30 s: transitions to `superseded` if another deploy replaced symlinks; ignores cleanly owner-stopped units (`inactive`/`dead`/`success`); after `--failure-threshold` (`3`) failures rolls back `current -> previous` and sets `status = "rolled_back"`. Rollback stops `.socket`/`.path` units atomically alongside services and tracks role-scoped states (`stopping`/`stopped`/`restarted`) in `$SPAWN_RSI_DIR/rollback-stopped-units` so retries recover rollback-stopped units while respecting clean owner stops.
6. **Immutable controller trees (`spawn ops controller <update|verify|gc|list|path>`)**: native Rust controller generation manager matching `deploy/controller.sh` (read-only trees, 3-slot `spawn-gate` manifest verification, `/proc` + judging + pin-aware GC, and in-process `sync_spawn`). When a commit supplies `web/pnpm-lock.yaml`, `update_with`/`sync_spawn` inherits `web/node_modules` only when its `.pnpm/lock.yaml` matches byte-for-byte (rejecting symlinks), otherwise runs `scripts/web-install.sh <stage>/web --offline --strict=web` and refuses to publish a module-less generation (never reusing a module-less `spawn-<commit>` directory); `verify` checks the same match when `web/pnpm-lock.yaml` is present; remote `controller_pack` includes `web/node_modules` (non-symlink only) in both the archive and its cache key/fingerprint, and `integrate/remote.rs::route_failure` classifies `CannotJudge` caused by a missing `# needs:` prerequisite (such as `check-web.sh` lacking `controller:web/node_modules/`) as `strike: true, FaultNext::Queued` so healthy peer nodes can judge it.

**Persistent release-level rollback halt.** The per-node `status = "rolled_back"` above is not the fleet-wide stop. When a node beat reports `upgrade.state = "rolled_back"` for the active release `seq`, the gateway persists `rolled_back = true` on the singleton `spawn_node_release` row (clearing the outstanding offer slot held by that node) and the release-offer rule refuses that seq fleet-wide. The flag lives on the release row, so a node restart or a later beat that overwrites its per-node rollback state cannot re-enable the bad rollout; the per-node verdict may return to `behind`, but no new offer is sent. The release row stays halted until a new release replaces it: publish a new release with `spawn node release <tag>` (a new `seq` resets `rolled_back` and clears the offer slot/cooldowns) to roll forward. No per-node cleanup or restart is needed. The offer rule is specified in [node-protocol-v1.md §3.1.1](./node-protocol-v1.md#node-auto-upgrade-offer-and-progress-issue-350).

### Activation gate, `update_id` and self-hosted runs (#623)

- **`update_id`**: each run writes `update_id` (`--update-id` or `upd-<utc>-<rand>`) across `upgrade-state.json` and `upgrade-audit.jsonl` (`upgrading` → `trial_prepared` → `active` / `rolled_back` / `rollback_failed`); surfaced once on Home via `GET /api/home` `upgrade.last` ([api](./api.md)).
- **Impact summary & self-hosted handoff**: prints `impact:` before switching; if invoked inside a unit it would restart (checked via `/proc/self/cgroup`), re-execs via `systemd-run --user --collect --wait --unit spawn-self-upgrade-<update_id>` logging to `<rsi>/upgrade-logs/<update_id>.log`.
- **Version skew & slow-link guard (`#606`)**: Home evaluates UI vs control-plane `SPAWN_BUILD_SHA` and worker-node `rollout` verdicts separately (`web/src/versionSkew.ts`). Rollout downloads stream to disk (`curl -o`) with `--speed-limit 32768 --speed-time 60` matching gateway `body_min_rate`.
- **User-facing rollout & live browser smoke gate**:
  - `scripts/fleet-rollout.sh` extends `phase_align` beyond `/api/features/truth` (`snapshot_head` + `purity.clean`) to poll `/api/home` every 2 s up to `--home-timeout-secs` (`SPAWN_FLEET_HOME_TIMEOUT`, default `30`; override endpoint with `--home-url`) requiring `system_status.tone == "healthy"`, empty `reasons`, `always_on.running >= expected`, and non-`tmpdir` healthy disk reporting, then asserts HTTP 200 valid JSON on `/api/agents` before reporting `ALIGNMENT home tone=healthy recovery=<N>s always_on=<r>/<e> disk=<label>`.
  - `scripts/verify-live-ui.mjs` runs a reusable zero-secret post-rollout API + headless Chrome CDP audit (`--url`, `--token-env` / `--token-stdin`, `--chrome`, `--out-dir`) across Desktop (`1280x800`) and Mobile (`390x844`) views on `/#/`, `/#/agents`, and Screen 2 (`/#/agents?terminal=<node>/<local>`), failing closed on console/page/HTTP `>=400` errors, `MiniMonitor`/jargon leaks, mobile horizontal overflow, or missing `.xterm` mount.

### Expand-Contract forward and backward compatibility (`N-1 <-> N`)

Adjacent releases (`N-1 <-> N`) must follow Expand-Contract (see [Version-coupled boundaries](#version-coupled-boundaries)):
- **Expand (`N` understands `N-1`)**: additive nullable/defaulted SQL columns, `#[serde(default)]` JSON fields, ignored/capability-gated HTTP/IPC fields, mutually tolerated `EventKind` variants during the watch window.
- **Contract (`N+1+`)**: drop columns, tighten constraints, or remove legacy paths only after `N` is established fleet-wide past the rollback window.

### Unified gate toolchain bundle (`deploy/gate/toolchain-manifest.json` & `spawn-node >= v0.1.35`)

Compute nodes running remote gates share a single relocatable, glibc-2.28-compatible `linux-x86_64` toolchain bundle pinned in [`deploy/gate/toolchain-manifest.json`](../deploy/gate/toolchain-manifest.json) (published on `thinkseek/spawn-gate` tag `toolchain-v1`) so every node produces an identical `toolchain_probe` signature and `gate_pg_id`. Lifecycle management is built natively into `spawn-node >= v0.1.35` (zero external installer scripts):

- **Validate manifest**: wired into `gate.toml`'s self-contained `toolchain_manifest` stage (`spawn-gate verify --manifest gate.toml --profile pr`).
- **Node config (`gate_toolchain`)**: configure `gate_toolchain` in `spawn-node` `--config <file>` with `version`, `url`, `sha256`, `size`, `dir`, and `keep` (matching [`deploy/gate/toolchain-manifest.json`](../deploy/gate/toolchain-manifest.json)). On boot `spawn-node` fails closed on `Ensure` (streaming download, exact size + SHA-256 verification before untar, pre-activation `bwrap` + PG16 `jit=off` probe, atomic `<dir>/current -> releases/<version>` flip, GC keeping `keep` releases) and automatically derives `gate_path`, `gate_pg_bin`, `rustup_home`, and `git` (explicit config fields override derived paths).
- **Manual sync & verify**:
  - `spawn-node toolchain sync --config <file> --json` — synchronize and atomically activate the pinned bundle.
  - `spawn-node toolchain doctor --config <file> --json` — run read-only `bwrap` + PG16 `jit=off` probe verification and emit `probe_sha256` without mutating state.
- **Control-plane auto-push & failure recovery (`spawn node toolchain`)**:
  - `spawn node toolchain set --manifest deploy/gate/toolchain-manifest.json` — owner-only; validates manifest digests/sizes, converts `linux-x86_64` to canonical `linux/amd64`, and arms singleton `spawn_node_gate_toolchain` so `spawn_node_gw_beat` pushes `gate_toolchain` offers to gate-capable nodes automatically (suppressing offers during active 10m `syncing` TTL, recording `node.gate_toolchain_failed`/`node.gate_toolchain_ready` facts, and re-pushing failed nodes with capped exponential backoff `30s..30m`; persistent failures with `attempts >= 3` raise `gate_toolchain_unhealthy` alerts until `state == "ready"`).
  - `spawn node toolchain status [--json]` — displays the armed target and per-gate-node `version`, `state`, `probe_sha256`, `attempts`, `reason`, and `unready` reasons.
  - `spawn node toolchain off` — owner-only; disarms control-plane gate toolchain auto-push.
  - **Host PG `LD_LIBRARY_PATH` guard (`scripts/rsi/gate-pg.sh`, #1023)**: for a non-`/usr` `SPAWN_GATE_PG_BIN` prefix — the self-contained PostgreSQL shipped in the toolchain bundle — the gate no longer unconditionally prepends `<pg_prefix>/lib` to `LD_LIBRARY_PATH`. Self-contained bundles embed `RUNPATH` (`$ORIGIN/../lib`), and forcing the path hijacked `initdb`'s child `/bin/sh` on Arch Linux (`bash` resolving a host `libreadline` from the PG lib directory). The prefix library dirs are probed with `LD_LIBRARY_PATH` unset and exported into the bwrap sandbox only when `postgres --version` **or** `initdb --version` fails without them; `/usr` prefixes and docker `SPAWN_GATE_PG_IMAGE` roots are unaffected. The decision is made once during `gate_pg_id` identification and reused for every sandbox invocation; `scripts/rsi/test-gate.sh` covers both the self-contained (`ld` empty) and fallback-needs-library cases.

### Gate cargo registry drift: classify, verify, and refresh the gate CARGO_HOME

The gate's `dependencies` stage resolves the candidate and base lockfiles with `cargo metadata --offline --locked` inside the `bwrap` sandbox, with the node's host-provisioned `CARGO_HOME/registry` and `CARGO_HOME/git` bound read-only (the gate sets `CARGO_HOME=/tmp/cargo-home` and `CARGO_NET_OFFLINE=true` inside the sandbox; the host directory is `$CARGO_HOME` of the gate process, default `~/.cargo` of the service user — see `cargo_home=${CARGO_HOME:-$HOME/.cargo}` and the `--ro-bind "$cargo_home/registry" /tmp/cargo-home/registry` lines in `scripts/rsi/gate.sh`). The pinned toolchain bundle ships a Rust toolchain but **not** a complete crate registry: whenever a `Cargo.lock` gains a registry crate that the gate registry has not fetched (the `anstream v1.0.0` entry pulled in by the `clap_builder` bump in #117 is the incident case), every gate on a stale-registry node fails to resolve both candidate and base. The old bare `cannot_judge` was recorded as an aborted gate, incremented `gate_aborts`, and after three strikes halted the mission while auto-resume kept burning retries on the unfixable node.

**Classification (control plane, no gate redeploy needed).** The `spawn` control-plane gate parser (`crates/spawn-cli/src/gate/decision.rs::cargo_offline_registry_gap`) inspects the captured gate log whenever a `dependencies` `cannot_judge` fact arrives. When the log contains the cargo offline signature — `failed to download \`<name> <version>\`` together with `--offline was specified` / `in the offline mode` / `CARGO_NET_OFFLINE` — it reclassifies the verdict as `HostFault { scenario: "dependencies", on: "base" }` whose reason names the exact crate/version (e.g. `anstream v1.0.0`) and the `cargo fetch --locked` refresh step. This works against the shell gate revision already deployed on nodes, which keeps emitting the bare fact; an explicit `host_fault` fact with the same shape is honored directly. A base host fault is infrastructure drift: it is routed to the fault queue with a node strike but increments `gate_host_faults`, **not** `gate_aborts`, so it cannot trigger the three-abort mission halt, and it does not reject the candidate. A `dependencies` cannot_judge without the download signature (or the signature in another scenario) keeps the conservative `cannot_judge` verdict. Regression coverage: `cargo_registry_gap_tests` in `decision.rs`, `bare_cannot_judge_with_offline_gap_log_reclassifies_as_base_host_fault` in `crates/spawn-cli/src/gate/tests/mod.rs`, and the matching `FAULT_ROWS` ledger row in `crates/spawn-cli/src/integrate/remote_primary_tests.rs`.

**Automatic controller-registry refresh on the integrator (`SPAWN_GATE_REMOTE=node`).** When gates are routed through `crates/spawn-cli/src/integrate/remote.rs::Primary` (the `node`/`node-required` remote-primary route; inactive when `SPAWN_GATE_REMOTE` is unset or `local`), staging a gate job first ensures the integrator host's Cargo registry covers the **deployed controller tree's** lockfile. `Primary::registry` hashes `<controller>/Cargo.lock` — the `spawn` controller generation rooted two levels above `rsi/scenarios` (`controller_of`, i.e. `SPAWN_GATE`'s tree under `controllers/spawn`) — and keeps an in-process manifest cache keyed by `(lock sha256, read instant)`: a changed lock hash invalidates the cache immediately, while an unchanged hash is reused for `PRIMARY_REGISTRY_EVERY` (1 h), after which the check reruns. If the controller tree has no `Cargo.toml`/`Cargo.lock`, no fetch is attempted. On a cache miss the fetch runs with `CARGO_HOME` set to the integrator process's `CARGO_HOME`, else `$HOME/.cargo` of the `spawn-integrate` service user — the same host registry `scripts/rsi/gate.sh` binds for the local and red-main (`SPAWN_GATE_BASE_CHECK`) gates the integrator host itself runs:

1. `cargo fetch --locked --offline --manifest-path <controller>/Cargo.toml` runs first (no network; success is silent; if the `cargo` binary cannot be started, the refresh is skipped silently).
2. Only when that exits non-zero (and the integrator is not stopping) does a network `cargo fetch --locked --manifest-path <controller>/Cargo.toml` run.

The refresh is best-effort and never fails gate staging: network success logs `integrate: refreshed cargo registry <CARGO_HOME> for updated Cargo.lock`; a failed network fetch logs `integrate: cargo fetch --locked for <CARGO_HOME> failed (using existing cache): <cargo stderr>` (stderr truncated to 200 bytes); a missing/unstartable `cargo` logs `integrate: cargo fetch --locked for <CARGO_HOME> could not start (using existing cache): <error>`. Afterward the `$CARGO_HOME/{registry,git}` tree is hashed (`registry_sha256`) and packed into the job's registry manifest (`registry-manifest.json`; on-disk pack cache kind `registry-v3`, content-addressed by that hash), and `requires.registry` carries the digest to the node. The auto-refresh covers the **controller (`spawn`) lockfile and the integrator host's `CARGO_HOME` only**: it does not fetch lockfiles of configured task sources (`cairn`, `pa`, …), and it cannot update a remote gate node's own `CARGO_HOME` — each node's `gate.sh` still bind-mounts that node's host `registry/` and `git/` read-only into the sandbox. The lock-hash invalidation is covered by `cargo_lock_change_invalidates_cached_registry_manifest` in `crates/spawn-cli/src/integrate/remote_primary_tests.rs`.

**Manual refresh on each gate node (the actual host unblock for nodes and task sources).** The automatic refresh above only updates the integrator host's controller registry; the gate sandbox still resolves candidate and base lockfiles against the **node's own** host registry, bound read-only, and the gate runs offline by design. The missing crate must therefore be fetched on every gate node that runs the gate, using the **same `CARGO_HOME` the node's gate process uses** (this also remains the path for task-source repos and for local-only deployments without `Primary`, and for an auto-refresh that logged `using existing cache`). Identify it from the spawn-node service environment / unit file (`CARGO_HOME=...`; otherwise the service user's `~/.cargo`), then for every source repo whose lockfile the gates resolve — `spawn` and the configured task sources such as `cairn`, `pa` — fetch and verify:

```sh
# <gate-cargo-home> is the host CARGO_HOME bound into the gate sandbox.
export CARGO_HOME=<gate-cargo-home>

# Refresh the locked graph for one source checkout (network needed once).
cargo fetch --locked --manifest-path /path/to/<repo>/Cargo.toml

# Verify the exact gate operation now succeeds offline (add
# --filter-platform "$(rustc -vV | sed -n 's/^host: //p')" for exact parity
# with the gate's host-filtered metadata call).
cargo metadata --offline --locked --format-version 1 \
  --manifest-path /path/to/<repo>/Cargo.toml >/dev/null
echo "OK: <repo> offline locked metadata resolves"
```

Run this for every configured source repo base before dispatching missions to a freshly provisioned node and after any merged `Cargo.lock` change that adds crates. On a unified host that both integrates and runs local gates, the integrator's auto-refresh covers the `spawn` controller lockfile automatically; the loop is still required for `cairn`/`pa` task sources and for every separate gate node. The refresh is shared by all gates on the node because they bind the same host registry; no mission restart is required — the next gate run succeeds. A ready-to-paste loop for the standard source set (`spawn`, `cairn`, `pa`; adjust paths to the node's checkouts):

```sh
export CARGO_HOME=<gate-cargo-home>
for repo in /path/to/spawn /path/to/cairn /path/to/pa; do
  [ -f "$repo/Cargo.toml" ] || { echo "SKIP $repo (no Cargo.toml)"; continue; }
  cargo fetch --locked --manifest-path "$repo/Cargo.toml" || { echo "REFRESH-FAIL $repo"; continue; }
  if cargo metadata --offline --locked --format-version 1 \
      --manifest-path "$repo/Cargo.toml" >/dev/null 2>"$repo/.offline-meta.err"; then
    echo "OK   $repo"
  else
    echo "FAIL $repo: $(grep -E 'failed to download|offline' "$repo/.offline-meta.err" | head -2 | tr '\n' ' ')"
  fi
done
```

If `cargo fetch --locked` reports the lockfile needs an update, the repo's `Cargo.lock` is out of date with its `Cargo.toml`; update and commit the lockfile through the normal candidate flow rather than loosening `--locked`.

**Rollout note.** The reclassification lives in the `spawn` control-plane binary, so the host running the integrator must run a build containing this change for the abort-counting behavior to stop; the controller-registry auto-refresh above shipped in #1023, so older integrator builds need the manual refresh for the integrator host too. Even with #1023 deployed, the manual per-node refresh remains the complete host unblock for a remote gate node's own registry, for task-source (`cairn`/`pa`) lockfiles, and for a failed auto-refresh; until the relevant builds are deployed, the manual refresh above is the fix for any stale node. Owner-side provisioning may alternatively vendor the full locked registry into the toolchain bundle so new nodes never hit this drift.
