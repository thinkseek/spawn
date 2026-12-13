# AR-5B: remote `JobKind::Agent` contract (stage 1) & live AR-5C / Phase 2A / Phase 3A status

Status: **live** on `main` (wire & eligibility contract frozen under AR-5B for owner decisions 3A, 5A and 2A; Stage 2 AR-5C + Phase 2A/3A remote dispatch, terminal bridge & self-healing recovery have shipped). Go side pinned to
`thinkseek/spawn-node@94e5bc16` and newer. Stage 1 landed the wire types, the
placement and capability rules, and the contract tests; AR-5C PR-2 (`#405`),
AR-5C PR-3 (`#408`), cross-host D6 CAS incremental sync (`#399`), remote-agent
recovery (`#400`), Phase 2A remote context pack wire & git-backed seal (`#495`),
Phase 3A `placement=remote` dispatch & `spawn project up` (`#494`), the
persistent node terminal bridge + native interactive attach (`#487`, `#549`, `#558`),
and self-healing drain/brief/recovery fixes (`#559`) have landed on `main`.

## 1. Who runs what (3A, 5A)

| Role | Runs | Never |
| --- | --- | --- |
| Control plane (Vultr 1C/1G, `spawn-loop`, `spawn serve`, gateway) | ledger, PostgreSQL, grants, judging, UI | `cargo`, gates, agent sessions |
| `spawn-node v1`, Linux + namespace sandbox (N252 first) | gates, **unattended** agent sessions | database access or DB credentials (it is DB-blind) |
| `spawn-node v1` without the sandbox (Mac24) | **attended** agent sessions only (an operator watches); and, once built, the node's own self-heal agent (§1.1) | other unattended agents, gates |

The capability gate is `spawn_core::node_proto::agent::eligible(spec,
engine, attendance)`; the ledger's `spawn_node_place` makes the same choice
when it grants (a table-driven test in `remote_agent.rs` holds the two to
one answer). It reads only the spec the node posts:

1. `versions["spawn-hc"]` is set. Only `94e5bc16` and later write it, and
   only after the `spawn-hc` probe passes. Otherwise: `NoAgentSupport`.
2. `versions["agent-runtime"] = "2"` (AR-5C): the node reads
   `inputs.workspace`, runs the session in the jail where it has one, and
   returns the work. Otherwise: `OldRuntime`.
3. `capacities_total["agent_<engine>"] > 0`. The Go node zeroes it when the
   engine probe fails. Otherwise: `NoEngine`.
4. Unattended runs (`attended_on` null): `Isolation::Namespace` needs
   **both** `versions["agent-jail"]` (written only on Linux, once the jail
   probe passed: a tmpfs write works, `/` is read-only, `node.key` cannot
   be read) **and** the operator label `sandbox:namespace` (a
   `direct-unsafe` node is never labelled). It no longer reads
   `gate_sandbox`: an operator may stop gates and keep agents. Otherwise:
   `Unisolated`.
5. Attended runs (`attended_on = <node>`): only on that node, whose
   operator watches. Otherwise: `AttendedElsewhere`.

Inside the jail `/` is read-only; the session writes only its own tmpfs
(L0), `<job>/out` and its engine's home (both on a data disk, L1).

### 1.1 A node's self-heal agent runs on the host (owner decision 2026-12-10; not built)

The sandbox is for an agent that does a mission's work. A node's own
self-heal agent has the host for its subject: its work is to find what
overloads the node and to stop what is runaway, and in the jail it can do
neither. `--proc /proc --unshare-pid` gives a jailed engine a `/proc` of
its own. On 2026-12-10 the loop host's `ops` resident, started on `agy`
and so inside the engine view (fleet-architecture.md §3.9), saw 3
processes where the host had 96, eight of them test engines that each
held a core for 23 hours.

**Decision (owner, 2026-12-10):** the self-heal agent is not started in
the sandbox. It runs on the host. It is the one class of agent session
allowed outside the jail unattended, and it keeps the `ops` charter's
bounds: it stops only what is verified runaway, and it never reads
credentials, deploys, deletes data or writes the database.

