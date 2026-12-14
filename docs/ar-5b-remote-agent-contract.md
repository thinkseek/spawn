# AR-5B: remote `JobKind::Agent` contract (stage 1) & live AR-5C / Phase 2A / Phase 3A status

Status: **live** on `main` (wire/eligibility contract frozen under AR-5B for owner decisions 3A/5A/2A; Go pinned to `thinkseek/spawn-node@94e5bc16+`). Stage 2 AR-5C (`#405`, `#408`), cross-host D6
CAS sync (`#399`), remote recovery (`#400`), Phase 2A context pack & git seal (`#495`), Phase 3A `placement=remote` & `spawn project up` (`#494`), terminal bridge/attach (`#487`, `#549`, `#558`), and
self-healing resilience (`#559`) have shipped.

## 1. Who runs what (3A, 5A)

| Role | Runs | Never |
| --- | --- | --- |
| Control plane (Vultr 1C/1G, `spawn-loop`, `spawn serve`, gateway) | ledger, PostgreSQL, grants, judging, UI | `cargo`, gates, agent sessions |
| `spawn-node v1`, Linux + namespace sandbox (N252 first) | gates, **unattended** agent sessions | database access or DB credentials (it is DB-blind) |
| `spawn-node v1` without the sandbox (Mac24) | **attended** agent sessions only (an operator watches); and, once built, the node's own self-heal agent (§1.1) | other unattended agents, gates |

Capability gate: `spawn_core::node_proto::agent::eligible(spec, engine, attendance)` and SQL `spawn_node_place` (parity-tested in `remote_agent.rs`) require:

1. `versions["spawn-hc"]` set (`94e5bc16+`, post-probe) → else `NoAgentSupport`.
2. `versions["agent-runtime"] = "2"` (AR-5C: `inputs.workspace`, jail, return bundle) → else `OldRuntime`.
3. `capacities_total["agent_<engine>"] > 0` → else `NoEngine`.
4. Unattended (`attended_on` null): `Isolation::Namespace` needs `versions["agent-jail"]` (tmpfs RW, `/` RO, `node.key` blocked) + label `sandbox:namespace` → else `Unisolated`.
5. Attended (`attended_on = <node>`): only on that node → else `AttendedElsewhere`.

Inside the jail, `/` is read-only; sessions write only to L0 tmpfs, `<job>/out`, and engine home (L1 data disk).

### 1.1 A node's self-heal agent runs on the host (owner decision 2026-12-10; not built)

A node's self-heal agent must see and stop runaway host processes, which a `--proc /proc --unshare-pid` jail hides. **Owner decision (2026-12-10):** self-heal is the sole unattended class allowed on
the host outside the jail, bounded by the `ops` charter (stop verified runaways only; never read credentials, deploy, delete data, or write DB).

**Not built:** `eligible`/`spawn_node_place` still require `sandbox:namespace` for all unattended runs, and `scripts/ops-patrol.sh` only reports `load_high`. Planned: operator self-heal label +
heartbeat-load wake.

## 2. `RemoteRequired`: no local fallback on a thin control plane

`SPAWN_GATE_REMOTE` (`integrate/remote.rs::Fallback`):

| Value | When no node gives a believable verdict |
| --- | --- |
| unset / `local` | the gate runs on this host (unchanged) |
| `node` | `Fallback::FallbackLocal`: judged here (`PrimaryOutcome::Local`) |
| `node-required` | `Fallback::RemoteRequired`: `PrimaryOutcome::Refused`. Nothing is judged here; the task records an abort with reason `remote_required` and is picked up again by a later pass |

`RemoteRequired` refuses every `Primary::judge` `Local` fallback (un-queued, queue-wait timeout, unreadable ledger, over limit, unbelieved verdict, DB-only rejection), invalid remote settings
(`Route::Refused`: bad/relative `SPAWN_NODE_ARTIFACTS`/`SPAWN_NODE_RESULTS`, missing `CARGO_HOME`/`HOME`, bad `SPAWN_GATE_REMOTE_BELIEVE_REJECT`), and M3b head re-judgings (`verdicts.rs`),
recording a `remote_required` abort.

