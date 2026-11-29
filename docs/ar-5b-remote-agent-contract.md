# AR-5B: remote `JobKind::Agent` contract (stage 1)

Status: **locked** for owner decisions 3A, 5A and 2A. Go side pinned to
`thinkseek/spawn-node@94e5bc16`. Stage 1 lands the wire types, the
placement and capability rules, and the contract tests. Stage 2 (AR-5C) is
the ledger, gateway and dispatch work that Golden Demo #4 still needs.
Section 6 lists it.

## 1. Who runs what (3A, 5A)

| Role | Runs | Never |
| --- | --- | --- |
| Control plane (Vultr 1C/1G, `spawn-loop`, `spawn serve`, gateway) | ledger, PostgreSQL, grants, judging, UI | `cargo`, gates, agent sessions |
| `spawn-node v1`, Linux + namespace sandbox (N252 first) | gates, **unattended** agent sessions | database access or DB credentials (it is DB-blind) |
| `spawn-node v1` without the sandbox (Mac24) | **attended** agent sessions only (an operator watches) | unattended agents, gates |

The capability gate is `spawn_core::node_proto::agent::eligible(spec,
engine, attendance)`. It reads only the spec the node posts:

1. `versions["spawn-hc"]` is set. Only `94e5bc16` and later write it, and
   only after the `spawn-hc` probe passes. Otherwise: `NoAgentSupport`.
2. `capacities_total["agent_<engine>"] > 0`. The Go node zeroes it when the
   engine probe fails. Otherwise: `NoEngine`.
3. Unattended runs only: `Isolation::Namespace` needs **both**
   `gate_sandbox > 0` (the Go node zeroes it on a non-Linux host) **and** the
   operator label `sandbox:namespace`. The label is needed because a
   `direct-unsafe` node keeps the pool on any host. Otherwise: `Unisolated`.

At `94e5bc16` the Go agent executor starts the engine through `spawn-hc`
itself, not inside `bwrap`. "Unattended only on bwrap nodes" is therefore
a host-eligibility rule enforced on the control plane, not a claim that
every session is jailed. Wrapping the engine in `bwrap` is a node-side
follow-up.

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
| grant `inputs` | `GrantInputs::Agent(AgentInputs)`, an untagged union with `Gate(GateInputs)`; `Grant::validate` refuses any kind/inputs mismatch and an agent grant without inputs; `resume_native_session_id` is non-empty under `resume` and absent (not `""`) otherwise | `AgentGrantInputs` (`engine` required; terminal grammar; `prompt_mode ∈ {interactive, oneshot, resume}`) |
| grant `env` | `AGENT_GRANT_ENV` (11 names); no `*DATABASE_URL*`, `PGPASSWORD`, `PGPASSFILE`; `NODE_OWNED_ENV` refused | `AllowedAgentGrantEnv`, `CheckGrantEnvForKind` |
| grant `cost` | `{"agent_<engine>": 1}` (`agent::agent_grant`), ≤ 8 KiB; `agent_grant` reads its own bytes back with `read_grant` (strict JSON, every integer below 2^53, e.g. `turn_timeout_s`) and refuses what does not read back as itself | `Executor.reserve` charges the engine pool |
| events | `POST /node/v1/agent-events`, `NodeAgentEventsPush` (≤ 200 entries, ≤ 256 KiB, `agent.observed` only) | `proto.AgentEventsPush` |
| usage | an `agent.observed` entry with `event_kind: "model_usage"` and metadata `{message_id, model, input_tokens, output_tokens, cache_write_tokens, cache_read_tokens}`; `agent::usage_of` reads it as `model.usage` | **not emitted at `94e5bc16`** (node-side follow-up) |
| result | `ResultMeta` unchanged; `wrapper_error: "agent_drained"` (`AGENT_DRAINED`); `AgentHandoff::of_line` reads `agent_handoff` | `result.Meta.AgentHandoff`, `WrapAgentDrained` |
| IPC fixture | `testdata/spawn-ipc-v1/MANIFEST.sha256` already byte-equal (route `/ipc/v1/node/agent-events`) | same file |

**Unknown kinds.** A node older than `94e5bc16` refuses an `agent` grant in
`VerifyGrant` (`grant: kind "agent"`). It logs the refusal, never takes the
lease and posts no result. The grant lapses at `expires_ms`, and the sweep
fences the lease and requeues the job. Rule 1 of section 1 keeps such nodes
from ever being granted one. The Rust reader (`agent::read_grant`) refuses
any kind it does not know (`gate_shadow`, which only the ledger names, or
anything newer). Contract tests pin the exact grant bytes, and the N252
harness checks that `94e5bc16` accepts them and its parent refuses them.

## 4. Return path, disk budget, credentials

- **DB-blind.** A node never receives a database URL; sections 1 and 3
  enforce this. Everything flows through the signed gateway.
- **Returns.** Events go through `agent-events`. The log, capped at 32 MiB,
  and `agent_handoff` come back in the result. The agent's commits return
  in stage 2 as a `git bundle` of `base..head` (≤ 64 MiB), named by
  `agent_handoff.workspace_snapshot_digest` (`sha256:`) and fetched into D6
  by the integrator. Landing then goes through the ordinary node gate. No
  ref is ever pushed from a node.
- **23 GiB Vultr disk.** Agent bundles, plus logs that have not been landed
  or were dropped within 72 h, take at most 4 GiB in total. At most 4 agent
  leases at once means ≤ 384 MiB in flight. The gateway refuses a bundle
  past either cap (stage 2).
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

`crates/spawn-cli/src/remote_agent.rs` holds the control-plane contract
tests. Nothing in the binary dispatches an agent job until stage 2.

## 6. Stage 2 (AR-5C): what Golden Demo #4 (2A) still needs

1. `schema.sql`: admit `kind = 'agent'` in `spawn_remote_jobs`, apply the
   eligibility of section 1 in `spawn_node_gw_beat`, and give
   agent-events from a leased job that job's execution id (today they land
   with `execution_id = null`, which the cost fold skips).
2. Gateway: map `"agent" → JobKind::Agent` in `build_grant`; derive
   `model.usage` from `usage_of` at ingest; enforce the bundle caps.
3. Go node: emit `model_usage` entries; return the bundle.
4. `integrate.rs`, `owner.rs`, `warm.rs`: close the four local paths of
   section 2, and queue the head's re-judging for a node.

Demo #4 passes when Spawn dispatches a real agent job to N252, the session
lands a gate-passing change, `spawn_events` holds its events, and
`/api/cost` is non-zero.