**Not built.** Nothing starts such a session today. `eligible` and
`spawn_node_place` still refuse every unattended run on a node without
`sandbox:namespace`, and the loop host's `ops` resident still starts on
`agy`, in the view. Until it is built an overload is seen and reported
(`load_high`, `scripts/ops-patrol.sh`) and not ended by an agent. A plan,
not a contract: the node starts the session outside the jail when its
operator labels it for self-heal (a node without the label starts none);
the ledger's eligibility admits that one run without
`Isolation::Namespace`; the node's load, on its heartbeats, wakes that
node's agent.

## 2. `RemoteRequired`: no local fallback on a thin control plane

`SPAWN_GATE_REMOTE`, in `integrate/remote.rs` (`Fallback`):

| Value | When no node gives a believable verdict |
| --- | --- |
| unset / `local` | the gate runs on this host (unchanged) |
| `node` | `Fallback::FallbackLocal`: judged here (`PrimaryOutcome::Local`) |
| `node-required` | `Fallback::RemoteRequired`: `PrimaryOutcome::Refused`. Nothing is judged here; the task records an abort with reason `remote_required` and is picked up again by a later pass |

`RemoteRequired` covers every `Local` outcome of `Primary::judge`: not
queued, no lease within the queue wait, ledger unreadable, past the limit,
no believable verdict, and a rejection that names only test-database
errors. Two more are refused the same way (`remote::Route`):

- **A setting refused.** `node-required` with `SPAWN_NODE_ARTIFACTS` or
  `SPAWN_NODE_RESULTS` missing or relative, no `CARGO_HOME`/`HOME`, or
  `SPAWN_GATE_REMOTE_BELIEVE_REJECT` neither `1` nor `0`, is
  `Route::Refused`. Nothing is queued and nothing is judged here: every
  judging records the `remote_required` abort, naming the setting. (`node`
  with the same settings still judges here.)
- **The head's re-judging.** Under M3b (`SPAWN_GATE_REMOTE_BELIEVE_REJECT=1`)
  a believed rejection of a real merge would judge the head alone again
  (`verdicts.rs::rejection`). Under `node-required` that run is refused too.
  The judging records the `remote_required` abort, naming the head and its
  base. It is not queued for a node until stage 2.

Four paths still run a gate on this host under `node-required`. All of
them are stage 2:

1. a red-main base check (`SPAWN_GATE_BASE_CHECK`, `integrate.rs`);
2. an owner's landing gate (`owner.rs`);
3. the base warm after a landing (`warm.rs`, `gate.sh --base-only`), unless
   `SPAWN_INTEGRATE_WARM=0`;
4. a `SPAWN_GATE_REMOTE` value that is not known (nothing tells it from a
   typo of `local`), and so a non-remote integrator.

A thin plane must not start until those are closed, or until it runs with
`SPAWN_INTEGRATE_WARM=0` and takes no owner landing or red main.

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

