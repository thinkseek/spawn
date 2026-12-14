# Spawn fleet architecture

## 0. Goal

**Scale agents with as little human intervention as possible.**

- **North-star metric**: human interventions per agent-hour at given throughput (tasks completed, scenarios passed).
- **Human intent deduplication**: a human command (`human` or `spawn`) continues the prior intent of the same `(principal, session, action)` if the prior
  finished failed `<= 60 min` earlier; else starts a new intent. Counted at first command creation; outcome = last command (`taken`, `failed`, `pending`).
- **Views & endpoints**:
  - `spawn_human_intents`: one row per intent; read by Scorecard autonomy (`command` + `retries`), `/api/fleet` (`ladder_24h.human`), and experience views (§4).
  - `/api/fleet` `health.human_per_agent_hour`: `spawn_interventions` (24 h) / `agent_hours_24h`.
  - `GET /api/interventions?window=24h|7d[&until=<RFC 3339>]`: returns `{window, since_ms, until_ms, agent_hours, total, by_kind {command, resume, owner_task,
    cancel_reassign}, retries, per_agent_hour, items}` (400 on invalid params).
  - Scorecard (`web/src/components/scorecard/FleetDecisions.tsx`) reads `GET /api/scorecard/fleet` (`24h`, `7d`, `30d`, `90d`); `HomeView.tsx` reads `GET
    /api/home` exclusively.
- **Four design pillars**:
  1. **Decision ladder**: rules (free, exact) → Jev (System 1: fast, calibrated) → supervisor (System 2: Claude session) → human (scarcest). Never guesses;
     escalates on low confidence (§2.1).
  2. **Everything is experience**: every decision records tier, evidence, answer, confidence; subsequent facts label outcomes in `spawn_events`.
  3. **RSI consumes experience**: self-improvement runs as gated missions (§10.4); corpus-replay objectives remain unbuilt (§9).
  4. **Synchronization points**: work runs in parallel and joins only at named recorded hand-offs (§1.1).

## 1. Layers

```text
 5 Interface   web UI · HTTP API (reads + human writes) · CLI
 4 Control     Supervisor (perpetual Claude) · Dispatcher · Integrator (gate + CAS land)
 3 Observation Rules (settled facts) → Jev (ambiguity only) → observation.recorded
 2 Event log   PostgreSQL: spawn_events (truth), spawn_commands, grants, views, control stream (§10.1)
 1 Runtime     Bridge · embedded Herdr (spawn-hc) · D6 workspaces · transcripts/screen/exit → events
```

Commands flow down (`4 → queue → 1`); facts flow up (`1 → log → 3 → 4/5`). Layers meet only in PostgreSQL.

| Layer | Parts |
| --- | --- |
| 1 Runtime | Bridge, Herdr (`spawn-hc`), D6 workspaces & mission mirrors, transcripts/exit files, remote nodes (§1.2) |
| 2 Event log | `spawn_events` (incl. control stream), `spawn_commands`, grants, projections, views |
| 3 Observation | Observer: rules first, then Jev on ambiguity (rules-only if no Jev URL/UDS) |
| 4 Control | Dispatcher & liveness (`spawn loop`), supervisor session, integrator (`spawn integrate`) |
| 5 Interface | `spawn serve` (API + web UI), `spawn` CLI |

### 1.1 Synchronization points

Work joins only at named points backed by an explicit record naming scope (task, report revision, commit) and decider. Inferred progress (quiet pane) is a
defect; `.spawn/report.md` counts only once stored as `task.reported`.

- *Lead*: mission owner's deciding session (Spawn's supervisor or owner's supervising session). *ccd*: interactive `claude --dangerously-skip-permissions`
  session (never print mode).

| Point | Joins | Moves on when | Record | Decided by | Enforced today |
| --- | --- | --- | --- | --- | --- |
| Brief | asker → worker | goal/inputs/done criteria after prior report (§3.2) | `task.assigned`, `task.delivered` | supervisor/integrator/owner | non-empty brief; base = latest checkpoint |
| Review | worker → reviewer | verdict names task, report revision, commit | review verdict | independent `ccd` | lead-run outside log (§9) |
| Accept | report → mission | review-mode accept/reject names judged revision | `task.reviewed` (§10.3) | supervisor or owner | `--revision` check, note on reject, refused in gate mode |
| Gate, fleet | branch → `main` | verdict names candidate; CAS baseline advance | `task.gated`, `task.landed` (§10.2–10.3) | integrator | yes |
| Gate, owner | owner checkout → candidate | verdict file names candidate + base (`main`) | verdict file | owner's gate | enforced at Deploy |
| Deploy | candidate → `main` + live | `accepted` verdict matches HEAD + base + clean tree | `source.moved` (`spawn mission moved`) | `deploy/deploy.sh` | yes |
| Publish | owner checkout → remote | passed gate + secret scan | git push | owner | owner procedure |

**Review rules**: independent `ccd` checks (1) *completion quality* (done criteria evidenced, minimal diff, tests added, no TODO/disabled checks, report matches
diff) and (2) *efficiency* (cost/loops/scope creep → feeds experience, never rejects correct work). Verdicts: `pass`, `fix` (`file:line` defects), or `reject`,
bound to one `(revision, commit)`.

### 1.2 Runtime layer: nodes

Primary runs the control plane; remote **nodes** run at Layer 1 via Go `spawn-node` v1 ([node-protocol-v1.md](./node-protocol-v1.md)), enrolling once and
dialing outbound over signed HTTPS to `spawn-node-gateway` (no SSH, no inbound ports). Heartbeats update `spawn_node_state`.

- **CLI & lifecycle**:
  - `spawn node enroll-token <name> [--cell <cell>]`: one-time token (SHA-256 stored, 10 min expiry).
  - `spawn node revoke <name>`: fences all leases; name permanently retired.
  - `spawn node drain|undrain <name>`: stops new leases; `undrain` clears `degraded` + strikes. `spawn_node_auto_undegrade` auto-recovers degraded v1 nodes
    (`node.auto_undegraded`) on new `build_sha`/`spec_sha256` or after `SPAWN_NODE_DEGRADED_COOLDOWN_SECS` (default `900` s) of healthy beats without
    `node.lost` (`#559`).
  - `spawn node list [--json]` / `GET /api/nodes` (`spawn_reader`, redacts endpoints/keys): P1 rows (`lost` > `drained` > `live`) then v1 nodes (`proto:
    "node-v1"`).
  - **Retired (ADR-008 Purge-2B)**: P1 SSH track (`spawn node add --ssh`, `probe`, SSH heartbeat worker, `node_lost` alerts, `SPAWN_NODE_LOST_SECS`); historical
    P1 log rows remain readable.
- **Browser E2E & split systemd topology**:
  - `web/src/e2e.ts`: `spawn-e2e-v2` WebCrypto (`X25519` + `HKDF-SHA256` + AEAD, 120 s skew/replay guard; [spawn-e2e-v2.md](./spawn-e2e-v2.md)).
  - Split units: `spawn-core.service` (`spawn serve --ipc --ipc-sock %t/spawn/core.sock`), `spawn-node-edge.service` (Go HTTP/SSE + `SPAWN_WEB_DIR`),
    `spawn-node-gw.service` (signed node gateway), `spawn-node-out.service` (outbound RPC on `%t/spawn/out.sock`). Zero `spawn.env` / `*DATABASE_URL*` in Go
    units ([spawn-ipc-v1.md](./spawn-ipc-v1.md)).

#### Power and the low-battery soft drain (issue #91 P1a)

- `power` (`{on_ac, battery_pct, charging, remaining_mins}`) rides on node heartbeats when sensors exist (else `null`); shown in `spawn node list`, `GET
  /api/nodes`, and digests.
- **Soft drain** (`nodes/power.rs`): on battery with `battery_pct <= SPAWN_NODE_LOW_BATTERY_PCT` (default `20`, `0` disables) sets `low_battery_drain`,
  `effective_drained`, and `schedulable = false`. Computed on read (never alters recorded `state`/drain); plugging in restores eligibility immediately.

#### Transports and hops (issue #85)

> Retired: TCP/UDP transports retired in Issue #113 Phase 2d; SSH transport & jump hosts retired in ADR-008 Purge-2B (§1.2).

Historical summary: supported `ssh` (hardened `ProxyCommand` jump chains), `tcp`, and `udp` (`spawn node serve`/`register`) with up to 8 `--via` hops,
HMAC-SHA256 `auth` under `SPAWN_NODE_TOKEN`, 16-byte nonce replay cache (125 s window), and `spawn_node_record` loop validation on `node.joined`.

#### The end-to-end mesh (issue #87)