Stage-2 local-gate paths under `node-required`: (1) red-main `SPAWN_GATE_BASE_CHECK` (`integrate.rs`), (2) owner landing gate (`owner.rs`), (3) post-landing `warm.rs` (`gate.sh --base-only`, disable
via `SPAWN_INTEGRATE_WARM=0`), (4) unknown `SPAWN_GATE_REMOTE` values.

## 3. Wire contract: Rust ⇄ Go `94e5bc16`

| Item | Rust (`spawn-core::node_proto`) | Go |
| --- | --- | --- |
| kind tag | `JobKind::Agent` → `"agent"` | `proto.JobKindAgent` |
| grant `inputs` | `GrantInputs::Agent(AgentInputs)`, an untagged union with `Gate(GateInputs)`; `Grant::validate` refuses any kind/inputs mismatch and an agent grant without inputs; `resume_native_session_id` is non-empty under `resume` and absent (not `""`) otherwise. Runtime 2 (decision D3): `workspace: {repo, base}` (a slug `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$` without `..`, and 40 hex) replaces `workspace_ref` and `snapshot_digest`, and excludes a non-empty `working_dir`; `terminal` is the job id (`build_grant` refuses an agent grant whose terminal is not its job). With a workspace, `Grant::validate` refuses both tiers charged, and a `oneshot` (unattended) grant that charges no tier or runs an engine outside `UNATTENDED_ENGINES` (`claude`, `codex`, `agy`; a model is a model-relay route on the engine, never an engine id) | `AgentGrantInputs` (`engine` required; terminal grammar; `prompt_mode ∈ {interactive, oneshot, resume}`; `Workspace{Repo,Base}`); `startRuntime2`, `tiers.Of` |
| grant `env` | `AGENT_GRANT_ENV` (11 names); no `*DATABASE_URL*`, `PGPASSWORD`, `PGPASSFILE`; `NODE_OWNED_ENV` refused | `AllowedAgentGrantEnv`, `CheckGrantEnvForKind` |
| grant `cost` | the ledger's chosen cost: `{"agent_<engine>": 1, "tmpfs_mb": N}` on L0, or `{"agent_<engine>": 1, "scratch_mb": N}` spilled to L1 (attended: `{"agent_<engine>": 1}`), ≤ 32 KiB; the gateway's `build_grant` maps `"agent"` to `JobKind::Agent` and validates it; `agent_grant` reads its own bytes back with `read_grant` | `Executor.reserve` routes by key: `tmpfs_mb` and `scratch_mb` to the tiers, the rest to the pools |
| events | `POST /node/v1/agent-events`, `NodeAgentEventsPush` (≤ 200 entries, ≤ 256 KiB, `agent.observed` only) | `proto.AgentEventsPush` |
| usage | an `agent.observed` entry with `event_kind: "model_usage"`, metadata exactly `{message_id, model, input_tokens, output_tokens, cache_write_tokens, cache_read_tokens}` and `observed_at_ms`; `agent_events::ledger_payload` (gateway and IPC alike) adds one `model.usage` entry keyed as its entry (≤ 256 bytes), which the ledger records under source `usage` (the entries under `observer`), so neither key space shadows the other; its `message_id` and `model` are bounded as a key is, as sent (1 to 256 bytes, no control character; the ledger keys the cost fold by `remote:<job>:<message_id>`, ≤ 328 bytes), then redacted in the usage entry: its `message_id`, and the entry's key (the Go emitter's embeds the message id) for the entry and its usage alike, are kept by `redact::safe_key` (one holding a credential becomes `[redacted]:sha256:<32 hex>` of itself, one that reads as a generated key, starting `[redacted]:` or `literal:`, becomes `literal:sha256:<32 hex>` of itself, any other stays as sent: the same call one key, two calls two, and a plain key never aliases a credential's), a `model` redaction lengthened past 256 bytes becomes `[redacted]`; the entry itself is redacted as any; a malformed entry refuses the push | emitted from the transcript, key `n:<boot8>:<term>:usage:<message_id>:<hex12>` |
| result | `ResultMeta.agent_return: {base, head, bundle_bytes, bundle_sha256, report}` (`deny_unknown_fields`; bundle ≤ 64 MiB, 0 exactly when `head == base`, then the empty SHA-256; report ≤ 64 KiB); the body is the line, the log, the bundle; `wrapper_error: "agent_drained"` (`AGENT_DRAINED`); `AgentHandoff::of_line` reads `agent_handoff`, without `workspace_snapshot_digest` | `result.Meta.AgentReturn`, `AgentHandoff`, `WrapAgentDrained`, `WrapScratchBudgetExceeded` |
| heartbeat | `Beat`: `scratch_budget_mb {free,total}`, `load1_milli`, `unready_reasons` (≤ 8 names `^[a-z][a-z0-9_]{0,31}$`, sorted, distinct, only on a `draining` beat), `mem_total_bytes`/`mem_avail_bytes`/`ephemeral_ram_budget_bytes` (all or none, budget ≤ avail ≤ total), `disks` (≤ 8 `{mount_point, fs_type, role: root\|data\|memory\|other, read_only?, total_bytes, avail_bytes, used_pct}`), `root_disk_misuse`; `scratch_budget_mb.total` ≤ 2^43 − 1 MiB (`MAX_SCRATCH_BUDGET_MB`); no `mem_available_mb`; the ledger's `spawn_node_beat_valid` checks the same | `proto.Heartbeat`, `proto/health.go` (O55 #4) |
| IPC fixture | `testdata/spawn-ipc-v1/MANIFEST.sha256` already byte-equal (route `/ipc/v1/node/agent-events`) | same file |

**Byte fixtures & unknown kinds.** `remote_agent.rs` and Go golden tests pin `AGENT_GRANT_V2`, `GO_RESULT_META_AGENT`, and `GO_BEAT_TIERS`. Nodes `< 94e5bc16` refuse `agent` grants in `VerifyGrant`
(blocked by §1 rule 1; expiry requeues); Rust `agent::read_grant` refuses unknown kinds (including `gate_shadow`).

## 4. Return path, placement, disk budget, credentials

- **DB-blind & OAuth.** Nodes receive no DB URL or credentials (`AGENT_GRANT_ENV` refuses e.g. `ANTHROPIC_API_KEY`); each node runs its own engine login under its own `HOME`.
- **Execution & cost.** `inputs.terminal = job_id` (enforced by `spawn_remote_job_enqueue`). `spawn_node_gw_agent_events` matches `holders`, records `execution_id = exec_<job_id>`, keys usage as
  `remote:<job_id>:<message_id>` (attributed via `spawn_cost_record`), feeds `task_activity` via `spawn_events_remote_execution` (excluded from Observer facts), bounds stored result to 512 KiB jsonb
  (`spawn_remote_jobs_result_check`), and drops/counts unknown-terminal usage (`usage_dropped`).
- **Returns.** Result body = metadata line + log (`<= 32 MiB`) + `git bundle` of `base..head` (`<= 64 MiB`, `agent_return`; streamed to `bundle.part`, verified, renamed before `meta.json`).
  `spawn_node_gw_result` rejects `agent_return` on non-agent jobs and stamps completion epoch. `remote_agent_jobs_completed` lists unjudged jobs (protected from GC via `active_remote_job_refs` /
  `spawn_gc_sweep`) until judging moves the epoch and lands through the ordinary node gate; nodes never push refs.
- **Admission (`spawn_remote_job_enqueue` / `spawn_remote_agent_job_problem`).** Rejects malformed job IDs, `terminal != job_id`, missing `workspace` or non-empty `working_dir`, bad `prompt_mode` /
  `resume_native_session_id`, timeouts `>= 2^53`, non-allowlisted env/inputs, invalid `spec.requires` / `spec.artifact_urls`, grant `> 32 KiB`, non-positive/`>= 2^53` costs, dual-tier charges,
  unattended/oneshot mismatch, unattended engines outside `claude`/`codex` or uncharged, and attended L0 charges.
- **Placement.** Grants only when `spawn_node_ready` (not draining, no `unready_reasons`). Candidate scan (32 rows) filters `spawn_node_admits` first. `spawn_node_place` prefers L0 (`tmpfs_mb`),
  spills positive L0 to L1 (`scratch_mb`) if needed (ranks: L0 > warm base > headroom > L0 free; 10 s holdback for strictly better ready nodes). Watchdog `tmpfs_budget_exceeded` spills to `scratch_mb`
  with +1 attempt, unstruck (`scratch_budget_exceeded` is struck). Readiness changes log `node.ready` / `node.unready`.
- **23 GiB Vultr spool (`results::Spool`).** Capped at 4 GiB under exclusive `<results>/.spool.lock` `flock` (1 upload per result dir; removes prior orphan parts; drops parts on exit; past cap ->
  `503 busy`). Preflight `spawn_node_gw_result_preflight` (`acked`/`accept`/`conflict`/`fenced`) answers acked/fenced without spool space; NUL in line -> `400`; conflict still validates body (`400` on
  mismatch) before `409`; integrator deletes `<results>/<job>.<epoch>/` after judging. Concurrency is bounded by engine pools + L0/L1 budgets (D2).

## 5. Seam map (where Wave 2 cuts)

```text
spawn-core::node_proto::agent   eligible · agent_grant · usage_of · read_grant   (pure, shared)
        ▲                              ▲                        ▲
integrate/remote.rs           spawn-node-gateway            serve.rs (/api/cost)
  Fallback, Primary             build_grant("agent")          reads model.usage only
  RemoteJobKind::Agent          agent-events → ledger
integrate.rs: the 4 local paths of section 2      bridge.rs: untouched (no remote transcript)
```

`crates/spawn-cli/src/remote_agent.rs` holds the control-plane CLI (`spawn remote-agent enqueue|status|recover`) and contract tests; `crates/spawn-cli/src/deliver/` and `crates/spawn-cli/src/integrate/` dispatch `placement=remote` tasks (`spawn task remote`) and collect remote agent completions.

## 6. Stage 2 (AR-5C) & follow-on live delivery

Landed on `main`:

1. `schema.sql` & gateway (`#405`, AR-5C PR-2): `kind = 'agent'` and `attended_on` in `spawn_remote_jobs`, `spawn_node_gw_beat` placement (`spawn_node_beat_valid`, `spawn_node_fits`, `spawn_node_avail`, `spawn_node_ready`, `spawn_node_place`), fault-time spill, execution-tied `agent-events` + `model.usage` cost fold, `spawn_task_delivered_remote`, and `"agent" -> JobKind::Agent` in `build_grant`.
2. Thin control plane & recovery (`#399`, `#400`, `#408`): cross-host D6 CAS incremental sync, `spawn remote-agent enqueue|status|recover`, `spawn task remote`, agent collection, and closed `RemoteRequired` paths (`TaskDeliveredRecord` and episode views handle `remote_job` without `command_id`).
3. Context packs & remote placement (`#494`, `#495`): Phase 2A remote context pack wire, git-backed seal, portable resident memory, `Placement { Local, Remote }` dispatch from first delivery, and `spawn project up --placement local|remote`.
4. Terminal bridge & native attach (`#487`, `#549`, `#558`): persistent `/node/v1/terminal-bridge` WebSocket + loopback admin relay exposing `<node>/<local>` snapshots, RPC, queue operations, interactive external terminals, and ttyd-style interactive WebSocket attach (`mode=observe|interactive`, with `spawn_managed_only` enforcing read-only observe fail-closed).
5. Self-healing resilience (`#559`): graceful `agent_drained` fault refunds the attempt (`drain_refunds` cap 6/job) without excluding the node; `spawn_node_auto_undegrade` clears degraded nodes on build/spec update or after `SPAWN_NODE_DEGRADED_COOLDOWN_SECS` (`900` s); over-cap remote briefs (`> 6144` B) externalize verbatim as `.spawn/context/brief.md` inside the ContextPack so the grant JSON stays `<= 32 KiB`; `spawn task restart` redispatches dead-lettered remote jobs; stale `remote_agent_dead_letter` alerts auto-reconcile on cancel/land/supersede.