**Byte fixtures.** `remote_agent.rs` pins `AGENT_GRANT_V2` (the grant
`build_grant` writes; the gateway's own test pins the same bytes),
`GO_RESULT_META_AGENT` (with its log and bundle) and `GO_BEAT_TIERS`. The
Go side pins the same bytes in its golden tests.

**Unknown kinds.** A node older than `94e5bc16` refuses an `agent` grant in
`VerifyGrant` (`grant: kind "agent"`). It logs the refusal, never takes the
lease and posts no result. The grant lapses at `expires_ms`, and the sweep
fences the lease and requeues the job. Rule 1 of section 1 keeps such nodes
from ever being granted one. The Rust reader (`agent::read_grant`) refuses
any kind it does not know (`gate_shadow`, which only the ledger names, or
anything newer). Contract tests pin the exact grant bytes, and the N252
harness checks that `94e5bc16` accepts them and its parent refuses them.

## 4. Return path, placement, disk budget, credentials

- **DB-blind.** A node never receives a database URL; sections 1 and 3
  enforce this. Everything flows through the signed gateway.
- **Execution and cost.** The control plane names the terminal after the
  job (`inputs.terminal = job_id`; `spawn_remote_job_enqueue` refuses an
  agent job otherwise). `spawn_node_gw_agent_events` finds the `agent` job
  of that id this node holds or ever held (`holders`, every node a lease
  of the job was granted to, kept through a fence and a W3 requeue) and
  records the terminal's events, and the payload's `usage`, with
  `execution_id = exec_<job_id>` (an execution id, so typed readers such
  as `read_global` parse it; the grant's `SPAWN_EXECUTION_ID` env is
  unchanged). Each usage entry's `message_id` is stored as
  `remote:<job_id>:<message_id>`, so two remote jobs and a local session
  that report the same message id are three cost rows.
  `spawn_cost_record` gives a message of such an execution the job's
  `task_id` first. A task delivered to a remote job is busy by that job's
  usage and `agent.observed` entries (`task_activity`, read by
  `task_stalled`, through the index `spawn_events_remote_execution`,
  which `PostgresStore::migrate` builds concurrently after the schema's
  transaction, as it does `spawn_events_node`), and remote usage is
  never a session fact for the Observer. The stored result is bounded at
  512 KiB of jsonb text (`spawn_remote_jobs_result_check`), which holds
  any 256 KiB metadata line as jsonb writes it back. Usage of a terminal that is no
  job's is dropped and counted (`usage_dropped`); the node's answer is
  unchanged, the gateway logs the new members.
- **Returns.** Events go through `agent-events`. The result body is the
  metadata line, the log (≤ 32 MiB), then the agent's commits as a
  `git bundle` of `base..head` (≤ 64 MiB, `agent_return`). The gateway
  streams the bundle to `bundle.part`, checks its length and SHA-256, and
  renames it to `bundle` before `meta.json`, which stays the commit point.
  `spawn_node_gw_result` refuses an `agent_return` on any non-agent job.
  The integrator lists the uncollected ones with
  `PostgresStore::remote_agent_jobs_completed` (still at the epoch their
  result was stored at; any judging, a valid run or a fault, kept or not,
  moves the epoch, so a judged job is never listed again; until then host
  disk GC counts it in use, `active_remote_job_refs`, and the row sweep
  `spawn_gc_sweep` neither counts nor deletes its row; the stored result
  always names the epoch it completed at, stamped by
  `spawn_node_gw_result` when the result omits it), fetches the bundle into the task's branch and
  lands it through the ordinary node gate. No ref is ever pushed from a
  node.
- **Admission.** `spawn_remote_job_enqueue` refuses an agent job that
  agent runtime 2 or the gateway's grant would refuse
  (`spawn_remote_agent_job_problem`), so a queued job is never one the
  gateway cannot grant: an id that is not an execution id's body (a
  `.`), its terminal not its job (the very string), no workspace or a
  `working_dir`, an unknown `prompt_mode`, a `resume_native_session_id`
  missing or empty under `resume` or present outside it, an optional
  input of the wrong type, a timeout past 2^53, an env name outside
  `AGENT_GRANT_ENV`, an input that is not one of an agent's (a gate's
  `repo`, `candidate`, ...: a grant's inputs are read by its kind), a
  `spec.requires` or `spec.artifact_urls` the
  gateway's `JobSpec` would not read (holds not strings; an unknown role,
  a digest not `sha256:`, a size not an integer below 2^53, a URL neither a gateway
  path as `check_target` takes it nor `https://`), a grant over 32 KiB
  (bounded from above, those two included), no slot of its engine's pool,
  an engine, `workspace.repo` or `workspace.base` that is not a JSON
  string, any charge in `cost` (a tier's or any other pool's) not a
  positive integer below 2^53 (jsonb stores a number as its numeric, so
  a whole exponent such as `1e3` is `1000` and taken; `1e-1`, `1.5e0`,
  `1e16` are not), both tiers, unattended (no `attended_on`) without
  `oneshot` or the reverse, an unattended engine outside `claude` and
  `codex` or charging no tier, an attended one charging L0.