> Retired in Issue #113 Phase 2d in favor of Go `spawn-node` v1 (§1.2).

Historical summary: two-layer blind relay (`spawn-e2e-v1` Ed25519 + rotating X25519 prekeys + HKDF/ChaCha20-Poly1305; `spawn-wire-v1` token-sealed TCP/UDP;
`spawn-coord-v1` WebSocket/TCP recursive coordinator tree with `zone_summary` leases, optional STUN UDP hole punching, and `node.recorded` events indexed by
`spawn_events_node`). Replaced by outbound-only signed HTTPS `spawn-node` v1 + WebCrypto `spawn-e2e-v2`.

## 2. Observation: rules first, Jev on ambiguity

The Observer folds per-session facts (transcript, executions, screen) on every fact change and every 30 s while live:

| Facts | Decided by | State |
| --- | --- | --- |
| Permission dialog or notification | rules | `BLOCKED` (permission) |
| Open tool call, or pane busy `< 2 min` ago | rules | `WORKING` |
| Turn stopped while execution background job open (§2.2) | rules | `WORKING` (`WAITING_FOR_BACKGROUND_JOB`) |
| Execution ended by Stop | rules | `COMPLETED` |
| No execution yet | rules | `WAITING` |
| Turn stopped, prompt idle, no open background job | **Jev** | `WAITING` / `BLOCKED` / `COMPLETED` |
| Live, no open tool, no fact for 2 min (or tool open 10 min w/o progress) | **Jev** | `WORKING` / `WAITING` / `BLOCKED` |
| Failed turn or error on screen | **Jev** | `WORKING` / `WAITING` / `BLOCKED` |
| Process exited on its own (non-zero defaults `BLOCKED` + attention) | **Jev** | `COMPLETED` / `BLOCKED` |
| Process lost | **Jev** | `UNKNOWN` / `BLOCKED` / `COMPLETED` |

- Failing tool calls alone are not ambiguous (passed as latest error context if Jev is invoked).
- **Jev contract**: single request returns `semantic_state` distribution, `needs_human`, `stuck`, `confidence`, `latency_ms`, and `evidence` (`screen_tail`,
  `task`, `open_tools`, `turn`). All fields after `judge` are additive/optional (`EventKind` stays closed).
- **Transport & degradation**: uses `SPAWN_JUDGE_URL` / `--judge-url` or `SPAWN_OUT_SOCK` (`spawn-node-out.service` `%t/spawn/out.sock`, `POST
  /out/v1/jev/call`, `validate_out_sock` enforces non-symlink, own UID, `0600`). Without Jev or when down: writes rules' guess with `reason = JudgeUnavailable`,
  `judge = "none"`, attention = true; retries at 30 s doubling to 10 min (never marked dead).
- **Settling & dedup**: writes immediately on verdict change; otherwise settles after 2 s of quiet to advance `based_on_seq` to latest fact (reusing Jev verdict
  if evidence fingerprint unchanged). Restores state solely from `source = 'observer'`.
- **Attention signal**: `true` when `P(BLOCKED|UNKNOWN)` over fact-allowed states `>= 0.5`, or `needs_human >= 0.5`, or `stuck >= 0.5`, or `> 0.5` Jev mass
  falls on fact-disallowed states.

### 2.1 Trust boundaries

1. **Facts > rules > Jev**: Jev never overrides settled facts; stored as inference with confidence/evidence.
2. **Observation never acts**: writes judgements only; Control applies deterministic policy.
3. **Jev triggers only reversible, bounded actions**: at most a rate-limited `continue` nudge (`<= 1/episode`, `<= 3/agent-hour`). Side effects require rules,
   supervisor, or human.
4. **Trust is measured**: outcomes compare against predictions (§4); thresholds change only via gated landings.
5. **Jev is optional**: outage degrades to rules + escalation, never correctness loss.

### 2.2 Waiting on its own job

Background jobs started via Bash (`run_in_background`), Monitor, or async Agent/Skill keep a worker active while waiting at its prompt:

- **Transcript records** (`ingest::claude_line`, source `claude`):
  - `job.started {job_id, kind: bash|monitor|agent}` from `toolUseResult.{backgroundTaskId, taskId+timeoutMs, agentId+isAsync, resumedAgentId}`.
  - `job.ended {job_id, how: completed|failed|killed|stopped|expired}` from `<task-notification>` / `[Monitor expired …]` / `TaskStop` (deduped by job id +
    digest; `queue-operation` ignored to avoid sub-agent leaks/reordering).
- **Execution scope**: open only within the execution that started it; execution end/resume closes all open jobs.
- **Rule & bound**: stopped turn with open job → rules decide `WORKING` (`WAITING_FOR_BACKGROUND_JOB`), no Jev call, no nudge, no activity stall. Open `>=
  SPAWN_STALL_JOB_SECS` (default `7200` s) → single escalation (`background job past its bound`, tag `<session> job-<execution>-<job>-<start>`). Surfaced in
  `GET /api/attention` `on_own_jobs`.

## 3. Control: dispatcher, supervisor, human

- **Dispatcher** (`crates/spawn-cli/src/dispatch.rs`, principal `spawn-dispatch`): deterministic stateless policy over log records (marks state via idempotency
  keys & digest tags `<session> <id>`).
  - **Pass trigger**: checks `max(spawn_events.id)` watermark; runs only when watermark advances or a record-derived timer falls due (`LISTEN spawn_events`
    wakes early; Bridge screen/transcript polling still runs every pass).
  - **Guarded nudge**: requires Jev `WAITING` at idle prompt with `confidence >= 0.7`, `needs_human <= 0.2`, `stuck < 0.5`; max 1/episode, 3/agent-hour.
    Un-typed refusals retry under `<key>-retry-<n>` (2x) then escalate.
  - **Failed Stop retry** (`dispatch/stops.rs`): retries failed Stop/Discard under `stop-<execution>-retry-<n>` (1 min doubling, 3x) then escalates `stop
    failed`; blocks typing/nudges meanwhile.
  - **One-resume fallback** (`dispatch/worker.rs`): resumes a lost worker once (`dispatch-resume-<execution>`) if recovery recorded no interruption. Fails (and
    escalates `resume failed`) if the resumed execution dies before `ready`, exits/loses within 60 s, or fails before launch (`failed_resume`, `resumed_young`).
    Resets once an execution stays up.
- **Unified recovery** (`crates/spawn-cli/src/recover/mod.rs`, `RECOVERY_FACTS`, `spawn_host_record` → `execution.interrupted` / `execution.cleared`, revivals
  as `spawn-liveness` keyed `recover-<execution>-<attempt>`):

| Priority / Cause | Trigger | Path | Policy & bounds |
| --- | --- | --- | --- |
| `stopped` | Human/supervisor/cancel/retire Stop/Discard | `final` | Never revived |
| `restarted` / `reassigned` | Dispatcher Stop for `task.restarted` / `task.cancelled` (`reassigned_as`) | `final` | Never revived by recovery (restart/reassign handles next step) |
| `budget` | Integrator over-budget Stop | `handoff` | Final checkpoint + new native session on same branch |
| `memory_limit` | Resource envelope kill | `resume` | Immediate; crash backoff on repeat |
| `host_restart` | Terminal server gone | `resume` | Crash backoff (`10, 20, 40 … 640 s`) |
| `disk_full` | Workspace free `< SPAWN_DISK_FLOOR_GB` | `wait` | Probe every `SPAWN_RECOVER_PROBE_SECS` (10 s) |
| `database_unavailable` | `>= 2` unreachable loop passes | `wait` | Clears on first reachable pass; loop survives DB outages (`StoreError::Unreachable` skips `MAX_FAILURES`) |
| `model_auth` | API 401/403, `authentication_failed`, `/login` | `wait` | Probe credentials every 10 s; retry every `SPAWN_RECOVER_AUTH_RETRY_SECS` (1800 s) |
| `model_unavailable` | API 529/503/500/429, overloaded/rate_limit | `wait` | `SPAWN_RECOVER_MODEL_BACKOFF_SECS` (60 s..4x) / `retry_at_ms`; ended cap `SPAWN_RECOVER_MODEL_RETRIES` (3) → `final` |
| `context_exhausted` | API `Prompt is too long` | `handoff` | Stop + checkpoint + fresh native session on same branch |
| `model_error` | Other 4xx (400/404/413) w/o progress | `final` | Never revived; told to supervisor once (`model-<execution>`) |
| `crashed` | Non-zero exit, signal, or terminal vanished | `resume` | Backoff `10..640 s`; 3 failed resumes (`< 60 s` w/o progress) → `handoff` (`resumes_failed`) |
| `exited` | Exit 0 | `resume` | Due immediately |