- **Placement.** A beat grants only while the node is ready
  (`spawn_node_ready`: not draining, no `unready_reasons`). Its candidate
  scan (32 rows) takes only jobs the node may run at all
  (`spawn_node_admits`, decision 5A) before the limit, so jobs pinned to
  another node never starve the ones behind them.
  `spawn_node_place` gives each queued job the cost to grant and a rank:
  L0 (`tmpfs_mb`) when it fits the beat's free RAM tier, else spilled to
  L1 (`scratch_mb`, the same size) when that fits, else nothing. Only a
  positive L0 charge with no L1 key spills, here and in W3, so a zero
  `tmpfs_mb` never replaces a job's `scratch_mb`. Ranks
  prefer L0, a warm base, the most slot or CPU headroom, the most L0 left.
  A job younger than 10 s is left to a fresh, ready node of the cell that
  ranks strictly better. A spill at placement is not stored. A job the
  node's watchdog stopped for its RAM tier (`tmpfs_budget_exceeded`) is
  queued again spilled: `spawn_remote_job_fault` rewrites its `tmpfs_mb`
  to `scratch_mb`, gives it one more attempt, does not exclude the node and
  clears the completion fields (a queued row). The integrator's collector
  keeps the kill's name as the fault's evidence, unstruck
  (`scratch_budget_exceeded`, the data mount's, is struck).
  A change of readiness is recorded once, as `node.ready` or
  `node.unready`.
- **23 GiB Vultr disk.** The gateway's results spool holds at most 4 GiB:
  each upload reserves its whole result (metadata line, log, bundle) under
  the cap until it ends (`results::Spool`), so uploads at once never pass
  it together, and a retry of a stored result is credited what it holds.
  One upload per result directory at a time. An upload that writes a
  result first removes what an earlier upload left there without its
  `meta.json` (parts, `log`, `bundle`; an unlink that fails fails the
  reservation) and counts every file of the result, parts and renamed
  files alike, as its reservation until it ends, so a rename or the ledger
  call never counts a byte twice; a retry of a stored result removes and
  counts only the three parts. The parts are removed when the upload ends
  however it ends (the reservation's drop); every other file, any other
  `.part` included, counts toward the cap as disk. The gateway sweeps the three when it
  opens the spool. A retry whose metadata differs from
  the stored result is still checked in full (a corrupt body is
  `bad_request`) before it is answered as a conflict. A retry of the very
  result stored (its answer lost) is acknowledged by the ledger even after
  the result was judged valid or kept, which moves the epoch; the gateway
  asks first, under the result's claim (`spawn_node_gw_result_preflight`:
  acked, accept, conflict or fenced), and answers an acked or a fenced
  result without spool room or a write, so a full spool never refuses it
  and a reclaimed result is never written back (a W3 spill's old epoch is
  fenced, as is the epoch a judging moved a row to: a completed row is
  found at the epoch its result is stamped with). A line holding a NUL is
  `400` before a byte is stored. The spool's root is one gateway's: `Spool::open` takes
  `<results>/.spool.lock` (an exclusive `flock`, held for the gateway's
  life) before it sweeps a part, so a second gateway over the same
  directory, on any port, with or without the admin bridge, fails to
  start and touches nothing. An entry that
  vanishes while the spool is scanned (a rename, a reclaim) counts as
  nothing rather than failing the upload.
  Past it a result is answered `503 busy` and the node sends it again.
  The integrator deletes `<results>/<job>.<epoch>/` once it judged the
  result. Concurrent agents are bounded by the engines' pools and the
  L0/L1 budgets (decision D2), not a fixed lease count.
- **OAuth.** Each node runs its own engine login under its own `HOME`. A
  grant can name no credential (the `AGENT_GRANT_ENV` allowlist refuses
  `ANTHROPIC_API_KEY`, for example). Refresh files are never copied between
  machines, and the control plane holds no node credential.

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