- **Failed deliveries & re-issue** (`deliver.rs`):
  - First delivery (`assigned`, rev 0) whose retries are spent with no `MAY_HAVE_TYPED` attempt is re-issued after `SPAWN_REISSUE_AFTER_SECS` (300 s) atomically
    via `spawn_task_reissue` (`task.cancelled` `reissued_as` + new `task.assigned` `reissue_of`). A re-issue is never re-issued again (escalates `delivery
    failed`).
  - After any `source.moved` deploy record, spent non-`MAY_HAVE_TYPED` deliveries get 1 fresh attempt (`deliver-<task>-<rev>-moved-<event>`).
- **Stall detection** (`dispatch/stall.rs`, `stall_facts`, DB clock `spawn_now_ms()`, tag `<session> stall-<task>-<step>-<n>`):

| Step | Scope | Measured from | Default bound |
| --- | --- | --- | --- |
| `delivery` | Assigned/revise task at head of session queue | `task.assigned` or reject/gate send-back | `SPAWN_STALL_DELIVERY_SECS` (600) |
| `activity` | Delivered task (skipped while background job open) | `max(task.delivered, latest non-observer/storage fact)` | `SPAWN_STALL_ACTIVITY_SECS` (900) |
| `judgement` (review) | Reported task under review | `task.reported` | `SPAWN_STALL_REVIEW_SECS` (1800) |
| `judgement` (gate) | Next ready task on gated mission | `max(ready record, latest non-stale verdict)` | `SPAWN_STALL_GATE_SECS` (3600) |
| `landing` | Landing task on unheld source | `max(task.gated accepted, latest hold end)` | `SPAWN_STALL_LANDING_SECS` (600) |
| `stop` | Closed ephemeral task whose worker still runs | closing record | `SPAWN_STALL_STOP_SECS` (300) |
| `halted` | Halted mission with open tasks | `mission.halted` | `SPAWN_STALL_HALTED_SECS` (0) |

- **Supervisor** (`agent_supervisor`, `supervise::charter`): perpetual Claude session using CLI (`spawn fleet`, `spawn tail`, `spawn submit`). Never blocks on
  humans: acts within grants (`Decided (the owner may reverse): ...`), notes owner-only items (`For the owner: ...`) and moves on.
  - **Charter sync** (`dispatch/charter.rs`): Start records charter FNV-1a hash. On mismatch after deploy, dispatcher types replacement charter at next idle
    prompt (`charter <hash>`, key `dispatch-charter-<hash>-over-<cmd>`, 3 pre-type retries then escalates `new charter not typed`). Residents use approved
    `resident.proposed` charters unchanged by deploy.
  - **Autonomous Error Recording & Self-Repair (#373)**: on persistent `source.main_red` or reproducible healthy-host `server_error` (HTTP 5xx/panic),
    supervisor deduplicates by check/fingerprint and dispatches high-priority repair task (regression test + fix → CR/QA → red-unsolved gate → land). Halts and
    raises `For the owner:` after 3 failed cycles on the same root error. Never edits `deploy/`, `rsi/`, `scripts/`, credentials, or grants.
- **Human & attention queue** (`GET /api/attention`, `dispatch::read_plan`): single source of truth for UI sidebar badge & escalations (`web/src/attention.ts`).
  Shows supervisor questions (`HUMAN:` or `needs_human >= 0.5`), supervisor input box, pending escalations, unresolved told escalations, plus separate uncounted
  `supervisor.for_owner` (<= 10) and `on_own_jobs` lists.
- **Inputs & named keys**:
  - Non-loop `input` commands wait in `waiting` state until next `Ready` screen (FIFO, never block stop/discard/resume/key; fail if execution ends). Loop inputs
    fail fast on non-ready panes.
  - Named keys (`{"type":"key","key":"escape|up|down|left|right|enter|y|n"}`) press immediately regardless of pane state (`pressing`/`pressed`, at-most-once,
    never wait behind inputs; 409 if no live execution).
- **Authority & Integrator**: restricted DB roles enforce separation; `spawn integrate` holds one DB-wide advisory lock and records `integrator.started` (`pid`,
  `ancestors`, `cgroup`, `gate`, `root`, `once`).

### 3.1 The supervisor session never ends

`session_supervisor` is perpetual; only an explicit human `stop` ends it. Durable memory lives in PostgreSQL, never context alone.

| Threat | Recovery |
| --- | --- |
| `spawn loop` restart/upgrade | Engine runs in detached `spawn-hc` (`KillMode=process`); next loop reattaches |
| Engine exit/crash/reboot | Unified recovery (`exited`/`crashed`/`host_restart`) resumes native session; 3 `< 60 s` failures → handoff |
| Model outage / auth expiry | `model_unavailable` (60 s..4 min backoff; 3 ended-engine retries) / `model_auth` (10 s cred probe, 30 min retry) |
| Context full / missing transcript | Restore from `<root>/.transcripts` ([storage.md](storage.md#the-transcript-archive)); else fresh `start` on same branch w/ log handoff |
| Memory kill / disk full / DB outage | `memory_limit` resumes; `disk_full` waits for `SPAWN_DISK_FLOOR_GB`; loop survives DB outage & replays checkpoints |
| Charter deploy / stuck loop | Charter typed on hash mismatch; `stuck` escalates to human (never auto-stopped) |

### 3.2 Missions, tasks and workers

| Layer | Who | Does | Never does |
| --- | --- | --- | --- |
| Intake | Human / standing source | `spawn mission add`, human input | Bypass event log |
| Decision | Supervisor | Split missions, route tasks, review reports, close missions | Type in panes (except nudge / transient `continue`) |
| Delivery | Dispatcher | Deliver 1 task/worker (merge `main`; [storage.md](storage.md)), retry (`60 s` 2x 3x; not-ready `5 s` 10x), re-issue, collect reports, digest | Choose routing |
| Execution | Workers | Complete 1 task, write `.spawn/report.md` | Pull unrecorded work |

| Aspect | Resident | Ephemeral |
| --- | --- | --- |
| Lifecycle | Proposed (`spawn resident propose [--pool P]`) + human-approved (`approve`); long-lived domain charter | Created per task; stopped on land/accept/cancel |
| Liveness | Resumed like supervisor; stoppable by supervisor/human | Resumed at most once |
| Context / Workspace | Persistent domain branch; serial queue (unstarted tasks stealable within pool) | Self-contained brief + per-task branch |

- **Context cohesion**: 1 concern/session; serial execution per session; self-contained briefs; draft reports (`PENDING_RESULTS`, `(pending)`, `TBD`, `TODO`,
  draft Outcome) rejected once per digest (`task.report_unfinished`) without closing task; isolated workspaces; direct human messages to workers summarized in
  supervisor digest.
- **Task closure** (land/accept/cancel): delivered cancelled tasks trigger immediate Stop (`cancel-stop-<task>-<exec>`, once per resident task), branch
  set-aside commit (restoring base tree cleanly without rewinding; [storage.md](storage.md)), and `cancel-notice-<task>-<n>` typed when idle before next
  delivery.
- **Restart & reassign** (`delivered` tasks only; `spawn task restart|reassign`, `POST /api/sessions/<id>/restart|reassign` via `spawn_human_task`):
  - *Restart*: records `task.restarted`, stops execution (`restart-<task>-<n>-stop` → `restarted` final), resumes same native session (`restart-<task>-<n>`).
  - *Reassign*: atomic `task.cancelled` (`reassigned_as`) + ephemeral `task.assigned` (`reassign_of`), stops old worker (`reassign-<task>-stop`), forks new
    worker from old checkpoint (`reassigned_to`/`reassigned_from` in session API).
- **Work stealing** (`SPAWN_WORK_STEALING=0` disables auto; `spawn task steal` manual): dispatcher moves oldest unstarted, unpinned (`--pin`), rev-0,
  undelivered queued task from a busy resident to an idle approved resident in the same `pool` (at most 1/resident/pass; atomic `spawn_task_steal` →
  `task.stolen`).
- **Wake-on-Record follow-ups (`#416`–`#419`)**: `spawn follow-up set|list|cancel` or `<ws>/.spawn/follow-ups/*.json` (`follow_up_files.rs`), lead time `60_000
  ms`–`90 d`, max `32` open/session (`follow_up.{set,cancelled,told}` → `Why::FollowUp`).
- **Storage & sources**: `mission_*` tables fold from control stream (§10.1). Sources (abs path, `https://`, `ssh://`, `user@host:path`) mirror under
  `$SPAWN_WORKSPACE_ROOT/.sources/`; `GIT_ALLOW_PROTOCOL=file:https:ssh`, supervisor restricted to human-registered sources.

### 3.3 Engine models

- **Model relay** (`scripts/model-relay.py`, `spawn-model-relay`, `127.0.0.1:8791`, enabled via `SPAWN_MODEL_RELAY`): routes `deepseek-*` to DeepSeek
  Anthropic-compatible endpoint using Keep credential `/run/keep/deepseek.api-key` (`LoadCredential`, env fallback); forwards all other models to Claude gateway
  with engine's own `~/.claude/settings.json` token. Unreachable relay: `default` falls back to Claude settings with warning; `cheap` fails & retries.

| Profile | Main / Sonnet / Opus / Subagent | Small / Haiku | Intended work |
| --- | --- | --- | --- |
| `default` | Claude gateway (`claude-opus-5-5`, optional `SPAWN_{DEFAULT,SONNET,OPUS,SUBAGENT}_MODEL`) | `deepseek-flash` | Design, concurrency, security, debugging, hard gated work |
| `cheap` | `SPAWN_CHEAP_MODEL` (`deepseek-flash`) | `SPAWN_SMALL_MODEL` (`deepseek-flash`) | Docs, mechanical edits, straightforward tests |

- **Propagation**: recorded on `task.assigned` / `execution.started` (`launch` summary, zero secrets); profile change on a live worker stops
  (`switch-model-<task>-<rev>`) then resumes on new profile; inline `--settings` passes `ANTHROPIC_*` env vars without tokens. Optional
  `SPAWN_CLAUDE_CONFIG_DIR` isolates engine Claude config/transcripts.
- **Peer messages refused (`#42`)**: every launched Claude engine receives inline `"crossSessionInbound": "refuse"` (`CROSS_SESSION_INBOUND` in
  `crates/spawn-core/src/bridge/claude.rs`), preventing cross-session `SendMessage` bypass among same-UID Claude instances.

### 3.4 Alerts: what Spawn tells about itself

`spawn loop` (`crates/spawn-cli/src/alerts/mod.rs`) records transitions as `alert.fired` / `alert.cleared` (and owner `spawn alert judge <key>
right|false|stale|duplicate` → `alert.judged`) via `spawn_alert_record` into `spawn_alerts` ([storage.md](storage.md#alerts)). Surfaced identically by `spawn
alerts --once|--follow` and `GET /api/alerts` (notices carry `superseded_by`).

| Kind | Trigger & Key / Evidence | Clear Rule | Env & Default |
| --- | --- | --- | --- |
| `task_state`, `mission_state`, `gate_base_disagrees`, `command_failed` | Control-stream notices (`gate_rejections` cancel reset included) | Superseded by next on subject | Always on |
| `scenario_red` | Gate `main_red_scenarios` on mission | Next `accepted` gating without it | Always on |
| `validator_defect` | Task `host_fault` (`validator_defect`) or owner `source.moved` `validator_defects` | `passed`/`reused`, `gone`, `closed`, `quarantined` | Always on |
| `task_undelivered` | Assigned task on free worker past bound | Delivery / close | `SPAWN_ALERT_UNDELIVERED_SECS` (`300`) |
| `task_revise_stalled` | `revise` w/o delivery (`task_revise_stalled:<id>:<ms>`) | Delivery / pause / close | `SPAWN_ALERT_TASK_REVISE_STALL_SECS` (`3600`) |
| `task_gate_wait_stalled` | `reported` on gated mission w/o state-changing verdict | Verdict / close | `SPAWN_ALERT_TASK_GATE_WAIT_STALL_SECS` (`7800`) |
| `mission_halted` | `mission.halted` | `mission.resumed` | Always on |
| `postgres_crash` | PG log `terminated by signal` / `No space left` / `could not resize` | `ready to accept connections` or quiet window | `SPAWN_ALERT_PG_QUIET_SECS` (`900`) |
| `server_error` | HTTP `>= 500`/panic (`SPAWN_SERVER_ERRORS_LOG`, 1 MiB rotate, 16-hex fingerprint, cap 256/svc) | Quiet window ONLY (redeploy doesn't clear) | `SERVER_ERROR_QUIET_SECS` (`1800`) |
| `memory_low`, `load_high`, `tmpfs_high`, `disk_low` | Host readings (`tmpfs_high`: tmpfs only) | Hysteresis OK | `MEMORY` `4096/8192`, `LOAD` `900/750`‰, `TMPFS` `8000/6000`, `DISK` `0/45` GB |
| `database_size` | DB `>= floor` and `> ratio * log_bytes` | Reading below threshold | `DATABASE_{SECS,FLOOR_MB,RATIO}` (`600`/`1024`/`10`) |
| `source_away` | Local mission source dir missing 2 consecutive readings | Dir present or mission closed | `SPAWN_ALERT_CHECK_SECS` (`30`) |
| `agent_stuck` | `stuck >= 0.5` on active worker/dispatching supervisor (lists `spawn task restart --id N`) | `< 0.5`, exec end, task moves past worker, idle supervisor, or owner judge | Always on |
| `judge_down` | `host.judge` `down` (2 consecutive failures w/in 15 min) past bound | `host.judge` `up` | `SPAWN_ALERT_JUDGE_DOWN_SECS` (`900`) |
| `admission_wait` | Unadmitted wait record past bound | Admission | `SPAWN_ALERT_ADMISSION_SECS` (`600`) |
| `backup_stale`, `backup_budget`, `drill_failed` | Old dump/bundle, `over_alert`, `backup.verified` `ok=false` | Newer healthy record | `BACKUP_{DUMP,BUNDLE}_MAX_AGE_SECS` (`7200`/`93600`) |
| `integrator_down` | No `pg_locks` holder while unheld gated mission has `reported` task | Lock held | `SPAWN_ALERT_INTEGRATOR_DOWN_SECS` (`300`) |
| `controller_behind` | Owner `source.moved` ahead of deployed controller on waiting gated mission | Controller catches up | `SPAWN_ALERT_CONTROLLER_BEHIND_SECS` (`1800`) |
| `model_auth`, `cost_budget` | `execution.interrupted` (`model_auth`); UTC daily spend `>= budget.daily_usd` | Clear / next UTC day or budget raised | Always on |
| `mission_idle` | Open backlog mission w/ no in-work task since last task ended | Next `task.assigned` or close | `SPAWN_ALERT_MISSION_IDLE_SECS` (`900`) |
| `owner_request_waiting` | Pending `source.push_requested` past bound | `source.moved` / `source.push_refused` | `SPAWN_ALERT_OWNER_REQUEST_SECS` (`3600`) |
| `unverified_landings` | Post-cutoff landed objectives lacking passing `objective.verified` | None overdue | `SPAWN_ALERT_UNVERIFIED_SECS` (`86400`) |
| `source_main_red` | `(source, scenario)` row in `mission_source_reds` (Home critical; probes in `mission_source_red_probes`) | Key absent (`source.main_green` / replaced) | `CHECK_SECS` (`30`) |
| `host_fault_streak` | Mission trailing `task.gated` `host_fault` run `>= 5` (`DEFAULT_HOST_FAULT_STREAK`, Home critical) | Breaking verdict / mission close | Fixed `5` (no env) |
| `node_lost` (retired) | Retired P1 SSH heartbeat alert (v1 uses `spawn_node_state`) | N/A | Retired |

- **Causal clearing & freshness**: alerts clear only on records with higher `event_id` or `reading_ms >= fired_ms` (except `judge_down` `up` and `deploy_failed`
  replay of `deploy.finished` across restarts). Threshold `0` disables a watch. Zero secrets in evidence.
- **Credential health & UDS isolation** (`scripts/keep/credential-health.sh`): probes `http(s)://` or `unix://<sock>|<path>` health endpoints and enforces
  `go_unit_pg_isolation` (zero `spawn.env` / `*DATABASE_URL*` in `spawn-node-{edge,gw,out}.service` and drop-ins).

#### Messages: each one tracked by its id (objective 045)

- **Marker & typing** (`crates/spawn-core/src/message.rs`): Bridge appends `[spawn message #<command_id>]` (+ `spawn ack` instruction; space-separated on 1-line
  text so raw TTYs don't prematurely submit) and records `message.typed` (`cmd_<id>:message`) before `typing`.
- **Taken**: transcript user lines and `queued_command` (`commandMode = prompt`) attachments carrying markers emit `message.taken {command_id}`
  (`<uuid>:taken:<id>`).
- **Lifecycle** (`spawn_command_message`, `GET /api/sessions/<id>/commands`): `state` = `acted` > `answered` (first `turn.stopped`/`turn.failed` after taken) >
  `taken` > `typed` > `recorded`.
- **Not taken & alert** (`message_not_taken:<id>`): triggers after `SPAWN_MESSAGE_TAKEN_SECS` (`120` s) for tracked commands (sessions that have taken >= 1
  marker, excluding pre-type failures and pre-marker-era typings; never-typed tracked from `host.messages_marked`). Any transcript activity after typing
  (`read_since_typed > 0`) suppresses or clears the alert. Clears on taken, `later_taken`, execution end, or `read_since_typed > 0`.
- **Acted (objective 046)**: agents run `spawn ack <id> done|declined [<why>]` writing atomically to `$SPAWN_WORKSPACE/.spawn/acks/`; dispatcher collects safely
  (`agent_files`, no symlinks, workspace-scoped anti-spoof) into `message.acted` (`<id>:acted`). Task reports automatically record `done`/`declined` for their
  delivering command.

### 3.5 Cost: what the model calls cost

- **Live & archive ingestion** (`crates/spawn-cli/src/cost.rs`, `cost/archive.rs`): Bridge emits `model.usage` per assistant message; loop folds max counts at
  earliest timestamp into `spawn_cost_messages` (`spawn_cost_record`, re-reading 10 min back). Background startup thread backfills `<root>/.transcripts/` via
  `spawn_cost_archive_record` tracked in `spawn_cost_archive_files`.
- **Pricing at record time**: `SPAWN_MODEL_PRICES` overlays built-in USD/1M rates (`claude-fable-5-2` 8/40/10/0.20, `claude-opus-5-5`/`-5` 4/20/5/0.20,
  `claude-sonnet-5-5` 2/10/2.50/0.10, `claude-opus-4-{8,7,6}` 5/25/6.25/0.50, `claude-sonnet-4-{6,5}` 3/15/3.75/0.30, `claude-haiku-4-5` 1/5/1.25/0.10,
  `deepseek-v4-1-flash` 0.27/1.10/0.27/0.07, `gemini-4-neon`/`gemini-pro-orchestrator-neon` 1.25/10/1.25/0.3125, `gemini-4-hydrogen` 0.30/2.50/0.30/0.075,
  `grok-4.7-build` 3/15/3/0.75, `gpt-6.{3,2}-astra` 2.5/15/2.5/0.625, `gpt-6.2-sol` 1.25/10/1.25/0.3125, `ark/kimi-k3.1-pro` 0.60/2.50/0.60/0.15,
  `model_api/seed-serving-dev-test` 0). Lookup strips effort tiers (`-low|medium|high|xhigh|max`) and 6–8 digit dates (`spawn_cost_price_lookup`);
  `spawn_cost_backfill_unpriced` fills null rows on startup/price set. Unpriced models keep `usd = null` (never `$0`).
- **API & Coverage (`#728`)**: `GET /api/cost?window=24h|7d` returns `{window, since_ms, until_ms, total, models, missions, tasks, agents, executions,
  counted_since_ms, coverage}`. `coverage` joins finished remote `agent` jobs (`exec_<job_id>`) to `spawn_cost_messages` classifying `collected`,
  `collected_unpriced`, `not_provided`, `collection_failed` (reasons: `no_execution`, `unsupported`, `failed`, `unknown`), plus `model_mismatch` and
  `estimate_usd`.
- **Daily budget**: `spawn mission configure --id <m> --daily-usd <usd>` (`--no-daily-usd` clears) drives `cost_budget` alert (§3.4).

### 3.6 Engines beyond Claude Code: Herdr's second witness and agy (issue #91 P2)

- **Terminal host**: embedded `spawn-hc` (`HerdrCoreHost` + `HerdrPool` + `herdr_witness`, `SPAWN_TERMINAL_BACKEND=herdr` or unset; external `herdr` and `tmux`
  removed and refused).
- **Second witness merge** (`Bridge::follow_screen`, currently used for non-Claude engines like `agy`; Claude Code uses its own screen readings):

| Herdr (`H`) | Driver (`S`) | Recorded |
| --- | --- | --- |
| `working` | Busy or unknown | `Busy` |
| `blocked` (`visible_blocker`) | Permission or unknown | `Permission` |
| `idle` / `done` | Ready or Error | `S`'s state |
| `idle` (fallback) | Unknown | nothing (never Ready) |
| `unknown` / disagreement / `None` | anything | `S`'s own 2-in-a-row readings |
| different agent | anything | nothing |

- Witness-backed screens key `<exec>:hs:<pid>.<start_ms>:<seq>` (periodic `Busy` refreshes stay unkeyed).
- **Historical note**: pre-#293 external `crates/spawn-host/src/herdr.rs` (JSON-RPC protocol 22 client) was deleted in PR #293 and replaced by embedded
  `spawn-hc` (`crates/spawn-host/src/herdr_core.rs`, `EXPECTED_GENERATION = 1`, `herdr_global.rs`, `herdr_witness.rs`; see [rsi.md](rsi.md) §4).
- **`agy` (`AgyDriver`)**: enabled via `SPAWN_ENGINES` (includes `agy`) + `SPAWN_AGY_MODEL` + Herdr host (`SPAWN_AGY_PROGRAM` default `agy`, `SPAWN_AGY_HOME`
  default `~/.gemini/antigravity-cli`).
  - *Launch*: `--model <label> --dangerously-skip-permissions --settings '{"trustedWorkspaces":["<cwd>"],"toolPermission":"always-proceed"}'` (+ `--conversation
    <id>` on resume); fresh pane per start.
  - *Binding (`SessionBinding::Reported`)*: binds conversation only when `<home>/brain/<id>/.system_generated/logs/transcript_full.jsonl` contains a
    `USER_INPUT` carrying a typed command marker of this execution (anti-forgery).
  - *Transcript & screen*: reads `transcript_full.jsonl` (never truncated `transcript.jsonl` or `logs/chunks/`); tracks `GENERIC RUNNING` tasks and subagents
    via `SYSTEM_MESSAGE` (`sender=`) suppressing premature `turn.stopped`; strips email lines from startup banners/excerpts.

### 3.7 Zero-human answers and lifecycle hardening on Herdr (issue #91, PR 3)

- **Resolver** (`crates/spawn-cli/src/resolve.rs`, principal `spawn-resolve`): answers probed dialogs from `spawn_core::driver::table_answer` (currently only
  `agy` workspace `trust_prompt` → Enter; all other dialogs and `hard_block` screens escalate).
  - *Guards*: 2 identical pane reads + Herdr `blocked` (`visible_blocker`) for non-Claude + driver agreement + no unfinished command + closed breaker. Bridge
    re-verifies dialog is still live and un-interacted before pressing (else fails cleanly without pressing).
  - *Breaker* (log-folded, key `resolve:<exec>:<dialog>:1:1`): max 1 answer/dialog/exec (escalates if still visible after 5 s), 5 answers/exec/10 min, 20
    answers/host/min.
  - *Switch*: `SPAWN_AUTO_APPROVE = off | startup | all` (default `startup`: startup trust only; `all` enables resolver; `off` disables all auto-answers).
    Startup trust submits audited `resolve:<exec>:trust:1:<k>` key commands.
- **Stragglers**: on terminal close, sweeps own-UID processes with `/proc/<pid>/cwd` under workspace via pidfd (`SIGTERM` → `SIGKILL`) before final checkpoint;
  refuses overly broad paths (`< 3` parts, home/tmp/cwd).
- **Typing & operational limits**: `agent.prompt` used under 256 KiB (else chunked `pane.send_text` + Enter); one Spawn deployment per `SPAWN_HERDR_SESSION`;
  `read_agy_screen` recognizes up to 8 wrapped draft lines as `Drafted`.

### 3.8 Routing by preset, masking and capabilities (issue #91, PR 4)

- **Preset routing**: delivery launches the preset's engine & `model_label` ([agent-grading.md](./agent-grading.md)); unavailable engine/model escalates
  `engine_unavailable` (never silently falls back to Claude). Master Control wakes supervisor on its latest start's engine/model (default Claude).
- **Raw pane masking**: `HostContext::screen_tail`, `/api/sessions/<id>/pane`, and `serve/approvals.rs` apply `spawn_core::driver::excerpt_for` based on
  `PostgresStore::latest_engine`: only positive `claude` stays verbatim; `agy`/unknown drops email lines (`drop_agy_account_lines`).
- **Capability probe** (`serve/capabilities.rs`, `GET /api/capabilities`): runs at loop start and hourly on dedicated thread (`<prog> --version`, `agy models`
  for enabled engines only; bounded, no shell, stdin closed; login files `stat`-only). Untested `agy` `major.minor` raises `agy_version_untested`.

### 3.9 The filesystem view of an engine without deny rules (decision C2, N6; H5)

Engines lacking settings-level deny rules (`Guard::Sandbox`, i.e. `agy`) run inside `BwrapView` (`crates/spawn-host/src/engine_view/bwrap.rs` behind
`EngineView` port; Claude Code uses `Guard::Settings` and never enters it):

```text
exec bwrap --ro-bind / / --dev /dev --proc /proc --die-with-parent --unshare-pid \
    <masks> --bind <ws> <ws> --bind <engine home> <engine home> \
    --setenv TMPDIR <engine home>/.spawn-tmp --chdir <ws> -- spawn run -- agy <args>
```

- **Host-subject rule**: agents inspecting host processes (`ops` self-heal) must not run in `--unshare-pid` views
  ([ar-5b-remote-agent-contract.md](./ar-5b-remote-agent-contract.md) §1.1; `ops` migration pending).
- **Flags & ordering**: always `--unshare-pid --die-with-parent`; never `--new-session`, `--unshare-net`, `--unshare-all`, `--as-pid-1`. Masks first, writable
  binds last.
- **Masks** (canonicalized per launch; missing/non-file skipped with stderr note):
  - *Directories (`--tmpfs`)*: `/run/keep`, `/run/keep-test`, `$XDG_RUNTIME_DIR`, `/tmp`, loop `TMPDIR`, Herdr config dir, `~/.claude`, `~/.gemini` (with `agy`
    home re-bound writable inside), `~/.config/{antigravity,gh,anthropic,spawn,cloudflare,observe3-private}`, `~/.codex`, `~/.hermes`, `~/.ssh`, `~/.gnupg`,
    `~/.aws`. Masks Herdr socket and `/tmp` to block escape via sibling panes.
  - *Regular files (ro-bound to empty `0444` file under hidden `$XDG_RUNTIME_DIR/spawn-engine-view-<uid>`)*: `spawn.env` / `*.env*` / `env.sh`,
    `~/.claude.json`, `~/.pgpass`, `~/.netrc`, `~/.git-credentials`.
  - *Overlap guard*: refuses workspace or engine home overlapping any mask (except `agy` home under `~/.gemini`).
- **Policy (`SPAWN_ENGINE_VIEW`)**: `required` (default; fails closed `engine_unavailable:` if `bwrap` fails), `container` (falls back to weaker `ContainerView`
  only on outer-container namespace block), `off` (explicit opt-out). Capabilities probe also runs inside this view.
- **Session binding & anti-collision**: since `~/.gemini/config/hooks.json` and Herdr socket are masked, `Bridge::bind_reported` falls back to scanning `<agy
  home>/brain/*` (max 64 newest non-symlink dirs) guarded by: (1) marker from this execution, (2) `created_at >= started_at - 5 s`, (3) exclusion of
  `preexisting_natives`, (4) global uniqueness per native session across store.

## 4. Experience

All experience derives from `spawn_events` via five `spawn_reader`-readable SQL views (`crates/spawn-postgres/sql/schema.sql`):

| View | Granularity | Key columns |
| --- | --- | --- |
| `spawn_decisions` | Judgement, loop command, or human intent | `at_ms`, `tier` (`rules`/`model`/`dispatcher`/`supervisor`/`human`/`liveness`), `session_id`, `agent_id`, `source` |
| `spawn_interventions` | Scorecard interventions ([design.md](design.md) §15) | `at_ms`, `kind` (`command`/`resume`/`pause`/`owner_task`/`cancel_reassign`), `mission_id`, `task_id`, `command_id` |
| `spawn_human_intents` | Deduplicated human intent (§0) | `at_ms`, `intent`, `principal`, `agent_id`, `session_id`, `commands`, `attempts`, `outcome`, `action` |
| `spawn_outcomes` | Task closing record | `at_ms`, `outcome` (`landed`/`accepted`/`cancelled`/`aborted`/`over_budget`), `task_id`, `mission_id`, `by` |
| `spawn_escalations` | Distinct dispatcher digest tag to supervisor | `at_ms`, `tag`, `command_id` |

Helper views `spawn_task_spans` and `spawn_mission_spans` support `GET /api/scorecard/fleet?window=24h|7d|30d|90d[&until=...]`
(`crates/spawn-cli/src/scorecard/fleet.rs`), returning ladder counts, `agent_hours`, `human_per_agent_hour`, `escalations`, `interventions`, `outcomes`,
`landed_per_day`, `judgements`, and per-mission `idle_hours` (`owner_work` missions excluded from idle flag).

## 5. Interface

| View | Purpose |
| --- | --- |
| Escalations | Supervisor `HUMAN:` / `needs_human` prompt + input box; pending & unresolved told escalations (`/api/attention`); uncounted `For the owner:` items |
| Always-on agents | Supervisor + approved residents: liveness, state, uptime, active task |
| Health strip | Always-on liveness, disk/memory/gate-room resources, judgements, 24 h ladder & human/agent-hour |
| Scorecard (`FleetDecisions.tsx`) | `24h`/`7d`/`30d`/`90d` interventions/agent-hour, ladder, judgements (`GET /api/scorecard/fleet`, `GET /api/interventions`) |
| Fleet board | Grouped workers (on-task escalated-first, idle, ended) |
| Agent detail | Input box, armed-only live terminal keys, Jev panel, commands + message tracking, timelines |
| Missions | Open/idle/closed missions, nested objective retries, grading badges, pending resident approvals |
| Grading & Episodes (`#/grading`) | 3-tier grading presets (`GET /api/grading`) + control-stream episode replay & SQL parity (`GET /api/episodes`) |
| Features (`#/features`) | Capability graph (`GET /api/features`) + code dependency truth/purity (`GET /api/features/truth`) |
| RSI | Objective missions, backlog status, gate verdicts/logs, metrics, resident terminal |

- **Route contract**: canonical table `ROUTES` in `crates/spawn-cli/src/serve.rs` (34 GET + 9 POST, pinned by `routes_match_docs_api_md` & `spawn_ipc_v1.rs`)
  plus 2 out-of-table read-only `GET|HEAD` routes (`/api/features/truth`, `/api/episodes`) and 14 `ALIASES` (returning `Link: <canonical>;
  rel="successor-version"`). Full reference in [docs/api.md](./api.md). PWA assets built from `web/src/pwa/` into `SPAWN_WEB_DIR` (`spawn-node-edge.service`).
- **Write endpoints (`spawn_human` login)**: `POST /api/sessions/<id>/{input,key,restart,reassign}`, `POST /api/missions/<id>/resume`, `POST
  /api/master/message`, `POST /api/approvals/<session_id>/act` (plus 2 feature-map scan/associate POSTs). Guards: read-auth, `POST` only (405), `Origin`/`Host`
  or owner UID when tokenless, `Content-Type: application/json` (415), body `<= 16 KiB` (413), text `<= 8 KiB` non-blank (400), strict idempotency replay check
  (409 on payload mismatch; `{"probe": true}` supported). Terminal keys only fire when pane is explicitly armed (`web/src/keys.ts`).
- **Real-time & dashboard endpoints**:
  - `GET /api/stream`: SSE over `LISTEN spawn_events` + 1 s poll; 64 global slots (`SSE_SLOTS`), 16/non-loopback peer (`STREAMS_PER_PEER`);
    `Last-Event-ID`/`?after=` replays `<= 500` events else `event: resync` (`behind`/`cursor_ahead`/`stream_reset`/`slow_consumer`); `:` probe every 500 ms, `:
    keepalive` every 15 s, 256-frame channel, 10 s write timeout.
  - `POST /api/master/message`: `{text, mode: auto|queue|steer|restart, key}` via `spawn_human_master_message` (auto-wakes stopped supervisor; `<= 240 B` key;
    checks derived `:stop/:steer/:wake` collisions).
  - `GET /api/approvals` & `POST /api/approvals/<session_id>/act`: detects dialog prompts on last 30 pane lines (`id = <session>:<FNV-1a>`), `attention`,
    `mission_halted`; `allow`/`allow_always`/`deny` re-verify `approval_id` (409 if stale); `keys` (1–8 keys) / `text` act directly.
  - `GET /api/context/digest`: compact fleet summary + `< 4000 B` masked Markdown `digest_text` + `warnings`.
  - **Caching**: weak `ETag` (`304`), `Cache-Control: max-age=1` shared answer coalescing (`serve/answers.rs`), list truncation with full texts on
    `/api/tasks/<n>` and `/api/objectives/<m>/<n>`.

## 6. Invariants

**Storage and compute are separate.** PostgreSQL is the sole source of truth; every process is stateless compute rebuildable from the log.

| Edge | Rule |
| --- | --- |
| Live UI terminal (Herdr) | Compute peek; stored copy is observation `screen_tail` |
| Native transcripts (`~/.claude` / `.transcripts`) | Cache; log-rebuilt handoff is authoritative recovery (§3.1) |
| Attention supervisor quote / `For the owner:` | Compute peek at `session.native_started` transcript; falls back to observation `screen_tail` |
| Git / D6 CAS | Artifact storage referenced from `spawn_events` |

- `EventKind` stays closed; observation fields are additive.
- Facts > rules > Jev; observation never acts; Jev alone triggers only bounded nudges.
- **Least-privilege DB roles**: worker panes hold no DB login; supervisor uses `spawn_supervisor_<db>`; `spawn serve` uses `spawn_reader_<db>` and
  `spawn_human_<db>` (`spawn_login_role` / `spawn_principal`). Passwords derived via 600,000-round PBKDF2-HMAC-SHA256 of owner password + per-role salt
  (`spawn_postgres::role_url`).
- **No model keys in Spawn**: DeepSeek/Typesafe keys stay in relay/Keep `LoadCredential`; Claude gateway token stays in `~/.claude/settings.json`.
- **Audited core safety**: `dependency_guard.rs` enforces `#![forbid(unsafe_code)]`, `#![warn(missing_docs)]`, zero non-test `unsafe` across `spawn-core`,
  `spawn-postgres`, `spawn-cas`, `spawn-kdf`, `spawn-codegraph`, `spawn-jev`, plus `std::net` ratchet.
- **D6-only workspace backend**: pure-Rust `D6Workspace` (`d6`, zero per-agent `git` subprocesses); legacy backends (`git`, `auto`, `cow`, `overlay`,
  `d6-shadow`) fail closed at startup ([d6-cas-v1.md](./d6-cas-v1.md), [upgrading.md](./upgrading.md)).
- Every landing passes the black-box gate, host-side commit, CAS baseline advance, and halt rules (§10).

## 7. The closed loop

```text
 worker acts ──► observe (rules → Jev) ──► dispatch (rules → Jev nudge → supervisor → human)
      ▲                                              │
      └──────────── command ◄────────────────────────┘
```

Supervisor is kept alive by recovery/liveness, receives coalesced digests, and submits worker commands; humans intervene via UI/CLI (`human`), every decision
recorded with evidence and subsequent outcome.

### 7.1 The end-to-end check

`scripts/e2e.sh` (gate scenario `rsi/scenarios/check-e2e.sh`, ~20 s) runs scripted engine + stub Jev against real PG, git, and `spawn-hc`, asserting:
1. Liveness starts supervisor.
2. Rules decide `WORKING` on open tool; Jev decides idle prompt → supervisor digest.
3. Guarded nudge restarts stalled worker once.
4. `HUMAN:` reaches attention queue despite Jev confidence; human command resolves it.
5. Jev outage escalates stalled worker via rules alone (no nudge).
6. Mission lifecycle: resident approval, serial delivery/reject/accept, scratch mission, ephemeral repo worker stop, fresh source head.
7. Landing: gate accept + merge, gate reject send-back, out-of-band push halt + human resume, objective auto-land & non-reassignment.
8. Human worker message digested to supervisor; killed resident resumes; supervisor-stopped stays down.
9. Supervisor survives engine kill, `spawn-hc` kill (native resume), and `spawn loop` restart.

## 8. Known limit: one uid

All engines share the owner's UID. Database boundaries hold (worker panes have no DB login), and Bridge reads transcripts/exit files with `O_NOFOLLOW`,
regular-file checks, and size caps. However, unsandboxed agents can inspect `/proc` or reach same-UID sockets; per-agent isolation requires per-agent UIDs or
sandboxes (the gate uses `bwrap`, [rsi.md](rsi.md) §4; `agy` uses `BwrapView`, §3.9).

## 9. Not built

- **Outcome labels & corpus replay**: per-task episode replay + SQL parity (`spawn mission episodes`, `GET /api/episodes`) exist, but downstream labelling of
  Observer judgements and black-box playbook replay over exported corpora are unbuilt.
- **RSI objectives over corpus**: rules coverage, Jev filtering, and playbook reach replay gates are unbuilt.
- **Additional dispatcher rules**: auto-stopping COMPLETED one-shot tasks (currently escalates); live-prompt transient API retry notification threshold.
- **Long-period drift analytics**: Scorecard covers `24h`/`7d`/`30d`/`90d`, but window-over-window drift and alert/incident correlation beyond fixed presets
  remain unbuilt.
- **Versioned backlog/scenarios/gate with source** ([storage.md](storage.md)).
- **Recorded Review synchronization point** (§1.1): no review-verdict record type; `spawn task accept` and gate-mode integrator do not enforce a recorded
  review.

## 10. One log, one landing path

RSI is an objective mission whose tasks the gate accepts; all missions, tasks, residents, and landings live in `spawn_events` and project into `mission_*`.

### 10.1 The control stream

- **Stream**: `session_control` / `agent_control` / source `control`; event `control.recorded` with `{type, ...}` (74 typed `ControlRecord` variants +
  `GradingRecord` in `crates/spawn-core/src/control/`, zero new `EventKind` variants).
- **Key record groups**:
  - Missions: `mission.{added,configured,closed,halted,resumed,paused,unpaused}` (`mission.paused` stops deliveries & workers with `pause-<m>-<ev>-<exec>`,
    counts `paused_hours`, unpause resumes stopped workers).
  - Sources & pushes: `source.{moved,held,released,hold_expired,push_requested,push_refused,push_no_verdict,main_red,main_probe,main_green}`.
  - Tasks: `task.{assigned,delivered,report_unfinished,reported,reviewed,cancelled,gated,held,landed,aborted,over_budget,restarted,stolen,fork_failed}`.
  - Residents & host: `resident.{proposed,approved,retired}`, `legacy.imported`, `host.{disk,judge}`, `alert.{fired,cleared,judged}`.
- **Writers & projection**: only checked SQL functions (`spawn_control_record`, `spawn_host_record`, `spawn_alert_record`; owner-only for integrator/host/alert
  records) append; `spawn_control_apply` projects `mission_*` atomically in the same transaction; `spawn_control_refold()` rebuilds identically (`spawn mission
  episodes --verify-parity` verifies). Excluded from session/Bridge/Observer projections.
- **Verifiable chains & DAGs (`#535`)**: `spawn_core::coord::{chain, dag}` verifies causal `ChainBundle`s and wave plans (`spawn context
  export-chain|verify-chain|plan-waves|verify-dag|preflight`).

### 10.2 One gate

`scripts/rsi/gate.sh <repo> <base> <candidate> <scenarios> [<scenario>]` exports base & candidate and judges inside `bwrap` ([rsi.md](rsi.md) §4) using the
deployed controller (`~/.local/share/spawn-rsi/controllers/<name>` → `<name>-<commit>`, atomic switch via `deploy/controller.sh`, read-only pnpm deps at
`deps/<name>/<sha256>` / `SUPPLY_PA_DEPS`):

- **Static & integrity guards**: blocks edits to `<scenarios>/protected` (`rsi/`, `scripts/`, `deploy/`, `web/` except `web/src/` + `web/index.html`,
  `rust-toolchain*`, `.cargo/`), build-time code (`build.rs`, Cargo `build`), lint config changes, test count drops, or deleted base tests (except
  `<scenarios>/retired-tests`).
- **Execution**: runs `<scenarios>/build`, task scenario (must fail base exit 1, pass candidate), and all regression scenarios (`check-tests` first, incl.
  `leftover-{scratch,schema,public}` hygiene, `check-clippy`, `check-e2e`, `check-blackbox`, `check-web`, `check-features`, `check-model-relay`; skips ratchet,
  `# rsi: task-only`, `<digits>.sh`, and `<scenarios>/quarantined`).
- **Flake / validator-defect / red-main triage**:
  - Failing candidate check runs twice (pass on 2nd = `flakes`); 2 fails → run on base (pass = regression; fail = exit 6 `host_fault` or `main_red` if 2 base
    runs share `FAILED <test>:` lines).
  - Failing solved numbered regression re-runs on candidate then fresh isolated base server: base passes 2x → 2/2 or 2/3 fails = candidate rejection, 1/3 =
    `cannot_judge` (exit 6); base fails = `validator_defect` (exit 6 for tasks, noted for `SPAWN_GATE_OWNER_CANDIDATE=1`).
  - Last failing regression runs first (`.known-failure.<hash>`). Scenarios declaring `# reads: binary [<path>...]` reuse cached base results when binary SHA +
    declared paths match (`SPAWN_GATE_REUSE=0` disables).
- **Base cache**: keyed by base commit, scenario/gate blobs, tool versions, PG version, build hook, bind-dir fingerprints, and referenced `scripts/` files;
  pruned after 14 days idle.
- **Exit codes**: `0` verdict; `3` config/env error; `4` lost run / base disagreement; `5` `no_room` (`TMPDIR < SPAWN_GATE_MIN_FREE_GB` or
  `SPAWN_GATE_SLOT_WAIT_SECS` default 30 min); `6` `host_fault` / `cannot_judge` (incl. missing `# needs:` preflight). Tested by `scripts/rsi/test-gate.sh`.

### 10.3 Landing

- **Mission config** (`spawn mission configure`, owner-only): merges partial updates atomically (`spawn_mission_reconfigure`); clear only via
  `--no-{gate,budget,minutes,tool-calls,objectives,workers}`; refuses clearing gate while tasks are `landing`. Modes: `review` (supervisor accepts → gate) or
  `gate` (gate only).
- **Active-time budgets**: `--minutes` & `--tool-calls` measure active time (`integrate::active_ms`, gaps capped at `SPAWN_BUDGET_GAP_SECS` default 300 s,
  excluding screen refreshes/outages/wait gaps). Overruns stop worker, wait `SPAWN_KEPT_WAIT_SECS` (30 s) for final checkpoint push, and record
  `task.over_budget` (counts toward no halt; next task continues work, §10.4).
- **Integrator pass (`spawn integrate`)**:
  - **Step 0**: expire overdue holds (`source.hold_expired`) and apply pending owner pushes (`spawn mission push` → `source.push_requested`). Ungated pushes
    merge/CAS under landing lock → `source.moved` (or `source.push_refused`); `--gated` runs owner gate (`protected` emptied, `SPAWN_GATE_RED_UNSOLVED=1`,
    `SPAWN_GATE_OWNER_CANDIDATE=1`; 2 identical `no_verdict` reasons refuse request; `--urgent` preempts running task gate as `stale`/`discarded`; `--withdraw`
    cancels safely).
  - **Task judging** (longest-waiting ready task across missions, 1/mission/source at a time):
    1. Fetch `spawn/<agent>` (lagging push → `stale`).
    2. Build non-FF merge commit `C` (parents `main` + pushed head, `Spawn-{Task,Objective,Head}` trailers); conflicts merge `main` into idle workspace with
       markers and return `conflict`.
    3. Pre-gate host room probe: disk (`SPAWN_GATE_MIN_FREE_GB` 10), memory (`SPAWN_GATE_MIN_FREE_MEMORY_MB` 2048), PG parallel Gather check (skipped if
       `no-test-database`). Shortfall → `no_room` (5→40 min backoff, escalates after 2 h, no halt count).
    4. Run gate (`SPAWN_GATE_WALL_CLOCK_MINUTES` 120). If merge `C` rejects, judge head alone against `merge-base(head, main)`: head passes → `incompatible`
       (`revise`, not counted as rejection); head fails → `rejected`.
    5. Record `task.gated` before pushing. Checks `git ls-remote` on non-accepted verdicts: if `main` moved, record `stale` (uncounted). Host-fault
       classification (`check-tests` connection/PG crash errors, exit 4 `base_disagrees` alerting at 3 in a row, exit 6 `cannot_judge`/`gate`,
       `SilentRepeatTracker` capping 3 identical non-verdict errors) records `host_fault` with `SPAWN_GATE_HOST_FAULT_BACKOFF_SECS` (300 s doubling to 1 h,
       escalates at 2). Post-candidate host faults cap at `SPAWN_GATE_HOST_FAULT_CAP` (3/main → `aborted`); base-only and `main_red` never count toward cap or
       halt. Gate logs retained in `<root>/gate-logs/<judging>/<gate>/` (200 judgings / 2 GiB cap).
    6. **Red-main lifecycle (#373)**: verified `MainRed` records `source.main_red` into `(source, scenario)` ledger `mission_source_reds` (`host_fault` w/ 0
       backoff). Fresh candidate SHAs absent from `mission_source_red_probes.probed_candidates` bypass the hourly `SPAWN_GATE_MAIN_RED_PROBE_MS` wait and run
       under `SPAWN_GATE_RED_UNSOLVED=1` (excusing only main's shared failing tests so fixes can land); once `main` advances, `SPAWN_GATE_BASE_CHECK` verifies
       the scenario and emits `source.main_green` (scenario-scoped deletion + probe reap when last row clears).
    7. CAS push (`--force-with-lease`) to `main` under landing lock (respecting owner hold) → `task.landed`.
- **Owner hold** (`spawn mission hold|release --source <src>`): records `source.held` (`SPAWN_SOURCE_HOLD_SECS` default `10800` s, 1–86400) in
  `mission_source_holds`. Blocks task landings (`task.held`) without stopping gates/assignments; auto-expires via `source.hold_expired` + supervisor digest.
  Used by `deploy/hold.sh` & `deploy/deploy.sh`.
- **Closure rule (`spawn_task_may_continue`)**: done gated missions keep `delivered`/`reported`/`accepted`/`landing`; retired residents keep
  `accepted`/`landing`; dropped missions cancel all. Fold + writer emit explicit `task.cancelled` for every cancelled task.
- **Halt rules**: never halts on `gate_rejections` (objective yield instead) or `host_fault`. Halts on: (1) 3 consecutive `gate_aborts` (exit 3 backs off
  `SPAWN_GATE_ABORT_BACKOFF_SECS` `15,60,180`; auto-resumes up to `SPAWN_MISSION_AUTO_RESUME_MAX` `3`x w/ `600` s cooldown on `source.moved`/node recovery,
  `#559`), (2) scenario count below floor (reset on owner gated push/resume), (3) unexplained `main` move (`cause: main_moved`, cleared by `spawn mission
  moved`). Shared sources advance baselines together.

### 10.4 RSI as a mission

- **Live RSI config**: source `missions/spawn.git`, gate `rsi/scenarios`, accept `gate`, budget 45 min / 60 tool calls, resident `rsi`, backlog
  `rsi/backlog/*.json` (in controller).
- **Slot filling (`--workers N`, 1–16, default 1)**: assigns open unblocked (`after: [...]` within same mission, excluding `"owner_judged": true`) objectives
  fewest-yields → fewest-failures → lowest-id via `spawn_objective_assign` + grading catalog ([agent-grading.md](./agent-grading.md)). Resident takes 1 slot
  when free; extra slots spawn ephemeral `agent_worker_objective_<task>`.
- **Yield, solved-on-base, & continuation**:
  - `SPAWN_OBJECTIVE_ATTEMPTS` (3) work failures (`rejected`, `incompatible`, active-time abort; never `conflict`/`no_room`/`host_fault`/`stale`/`over_budget`)
    yields slot (`task.cancelled` `yielded`) to back of queue.
  - Scenario passing on base records `objective.solved` + cancels task cleanly without rejection/halt.
  - `task.over_budget` continues work on a new ephemeral task (`continues`, budget up to 2x); a 2nd consecutive overrun holds the objective (`over-budget-<ev>`
    digest) until `mission.configured`.
  - Ephemeral tasks fork from predecessor's last non-set-aside checkpoint + merge `main` (`task.fork_failed` gives up after `SPAWN_FORK_GIVE_UP_SECS` `300` s);
    briefs summarize last 3 unlanded tasks.
- **Objective kinds & remote/mirror backlogs (`#494`)**: `one_shot` closes on landing; `recurring` (`metric`, `target`, `dir`) stays open until gate verdict
  metric meets target. Source-relative backlogs read from mirror; `placement` supports `local` or `remote` (`spawn-node` v1); `spawn project up` provisions
  per-domain residents/missions and `spawn project plan` runs the `l3` frontier planner.
- **Gate concurrency, slots, warming, & draining**:
  - Default `--gates 1` (`SPAWN_INTEGRATE_GATES`; `> 1` requires `SPAWN_TEST_DATABASE_PER_GATE=1`; `no-test-database` missions run alongside).
  - CPU & host slots: `SPAWN_GATE_JOBS` respects `SPAWN_GATE_WORKER_CORES` (default 1/4 cores); `gate.sh` claims flock slots under
    `$HOME/.cache/spawn/gate-slots` capped by `host_jobs` file > `SPAWN_GATE_HOST_JOBS`.
  - **Base warm** (`SPAWN_INTEGRATE_WARM=0` disables): post-landing background `gate.sh --base-only` (`CARGO_BUILD_JOBS=1`, yields to waiting gates via demand
    lock, `setpriv --pdeathsig TERM`).
  - **Restart survival & drain**: when systemd user manager is present, each gate runs in its own unit and is adopted across integrator restarts. `SIGUSR1` /
    `spawn integrate --drain` records `integrator.draining`, stops new starts, exits `integrator.drained` when clear (or `integrator.drain_expired` after
    `SPAWN_INTEGRATE_DRAIN_SECS` `7200` s).
