//! Remote `JobKind::Agent` control plane: the `spawn remote-agent` CLI
//! (`enqueue` / `status` / `recover`) together with the AR-5B/AR-5C
//! contract tests that pin the agent grant, placement and cost fold against
//! the Go node's own bytes and the live SQL.
//!
//! The CLI speaks the agent runtime-2 contract (`docs/ar-5b-remote-agent-
//! contract.md`): the terminal name equals the job id, every job names a
//! `workspace` repository plus a 40-hex base commit, and an unattended job
//! charges an L0 (`tmpfs_mb`) or L1 (`scratch_mb`) tier while running under
//! the namespace jail. Enqueue ranks the fleet with
//! [`spawn_core::node_proto::recovery::rank_nodes_for_agent`], assigns the
//! winner's exact cell, and pins only when the operator names a target
//! (attended jobs always name their operator node; an unattended fleet arm
//! leaves `target_node_id` null so a host fault can fail over). Recover
//! stays inside the old job's cell, runs the closed
//! [`spawn_core::node_proto::recovery::RemoteRecoveryPlan`] and asks the
//! owner-only SQL `spawn_remote_job_recover` to fence the old lease, rewrite
//! the successor's `inputs.terminal`, merge the durable checkpoint and
//! enqueue a single canonical successor (repeat calls dedupe to it).
//!
//! The pure seam is `spawn_core::node_proto::agent`: who may run an agent
//! job (`agent::eligible`, owner decision 5A, which the ledger's
//! `spawn_node_admits`/`spawn_node_place` decide alike), the grant
//! (`agent::agent_grant`) and what a session's model calls cost
//! (`agent::usage_of`). It lives in `spawn-core` because both of its callers
//! share it: the gateway, which signs grants and ingests
//! `/node/v1/agent-events`, and this CLI, which places and recovers jobs.

mod checkpoint_cli;
mod handoff;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use spawn_core::node_proto::VERSION;
use spawn_core::node_proto::agent::{Attendance, read_grant, supports_context_pack};
use spawn_core::node_proto::codec::is_lower_hex;
use spawn_core::node_proto::grant::{
    AgentInputs, AgentWorkspace, Grant, GrantInputs, JobKind, PromptMode, TMPFS_MB, is_engine,
};
use spawn_core::node_proto::is_job_id;
use spawn_core::node_proto::json::OrderedMap;
use spawn_core::node_proto::recovery::{
    HostHealth, NodeCandidate, NodeEligibility, RecoveryTarget, RemoteCheckpointState,
    RemoteRecoveryPlan, plan_recovery, rank_nodes_for_agent,
};
use spawn_core::node_proto::spec::NodeSpec;
use spawn_postgres::{
    NodeStatus, NodeV1, PostgresStore, RemoteCheckpointRow, RemoteJobKind, RemoteJobProgress,
    RemoteJobSpec,
};

use crate::open_store;
use crate::verify::now_ms;

pub(crate) const USAGE: &str = concat!(
    "usage: spawn remote-agent enqueue --engine <engine> --base-commit <40-hex> [--workspace-repo <repo>] [--attendance unattended|attended] [--target-node <name-or-id>] [--model <model>] [--prompt <text>] [--json]\n",
    "       spawn remote-agent status [--job-id <id>] [--json]\n",
    "       spawn remote-agent recover --job-id <id> [--target-node <name-or-id>] [--checkpoint-turn <n>] [--target-engine <eng>] [--target-model <model>] [--cas-dir <dir>] [--json]\n",
    "       spawn remote-agent checkpoint <capture|verify|drill> ..."
);

static JOB_SEQ: AtomicU64 = AtomicU64::new(0);

/// Default L0 charge (tmpfs MiB) for an unattended agent workspace.
const DEFAULT_TMPFS_MB: i64 = 32_768;

/// Default workspace repository slug when `--workspace-repo` is absent.
const DEFAULT_WORKSPACE_REPO: &str = "spawn";

/// Resolved placement of a new enqueue, in tuple order:
/// `(attended_on, cell_id, target_node_id, prompt_mode, tmpfs_mb,
/// eligible_count, preferred_winner)`.
type Placement = (
    Option<String>,
    Option<String>,
    Option<String>,
    PromptMode,
    i64,
    usize,
    Option<RecoveryTarget>,
);

/// Input specification for enqueueing a remote agent job (`kind = 'agent'`).
#[derive(Debug, Clone)]
pub(crate) struct RemoteAgentJobSpec {
    pub(crate) job_id: String,
    pub(crate) cell_id: Option<String>,
    pub(crate) priority: Option<i32>,
    pub(crate) mission_id: Option<i64>,
    pub(crate) task_id: Option<i64>,
    pub(crate) agent_id: Option<String>,
    pub(crate) session_id: Option<String>,
    /// `None` for an unattended (jailed, oneshot, L0-charged) job;
    /// `Some(node_name)` for an attended job pinned to that operator node.
    pub(crate) attended_on: Option<String>,
    pub(crate) timeout_s: u64,
    pub(crate) inputs: AgentInputs,
    pub(crate) env: OrderedMap<String>,
    pub(crate) requires: BTreeMap<String, String>,
    pub(crate) base_commit: Option<String>,
    pub(crate) target_node_id: Option<String>,
    pub(crate) max_attempts: Option<i32>,
    pub(crate) queue_wait_ms: Option<i64>,
    /// L0 tmpfs charge for unattended jobs (ignored when [`Self::attended_on`]
    /// is set, because an attended job runs on the operator's own disk).
    pub(crate) tmpfs_mb: i64,
}

/// Validates and enqueues a `kind = 'agent'` job into `spawn_remote_jobs`.
pub(crate) fn enqueue_remote_agent_job(
    store: &PostgresStore,
    spec: &RemoteAgentJobSpec,
) -> Result<String, String> {
    if !is_job_id(&spec.job_id) {
        return Err(format!("invalid remote job id {:?}", spec.job_id));
    }
    if spec.timeout_s == 0 {
        return Err("invalid remote agent timeout_s 0".to_string());
    }
    if let Some(base) = spec.base_commit.as_deref()
        && !is_lower_hex(base, 40)
    {
        return Err("base_commit must be 40 lowercase hex chars".to_string());
    }
    match &spec.inputs.workspace {
        Some(workspace) => workspace.validate().map_err(|error| error.to_string())?,
        None => {
            return Err("agent inputs require a runtime-2 workspace {repo, base}".to_string());
        }
    }
    if spec.inputs.terminal.as_deref() != Some(spec.job_id.as_str()) {
        return Err("agent inputs.terminal must equal the job id (agent runtime 2)".to_string());
    }
    // The cost map the ledger stores and the gateway signs into the grant:
    // one engine slot plus exactly one runtime-2 tier for an unattended
    // workspace job (L0 tmpfs here; the SQL placer may spill L0 -> L1). An
    // attended job runs on the operator's own disk and carries no tier.
    let mut cost = BTreeMap::from([(format!("agent_{}", spec.inputs.engine), 1_i64)]);
    if spec.attended_on.is_none() {
        cost.insert(TMPFS_MB.to_string(), spec.tmpfs_mb.max(1));
    }

    // Validate the exact grant contract before writing anything to
    // PostgreSQL: strict JSON, the inputs/env allowlists, JSON-integer
    // safety, the 32 KiB wire cap and the AR-5C runtime-2 tier charge. The
    // probe must carry the job's real cost: the engine-only `agent_grant`
    // constructor is the pre-runtime-2 shape and its read-back validation
    // rejects an unattended oneshot workspace grant. This mirrors the
    // gateway's `build_grant` construction.
    let probe = spawn_core::node_proto::agent::AgentLease {
        job_id: &spec.job_id,
        lease_epoch: 1,
        attempt: 1,
        node_id: "0000000000000000000000000000000000000000000000000000000000000000",
        expires_ms: 1_800_000_000_000,
    };
    let grant_cost = cost
        .iter()
        .map(|(key, value)| {
            u64::try_from(*value)
                .map(|amount| (key.clone(), amount))
                .map_err(|_| format!("agent cost {key} must be non-negative, got {value}"))
        })
        .collect::<Result<OrderedMap<u64>, String>>()?;
    let probe_grant = Grant {
        v: VERSION,
        job_id: probe.job_id.to_string(),
        lease_epoch: probe.lease_epoch,
        node_id: probe.node_id.to_string(),
        kind: JobKind::Agent,
        expires_ms: probe.expires_ms,
        attempt: Some(probe.attempt),
        cost: Some(grant_cost),
        timeout_s: Some(spec.timeout_s),
        inputs: Some(GrantInputs::Agent(spec.inputs.clone())),
        env: (!spec.env.is_empty()).then(|| spec.env.clone()),
        requires: None,
        artifact_urls: None,
    };
    let probe_bytes = probe_grant.to_bytes();
    let read_back = read_grant(&probe_bytes).map_err(|error| error.to_string())?;
    if read_back != probe_grant {
        return Err("agent grant probe failed strict read-back equality".to_string());
    }

    let mut payload = json!({
        "timeout_s": spec.timeout_s,
        "inputs": spec.inputs,
        "env": spec.env,
        "requires": spec.requires,
    });
    if let Some(obj) = payload.as_object_mut() {
        if let (Some(agent_id), Some(session_id)) = (&spec.agent_id, &spec.session_id) {
            obj.insert("agent_id".to_string(), json!(agent_id));
            obj.insert("session_id".to_string(), json!(session_id));
        }
        if let Some(target_node_id) = &spec.target_node_id {
            obj.insert("target_node_id".to_string(), json!(target_node_id));
        }
    }

    let remote_spec = RemoteJobSpec {
        job_id: spec.job_id.clone(),
        kind: RemoteJobKind::Agent,
        cell_id: spec.cell_id.clone(),
        priority: spec.priority,
        judging_id: None,
        mission_id: spec.mission_id,
        task_id: spec.task_id,
        spec: payload,
        requires: spec.requires.clone(),
        cost,
        base_commit: spec.base_commit.clone(),
        max_attempts: spec.max_attempts,
        queue_wait_ms: spec.queue_wait_ms,
        attended_on: spec.attended_on.clone(),
        required_labels: Vec::new(),
    };
    store
        .remote_job_enqueue(&remote_spec)
        .map_err(|error| error.to_string())
}

/// Converts a ledger [`NodeV1`] row into a [`NodeCandidate`] for `engine`.
pub(crate) fn node_v1_to_candidate(node: &NodeV1, engine: &str) -> Option<NodeCandidate> {
    let node_id = node.node_id.clone()?;
    let spec_val = node.spec.clone()?;
    let spec: NodeSpec = serde_json::from_value(spec_val).ok()?;
    let pool = spawn_core::node_proto::agent::engine_pool(engine);
    let free_engine_slots = node
        .capacities
        .as_ref()
        .and_then(|caps| caps.get(pool.as_str()))
        .and_then(|entry| entry.get("free"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| spec.capacities_total.get(&pool).copied().unwrap_or(0));
    Some(NodeCandidate {
        node_id,
        name: node.name.clone(),
        // R4-4: a node whose loss was recorded (`lost_recorded = true`, the
        // sweep's `node.lost` verdict) is known-dead even if its row still
        // says `status = 'active'` (the loss marker is set before/alongside
        // the status transition). It must never rank as a placement or
        // recovery candidate, and the explicit-target rank gate rejects it
        // through the same `NodeEligibility::Inactive` filter.
        eligibility: NodeEligibility::from_flags(
            matches!(node.status, NodeStatus::Active) && !node.lost_recorded,
            node.drained,
            node.degraded,
        ),
        spec,
        warm_bases: node.warm_bases.clone(),
        free_engine_slots,
        load1_milli: node.load1_milli.unwrap_or(u64::MAX),
        mem_available_mb: node.mem_available_mb.unwrap_or(0),
    })
}

fn next_job_id(prefix: &str) -> String {
    let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{}-{:02x}", now_ms(), seq % 256)
}

fn take_flag_value(iter: &mut std::slice::Iter<'_, String>, flag: &str) -> Result<String, String> {
    iter.next()
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
}

#[derive(Debug, Default)]
struct EnqueueArgs {
    engine: Option<String>,
    /// `"unattended"` (default) or `"attended"`.
    attendance: Option<String>,
    /// Name-or-id of the operator node for an attended job.
    target_node: Option<String>,
    model: Option<String>,
    prompt: Option<String>,
    workspace_repo: Option<String>,
    base_commit: Option<String>,
    json_out: bool,
}

fn parse_enqueue_args(args: &[String]) -> Result<EnqueueArgs, String> {
    let mut parsed = EnqueueArgs::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--engine" => parsed.engine = Some(take_flag_value(&mut iter, "--engine")?),
            "--attendance" => {
                let raw = take_flag_value(&mut iter, "--attendance")?;
                if !matches!(raw.as_str(), "unattended" | "attended") {
                    return Err(format!("invalid --attendance {raw:?}\n{USAGE}"));
                }
                parsed.attendance = Some(raw);
            }
            "--target-node" => {
                parsed.target_node = Some(take_flag_value(&mut iter, "--target-node")?);
            }
            "--model" => parsed.model = Some(take_flag_value(&mut iter, "--model")?),
            "--prompt" => parsed.prompt = Some(take_flag_value(&mut iter, "--prompt")?),
            "--workspace-repo" => {
                parsed.workspace_repo = Some(take_flag_value(&mut iter, "--workspace-repo")?);
            }
            "--base-commit" => {
                parsed.base_commit = Some(take_flag_value(&mut iter, "--base-commit")?);
            }
            "--json" => parsed.json_out = true,
            other => return Err(format!("unknown flag {other:?}\n{USAGE}")),
        }
    }
    let engine = parsed
        .engine
        .as_deref()
        .ok_or_else(|| format!("--engine is required\n{USAGE}"))?;
    if !is_engine(engine) {
        return Err(format!("invalid engine {engine:?}"));
    }
    if let Some(base) = parsed.base_commit.as_deref()
        && !is_lower_hex(base, 40)
    {
        return Err("--base-commit must be 40 lowercase hex chars".to_string());
    }
    if let Some(repo) = parsed.workspace_repo.as_deref() {
        // Mirror `AgentWorkspace::validate`'s slug grammar for a clean CLI error.
        let valid = !repo.is_empty()
            && repo.len() <= 64
            && repo
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
            && repo
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            && !repo.contains("..");
        if !valid {
            return Err(format!("invalid --workspace-repo {repo:?}"));
        }
    }
    Ok(parsed)
}

// The two attendance placement arms (rank-and-pin unattended vs. named
// operator attended) plus the full runtime-2 spec construction are one
// sequential enqueue orchestration; splitting them would scatter the
// validation order that the CLI contract pins.
#[allow(clippy::too_many_lines)]
fn run_enqueue(store: &PostgresStore, args: &[String]) -> Result<i32, String> {
    let parsed = parse_enqueue_args(args)?;
    let engine = parsed.engine.as_deref().unwrap_or_default();
    let attended = parsed.attendance.as_deref() == Some("attended");
    // Runtime 2 requires a workspace commit; it feeds both `workspace.base`
    // and the job row's `base_commit` warm-cache hint.
    let base = parsed.base_commit.clone().ok_or_else(|| {
        format!("--base-commit <40-hex> is required for the runtime-2 workspace\n{USAGE}")
    })?;
    let nodes = store.nodes_v1().map_err(|error| error.to_string())?;
    let candidates: Vec<NodeCandidate> = nodes
        .iter()
        .filter_map(|node| node_v1_to_candidate(node, engine))
        .collect();

    let job_id = next_job_id("agent");

    // Placement and pin differ by attendance class (AR-5C) and by whether the
    // operator named a target (R2-2/R2-3):
    //   * attended            -> the named operator node, its cell, pinned;
    //   * unattended + target -> the named node after the same eligibility
    //                             rank gate, its cell, pinned;
    //   * unattended no target-> fleet rank, cell inherited from the winner,
    //                             and NO `target_node_id` pin so a host fault
    //                             can fail over to another cell peer.
    // The tuple order is documented on [`Placement`].
    let placement: Placement = if attended {
        let wanted = parsed.target_node.as_deref().ok_or_else(|| {
            format!("--attendance attended requires --target-node <name-or-id>\n{USAGE}")
        })?;
        let node = nodes
            .iter()
            .find(|node| node.name.as_str() == wanted || node.node_id.as_deref() == Some(wanted))
            .ok_or_else(|| format!("target node {wanted:?} not found"))?;
        let node_id = node
            .node_id
            .clone()
            .ok_or_else(|| format!("target node {wanted:?} lacks a node id"))?;
        let candidate = node_v1_to_candidate(node, engine)
            .ok_or_else(|| format!("target node {wanted:?} has no parseable node spec"))?;
        let ranked = rank_nodes_for_agent(
            &[candidate],
            engine,
            Attendance::Attended { node: &node.name },
            Some(&base),
            None,
        );
        if ranked.is_empty() {
            return Err(format!(
                "node {:?} is not eligible for an attended {engine} job (needs spawn-hc, \
                 agent-runtime 2 and a positive agent_{engine} capacity)",
                node.name
            ));
        }
        let chosen = ranked.into_iter().next();
        (
            Some(node.name.clone()),
            Some(node.cell_id.clone()),
            Some(node_id),
            PromptMode::Interactive,
            0,
            1,
            chosen,
        )
    } else if let Some(wanted) = parsed.target_node.as_deref() {
        // R2-2: an explicit unattended target gets the same closed eligibility
        // gate as a ranked winner (active, not drained/degraded, namespace
        // jail + runtime 2 + a free engine slot) before we pin and assign cell.
        let node = nodes
            .iter()
            .find(|node| node.name.as_str() == wanted || node.node_id.as_deref() == Some(wanted))
            .ok_or_else(|| format!("target node {wanted:?} not found"))?;
        let node_id = node
            .node_id
            .clone()
            .ok_or_else(|| format!("target node {wanted:?} lacks a node id"))?;
        let candidate = node_v1_to_candidate(node, engine)
            .ok_or_else(|| format!("target node {wanted:?} has no parseable node spec"))?;
        let ranked = rank_nodes_for_agent(
            &[candidate],
            engine,
            Attendance::Unattended,
            Some(&base),
            None,
        );
        if ranked.is_empty() {
            return Err(format!(
                "node {:?} is not eligible for an unattended {engine} job (active, not \
                 drained or degraded, namespace-jailed agent-runtime 2 with a free \
                 agent_{engine} slot)",
                node.name
            ));
        }
        let chosen = ranked.into_iter().next();
        (
            None,
            Some(node.cell_id.clone()),
            Some(node_id),
            PromptMode::Oneshot,
            DEFAULT_TMPFS_MB,
            1,
            chosen,
        )
    } else {
        let ranked = rank_nodes_for_agent(
            &candidates,
            engine,
            Attendance::Unattended,
            Some(&base),
            None,
        );
        let eligible_count = ranked.len();
        let chosen = ranked.first().cloned();
        // R2-2: the job's cell is the winner's exact cell so the ledger's
        // cell-scoped grant scan (`j.cell_id = v_n.cell_id`) can place it.
        // R2-3: no `target_node_id` pin on the fleet arm.
        let cell_id = chosen.as_ref().and_then(|target| {
            nodes
                .iter()
                .find(|node| node.node_id.as_deref() == Some(target.node_id.as_str()))
                .map(|node| node.cell_id.clone())
        });
        (
            None,
            cell_id,
            None,
            PromptMode::Oneshot,
            DEFAULT_TMPFS_MB,
            eligible_count,
            chosen,
        )
    };
    let (attended_on, cell_id, target_node_id, prompt_mode, tmpfs_mb, eligible_count, preferred) =
        placement;

    let spec = RemoteAgentJobSpec {
        job_id: job_id.clone(),
        cell_id,
        priority: None,
        mission_id: None,
        task_id: None,
        agent_id: None,
        session_id: None,
        attended_on: attended_on.clone(),
        timeout_s: 3600,
        inputs: AgentInputs {
            engine: engine.to_string(),
            // The runtime-2 contract ties the terminal's events to the job by
            // the job id; the node derives its terminal name from it.
            terminal: Some(job_id.clone()),
            workspace: Some(AgentWorkspace {
                repo: parsed
                    .workspace_repo
                    .unwrap_or_else(|| DEFAULT_WORKSPACE_REPO.to_string()),
                base: base.clone(),
            }),
            // A non-empty working_dir is rejected once `workspace` is set.
            working_dir: None,
            prompt_mode: Some(prompt_mode),
            initial_prompt: Some(
                parsed
                    .prompt
                    .unwrap_or_else(|| "Run assigned task".to_string()),
            ),
            resume_native_session_id: None,
            model: parsed.model,
            turn_timeout_s: Some(900),
            herdr_session: None,
            context_digest: None,
            native_resume: None,
        },
        env: OrderedMap::default(),
        requires: BTreeMap::new(),
        base_commit: Some(base),
        target_node_id,
        max_attempts: Some(2),
        queue_wait_ms: Some(60_000),
        tmpfs_mb,
    };
    enqueue_remote_agent_job(store, &spec)?;
    if parsed.json_out {
        println!(
            "{}",
            json!({
                "job_id": job_id,
                "engine": engine,
                "attendance": if attended { "attended" } else { "unattended" },
                "base_commit": spec.base_commit,
                "workspace_repo": spec.inputs.workspace.as_ref().map(|workspace| workspace.repo.clone()),
                "attended_on": attended_on,
                "preferred_target": preferred,
                "eligible_count": eligible_count,
            })
        );
    } else {
        let target_label = attended_on
            .clone()
            .or_else(|| preferred.as_ref().map(|target| target.name.clone()))
            .unwrap_or_else(|| "any".to_string());
        println!(
            "enqueued {job_id} (engine={engine}, target={target_label}, eligible={eligible_count})"
        );
    }
    Ok(0)
}

fn job_summary_json(job: &spawn_postgres::RemoteJob) -> Value {
    json!({
        "job_id": job.job_id,
        "cell_id": job.cell_id,
        "lease_epoch": job.lease_epoch,
        "attempts": job.attempts,
        "max_attempts": job.max_attempts,
        "base_commit": job.base_commit,
        "attended_on": job.attended_on,
        "enqueued_at_ms": job.enqueued_at_ms,
        "node_id": job.progress.node_id(),
        "progress": format!("{:?}", job.progress),
    })
}

/// Parsed `spawn remote-agent status` flags.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct StatusArgs {
    pub(crate) job_id: Option<String>,
    pub(crate) json_out: bool,
}

pub(crate) fn parse_status_args(args: &[String]) -> Result<StatusArgs, String> {
    let mut parsed = StatusArgs::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--job-id" => parsed.job_id = Some(take_flag_value(&mut iter, "--job-id")?),
            "--json" => parsed.json_out = true,
            other => return Err(format!("unknown flag {other:?}\n{USAGE}")),
        }
    }
    Ok(parsed)
}

fn run_status(store: &PostgresStore, args: &[String]) -> Result<i32, String> {
    let parsed = parse_status_args(args)?;
    let job_id = parsed.job_id;
    let json_out = parsed.json_out;
    if let Some(id) = job_id {
        let job = store.remote_job(&id).map_err(|error| error.to_string())?;
        let ckpt = store
            .remote_job_latest_checkpoint(&id)
            .map_err(|error| error.to_string())?;
        if json_out {
            println!(
                "{}",
                json!({
                    "job": job.as_ref().map(job_summary_json),
                    "latest_checkpoint": ckpt,
                })
            );
        } else if let Some(job) = job {
            println!(
                "{} epoch={} state={:?} ckpt_turn={}",
                job.job_id,
                job.lease_epoch,
                job.progress,
                ckpt.as_ref().map_or(0, |checkpoint| checkpoint.turn_seq)
            );
        } else {
            return Err(format!("remote job {id:?} not found"));
        }
        return Ok(0);
    }
    let jobs = store
        .remote_jobs_recent(RemoteJobKind::Agent, 20)
        .map_err(|error| error.to_string())?;
    let nodes = store.nodes_v1().map_err(|error| error.to_string())?;
    if json_out {
        println!(
            "{}",
            json!({
                "jobs": jobs.iter().map(job_summary_json).collect::<Vec<_>>(),
                "nodes": nodes.iter().map(|node| json!({
                    "name": node.name,
                    "node_id": node.node_id,
                    "status": format!("{:?}", node.status),
                    "drained": node.drained,
                    "degraded": node.degraded,
                })).collect::<Vec<_>>()
            })
        );
    } else {
        println!("{} recent agent jobs, {} v1 nodes", jobs.len(), nodes.len());
    }
    Ok(0)
}

fn checkpoint_row_to_state(row: &RemoteCheckpointRow) -> Result<RemoteCheckpointState, String> {
    Ok(RemoteCheckpointState {
        job_id: row.job_id.clone(),
        lease_epoch: u64::try_from(row.lease_epoch).map_err(|_| "negative lease_epoch")?,
        turn_seq: u64::try_from(row.turn_seq).map_err(|_| "negative turn_seq")?,
        node_id: row.node_id.clone(),
        snapshot_digest: row.snapshot_digest.clone(),
        tree_digest: row.tree_digest.clone(),
        context_bundle_digest: row.context_bundle_digest.clone(),
        transcript_tail_digest: row.transcript_tail_digest.clone(),
        native_session_id: row.native_session_id.clone(),
        summary: row.summary.clone(),
        recorded_at_ms: row.recorded_at_ms,
    })
}

/// Classify the origin node's health for the recovery planner (R2-4, R4-1).
///
/// An active, non-drained, non-degraded, not-lost origin is `Online`. Its
/// `terminal_alive` flag — the ONLY condition under which the planner may
/// choose `SameHostHotAdopt` — is true iff the job's CURRENT projected
/// progress is a `Leased` row held by THIS origin (`node_id == origin_id`),
/// that lease has not yet expired according to the Postgres ledger clock
/// (`lease_expires_ms > now_ms`, where `now_ms` is `spawn_now_ms()` — the
/// exact clock the SQL lease gates use), and the latest checkpoint's lease
/// epoch matches the job's current live epoch
/// (`ckpt_lease_epoch` is `None` only for callers without a checkpoint).
///
/// R4-1 closes three HotAdopt false-positives the loose
/// `matches!(progress, Leased { .. })` predicate allowed:
/// - the checkpoint was produced by predecessor A but the job is now leased
///   to successor B (`Leased { node_id: B }` while `origin_id = A`);
/// - A's lease already expired before the sweep (`lease_expires_ms <= now`);
/// - the checkpoint belongs to an older lease epoch than the current one.
///
/// In every such case `terminal_alive = false`, so HotAdopt never fires for
/// a fenced/superseded/expired predecessor; unattended jobs then fall to
/// cross-host oneshot failover (R4-2) and attended jobs to native resume.
fn origin_health_for_job(
    nodes: &[NodeV1],
    origin_id: &str,
    progress: &RemoteJobProgress,
    excluded_nodes: &[String],
    old_job_lease_epoch: i64,
    ckpt_lease_epoch: Option<i64>,
    now_ms: i64,
) -> HostHealth {
    // R3-3: an origin the old job already excludes (a prior host fault was
    // recorded against it) is fenced from recovery: it can never be the
    // HotAdopt/NativeResume host or the planner's implicit origin.
    if excluded_nodes.iter().any(|id| id == origin_id) {
        return HostHealth::Fenced;
    }
    match nodes
        .iter()
        .find(|node| node.node_id.as_deref() == Some(origin_id))
    {
        None => HostHealth::LostOrRevoked,
        Some(node)
            if !matches!(node.status, NodeStatus::Active)
                || node.lost_recorded
                || node.degraded =>
        {
            HostHealth::LostOrRevoked
        }
        Some(node) if node.drained => HostHealth::Drained,
        Some(_) if matches!(progress, RemoteJobProgress::Cancelled) => HostHealth::Fenced,
        Some(_) => HostHealth::Online {
            terminal_alive: matches!(
                progress,
                RemoteJobProgress::Leased {
                    node_id,
                    lease_expires_ms,
                    ..
                }
                if node_id == origin_id
                    && *lease_expires_ms > now_ms
                    && ckpt_lease_epoch.is_none_or(|epoch| epoch == old_job_lease_epoch)
            ),
        },
    }
}

/// R6-1B (PR#400 R6 P1): the SECOND-sample liveness confirmation for the
/// Case A `SameHostHotAdopt` return. The initial health classification judged
/// the job against `now_before`, sampled BEFORE the job read; this
/// confirmation clock is sampled AFTER the job row (and the checkpoint/node
/// reads), immediately before the in-place `Adopted` report. A lease that was
/// unexpired at the first sample but reaches `lease_expires_ms <= now_confirm`
/// in the window between the two samples must NOT be adopted on the stale
/// verdict: the caller reclassifies the origin `Online { terminal_alive: false }`
/// and re-plans so execution falls through to the locked SQL recover path with
/// `require_lease_expired: true`; SQL's post-`FOR UPDATE` clock then decides
/// fence-vs-`lease_still_live`.
///
/// The comparison is strict (`lease_expires_ms > now_confirm`), exactly
/// matching [`origin_health_for_job`] and the SQL guard
/// `v_old.lease_expires_ms > v_now`. Any non-`Leased` progress (or a row
/// whose expiry has been reached) fails the confirmation.
fn confirm_hot_adopt_live(progress: &RemoteJobProgress, now_confirm_ms: i64) -> bool {
    matches!(
        progress,
        RemoteJobProgress::Leased {
            lease_expires_ms, ..
        } if *lease_expires_ms > now_confirm_ms
    )
}

/// Resolve an explicit `recover --target-node <name-or-id>` to its node id
/// (R2-2). The target must exist, sit in the old job's exact cell, and pass
/// the same closed eligibility rank gate as a planner-chosen target — active,
/// not drained/degraded, runtime-2/jail/capacity gates and the job's
/// attendance binding. Every error here is returned BEFORE the SQL recover
/// call; `spawn_remote_job_recover` repeats the cell/attendance check as the
/// backstop and returns `ineligible_target` on any mismatch.
///
/// R7-1 (P1): `currently_leased_origin` is the node id the OLD JOB ITSELF
/// currently leases (its `RemoteJobProgress::Leased` holder, when that holder
/// is the checkpoint/origin). That live lease occupies one of the origin's
/// engine slots, so a beat echoing the lease advertises `free_engine_slots ==
/// 0` on a one-slot-left cell. The occupied slot is credited back to that
/// exact origin candidate (`free_engine_slots.max(1)`) BEFORE ranking, so the
/// gate reaches the SQL `require_lease_expired` guard — which decides
/// fence-vs-`lease_still_live` under the row lock — instead of rejecting the
/// holding origin as `NoEligibleNode`/ineligible before SQL. The credit is
/// applied ONLY to the exact holding node; any other node keeps its advertised
/// slots and a genuinely full non-holding node is still strictly rejected.
#[allow(clippy::too_many_arguments)] // identity + cell/engine/attendance/exclusion/lease-credit context of one recovery
fn resolve_explicit_recovery_target(
    nodes: &[NodeV1],
    wanted: &str,
    old_job_id: &str,
    job_cell: &str,
    engine: &str,
    attendance: Attendance<'_>,
    base_commit: Option<&str>,
    excluded_nodes: &[String],
    currently_leased_origin: Option<&str>,
    needs_context_pack: bool,
) -> Result<String, String> {
    let node = nodes
        .iter()
        .find(|node| node.name == wanted || node.node_id.as_deref() == Some(wanted))
        .ok_or_else(|| format!("target node {wanted:?} not found"))?;
    if node.cell_id != job_cell {
        return Err(format!(
            "target node {wanted:?} is in cell {:?} but job {old_job_id} is in cell {:?}; \
             recovery cannot cross cells",
            node.cell_id, job_cell
        ));
    }
    let node_id = node
        .node_id
        .clone()
        .ok_or_else(|| format!("target node {wanted:?} lacks a node id"))?;
    // R3-3: a node the old job already excludes (a prior host fault appended
    // it to `excluded_nodes`) is never an explicit recovery target. Refuse
    // here, before any SQL/fence; `spawn_remote_job_recover` repeats the
    // check and returns `ineligible_target` as the backstop.
    if excluded_nodes
        .iter()
        .any(|excluded_id| excluded_id == &node_id)
    {
        return Err(format!(
            "target node {wanted:?} ({node_id}) is excluded from recovery for job \
             {old_job_id} after a prior host fault; refusing to recover onto it"
        ));
    }
    let mut candidate = node_v1_to_candidate(node, engine)
        .ok_or_else(|| format!("target node {wanted:?} has no parseable node spec"))?;
    // Phase 2A: an explicit target is held to the same context-pack gate as
    // a ranked one. A node older than Phase 2A unpacks no pack, so it would
    // run the recovered turn without the task's contract. Refuse it here,
    // before any SQL/fence, exactly as `spawn_node_admits` refuses the grant.
    if needs_context_pack && !supports_context_pack(&candidate.spec) {
        return Err(format!(
            "target node {wanted:?} ({node_id}) unpacks no context pack \
             (versions[context-pack] != 1) and job {old_job_id} carries one; \
             refusing to recover onto it"
        ));
    }
    // R7-1: the old job's own live lease occupies this origin's last engine
    // slot. Credit that one held slot so the closed rank gate (which requires
    // `free_engine_slots > 0` for a NEW placement) admits the lease-holding
    // origin and the seam can reach the SQL renewal guard. Every other gate
    // above and inside `rank_nodes_for_agent` is unchanged.
    if currently_leased_origin == Some(node_id.as_str()) {
        candidate.free_engine_slots = candidate.free_engine_slots.max(1);
    }
    let ranked = rank_nodes_for_agent(&[candidate], engine, attendance, base_commit, None);
    if ranked.is_empty() {
        return Err(format!(
            "target node {wanted:?} is not an eligible recovery target for {engine} job \
             {old_job_id} (it must be active, not drained/degraded, in cell {job_cell:?} and \
             satisfy the attendance and runtime-2 gates)"
        ));
    }
    Ok(node_id)
}

/// Parsed `spawn remote-agent recover` flags (R3-4: `--target-node` is read
/// first by the orchestration seam).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RecoverArgs {
    pub(crate) job_id: Option<String>,
    pub(crate) target_node: Option<String>,
    pub(crate) checkpoint_turn: Option<u64>,
    pub(crate) target_engine: Option<String>,
    pub(crate) target_model: Option<String>,
    pub(crate) cas_dir: Option<PathBuf>,
    pub(crate) json_out: bool,
}

pub(crate) fn parse_recover_args(args: &[String]) -> Result<RecoverArgs, String> {
    let mut parsed = RecoverArgs::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--job-id" => parsed.job_id = Some(take_flag_value(&mut iter, "--job-id")?),
            "--target-node" => {
                parsed.target_node = Some(take_flag_value(&mut iter, "--target-node")?);
            }
            "--checkpoint-turn" => {
                let raw = take_flag_value(&mut iter, "--checkpoint-turn")?;
                let turn = raw.parse::<u64>().ok().filter(|n| *n >= 1).ok_or_else(|| {
                    format!("--checkpoint-turn must be a positive integer, got {raw:?}")
                })?;
                parsed.checkpoint_turn = Some(turn);
            }
            "--target-engine" => {
                parsed.target_engine = Some(take_flag_value(&mut iter, "--target-engine")?);
            }
            "--target-model" => {
                parsed.target_model = Some(take_flag_value(&mut iter, "--target-model")?);
            }
            "--cas-dir" => {
                parsed.cas_dir = Some(PathBuf::from(take_flag_value(&mut iter, "--cas-dir")?));
            }
            "--json" => parsed.json_out = true,
            other => return Err(format!("unknown flag {other:?}\n{USAGE}")),
        }
    }
    Ok(parsed)
}

/// The observable result of [`recover_report`], asserted directly by the
/// in-file ledger tests without capturing stdout.
#[derive(Debug)]
pub(crate) enum RecoverReport {
    /// R3-4 Case A: a live leased terminal on the planned origin is
    /// re-adopted in place. No SQL recover call, fence or successor row.
    Adopted {
        plan: RemoteRecoveryPlan,
        old_job_id: String,
        node_id: String,
        lease_epoch: u64,
        turn_seq: u64,
    },
    /// R3-4 Cases B/C/D: the SQL recover call committed a successor (or its
    /// race dedup branch returned the canonical first successor). `outcome`
    /// is the SQL JSON and carries the canonical target/plan.
    Recovered {
        plan: RemoteRecoveryPlan,
        outcome: Value,
        intended_target_id: String,
    },
    /// R3-5: the canonical successor already existed before planning; the
    /// response is the canonical dedup JSON (target/plan read from the
    /// successor row, so a retry naming another target stays canonical).
    CanonicalDedup { response: Value },
}

/// Production entry point for `spawn remote-agent recover`. `run_recover`
/// only parses flags and renders the report; the ledger tests call
/// [`recover_report_with_confirm`] (or this wrapper) directly. The pre-read
/// clock (`now_before`) is sampled here, immediately before the job read that
/// happens inside the seam, preserving the R5-1 ordering.
pub(crate) fn recover_report(
    store: &PostgresStore,
    args: &RecoverArgs,
) -> Result<RecoverReport, String> {
    // R7-2 (P2): validate the required `--job-id` BEFORE sampling the
    // ledger clock (or touching the database at all). A missing id is a pure
    // usage error and must always surface the usage text cleanly — even when
    // `spawn_now_ms()` / the ledger connection would fail first. The seam
    // repeats the same guard for its direct test callers.
    if args.job_id.is_none() {
        return Err(format!("--job-id is required\n{USAGE}"));
    }
    // R5-1/R6-1B: sample the ledger clock BEFORE the job read. The health gate
    // must judge the row against a clock taken no later than the read;
    // otherwise a renewal committing between the clock sample and the read
    // could be misclassified against a newer clock. This is the same
    // `spawn_now_ms()` the SQL lease guard evaluates under the row lock.
    let now_before_ms = store.now_ms().map_err(|error| error.to_string())?;
    recover_report_with_confirm(store, args, now_before_ms, None)
}

/// Orchestration seam for `spawn remote-agent recover` with injectable clock
/// samples (R6-1B).
///
/// `now_before_ms` drives the initial health classification (production passes
/// the sample taken before the job read). `confirm_now_ms` overrides the
/// SECOND sample taken immediately before the Case A Adopted return; `None`
/// samples the ledger clock at that point. The in-file ledger tests pass
/// deterministic values to pin the
/// `now_before < lease_expires_ms <= now_confirm` window without sleeping.
///
/// Order (R3-4/R3-5, R5-1/R5-2, R6-1B): sample the ledger clock BEFORE the
/// job read (so the clock value is `<=` the read's commit time and a stale
/// expired read can be detected against a heartbeat renewal) -> load old job ->
/// Completed exact error -> early canonical-successor dedup -> checkpoint /
/// node table / health classification / planner -> Case A in-place HotAdopt
/// with the R5-2 same-cell + attendance + exact-origin guard -> R6-1B
/// two-sample confirmation; a lease that expired between the samples is
/// reclassified terminal-dead and re-planned instead of adopted -> resolve the
/// explicit target against the exclusion/cell/eligibility gates -> Case C
/// same-host native resume SQL -> Cases B/D cross-host failover SQL. Every
/// terminal-dead recovery that stays on the origin (no explicit target, or an
/// explicit target resolving to THIS origin) sends
/// `require_lease_expired: true`; a SQL `lease_still_live` answer is
/// converted into the same in-place Adopted report, pairing the SQL-locked
/// `turn_seq` with the SQL-locked `native_session_id`.
#[allow(clippy::too_many_lines)] // the four R3 recovery cases are one ordered seam; each arm is documented
fn recover_report_with_confirm(
    store: &PostgresStore,
    args: &RecoverArgs,
    now_before_ms: i64,
    confirm_now_ms: Option<i64>,
) -> Result<RecoverReport, String> {
    let old_job_id = args
        .job_id
        .clone()
        .ok_or_else(|| format!("--job-id is required\n{USAGE}"))?;
    // The pre-read sample supplied by the caller (production:
    // `store.now_ms()` immediately before this seam's job read).
    let now_ms = now_before_ms;
    let old_job = store
        .remote_job(&old_job_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("remote job {old_job_id:?} not found"))?;

    // R3-5: a job that already reached its successful terminal state is never
    // recovered. The exact CLI error mirrors the SQL `already_succeeded`.
    if matches!(old_job.progress, RemoteJobProgress::Completed { .. }) {
        return Err("recover rejected: \"already_succeeded\"".to_string());
    }

    // R3-5: canonical successor first — before the checkpoint read, health
    // classification, planning or explicit-target resolution. A retry with a
    // different `--target-node` still reports the FIRST successor's pin/plan.
    if let Some(existing) = store
        .remote_job_recovery_successor(&old_job_id)
        .map_err(|error| error.to_string())?
    {
        let ckpt_row = store
            .remote_job_latest_checkpoint(&old_job_id)
            .map_err(|error| error.to_string())?;
        let checkpoint = serde_json::to_value(&ckpt_row).unwrap_or(Value::Null);
        let response = json!({
            "ok": true,
            "dedup": true,
            "old_job_id": old_job_id,
            "new_job_id": existing.job_id,
            "target_node_id": existing.spec.get("target_node_id").cloned().unwrap_or(Value::Null),
            "fenced_epoch": old_job.lease_epoch,
            "checkpoint": checkpoint,
            // R4-5: the key matches the SQL dedup/recover response
            // (`recovery_plan`), so the unified `{ plan, recovery }` envelope
            // renderer reads the canonical plan from either branch.
            "recovery_plan": existing.spec.get("recovery_plan").cloned().unwrap_or(Value::Null),
        });
        return Ok(RecoverReport::CanonicalDedup { response });
    }

    let selected_ckpt = handoff::select_recoverable_checkpoint(
        store,
        &old_job_id,
        args.checkpoint_turn,
        args.cas_dir.as_deref(),
    )?;
    let ckpt_row = selected_ckpt.as_ref().map(|s| s.row.clone());
    let engine = args
        .target_engine
        .as_deref()
        .or_else(|| old_job.spec["inputs"]["engine"].as_str())
        .unwrap_or("claude");
    // AR-5C attendance is the pinned operator node (`attended_on`); the
    // recovery planner applies the matching eligibility gate.
    let attendance = match old_job.attended_on.as_deref() {
        Some(node_name) => Attendance::Attended { node: node_name },
        None => Attendance::Unattended,
    };
    let nodes = store.nodes_v1().map_err(|error| error.to_string())?;
    let excluded = &old_job.excluded_nodes;

    // R2-2/R3-3: recovery stays inside the old job's exact cell and never
    // ranks a node the old job already faulted on. The ledger's grant scan
    // only places a job on a node with `j.cell_id = n.cell_id`.
    let cell_nodes: Vec<&NodeV1> = nodes
        .iter()
        .filter(|node| node.cell_id == old_job.cell_id)
        .filter(|node| {
            node.node_id
                .as_deref()
                .is_none_or(|id| !excluded.iter().any(|excluded_id| excluded_id == id))
        })
        .collect();
    // Phase 2A: a job whose inputs name a context pack
    // (`inputs.context_digest`) is granted only to a node that unpacks one
    // (`versions["context-pack"] == "1"`, the gate `spawn_node_admits`
    // applies to every grant). A node older than Phase 2A would fetch no
    // pack and run the recovered turn without the task's contract, so it is
    // never a recovery candidate for such a job; a job carrying no pack
    // ranks every node of the cell exactly as before.
    let needs_context_pack = old_job.spec["inputs"]["context_digest"].is_string();
    let mut candidates: Vec<NodeCandidate> = cell_nodes
        .iter()
        .filter_map(|node| node_v1_to_candidate(node, engine))
        .filter(|candidate| !needs_context_pack || supports_context_pack(&candidate.spec))
        .collect();
    let ckpt_state = ckpt_row.as_ref().map(checkpoint_row_to_state).transpose()?;
    let origin_id = ckpt_state
        .as_ref()
        .map(|checkpoint| checkpoint.node_id.as_str())
        .or_else(|| old_job.progress.node_id())
        .unwrap_or_default();
    // R7-1 (P1): `old_job` ITSELF currently holds a lease on `origin_id` —
    // this job is the occupant of one of the origin's engine slots, so a beat
    // echoing its live lease can advertise `free_engine_slots == 0` even on a
    // healthy 1-node cell. The slot credit follows the HOLDING job: apply
    // `free_engine_slots.max(1)` to that exact candidate BEFORE planning
    // (both the initial classification plan and the R6-1B downgrade re-plan),
    // so an unattended or native-less job on a full cell reaches the SQL
    // `require_lease_expired` guard instead of failing `NoEligibleNode`
    // before SQL checks the renewed lease. The same credit is passed to
    // `resolve_explicit_recovery_target` for an explicit `--target-node`.
    // Any OTHER node (`node_id != currently_leased_origin`) or any non-Leased
    // job (`None`) keeps its exact advertised slots, so `free_engine_slots ==
    // 0` on a non-holding node is still strictly rejected by the rank gate.
    let currently_leased_origin: Option<&str> = match &old_job.progress {
        // `origin_id` is a borrowed `&str` (the checkpoint node id or the
        // progress accessor); match ergonomics bind the Leased field as
        // `node_id: &String`, so `node_id == origin_id` is the standard
        // `&String` vs `&str` value comparison and is clippy `op_ref`-clean.
        RemoteJobProgress::Leased { node_id, .. } if node_id == origin_id => Some(node_id.as_str()),
        _ => None,
    };
    if let Some(leased_origin) = currently_leased_origin {
        for candidate in &mut candidates {
            if candidate.node_id == leased_origin {
                candidate.free_engine_slots = candidate.free_engine_slots.max(1);
            }
        }
    }
    // Health is read from the full node table (the origin row is unique by
    // id); only the ranking candidates are cell/exclusion-scoped above.
    // R4-1: the liveness conjunction is evaluated against the Postgres ledger
    // clock (`spawn_now_ms()`, sampled before the job read above) — the exact
    // clock the SQL lease gates use — and the checkpoint/current lease epochs.
    // `mut` because R6-1B may downgrade a stale HotAdopt verdict to
    // `Online { terminal_alive: false }` after the second clock sample fails.
    let mut origin_health = origin_health_for_job(
        &nodes,
        origin_id,
        &old_job.progress,
        excluded,
        old_job.lease_epoch,
        ckpt_row.as_ref().map(|row| row.lease_epoch),
        now_ms,
    );
    let mut plan = plan_recovery(
        origin_id,
        origin_health,
        ckpt_state.as_ref(),
        &candidates,
        engine,
        attendance,
        old_job.base_commit.as_deref(),
    );

    // R4-6: a strict R4-1 HotAdopt verdict means the CURRENT lease is live,
    // held by this exact origin, unexpired on the ledger clock and
    // epoch-matching the checkpoint. Re-adopt it in place immediately when
    // the operator passed no target or named THIS origin (by node name or
    // node id). This must run BEFORE `resolve_explicit_recovery_target`:
    // that rank gate requires a free engine slot for a NEW job, while the
    // live adoptable lease itself occupies the origin's slot — a beat
    // advertising `free_engine_slots == 0` must not turn the explicit
    // origin adoption into "not an eligible recovery target". Naming any
    // OTHER node does not match here and falls through to explicit
    // resolution + Case B cross-host override.
    let hot_adopt_origin: Option<(String, u64, u64, bool)> = match &plan {
        RemoteRecoveryPlan::SameHostHotAdopt {
            node_id,
            lease_epoch,
            turn_seq,
            ..
        } => {
            let same_hot_origin = match args.target_node.as_deref() {
                None => true,
                // R5-2 (P1): an explicit `--target-node <origin>` matches the
                // HotAdopt origin ONLY when the named node is the planned
                // origin's exact node id AND it is still enrolled in the old
                // job's exact cell AND the job's attendance binding names that
                // same node. A cross-cell re-enrollment
                // (`UPDATE spawn_node_state SET cell_id = 'c-other'`) must not
                // be adopted in place here: the match fails, the seam falls
                // through to `resolve_explicit_recovery_target`, whose cell
                // gate rejects with "recovery cannot cross cells". The
                // attendance clause preserves the AR-5C pin: a name that
                // resolves to the origin id but is not the attended operator
                // is not the same hot origin.
                Some(wanted) => nodes.iter().any(|node| {
                    (node.name == wanted || node.node_id.as_deref() == Some(wanted))
                        && node.node_id.as_deref() == Some(node_id.as_str())
                        && node.cell_id == old_job.cell_id
                        && old_job
                            .attended_on
                            .as_deref()
                            .is_none_or(|attended| node.name == attended)
                }),
            };
            Some((node_id.clone(), *lease_epoch, *turn_seq, same_hot_origin))
        }
        _ => None,
    };
    if let Some((node_id, lease_epoch, turn_seq, same_hot_origin)) = hot_adopt_origin
        && same_hot_origin
    {
        // R6-1B (P1): sample the ledger clock a SECOND time, AFTER the job row
        // (and the checkpoint/node reads above) and immediately before the
        // in-place Adopted return. The initial HotAdopt verdict only proved
        // `lease_expires_ms > now_before`; the lease can expire in the window
        // between the two samples (or a heartbeat can renew it — the SQL lock
        // path resolves that). A failed confirmation must NOT return Adopted
        // on the stale verdict: downgrade the origin to terminal-dead and
        // re-run the planner so execution falls through to the SQL arms with
        // `require_lease_expired: true`. The seam's `confirm_now_ms` override
        // makes the window deterministic in tests without sleeping.
        let now_confirm = match confirm_now_ms {
            Some(ms) => ms,
            None => store.now_ms().map_err(|error| error.to_string())?,
        };
        if confirm_hot_adopt_live(&old_job.progress, now_confirm) {
            return Ok(RecoverReport::Adopted {
                plan,
                old_job_id,
                node_id,
                lease_epoch,
                turn_seq,
            });
        }
        // The lease reached its expiry between the pre-read sample and this
        // confirmation. Reclassify and re-plan: an attended job with a native
        // checkpoint takes Case C SameHostNativeResume; an unattended (or
        // native-less) job takes Case D CrossHostCheckpointFailover — both
        // carry the R6 `require_lease_expired` guard below. Under SQL's
        // FOR UPDATE lock + post-lock `spawn_now_ms()`, a heartbeat renewal
        // returns `lease_still_live` -> Adopted; a genuinely expired lease is
        // fenced and the successor created.
        origin_health = HostHealth::Online {
            terminal_alive: false,
        };
        plan = plan_recovery(
            origin_id,
            origin_health,
            ckpt_state.as_ref(),
            &candidates,
            engine,
            attendance,
            old_job.base_commit.as_deref(),
        );
    }

    // R3-4: parse/resolve the explicit target first; its exclusion, cell and
    // eligibility gates all run BEFORE the SQL recover call.
    let explicit_target_id = match args.target_node.as_deref() {
        Some(wanted) => Some(resolve_explicit_recovery_target(
            &nodes,
            wanted,
            &old_job_id,
            &old_job.cell_id,
            engine,
            attendance,
            old_job.base_commit.as_deref(),
            excluded,
            currently_leased_origin,
            needs_context_pack,
        )?),
        None => None,
    };

    // R6-1B: the locked SQL never-fence guard arms for every terminal-dead
    // classification that stays on the origin — the automatic no-target arms
    // (Case C same-host native resume and Case D cross-host failover) AND an
    // explicit `--target-node` that resolves to THIS origin (including the
    // R5-2 same-origin HotAdopt match whose second confirmation just failed).
    // An explicit override to a DIFFERENT cross-host node is an
    // operator-directed failover and keeps the exact R4 fence semantics (no
    // guard); direct SQL callers omitting the flag are unchanged. The guard
    // is computed here, after explicit-target resolution, so the
    // `explicit_target_id == Some(origin_id)` clause is exact.
    let require_lease_expired_guard = matches!(
        origin_health,
        HostHealth::Online {
            terminal_alive: false
        }
    ) && (args.target_node.is_none()
        || explicit_target_id.as_deref() == Some(origin_id));

    // Case C: a non-leased attended/origin job with a native session resumes
    // on the planned host. An explicit target equal to that host is the same
    // resume; an override to another host falls through to Case D. R4-2
    // defense-in-depth: the execution arm additionally requires the job to
    // carry an attended binding (the planner already gates the arm on
    // `Attendance::Attended`; an unattended job's SQL contract is oneshot with
    // a null native session id and must reach the cross-host branch).
    let model_or_engine_switched = args.target_engine.is_some() || args.target_model.is_some();
    let native_resume = match &plan {
        RemoteRecoveryPlan::SameHostNativeResume {
            node_id,
            resume_native_session_id,
            ..
        } if !model_or_engine_switched
            && old_job.attended_on.is_some()
            && explicit_target_id
                .as_deref()
                .is_none_or(|target| target == node_id.as_str()) =>
        {
            Some((node_id.clone(), resume_native_session_id.clone()))
        }
        _ => None,
    };
    if let Some((host_node, native_session_id)) = native_resume {
        let mut inputs = old_job
            .spec
            .get("inputs")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if let Some(object) = inputs.as_object_mut() {
            object.insert("prompt_mode".to_string(), json!("resume"));
            object.insert(
                "resume_native_session_id".to_string(),
                json!(native_session_id),
            );
        }
        let mut rec_spec = json!({ "inputs": inputs, "recovery_plan": plan.clone() });
        // R5-1: opt the SQL guard in for the automatic no-target online
        // terminal-dead arm so a heartbeat renewal racing this call turns
        // into an Adopted report instead of a fenced successor.
        if require_lease_expired_guard {
            rec_spec["require_lease_expired"] = json!(true);
        }
        let new_job_id = next_job_id("agent-rec");
        let outcome = store
            .remote_job_recover(&old_job_id, &new_job_id, Some(&host_node), &rec_spec)
            .map_err(|error| error.to_string())?;
        if outcome["ok"] != true {
            if outcome["error"] == "lease_still_live" {
                return lease_still_live_adoption(&outcome, &old_job_id);
            }
            return Err(recover_rejected_error(&outcome));
        }
        return Ok(RecoverReport::Recovered {
            plan,
            outcome,
            intended_target_id: host_node,
        });
    }

    // Cases B/D: cross-host failover — the planner chose a
    // CrossHostCheckpointFailover target, or an explicit target overrides a
    // same-host plan / an Unrecoverable verdict.
    let destination_id = match explicit_target_id.clone() {
        Some(id) => id,
        None => match &plan {
            RemoteRecoveryPlan::CrossHostCheckpointFailover { target, .. } => {
                target.node_id.clone()
            }
            RemoteRecoveryPlan::SameHostHotAdopt { .. }
            | RemoteRecoveryPlan::SameHostNativeResume { .. } => {
                // The matching arms above handle the no-override same-host
                // cases; an explicit override always arrives as `Some(id)`.
                return Err("recovery plan did not select a cross-host destination".to_string());
            }
            RemoteRecoveryPlan::Unrecoverable { reason } => {
                return Err(format!("job {old_job_id} unrecoverable: {reason:?}"));
            }
        },
    };

    // Case B's explicit override from a HotAdopt arm may bypass the
    // planner's digest check (HotAdopt returns before it); the cross-host
    // plan and the SQL gate both need a syntactically valid durable digest.
    let ckpt = ckpt_state.as_ref().ok_or_else(|| {
        format!("job {old_job_id} has no durable checkpoint; cannot cross-host recover")
    })?;
    spawn_core::node_proto::cas_sync::check_sha256_digest(&ckpt.snapshot_digest).map_err(
        |error| format!("checkpoint snapshot_digest is not a valid sha256 digest: {error}"),
    )?;

    let destination = nodes
        .iter()
        .find(|node| node.node_id.as_deref() == Some(destination_id.as_str()))
        .ok_or_else(|| format!("resolved recovery target {destination_id:?} vanished"))?;
    let cross_plan = cross_host_plan_for(ckpt, destination, old_job.base_commit.as_deref());

    // Case D: a resume-shaped predecessor's native session is bound to the
    // origin host; normalize the cloned inputs to the attendance-consistent
    // fresh mode before the SQL runtime-2 contract gate.
    let inputs =
        normalize_cross_host_inputs(old_job.spec.get("inputs"), old_job.attended_on.is_some());
    let mut rec_spec = json!({ "inputs": inputs, "recovery_plan": cross_plan.clone() });
    if let Some(selected) = selected_ckpt.as_ref() {
        let handoff_envelope = if model_or_engine_switched {
            let tgt_model = args
                .target_model
                .as_deref()
                .or_else(|| old_job.spec["inputs"]["model"].as_str())
                .unwrap_or("default");
            Some(handoff::build_and_validate_handoff(
                &old_job,
                &selected.row,
                destination,
                engine,
                tgt_model,
            )?)
        } else {
            None
        };
        handoff::attach_checkpoint_and_handoff(
            &mut rec_spec,
            selected,
            handoff_envelope.as_ref(),
            args.target_engine.as_deref(),
            args.target_model.as_deref(),
        );
    }
    // R5-1: the automatic Case D arm (no explicit target, origin still online
    // with a dead terminal) carries the same renewal-race guard as Case C.
    if require_lease_expired_guard {
        rec_spec["require_lease_expired"] = json!(true);
    }
    let new_job_id = next_job_id("agent-rec");
    let outcome = store
        .remote_job_recover(&old_job_id, &new_job_id, Some(&destination_id), &rec_spec)
        .map_err(|error| error.to_string())?;
    if outcome["ok"] != true {
        if outcome["error"] == "lease_still_live" {
            return lease_still_live_adoption(&outcome, &old_job_id);
        }
        return Err(recover_rejected_error(&outcome));
    }
    Ok(RecoverReport::Recovered {
        plan: cross_plan,
        outcome,
        intended_target_id: destination_id,
    })
}

/// Build the canonical cross-host failover plan for a resolved destination
/// from the latest durable checkpoint. `warm_hit` records whether the old
/// job's base commit is already warm in the destination's cache.
fn cross_host_plan_for(
    ckpt: &RemoteCheckpointState,
    destination: &NodeV1,
    base_commit: Option<&str>,
) -> RemoteRecoveryPlan {
    let warm_hit =
        base_commit.is_some_and(|base| destination.warm_bases.iter().any(|warm| warm == base));
    RemoteRecoveryPlan::CrossHostCheckpointFailover {
        target: RecoveryTarget {
            node_id: destination.node_id.clone().unwrap_or_default(),
            name: destination.name.clone(),
            warm_hit,
        },
        snapshot_digest: ckpt.snapshot_digest.clone(),
        tree_digest: ckpt.tree_digest.clone(),
        context_bundle_digest: ckpt.context_bundle_digest.clone(),
        transcript_tail_digest: ckpt.transcript_tail_digest.clone(),
        turn_seq: ckpt.turn_seq,
        summary: ckpt.summary.clone(),
    }
}

/// R3-4 Case D: clone the old job's inputs for a cross-host successor and
/// strip resume-only state. A predecessor in `prompt_mode = "resume"` carried
/// an engine-native session id bound to the origin host; cross-host failover
/// starts a fresh engine, so the mode resets to `interactive` for an attended
/// binding and `oneshot` for an unattended one (the mode/attendance
/// consistency `spawn_remote_agent_job_problem` enforces), and the session id
/// is always removed. Non-resume inputs pass through apart from the defensive
/// removal of a stray session id.
fn normalize_cross_host_inputs(old_inputs: Option<&Value>, attended: bool) -> Value {
    let mut inputs = old_inputs.cloned().unwrap_or_else(|| json!({}));
    if let Some(object) = inputs.as_object_mut() {
        if object.get("prompt_mode").and_then(Value::as_str) == Some("resume") {
            object.insert(
                "prompt_mode".to_string(),
                json!(if attended { "interactive" } else { "oneshot" }),
            );
        }
        object.remove("resume_native_session_id");
    }
    inputs
}

/// Render a failed SQL recover outcome as the CLI error. `bad_request` carries
/// the runtime-2 predicate reason (`problem`); surface it so operators see
/// which contract clause rejected the successor.
fn recover_rejected_error(outcome: &Value) -> String {
    match outcome.get("problem").and_then(Value::as_str) {
        Some(problem) => format!("recover rejected: {} ({problem})", outcome["error"]),
        None => format!("recover rejected: {}", outcome["error"]),
    }
}

/// R5-1/R6-1B: convert a SQL `lease_still_live` refusal into the in-place
/// adoption report the race means. The SQL guard ran under the job row's
/// `FOR UPDATE` lock after the renewing heartbeat committed, and it returned
/// the exact live `node_id` / `lease_epoch` plus the `turn_seq` AND
/// `native_session_id` of the SAME locked latest checkpoint row (`v_ckpt`);
/// because the guard returns before any fence or successor write, the job is
/// still leased to this origin and the correct outcome is
/// `RecoverReport::Adopted` with a `SameHostHotAdopt` plan.
///
/// R6 P2: both `turn_seq` and `native_session_id` are read from the SQL
/// outcome so they always describe one checkpoint. The CLI's earlier
/// pre-lock `ckpt_row` read can be stale when a heartbeat concurrently
/// commits a newer checkpoint (newer `turn_seq` + a different native id);
/// pairing SQL's newer turn with the stale CLI native id would corrupt the
/// adopted session. A JSON null/missing `native_session_id` becomes `None`.
/// This is the same report the Case A arm returns for a non-racing live lease.
fn lease_still_live_adoption(outcome: &Value, old_job_id: &str) -> Result<RecoverReport, String> {
    let node_id = outcome
        .get("node_id")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("lease_still_live response missing string node_id: {outcome}"))?
        .to_string();
    let lease_epoch = outcome
        .get("lease_epoch")
        .and_then(Value::as_i64)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| {
            format!("lease_still_live response missing non-negative lease_epoch: {outcome}")
        })?;
    let turn_seq = outcome
        .get("turn_seq")
        .and_then(Value::as_i64)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| {
            format!("lease_still_live response missing non-negative turn_seq: {outcome}")
        })?;
    let native_session_id = outcome
        .get("native_session_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let plan = RemoteRecoveryPlan::SameHostHotAdopt {
        node_id: node_id.clone(),
        job_id: old_job_id.to_string(),
        lease_epoch,
        turn_seq,
        native_session_id,
    };
    Ok(RecoverReport::Adopted {
        plan,
        old_job_id: old_job_id.to_string(),
        node_id,
        lease_epoch,
        turn_seq,
    })
}

/// R4-5: the unified machine-readable envelope for every recover outcome
/// that carries a ledger/SQL recovery object: `{ "plan": <canonical plan>,
/// "recovery": <the SQL/ledger response> }`. A dedup answer carries the
/// CANONICAL first successor's embedded plan under `recovery_plan` (the
/// caller's locally planned ADT is ignored for it); a fresh recovery carries
/// the plan this seam computed. The early `CanonicalDedup` report has no local
/// plan, so it passes `None` and always reads `recovery.recovery_plan`.
fn recovery_envelope(plan: Option<&RemoteRecoveryPlan>, recovery: &Value) -> Value {
    let dedup = recovery
        .get("dedup")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let plan_value = if dedup {
        recovery
            .get("recovery_plan")
            .cloned()
            .unwrap_or(Value::Null)
    } else if let Some(plan) = plan {
        serde_json::to_value(plan).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    json!({ "plan": plan_value, "recovery": recovery })
}

/// Render a [`RecoverReport`] as the exact JSON string `spawn remote-agent
/// recover --json` prints (without the trailing newline). Extracted as a pure
/// function so the R4-5 envelope parity is testable without stdout capture.
pub(crate) fn render_recover_json(report: &RecoverReport) -> Value {
    match report {
        RecoverReport::Adopted {
            plan,
            old_job_id,
            node_id,
            lease_epoch,
            turn_seq,
        } => json!({
            "plan": plan,
            "adopted": true,
            "job_id": old_job_id,
            "node_id": node_id,
            "lease_epoch": lease_epoch,
            "turn_seq": turn_seq,
        }),
        RecoverReport::CanonicalDedup { response } => recovery_envelope(None, response),
        RecoverReport::Recovered { plan, outcome, .. } => recovery_envelope(Some(plan), outcome),
    }
}

/// Render a [`RecoverReport`] as the exact human-readable line `spawn
/// remote-agent recover` prints (without the trailing newline).
pub(crate) fn render_recover_text(report: &RecoverReport) -> String {
    match report {
        RecoverReport::Adopted {
            old_job_id,
            node_id,
            lease_epoch,
            turn_seq,
            ..
        } => format!(
            "adopted {old_job_id} in place on {node_id} \
             (lease_epoch={lease_epoch}, turn_seq={turn_seq})"
        ),
        RecoverReport::CanonicalDedup { response } => {
            // R4-5: an unpinned canonical successor (e.g. an unpinned
            // attended recovery resolved to the operator's named node inside
            // SQL) has null `target_node_id`; the text names `control`
            // rather than inventing a host.
            format!(
                "recovered {} -> {} (dedup: existing successor) on {}",
                response["old_job_id"].as_str().unwrap_or("?"),
                response["new_job_id"].as_str().unwrap_or("?"),
                response["target_node_id"].as_str().unwrap_or("control"),
            )
        }
        RecoverReport::Recovered {
            outcome,
            intended_target_id,
            ..
        } => {
            let dedup = outcome["dedup"].as_bool().unwrap_or(false);
            let reported_new_id = outcome["new_job_id"].as_str().unwrap_or("?");
            // R4-5: for a dedup answer the reported target is the CANONICAL
            // successor's pin. When that successor is unpinned the SQL answer
            // carries null and the line prints `control`; it must NEVER fall
            // back to the losing caller's `--target-node`
            // (`intended_target_id`). Fresh (non-dedup) outcomes always carry
            // the destination this seam pinned, with the local id as a
            // defensive last resort.
            let reported_target = if dedup {
                outcome["target_node_id"].as_str().unwrap_or("control")
            } else {
                outcome["target_node_id"]
                    .as_str()
                    .unwrap_or(intended_target_id)
            };
            let old_job_id = outcome["old_job_id"].as_str().unwrap_or("?");
            if dedup {
                format!(
                    "recovered {old_job_id} -> {reported_new_id} \
                     (dedup: existing successor) on {reported_target}"
                )
            } else {
                format!("recovered {old_job_id} -> {reported_new_id} on {reported_target}")
            }
        }
    }
}

fn run_recover(store: &PostgresStore, args: &[String]) -> Result<i32, String> {
    let parsed = parse_recover_args(args)?;
    let report = recover_report(store, &parsed)?;
    if parsed.json_out {
        println!("{}", render_recover_json(&report));
    } else {
        println!("{}", render_recover_text(&report));
    }
    Ok(0)
}

/// Validate a user-supplied remote job id against the same path-segment
/// grammar the enqueue path uses ([`is_job_id`]: 1..=128 of
/// `[A-Za-z0-9._-]`, not `.`/`..`). This is a pure shape check and runs
/// before the store is opened (#470).
fn validate_job_id_shape(id: &str) -> Result<(), String> {
    if is_job_id(id) {
        Ok(())
    } else {
        Err(format!("invalid remote job id {id:?}"))
    }
}

/// Pure, store-free pre-dispatch validation for `spawn remote-agent`. It
/// parses the subcommand flags and checks the `--job-id` shape (and the
/// required `recover` id's presence) so a malformed invocation fails as a
/// usage error BEFORE [`crate::open_store`] pays the store-open/connection
/// cost or touches the database (#470). The subcommand handlers repeat their
/// own parsing and the recover seam repeats the presence guard for direct
/// test callers.
fn preflight_command_args(verb: &str, rest: &[String]) -> Result<(), String> {
    match verb {
        "status" => {
            let args = parse_status_args(rest)?;
            if let Some(id) = args.job_id.as_deref() {
                validate_job_id_shape(id)?;
            }
            Ok(())
        }
        "recover" => {
            let args = parse_recover_args(rest)?;
            let id = args
                .job_id
                .as_deref()
                .ok_or_else(|| format!("--job-id is required\n{USAGE}"))?;
            validate_job_id_shape(id)
        }
        // `enqueue` mints its own job id and parses its richer flags in
        // `run_enqueue` after the store is open.
        "enqueue" => Ok(()),
        _ => Err(USAGE.to_string()),
    }
}

/// Entrypoint for `spawn remote-agent <enqueue|status|recover>`.
pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    let Some((verb, rest)) = args.split_first() else {
        return Err(USAGE.to_string());
    };
    if verb == "checkpoint" {
        return checkpoint_cli::run(rest);
    }
    // Flag/shape validation first: a bad `--job-id` or unknown verb must not
    // open the store (or incur its side effects) before the usage error.
    preflight_command_args(verb, rest)?;
    let store = open_store()?;
    match verb.as_str() {
        "enqueue" => run_enqueue(&store, rest),
        "status" => run_status(&store, rest),
        "recover" => run_recover(&store, rest),
        _ => Err(USAGE.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use spawn_core::node_proto::agent::{
        self, AGENT_JAIL, AGENT_RUNTIME, AGENT_RUNTIME_VERSION, Attendance, CONTEXT_PACK,
        CONTEXT_PACK_VERSION, HERDR_VERSION, Ineligible, SANDBOX_LABEL, SANDBOX_POOL,
    };
    use spawn_core::node_proto::agent_events::{NodeAgentEventsPush, ledger_payload};
    use spawn_core::node_proto::grant::{
        AgentInputs, AgentWorkspace, Grant, GrantInputs, JobKind, PromptMode,
    };
    use spawn_core::node_proto::json::OrderedMap;
    use spawn_core::node_proto::recovery::{
        HostHealth, RemoteCheckpointState, RemoteRecoveryPlan, plan_recovery,
    };
    use spawn_core::node_proto::result::{AgentReturn, ResultMeta, RunOutcome, split_body};
    use spawn_core::node_proto::spec::{Holds, NodeSpec};
    use spawn_postgres::{
        NodeAction, NodeEnroll, NodeStatus, NodeV1, PostgresStore, RemoteJobKind,
        RemoteJobProgress, RemoteJobSpec,
    };

    /// `proto.AgentEventsPush.Marshal()` of `spawn-node@94e5bc16`, verbatim:
    /// a tool call and one model call's usage, from terminal `t7`.
    const GO_PUSH: &str = r#"{"v":1,"cell_id":"c0","terminal":"t7","fidelity":"session_enriched","latest_key":"k-2","events":[{"source_event_id":"n252:t7:k-1","kind":{"name":"agent.observed","detail":{"terminal_address":"t7","engine":"claude","native_session_id":"nat-1","fidelity":"session_enriched","origins":["herdr_pty","native_session"],"event_kind":"tool_started","summary":"Bash: cargo test","observed_at_ms":1764400000000,"metadata":{"tool_name":"Bash"}}}},{"source_event_id":"n252:t7:k-2","kind":{"name":"agent.observed","detail":{"terminal_address":"t7","engine":"claude","native_session_id":"nat-1","fidelity":"session_enriched","origins":["native_session"],"event_kind":"model_usage","observed_at_ms":1764400000000,"metadata":{"message_id":"msg_01","model":"claude-opus-5-5","input_tokens":1200,"output_tokens":340,"cache_write_tokens":5000,"cache_read_tokens":80000}}}}]}"#;

    /// The unattended agent grant of agent runtime 2 (AR-5C, decision D3),
    /// byte for byte spawn-node's `testdata/ar5c/agent_grant_v2.json`: the
    /// terminal is the job (its execution), the workspace a repo and a
    /// base, the cost one engine slot and its L0 tmpfs. The gateway's
    /// `build_grant` writes the same bytes without the empty `requires` and
    /// `artifact_urls`, which a node reads alike.
    const AGENT_GRANT_V2: &str = r#"{"v":1,"job_id":"agent-0123456789abcdef","lease_epoch":1,"node_id":"3f6c1b2e9d8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e","kind":"agent","expires_ms":1793771200000,"attempt":1,"cost":{"agent_claude":1,"tmpfs_mb":32768},"timeout_s":14400,"inputs":{"engine":"claude","terminal":"agent-0123456789abcdef","workspace":{"repo":"spawn","base":"5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c"},"prompt_mode":"oneshot","initial_prompt":"Fix the flaky test.\n\nCommit your work; write .spawn/report.md.","model":"claude-opus-5-5"},"env":{"SPAWN_EXECUTION_ID":"agent-0123456789abcdef","SPAWN_MISSION_ID":"7","SPAWN_TASK_ID":"42"},"requires":{},"artifact_urls":[]}"#;

    /// `result.Meta.Marshal()` of an agent job that committed its work,
    /// byte for byte spawn-node's `testdata/ar5c/go_result_meta_agent.json`:
    /// the metadata line whose body goes on with [`AGENT_LOG`], then the
    /// 1234-byte bundle (the fixture pins only its length and digest).
    const GO_RESULT_META_AGENT: &str = r#"{"v":1,"job_id":"agent-0123456789abcdef","lease_epoch":1,"exit_code":0,"signal":null,"timed_out":false,"self_fenced":false,"seconds":812,"verdict_raw":null,"stdout_bytes":5,"log_bytes":5,"log_sha256":"d117fa006ba9208500b2930ce69cbde436c647afa917cb7396a9bc9111a46dd2","env":{"host":"n252","toolchain":"","node":"n252","tier":"tmpfs-bwrap"},"agent_return":{"base":"5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c","head":"9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e0d","bundle_bytes":1234,"bundle_sha256":"1e6ed65d77d6364eeaed5a745ba5c4985ae2b700dd85d7cf7f027bdf294a33fc","report":"Fixed the flaky test.\n"}}"#;

    /// The log of [`GO_RESULT_META_AGENT`].
    const AGENT_LOG: &[u8] = b"done\n";

    /// `proto.Heartbeat.Marshal()` of N252 holding one agent lease, byte for
    /// byte spawn-node's `testdata/ar5c/go_beat_tiers.json`, with the §1.4
    /// telemetry: memory, the L0 (`tmpfs_budget_mb`) and L1
    /// (`scratch_budget_mb`) budgets, the load and the disks. Its
    /// `spec_sha256` is zeros; a ledger test beats it under its own spec.
    const GO_BEAT_TIERS: &str = r#"{"v":1,"cell_id":"c0","state":"active","spec_sha256":"0000000000000000000000000000000000000000000000000000000000000000","capacities":{"gate_sandbox":{"free":11,"total":12},"agent_claude":{"free":7,"total":8}},"tmpfs_budget_mb":{"free":983040,"total":1048576},"scratch_budget_mb":{"free":2097152,"total":4194304},"leases":[{"job_id":"agent-0123456789abcdef","lease_epoch":1,"phase":"running","elapsed_s":12}],"lease_results_pending":[],"warm_bases":["5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c"],"load1_milli":5120,"edge":"timer","mem_total_bytes":2199023255552,"mem_avail_bytes":2188285837312,"ephemeral_ram_budget_bytes":1638530023424,"disks":[{"mount_point":"/","fs_type":"ext4","role":"root","total_bytes":106300440576,"avail_bytes":64424509440,"used_pct":40},{"mount_point":"/data01","fs_type":"xfs","role":"data","total_bytes":3840774504448,"avail_bytes":3329673396224,"used_pct":12}]}"#;

    const BOOT: &str = "00000000000000018796a5b4c3d2e1f0";
    const SPEC_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const JOB: &str = "agent-0123456789abcdef";
    const BASE: &str = "5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c";

    /// The versions of a node whose agent probes all passed, the context
    /// pack last: `PROBED[..4]` is a node older than Phase 2A.
    const PROBED: [(&str, &str); 5] = [
        ("spawn-node", "ar5c"),
        (HERDR_VERSION, "0.4.1"),
        (AGENT_RUNTIME, AGENT_RUNTIME_VERSION),
        (AGENT_JAIL, "bwrap 0.9.0"),
        (CONTEXT_PACK, CONTEXT_PACK_VERSION),
    ];

    /// A spec as spawn-node posts it after its probes: `versions`, the
    /// gates' and the engine's pools.
    fn spec_of(
        name: &str,
        sandbox_slots: u64,
        engine_slots: u64,
        labels: &[&str],
        versions: &[(&str, &str)],
    ) -> NodeSpec {
        let versions: serde_json::Map<String, Value> = versions
            .iter()
            .map(|(key, value)| ((*key).to_string(), json!(value)))
            .collect();
        let body = json!({
            "v": 1, "name": name, "cell_id": "c0", "labels": labels,
            "resources_total": {"cores": 192, "mem_mb": 2_062_000, "disk_mb": 3_600_000},
            "capacities_total": {SANDBOX_POOL: sandbox_slots, "agent_claude": engine_slots},
            "tmpfs_budget_mb": 1_048_576, "holds": {},
            "versions": versions
        });
        NodeSpec::parse(body.to_string().as_bytes()).expect("a node spec")
    }

    /// Owner decision 5A at the control plane: Mac24 (no jail: it is not
    /// Linux, so it never advertises `agent-jail`, and the Go node zeroes
    /// `gate_sandbox`) runs only attended sessions its own operator
    /// watches. N252 runs unattended ones too.
    #[test]
    fn mac24_is_excluded_from_unattended_agents_and_n252_is_not() {
        let mac24 = spec_of("mac24", 0, 1, &["os:darwin"], &PROBED[..3]);
        let n252 = spec_of("n252", 12, 8, &[SANDBOX_LABEL, "os:linux"], &PROBED);
        assert_eq!(
            agent::eligible(&mac24, "claude", Attendance::Unattended),
            Err(Ineligible::Unisolated)
        );
        assert_eq!(
            agent::eligible(&mac24, "claude", Attendance::Attended { node: "mac24" }),
            Ok(())
        );
        assert_eq!(
            agent::eligible(&n252, "claude", Attendance::Unattended),
            Ok(())
        );
        assert_eq!(
            agent::eligible(&n252, "claude", Attendance::Attended { node: "mac24" }),
            Err(Ineligible::AttendedElsewhere("mac24".into()))
        );
    }

    /// The grant of agent runtime 2, byte for byte: read back as a node
    /// reads it, it is this very grant, and it names a workspace, not the
    /// stage-1 snapshot.
    #[test]
    fn the_v2_agent_grant_is_byte_for_byte_the_wire() {
        let grant = Grant {
            v: 1,
            job_id: JOB.into(),
            lease_epoch: 1,
            node_id: "3f6c1b2e9d8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e".into(),
            kind: JobKind::Agent,
            expires_ms: 1_793_771_200_000,
            attempt: Some(1),
            cost: Some(OrderedMap(vec![
                ("agent_claude".into(), 1),
                ("tmpfs_mb".into(), 32_768),
            ])),
            timeout_s: Some(14_400),
            inputs: Some(GrantInputs::Agent(AgentInputs {
                engine: "claude".into(),
                terminal: Some(JOB.into()),
                workspace: Some(AgentWorkspace {
                    repo: "spawn".into(),
                    base: BASE.into(),
                }),
                working_dir: None,
                prompt_mode: Some(PromptMode::Oneshot),
                initial_prompt: Some(
                    "Fix the flaky test.\n\nCommit your work; write .spawn/report.md.".into(),
                ),
                resume_native_session_id: None,
                model: Some("claude-opus-5-5".into()),
                turn_timeout_s: None,
                herdr_session: None,
                context_digest: None,
                native_resume: None,
            })),
            env: Some(OrderedMap(vec![
                ("SPAWN_EXECUTION_ID".into(), JOB.into()),
                ("SPAWN_MISSION_ID".into(), "7".into()),
                ("SPAWN_TASK_ID".into(), "42".into()),
            ])),
            requires: Some(Holds::default()),
            artifact_urls: Some(Vec::new()),
        };
        assert_eq!(String::from_utf8(grant.to_bytes()).unwrap(), AGENT_GRANT_V2);
        assert_eq!(agent::read_grant(AGENT_GRANT_V2.as_bytes()), Ok(grant));
        assert!(!AGENT_GRANT_V2.contains("snapshot_digest"));
        // A workspace that is not a repo slug and a full commit is refused.
        for (from, to) in [
            (r#""repo":"spawn""#, r#""repo":"../spawn""#),
            (r#""repo":"spawn""#, r#""repo":"spawn..git""#),
            (r#""repo":"spawn""#, r#""repo":"spawn..""#),
            (
                format!(r#""base":"{BASE}""#).as_str(),
                r#""base":"5f0c2a9""#,
            ),
            // Runtime 2 as Go admits it: a workspace or a working_dir, one
            // tier charged, and an unattended (oneshot) session charges one
            // and runs an engine that needs no operator.
            (r#""prompt_mode""#, r#""working_dir":"spawn","prompt_mode""#),
            (r#""tmpfs_mb":32768"#, r#""scratch_mb":1,"tmpfs_mb":32768"#),
            (r#","tmpfs_mb":32768"#, ""),
            (r#""engine":"claude""#, r#""engine":"gemini""#),
        ] {
            let bytes = AGENT_GRANT_V2.replace(from, to);
            assert_ne!(bytes, AGENT_GRANT_V2);
            assert!(
                matches!(
                    agent::read_grant(bytes.as_bytes()),
                    Err(spawn_core::node_proto::Error::Grant(_))
                ),
                "{to}"
            );
        }
        // An attended session charges no tier.
        let attended = AGENT_GRANT_V2
            .replace(r#","tmpfs_mb":32768"#, "")
            .replace(r#""oneshot""#, r#""interactive""#);
        assert!(agent::read_grant(attended.as_bytes()).is_ok());
    }

    /// An agent's result: the metadata line, its log, then its bundle; the
    /// line round-trips byte for byte, the log and the bundle check
    /// against it, and the outcome reads as the session's own exit.
    #[test]
    fn the_go_agent_result_carries_its_work_after_its_log() {
        let meta = ResultMeta::parse(GO_RESULT_META_AGENT.as_bytes()).expect("the agent's line");
        assert_eq!(
            String::from_utf8(meta.to_bytes()).unwrap(),
            GO_RESULT_META_AGENT
        );
        assert_eq!(
            meta.outcome(),
            Ok(RunOutcome::Exited {
                code: 0,
                verdict: None
            })
        );
        let agent_return = meta.agent_return.clone().expect("an agent's return");
        assert_eq!(
            (agent_return.base.as_str(), agent_return.report.as_str()),
            (BASE, "Fixed the flaky test.\n")
        );
        // The fixture's bundle is only a length and a digest: a stand-in of
        // that length splits off alike and fails the digest.
        let stand_in = vec![b'#'; usize::try_from(agent_return.bundle_bytes).unwrap()];
        let body = [GO_RESULT_META_AGENT.as_bytes(), b"\n", AGENT_LOG, &stand_in].concat();
        let (line, rest) = split_body(&body).expect("a result body");
        assert_eq!(line, GO_RESULT_META_AGENT.as_bytes());
        assert_eq!(rest.len() as u64, meta.log_bytes + meta.bundle_bytes());
        let (log, bundle) = rest.split_at(usize::try_from(meta.log_bytes).unwrap());
        assert_eq!(meta.check_log(log), Ok(()));
        assert_eq!(bundle, stand_in.as_slice());
        assert_eq!(
            agent_return.check_bundle(bundle),
            Err(spawn_core::node_proto::Error::DigestMismatch)
        );
        assert!(agent_return.check_bundle(AGENT_LOG).is_err());
        // The same return over a bundle that matches it checks.
        let matching = AgentReturn {
            bundle_bytes: AGENT_LOG.len() as u64,
            bundle_sha256: meta.log_sha256.clone(),
            ..agent_return.clone()
        };
        assert_eq!(matching.check_bundle(AGENT_LOG), Ok(()));

        // A return of another shape, or an unknown member in it, is refused.
        for (from, to) in [
            (r#""bundle_bytes":1234"#, r#""bundle_bytes":0"#),
            (r#""bundle_bytes":1234"#, r#""bundle_bytes":67108865"#),
            (
                r#""head":"9e8d7c6b"#,
                r#""head":"5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c","x":"9e8d7c6b"#,
            ),
            (r#""report":"#, r#""usd":3,"report":"#),
        ] {
            let line = GO_RESULT_META_AGENT.replace(from, to);
            assert_ne!(line, GO_RESULT_META_AGENT);
            assert!(ResultMeta::parse(line.as_bytes()).is_err(), "{to}");
        }
    }

    /// N252's beat with its tiers, byte for byte: it round-trips, and the
    /// fields the ledger places by are where `spawn_node_avail` reads them.
    #[test]
    fn the_go_beat_with_its_tiers_round_trips() {
        use spawn_node_proto::heartbeat::{Beat, MountRole};
        let beat = Beat::parse(GO_BEAT_TIERS.as_bytes()).expect("N252's beat");
        assert_eq!(beat.to_bytes().unwrap(), GO_BEAT_TIERS.as_bytes());
        assert_eq!(
            (
                beat.tmpfs_budget_mb.free,
                beat.scratch_budget_mb.map(|scratch| scratch.free)
            ),
            (983_040, Some(2_097_152))
        );
        assert_eq!(
            beat.disks.iter().map(|disk| disk.role).collect::<Vec<_>>(),
            [MountRole::Root, MountRole::Data]
        );
        assert!(beat.unready_reasons.is_empty());
    }

    /// A ledger in a schema of its own.
    struct Ledger {
        store: PostgresStore,
        schema: spawn_postgres::testing::TestSchema,
    }

    impl Ledger {
        fn new(case: &str) -> Self {
            let schema = spawn_postgres::testing::TestSchema::new(case);
            let store = PostgresStore::connect_in_schema_with_options(
                schema.url(),
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect");
            Self { store, schema }
        }

        /// An admin connection to the ledger's schema.
        fn admin(&self) -> postgres::Client {
            let mut client = postgres::Client::connect(self.schema.url(), postgres::NoTls)
                .expect("an admin connection");
            client
                .batch_execute(&format!("set search_path to {}", self.schema))
                .unwrap();
            client
        }

        /// Enroll node `name` with `spec` and beat it once, as the gateway
        /// does; its id.
        fn node_with(&self, name: &str, seed: u8, spec: &Value) -> String {
            let token = [seed; 32];
            let pubkey = [seed.wrapping_add(100); 32];
            self.store
                .node_enroll_token(name, None, &token, 600_000)
                .expect("a token");
            let enrolled = self
                .store
                .node_gw_enroll(
                    &NodeEnroll {
                        token_sha256: &token,
                        pubkey: &pubkey,
                        boot_id: BOOT,
                        spec_sha256: SPEC_SHA,
                        spec,
                    },
                    |answer| answer["ok"] == true,
                )
                .expect("enroll");
            assert!(enrolled.committed, "{}", enrolled.answer);
            let node = enrolled.answer["node_id"].as_str().unwrap().to_string();
            let beat = json!({"v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
                              "capacities": {"agent_claude": {"free": 1, "total": 1}},
                              "tmpfs_budget_mb": {"free": 4096, "total": 4096},
                              "leases": [], "lease_results_pending": [],
                              "warm_bases": [], "edge": "timer"});
            let beaten = self
                .store
                .node_gw_beat(&node, BOOT, 1, &beat, |_| true)
                .expect("a beat");
            assert!(beaten.committed, "{}", beaten.answer);
            node
        }

        /// Enroll and beat node `name` with a stage-1 spec; its id.
        fn node(&self, name: &str) -> String {
            self.node_with(name, 7, &json!({"v": 1, "name": name, "holds": {}}))
        }

        /// Enroll an agent-runtime-2 node in an explicit scheduling `cell`
        /// with the probed spec and one ready beat advertising `free`
        /// `agent_claude` slots; returns its node id.
        fn node_agent_cell(&self, name: &str, seed: u8, cell: &str, free: u64) -> String {
            let token = [seed; 32];
            let pubkey = [seed.wrapping_add(100); 32];
            self.store
                .node_enroll_token(name, Some(cell), &token, 600_000)
                .expect("a cell token");
            let spec = json!({
                "v": 1, "name": name, "cell_id": cell,
                "labels": ["os:linux", SANDBOX_LABEL],
                "resources_total": {"cores": 32, "mem_mb": 128_000, "disk_mb": 1_000_000},
                "capacities_total": {SANDBOX_POOL: 4, "agent_claude": 8},
                "tmpfs_budget_mb": 16_384, "holds": {},
                "versions": {
                    "spawn-node": "ar5c",
                    HERDR_VERSION: "0.5.0",
                    AGENT_RUNTIME: AGENT_RUNTIME_VERSION,
                    AGENT_JAIL: "bwrap 0.9.0",
                },
            });
            let enrolled = self
                .store
                .node_gw_enroll(
                    &NodeEnroll {
                        token_sha256: &token,
                        pubkey: &pubkey,
                        boot_id: BOOT,
                        spec_sha256: SPEC_SHA,
                        spec: &spec,
                    },
                    |answer| answer["ok"] == true,
                )
                .expect("enroll");
            assert!(enrolled.committed, "{}", enrolled.answer);
            let node = enrolled.answer["node_id"].as_str().unwrap().to_string();
            let beat = json!({"v": 1, "cell_id": cell, "state": "idle",
                              "spec_sha256": SPEC_SHA,
                              "capacities": {"agent_claude": {"free": free, "total": 8}},
                              "tmpfs_budget_mb": {"free": 16_384, "total": 16_384},
                              "leases": [], "lease_results_pending": [],
                              "warm_bases": [], "edge": "timer"});
            let beaten = self
                .store
                .node_gw_beat(&node, BOOT, 1, &beat, |_| true)
                .expect("a beat");
            assert!(beaten.committed, "{}", beaten.answer);
            node
        }

        /// The job id whose `inputs.initial_prompt` is exactly `marker`.
        fn job_id_by_prompt(&self, marker: &str) -> String {
            let mut admin = self.admin();
            admin
                .query_one(
                    "select job_id from spawn_remote_jobs \
                      where spec -> 'inputs' ->> 'initial_prompt' = $1 \
                      order by enqueued_at_ms desc, job_id desc limit 1",
                    &[&marker],
                )
                .expect("the marker job")
                .get(0)
        }

        /// The raw job row as JSON.
        fn job_row(&self, job_id: &str) -> Value {
            self.admin()
                .query_one(
                    "select to_jsonb(j) as j from spawn_remote_jobs j where job_id = $1",
                    &[&job_id],
                )
                .unwrap()
                .get("j")
        }

        /// Count agent jobs carrying `recovered_from_job_id = old`.
        fn successor_count(&self, old: &str) -> i64 {
            self.admin()
                .query_one(
                    "select count(*) from spawn_remote_jobs \
                      where spec ->> 'recovered_from_job_id' = $1",
                    &[&old],
                )
                .unwrap()
                .get(0)
        }

        /// The `agent.observed` rows of session `session`, in order.
        fn observed(&self, session: &str) -> Vec<Value> {
            self.admin()
                .query(
                    "select kind from spawn_events
                      where session_id = $1 and event_name = 'agent.observed' order by id",
                    &[&session],
                )
                .unwrap()
                .iter()
                .map(|row| row.get(0))
                .collect()
        }
    }

    /// An agent job `job_id` of task 42 for `engine`: unattended (one
    /// engine slot and 32 GiB of L0) or attended on `attended_on` (its
    /// operator's own disk: no tmpfs).
    fn agent_job(job_id: &str, attended_on: Option<&str>) -> RemoteJobSpec {
        let mut cost = std::collections::BTreeMap::from([("agent_claude".to_string(), 1)]);
        // Unattended exactly when oneshot, charging its L0.
        let mode = if attended_on.is_none() {
            cost.insert("tmpfs_mb".to_string(), 32_768);
            "oneshot"
        } else {
            "interactive"
        };
        RemoteJobSpec {
            job_id: job_id.to_string(),
            kind: RemoteJobKind::Agent,
            cell_id: None,
            priority: None,
            judging_id: None,
            mission_id: Some(7),
            task_id: Some(42),
            spec: json!({"timeout_s": 14_400,
                         "inputs": {"engine": "claude", "terminal": job_id,
                                    "workspace": {"repo": "spawn", "base": BASE},
                                    "prompt_mode": mode,
                                    "initial_prompt": "Fix the failing test"}}),
            requires: std::collections::BTreeMap::new(),
            cost,
            base_commit: Some(BASE.to_string()),
            max_attempts: None,
            queue_wait_ms: None,
            attended_on: attended_on.map(str::to_string),
            required_labels: Vec::new(),
        }
    }

    /// The Go node's push, read and redacted as the gateway reads it, lands
    /// in `spawn_events` under the node's own name (`n252/t7`), once. A
    /// second push of the same entries is deduplicated. Its usage entry
    /// names no job (terminal `t7` is none), so it is dropped, counted.
    #[test]
    fn a_go_nodes_agent_events_land_in_spawn_events_once() {
        let ledger = Ledger::new("remote_agent_events");
        let node = ledger.node("n252");
        let push = NodeAgentEventsPush::parse(GO_PUSH.as_bytes()).expect("the Go node's push");
        let payload = ledger_payload(&push.events).expect("a ledger payload");
        let first = ledger
            .store
            .node_gw_agent_events(&node, BOOT, &push.terminal, &payload, |answer| {
                answer["ok"] == true
            })
            .expect("ingest");
        assert!(first.committed, "{}", first.answer);
        assert_eq!(first.answer["terminal_address"], "n252/t7");
        assert_eq!(first.answer["received"], 2);
        assert_eq!(first.answer["inserted"], 2);
        assert_eq!(
            (
                &first.answer["execution_id"],
                &first.answer["usage_inserted"],
                &first.answer["usage_dropped"]
            ),
            (&Value::Null, &json!(0), &json!(1))
        );
        let session = first.answer["session_id"].as_str().unwrap().to_string();
        let rows = ledger.observed(&session);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(
            rows.iter()
                .all(|row| row["detail"]["terminal_address"] == "n252/t7"),
            "{rows:?}"
        );
        assert_eq!(rows[1]["detail"]["event_kind"], agent::MODEL_USAGE);

        let again = ledger
            .store
            .node_gw_agent_events(&node, BOOT, &push.terminal, &payload, |answer| {
                answer["ok"] == true
            })
            .expect("ingest again");
        assert_eq!(again.answer["inserted"], 0);
        assert_eq!(again.answer["deduplicated"], 2);
        assert_eq!(ledger.observed(&session).len(), 2);

        let usage = agent::usage_of(&push).expect("well-formed usage");
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].name(), "model.usage");

        // A stale boot is refused before anything is written.
        let stale = ledger
            .store
            .node_gw_agent_events(
                &node,
                "ffffffffffffffffffffffffffffffff",
                &push.terminal,
                &payload,
                |_| true,
            )
            .expect("answered");
        assert_eq!(stale.answer["error"], "stale_boot");
        assert_eq!(ledger.observed(&session).len(), 2);
    }

    /// [`agent_job`] carrying a task's context pack (Phase 2A): its
    /// `inputs.context_digest` and the one `context_pack` artifact of that
    /// digest, as admission wants them together.
    fn packed_job(job_id: &str, attended_on: Option<&str>) -> RemoteJobSpec {
        let pack = format!("sha256:{}", "e".repeat(64));
        let mut job = agent_job(job_id, attended_on);
        job.spec["inputs"]["context_digest"] = json!(pack);
        job.spec["artifact_urls"] = json!([{"role": "context_pack", "digest": pack, "size": 2048,
                                            "url": format!("/node/v1/artifacts/{pack}")}]);
        job
    }

    /// The Rust and the SQL placement agree, row by row:
    /// `agent::eligible_for_context` is `Ok` exactly when
    /// `spawn_node_place` gives a cost, for an unattended job, for jobs
    /// attended on a node, and for one carrying a context pack (which a
    /// node older than Phase 2A is refused), with room to spare.
    #[test]
    fn agent_eligible_and_spawn_node_place_agree() {
        let ledger = Ledger::new("remote_agent_parity");
        let jobs = [
            ("agent-unattended-0001", None, false),
            ("agent-on-mac24-00001", Some("mac24"), false),
            ("agent-on-n252-000001", Some("n252"), false),
            ("agent-with-a-pack-01", None, true),
        ];
        for (job_id, attended_on, packed) in jobs {
            let job = if packed {
                packed_job(job_id, attended_on)
            } else {
                agent_job(job_id, attended_on)
            };
            ledger
                .store
                .remote_job_enqueue(&job)
                .expect("enqueue an agent job");
        }
        let linux = [SANDBOX_LABEL, "os:linux"];
        let rows: Vec<(&str, NodeSpec)> = vec![
            ("probed", spec_of("n252", 12, 8, &linux, &PROBED)),
            (
                "mac24",
                spec_of("mac24", 0, 1, &["os:darwin"], &PROBED[..3]),
            ),
            ("gates off", spec_of("n252", 0, 8, &linux, &PROBED)),
            ("no label", spec_of("n252", 12, 8, &["os:linux"], &PROBED)),
            ("no jail", spec_of("n252", 12, 8, &linux, &PROBED[..3])),
            ("empty jail", {
                let mut versions = PROBED;
                versions[3].1 = "";
                spec_of("n252", 12, 8, &linux, &versions)
            }),
            (
                "stage 1",
                spec_of("n252", 12, 8, &linux, &[PROBED[0], PROBED[1], PROBED[3]]),
            ),
            ("runtime 1", {
                let mut versions = PROBED;
                versions[2].1 = "1";
                spec_of("n252", 12, 8, &linux, &versions)
            }),
            (
                "no spawn-hc",
                spec_of("n252", 12, 8, &linux, &[PROBED[0], PROBED[2], PROBED[3]]),
            ),
            ("no engine", spec_of("n252", 12, 0, &linux, &PROBED)),
            ("no versions", spec_of("n252", 12, 8, &linux, &[])),
            // Phase 2A: everything an agent job needs, and no pack.
            (
                "no context pack",
                spec_of("n252", 12, 8, &linux, &PROBED[..4]),
            ),
        ];
        let avail = json!({"agent_claude": 8, "gate_sandbox": 12,
                           "tmpfs_mb": 1_048_576, "scratch_mb": 0});
        let mut admin = ledger.admin();
        let mut checked = 0;
        for (row, spec) in &rows {
            let spec_json = serde_json::to_value(spec).unwrap();
            for (job_id, attended_on, packed) in jobs {
                let attendance = attended_on
                    .map_or(Attendance::Unattended, |node| Attendance::Attended { node });
                let rust = agent::eligible_for_context(spec, "claude", attendance, packed);
                // The placement, and the 5A filter the beat's scan applies
                // before its limit.
                let answer = admin
                    .query_one(
                        "select p.o_cost is not null, spawn_node_admits($1, $2, j)
                           from spawn_remote_jobs j
                          cross join lateral spawn_node_place($1, $2, $3, '{}'::text[], 0, j) p
                          where j.job_id = $4",
                        &[&spec.name, &spec_json, &avail, &job_id],
                    )
                    .expect("spawn_node_place");
                let (placed, admitted): (bool, bool) = (answer.get(0), answer.get(1));
                assert_eq!(placed, rust.is_ok(), "{row}, {job_id}: Rust says {rust:?}");
                assert_eq!(admitted, rust.is_ok(), "{row}, {job_id}: admits");
                checked += 1;
            }
        }
        assert_eq!(checked, rows.len() * jobs.len());
        // Not vacuous: both answers occur.
        let probed = &rows[0].1;
        assert_eq!(
            agent::eligible(probed, "claude", Attendance::Unattended),
            Ok(())
        );
        assert_eq!(
            agent::eligible(&rows[1].1, "claude", Attendance::Unattended),
            Err(Ineligible::Unisolated)
        );
    }

    /// Phase 2A: a node that unpacks no context pack runs every agent job
    /// that carries none, and no job that carries one; a node that does
    /// runs both.
    #[test]
    fn a_node_older_than_phase_2a_takes_only_the_jobs_with_no_pack() {
        let linux = [SANDBOX_LABEL, "os:linux"];
        let older = spec_of("n252", 12, 8, &linux, &PROBED[..4]);
        let packing = spec_of("n252", 12, 8, &linux, &PROBED);
        assert!(!agent::supports_context_pack(&older));
        assert!(agent::supports_context_pack(&packing));
        for (spec, packed, want) in [
            (&older, false, Ok(())),
            (&older, true, Err(Ineligible::NoContextPack)),
            (&packing, false, Ok(())),
            (&packing, true, Ok(())),
        ] {
            assert_eq!(
                agent::eligible_for_context(spec, "claude", Attendance::Unattended, packed),
                want,
                "{}, pack {packed}",
                spec.name
            );
        }
        // The pack is asked of nothing else: an older node is refused for
        // want of the pack only, never for want of the jail.
        assert_eq!(
            agent::eligible(&older, "claude", Attendance::Unattended),
            Ok(())
        );
    }

    /// Phase 2A recovery: a job carrying a context pack is recovered only
    /// onto a node that unpacks one. The planner's candidates drop a node
    /// older than Phase 2A (agent runtime 2, jail and sandbox label and all,
    /// but no `versions["context-pack"]`), and an explicit `--target-node`
    /// naming it is refused before any SQL; the same job carrying no pack
    /// recovers onto it exactly as before. `rank_nodes_for_agent` itself is
    /// pack-blind (it reads `agent::eligible`), which is why the recovery
    /// seam applies the gate.
    #[test]
    fn recovery_takes_a_pack_bearing_job_only_to_a_node_that_unpacks_one() {
        let linux = [SANDBOX_LABEL, "os:linux"];
        let packing =
            serde_json::to_value(spec_of("n252", 12, 8, &linux, &PROBED)).expect("a spec");
        let older =
            serde_json::to_value(spec_of("n199", 12, 8, &linux, &PROBED[..4])).expect("a spec");
        let packing_id = "a".repeat(64);
        let older_id = "b".repeat(64);
        let nodes = vec![
            health_node_fixture(
                &packing_id,
                "n252",
                NodeStatus::Active,
                false,
                false,
                false,
                Some(packing),
            ),
            health_node_fixture(
                &older_id,
                "n199",
                NodeStatus::Active,
                false,
                false,
                false,
                Some(older),
            ),
        ];
        // What `recover_report` ranks: the cell's candidates, filtered by
        // whether the old job carries a pack of its own.
        let ranked = |needs_context_pack: bool| -> Vec<String> {
            nodes
                .iter()
                .filter_map(|node| super::node_v1_to_candidate(node, "claude"))
                .filter(|candidate| {
                    !needs_context_pack || agent::supports_context_pack(&candidate.spec)
                })
                .map(|candidate| candidate.name.clone())
                .collect()
        };
        assert_eq!(ranked(false), ["n252", "n199"], "no pack ranks both");
        assert_eq!(
            ranked(true),
            ["n252"],
            "a pack ranks the node that unpacks it"
        );
        // The same gate on an explicit `--target-node`, before any SQL.
        let explicit = |wanted: &str, needs_context_pack: bool| {
            super::resolve_explicit_recovery_target(
                &nodes,
                wanted,
                "agent-with-a-pack-01",
                "c0",
                "claude",
                Attendance::Unattended,
                Some(BASE),
                &[],
                None,
                needs_context_pack,
            )
        };
        let refused = explicit("n199", true).expect_err("the older node is refused");
        assert!(refused.contains("unpacks no context pack"), "{refused}");
        assert_eq!(
            explicit("n199", false).expect("a job with no pack, as before"),
            older_id
        );
        assert_eq!(
            explicit("n252", true).expect("the node that unpacks one"),
            packing_id
        );
    }

    /// N252's beat places an unattended agent job on L0 while its RAM tier
    /// has room, and spills the next to L1 (`scratch_mb`) when it has none:
    /// the grant carries the chosen cost, the row keeps its own.
    #[test]
    fn the_go_beat_places_an_agent_on_l0_then_spills_it_to_l1() {
        let ledger = Ledger::new("remote_agent_tiers");
        let spec = serde_json::to_value(spec_of(
            "n252",
            12,
            8,
            &[SANDBOX_LABEL, "os:linux"],
            &PROBED,
        ))
        .unwrap();
        let node = ledger.node_with("n252", 11, &spec);
        for job_id in [JOB, "agent-0123456789ab-second01"] {
            ledger
                .store
                .remote_job_enqueue(&agent_job(job_id, None))
                .expect("enqueue");
        }
        // The fixture beats under a zero spec digest; this node's is SPEC_SHA.
        let mut tiers: Value = serde_json::from_str(GO_BEAT_TIERS).unwrap();
        tiers["spec_sha256"] = json!(SPEC_SHA);
        let grants = |answer: &Value| -> Vec<(String, Value)> {
            answer["grants"]
                .as_array()
                .expect("grants")
                .iter()
                .map(|grant| {
                    (
                        grant["job_id"].as_str().unwrap().to_string(),
                        grant["cost"].clone(),
                    )
                })
                .collect()
        };
        let first = ledger
            .store
            .node_gw_beat(&node, BOOT, 2, &tiers, |_| true)
            .expect("a beat")
            .answer;
        assert_eq!(first["ok"], true, "{first}");
        // Two grants an answer at most: both fit L0 here.
        assert_eq!(
            grants(&first),
            [
                (
                    JOB.to_string(),
                    json!({"agent_claude": 1, "tmpfs_mb": 32_768})
                ),
                (
                    "agent-0123456789ab-second01".to_string(),
                    json!({"agent_claude": 1, "tmpfs_mb": 32_768})
                ),
            ]
        );

        ledger
            .store
            .remote_job_enqueue(&agent_job("agent-0123456789ab-third001", None))
            .expect("enqueue");
        let mut full = tiers.clone();
        full["tmpfs_budget_mb"]["free"] = json!(0);
        full["leases"] = json!([{"job_id": JOB, "lease_epoch": 1},
                                {"job_id": "agent-0123456789ab-second01", "lease_epoch": 1}]);
        let second = ledger
            .store
            .node_gw_beat(&node, BOOT, 3, &full, |_| true)
            .expect("a beat")
            .answer;
        assert_eq!(
            grants(&second),
            [(
                "agent-0123456789ab-third001".to_string(),
                json!({"agent_claude": 1, "scratch_mb": 32_768})
            )]
        );
        let row = ledger
            .store
            .remote_job("agent-0123456789ab-third001")
            .unwrap()
            .unwrap();
        assert_eq!(row.cost, json!({"agent_claude": 1, "tmpfs_mb": 32_768}));

        // No L0 and no L1 left: nothing.
        ledger
            .store
            .remote_job_enqueue(&agent_job("agent-0123456789ab-fourth01", None))
            .expect("enqueue");
        let mut exhausted = full;
        exhausted["scratch_budget_mb"]["free"] = json!(0);
        exhausted["leases"]
            .as_array_mut()
            .unwrap()
            .push(json!({"job_id": "agent-0123456789ab-third001", "lease_epoch": 1}));
        let third = ledger
            .store
            .node_gw_beat(&node, BOOT, 4, &exhausted, |_| true)
            .expect("a beat")
            .answer;
        assert_eq!(grants(&third), []);
    }

    /// A terminal named after an agent job the node holds is that job's
    /// execution: its events carry `execution_id = exec_<job_id>`, its
    /// usage is recorded once under it (its message the job's own), and
    /// the cost fold gives the job's task.
    #[test]
    fn an_agent_jobs_usage_reaches_the_cost_fold_under_its_task() {
        let ledger = Ledger::new("remote_agent_cost");
        let spec = serde_json::to_value(spec_of(
            "n252",
            12,
            8,
            &[SANDBOX_LABEL, "os:linux"],
            &PROBED,
        ))
        .unwrap();
        let node = ledger.node_with("n252", 13, &spec);
        ledger
            .store
            .remote_job_enqueue(&agent_job(JOB, None))
            .expect("enqueue");
        // The fixture beats under a zero spec digest; this node's is SPEC_SHA.
        let mut tiers: Value = serde_json::from_str(GO_BEAT_TIERS).unwrap();
        tiers["spec_sha256"] = json!(SPEC_SHA);
        let leased = ledger
            .store
            .node_gw_beat(&node, BOOT, 2, &tiers, |_| true)
            .expect("a beat")
            .answer;
        assert_eq!(leased["grants"][0]["job_id"], JOB, "{leased}");

        let push = GO_PUSH.replace(r#""terminal":"t7""#, &format!(r#""terminal":"{JOB}""#));
        let push = NodeAgentEventsPush::parse(push.as_bytes()).expect("a push");
        let payload = ledger_payload(&push.events).expect("a ledger payload");
        for round in 0..2 {
            let answer = ledger
                .store
                .node_gw_agent_events(&node, BOOT, &push.terminal, &payload, |answer| {
                    answer["ok"] == true
                })
                .expect("ingest")
                .answer;
            assert_eq!(answer["execution_id"], format!("exec_{JOB}"), "{answer}");
            assert_eq!(
                (&answer["usage_inserted"], &answer["usage_dropped"]),
                (&json!(1 - round), &json!(0)),
                "{answer}"
            );
        }
        let mut admin = ledger.admin();
        let rows: Vec<(String, Option<String>)> = admin
            .query(
                "select event_name, execution_id from spawn_events
                  where session_id like 'session_term_%' order by id",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        let job = Some(format!("exec_{JOB}"));
        assert_eq!(
            rows,
            [
                ("agent.observed".to_string(), job.clone()),
                ("agent.observed".to_string(), job.clone()),
                ("model.usage".to_string(), job),
            ]
        );
        // Priced: 1200 in, 340 out, 5000 cache written, 80000 cache read
        // at 15 / 75 / 18.75 / 1.5 USD a million tokens is 257 250 µUSD.
        let prices = json!({"claude-opus-5-5": {"input": 15, "output": 75,
                                                "cache_write": 18.75, "cache_read": 1.5}});
        ledger.store.cost_record(&prices).expect("the cost fold");
        let folded: Vec<(String, Option<i64>, String, Option<i64>)> = admin
            .query(
                "select message_id, task_id, execution_id, (usd * 1000000)::bigint
                   from spawn_cost_messages",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect();
        assert_eq!(
            folded,
            [(
                format!("remote:{JOB}:msg_01"),
                Some(42),
                format!("exec_{JOB}"),
                Some(257_250)
            )]
        );

        // A malformed usage entry is refused whole, before anything is written.
        let mut bad = payload;
        bad["usage"][0]["kind"]["detail"]["input_tokens"] = json!("1200");
        let refused = ledger
            .store
            .node_gw_agent_events(&node, BOOT, &push.terminal, &bad, |_| true)
            .expect("answered")
            .answer;
        assert_eq!(refused["error"], "bad_request", "{refused}");
    }

    /// Enroll N252, queue the agent jobs `jobs` (each with its task), lease
    /// them in one beat and push the Go node's events (one model call,
    /// `msg_01`) from each job's terminal.
    fn lease_and_push(ledger: &Ledger, jobs: &[(&str, i64)]) {
        let spec = serde_json::to_value(spec_of(
            "n252",
            12,
            8,
            &[SANDBOX_LABEL, "os:linux"],
            &PROBED,
        ))
        .unwrap();
        let node = ledger.node_with("n252", 14, &spec);
        for (job, task) in jobs {
            let mut queued = agent_job(job, None);
            queued.task_id = Some(*task);
            ledger.store.remote_job_enqueue(&queued).expect("enqueue");
        }
        let mut tiers: Value = serde_json::from_str(GO_BEAT_TIERS).unwrap();
        tiers["spec_sha256"] = json!(SPEC_SHA);
        let leased = ledger
            .store
            .node_gw_beat(&node, BOOT, 2, &tiers, |_| true)
            .expect("a beat")
            .answer;
        assert_eq!(
            leased["grants"].as_array().map(Vec::len),
            Some(jobs.len()),
            "{leased}"
        );
        for (job, _) in jobs {
            let push = GO_PUSH.replace(r#""terminal":"t7""#, &format!(r#""terminal":"{job}""#));
            let push = NodeAgentEventsPush::parse(push.as_bytes()).expect("a push");
            let payload = ledger_payload(&push.events).expect("a ledger payload");
            let answer = ledger
                .store
                .node_gw_agent_events(&node, BOOT, job, &payload, |answer| answer["ok"] == true)
                .expect("ingest")
                .answer;
            assert_eq!(answer["usage_inserted"], 1, "{answer}");
        }
    }

    /// Two remote jobs, and a local session, whose engines name the same
    /// message: three calls in the cost fold, each under its own task.
    /// The remote events read back through the typed log as every reader
    /// of it reads them (an execution id, source `usage`).
    #[test]
    fn remote_calls_fold_apart_and_read_back_typed() {
        use spawn_core::event::{EventKind, GlobalPosition, Source};
        use spawn_core::port::EventLog as _;

        const OTHER: &str = "agent-0123456789abcdee";
        let ledger = Ledger::new("remote_agent_apart");
        lease_and_push(&ledger, &[(JOB, 42), (OTHER, 43)]);
        let mut admin = ledger.admin();
        admin
            .query(
                "select * from spawn_append_trusted('agent_local', 'session_local',
                     'exec_local-1', 'claude', 'local-1', $1)",
                &[&json!({"name": "model.usage", "detail": {
                    "message_id": "msg_01", "model": "claude-opus-5-5", "at_ms": 1,
                    "input_tokens": 1, "output_tokens": 1, "cache_write_tokens": 0,
                    "cache_read_tokens": 0}})],
            )
            .expect("a local call");
        ledger.store.cost_record(&json!({})).expect("the cost fold");
        let folded: Vec<(String, Option<i64>, String)> = admin
            .query(
                "select message_id, task_id, execution_id from spawn_cost_messages
                  order by message_id",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        let call =
            |message: String, task: Option<i64>, execution: String| (message, task, execution);
        assert_eq!(
            folded,
            [
                call("msg_01".into(), None, "exec_local-1".into()),
                call(
                    format!("remote:{OTHER}:msg_01"),
                    Some(43),
                    format!("exec_{OTHER}")
                ),
                call(
                    format!("remote:{JOB}:msg_01"),
                    Some(42),
                    format!("exec_{JOB}")
                ),
            ]
        );

        let records = ledger
            .store
            .read_global(GlobalPosition(0), 1000)
            .expect("the log reads back typed");
        let usage: Vec<(String, String)> = records
            .iter()
            .filter(|record| record.event.source == Source::Usage)
            .map(|record| {
                let EventKind::ModelUsage { message_id, .. } = &record.event.kind else {
                    panic!("usage is model.usage: {record:?}");
                };
                let execution = record.event.execution_id.as_ref().expect("an execution");
                (execution.as_str().to_string(), message_id.clone())
            })
            .collect();
        assert_eq!(
            usage,
            [
                (format!("exec_{JOB}"), format!("remote:{JOB}:msg_01")),
                (format!("exec_{OTHER}"), format!("remote:{OTHER}:msg_01")),
            ]
        );
    }

    /// PR #400's CLI surface against the live ledger: parse the runtime-2
    /// flags, enqueue an unattended job (the 40-hex base commit is required,
    /// deterministic rank pins the first eligible node), read its status,
    /// confirm recover fails closed without a durable checkpoint, and then
    /// enqueue an attended job pinned by name to the named operator node
    /// with no L0 tier charge.
    /// flag parsing, the live-ledger enqueue/status/recover sequence and the
    /// attended pin assertions in one scenario.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn cli_parse_enqueue_status_and_recover_work_end_to_end() {
        let parsed = super::parse_enqueue_args(&[
            "--engine".into(),
            "claude".into(),
            "--base-commit".into(),
            BASE.into(),
            "--workspace-repo".into(),
            "spawn".into(),
            "--model".into(),
            "claude-opus-5-5".into(),
            "--prompt".into(),
            "ship PR3".into(),
            "--json".into(),
        ])
        .expect("parse enqueue args");
        assert_eq!(parsed.engine.as_deref(), Some("claude"));
        assert_eq!(parsed.base_commit.as_deref(), Some(BASE));
        assert_eq!(parsed.workspace_repo.as_deref(), Some("spawn"));
        assert_eq!(parsed.model.as_deref(), Some("claude-opus-5-5"));
        assert!(parsed.json_out);
        assert!(super::parse_enqueue_args(&["--engine".into(), "BadCap".into()]).is_err());
        assert!(
            super::parse_enqueue_args(&[
                "--engine".into(),
                "claude".into(),
                "--base-commit".into(),
                "zzz".into(),
            ])
            .is_err()
        );
        assert!(
            super::parse_enqueue_args(&[
                "--engine".into(),
                "claude".into(),
                "--attendance".into(),
                "bogus".into(),
            ])
            .is_err()
        );

        let ledger = Ledger::new("ra400_cli_e2e");
        let versions = json!({
            "spawn-node": "ar5c",
            HERDR_VERSION: "0.5.0",
            AGENT_RUNTIME: AGENT_RUNTIME_VERSION,
            AGENT_JAIL: "bwrap 0.9.0",
        });
        let spec_a = json!({
            "v": 1, "name": "cli-node-a", "cell_id": "c0",
            "labels": ["os:linux", SANDBOX_LABEL],
            "resources_total": {"cores": 32, "mem_mb": 128_000, "disk_mb": 1_000_000},
            "capacities_total": {SANDBOX_POOL: 4, "agent_claude": 2},
            "tmpfs_budget_mb": 16_384, "holds": {},
            "versions": versions,
        });
        let spec_b = json!({
            "v": 1, "name": "cli-node-b", "cell_id": "c0",
            "labels": ["os:linux", SANDBOX_LABEL],
            "resources_total": {"cores": 32, "mem_mb": 128_000, "disk_mb": 1_000_000},
            "capacities_total": {SANDBOX_POOL: 4, "agent_claude": 2},
            "tmpfs_budget_mb": 16_384, "holds": {},
            "versions": versions,
        });
        let node_a = ledger.node_with("cli-node-a", 41, &spec_a);
        let node_b = ledger.node_with("cli-node-b", 42, &spec_b);
        assert_ne!(node_a, node_b);

        // Runtime 2 requires the 40-hex base commit before any store write.
        assert!(
            super::run_enqueue(&ledger.store, &["--engine".into(), "claude".into()]).is_err(),
            "base-commit required"
        );

        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--json".into(),
                ],
            )
            .expect("enqueue via cli"),
            0
        );
        let recent = ledger
            .store
            .remote_jobs_recent(RemoteJobKind::Agent, 5)
            .expect("recent agent jobs");
        assert_eq!(recent.len(), 1);
        let job_id = recent[0].job_id.clone();

        let mut admin = ledger.admin();
        let row: Value = admin
            .query_one(
                "select to_jsonb(j) as j from spawn_remote_jobs j where job_id = $1",
                &[&job_id],
            )
            .unwrap()
            .get("j");
        assert_eq!(row["spec"]["inputs"]["terminal"], job_id);
        assert_eq!(row["spec"]["inputs"]["workspace"]["base"], BASE);
        assert_eq!(row["spec"]["inputs"]["workspace"]["repo"], "spawn");
        assert_eq!(row["spec"]["inputs"]["prompt_mode"], "oneshot");
        assert_eq!(row["cost"]["agent_claude"], 1);
        assert_eq!(row["cost"]["tmpfs_mb"], 32_768);
        // R2-2/R2-3: the fleet arm inherits the deterministic winner's cell
        // (equal profiles and beats -> name sort pins cli-node-a for ranking)
        // but leaves `target_node_id` absent so a host fault can fail over.
        assert_eq!(row["cell_id"].as_str(), Some("c0"));
        assert!(
            row["spec"].get("target_node_id").is_none(),
            "fleet enqueue must not pin: {}",
            row["spec"]
        );
        assert!(row["attended_on"].is_null());

        assert_eq!(
            super::run_status(
                &ledger.store,
                &["--job-id".into(), job_id.clone(), "--json".into()]
            )
            .expect("status single"),
            0
        );
        assert!(
            super::run_recover(&ledger.store, &["--job-id".into(), job_id.clone()]).is_err(),
            "recover fails closed without a durable checkpoint"
        );

        // Attended dispatch is pinned by name to the operator node and
        // carries no L0 tmpfs tier (the operator's own disk).
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-node-b".into(),
                    "--json".into(),
                ],
            )
            .expect("attended enqueue via cli"),
            0
        );
        let recent = ledger
            .store
            .remote_jobs_recent(RemoteJobKind::Agent, 5)
            .expect("recent agent jobs");
        assert_eq!(recent.len(), 2);
        let attended_id = recent[0].job_id.clone(); // newest first
        let row2: Value = admin
            .query_one(
                "select to_jsonb(j) as j from spawn_remote_jobs j where job_id = $1",
                &[&attended_id],
            )
            .unwrap()
            .get("j");
        assert_eq!(row2["attended_on"], "cli-node-b");
        assert_eq!(row2["cell_id"].as_str(), Some("c0"));
        assert_eq!(row2["spec"]["inputs"]["prompt_mode"], "interactive");
        assert!(row2["cost"].get("tmpfs_mb").is_none());
        assert_eq!(
            row2["spec"]["target_node_id"].as_str(),
            Some(node_b.as_str())
        );
    }

    /// Build a full [`NodeV1`] fixture for the R2-4 health seam; only the
    /// health-relevant flags vary.
    fn health_node_fixture(
        id: &str,
        name: &str,
        status: NodeStatus,
        drained: bool,
        degraded: bool,
        lost_recorded: bool,
        spec: Option<Value>,
    ) -> NodeV1 {
        NodeV1 {
            name: name.to_string(),
            node_id: Some(id.to_string()),
            cell_id: "c0".to_string(),
            status,
            drained,
            degraded,
            lost_recorded,
            host_fault_strikes: 0,
            boot_id: Some(BOOT.to_string()),
            beat_seq: 1,
            last_beat_ms: Some(1_764_400_000_000),
            spec_sha256: Some(SPEC_SHA.to_string()),
            spec,
            warm_bases: vec![BASE.to_string()],
            power: None,
            build_sha: None,
            node_version: None,
            load1_milli: Some(500),
            mem_available_mb: Some(1_500_000),
            mem_total_bytes: None,
            mem_avail_bytes: None,
            tmpfs_free_mb: None,
            tmpfs_total_mb: None,
            capacities: Some(json!({"agent_claude": {"free": 8, "total": 8}})),
            spec_matched: true,
            beat_state: Some("idle".to_string()),
            unready_reasons: Vec::new(),
            root_disk_misuse: false,
            scratch_free_mb: None,
            scratch_total_mb: None,
            ephemeral_ram_budget_bytes: None,
            disks: Vec::new(),
            upgrade: None,
        }
    }

    fn r2_checkpoint_state(origin_id: &str, native: Option<&str>) -> RemoteCheckpointState {
        RemoteCheckpointState {
            job_id: "agent-r24-pure-0001".to_string(),
            lease_epoch: 1,
            turn_seq: 2,
            node_id: origin_id.to_string(),
            snapshot_digest: format!("sha256:{}", "aa".repeat(32)),
            tree_digest: format!("sha256:{}", "bb".repeat(32)),
            context_bundle_digest: None,
            transcript_tail_digest: None,
            native_session_id: native.map(str::to_string),
            summary: Some("r2-4".to_string()),
            recorded_at_ms: 1_764_400_000_000,
        }
    }

    /// R2-4: `origin_health_for_job` implements the exact arm order and the
    /// classified health drives the closed planner to the same-host plans
    /// (the pre-R2 catch-all mapped every active origin to LostOrRevoked and
    /// made HotAdopt/NativeResume unreachable).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r2_4_origin_health_arms_drive_same_host_plans() {
        let origin_id = "a".repeat(64);
        let spec_value = serde_json::to_value(spec_of(
            "cli-op",
            4,
            8,
            &["os:linux", SANDBOX_LABEL],
            &PROBED,
        ))
        .expect("spec json");
        let active = health_node_fixture(
            &origin_id,
            "cli-op",
            NodeStatus::Active,
            false,
            false,
            false,
            Some(spec_value.clone()),
        );
        let nodes = vec![active.clone()];

        let leased = RemoteJobProgress::Leased {
            node_id: origin_id.clone(),
            leased_at_ms: 1,
            lease_expires_ms: 2,
        };
        // R4-1 strict conjunction: now_ms=1 < expiry=2, checkpoint epoch 1
        // matches the job's current lease epoch 1 -> live adoptable lease.
        assert_eq!(
            super::origin_health_for_job(&nodes, &origin_id, &leased, &[], 1, Some(1), 1),
            HostHealth::Online {
                terminal_alive: true
            }
        );
        // R3-3: an excluded origin (a prior host fault) classifies Fenced
        // even though the node row is active and the job is still Leased;
        // a different excluded id does not affect this origin.
        assert_eq!(
            super::origin_health_for_job(
                &nodes,
                &origin_id,
                &leased,
                std::slice::from_ref(&origin_id),
                1,
                Some(1),
                1,
            ),
            HostHealth::Fenced
        );
        assert_eq!(
            super::origin_health_for_job(
                &nodes,
                &origin_id,
                &leased,
                &["other-node".to_string()],
                1,
                Some(1),
                1,
            ),
            HostHealth::Online {
                terminal_alive: true
            }
        );
        for progress in [
            RemoteJobProgress::Queued {
                queue_deadline_ms: None,
            },
            RemoteJobProgress::DeadLetter,
        ] {
            assert_eq!(
                super::origin_health_for_job(&nodes, &origin_id, &progress, &[], 1, Some(1), 1),
                HostHealth::Online {
                    terminal_alive: false
                }
            );
        }
        assert_eq!(
            super::origin_health_for_job(
                &nodes,
                &origin_id,
                &RemoteJobProgress::Cancelled,
                &[],
                1,
                Some(1),
                1,
            ),
            HostHealth::Fenced
        );
        // No origin row at all.
        assert_eq!(
            super::origin_health_for_job(&nodes, "missing-node", &leased, &[], 1, Some(1), 1),
            HostHealth::LostOrRevoked
        );
        // Non-active, lost-recorded and degraded all collapse to LostOrRevoked.
        for (status, drained, degraded, lost) in [
            (NodeStatus::Revoked, false, false, false),
            (NodeStatus::Active, false, false, true),
            (NodeStatus::Active, false, true, false),
        ] {
            let node = health_node_fixture(
                &origin_id,
                "cli-op",
                status,
                drained,
                degraded,
                lost,
                Some(spec_value.clone()),
            );
            assert_eq!(
                super::origin_health_for_job(&[node], &origin_id, &leased, &[], 1, Some(1), 1),
                HostHealth::LostOrRevoked,
                "status={status:?} drained={drained} degraded={degraded} lost={lost}"
            );
        }
        // Drain is its own arm (after the LostOrRevoked flags).
        let drained_node = health_node_fixture(
            &origin_id,
            "cli-op",
            NodeStatus::Active,
            true,
            false,
            false,
            Some(spec_value),
        );
        assert_eq!(
            super::origin_health_for_job(&[drained_node], &origin_id, &leased, &[], 1, Some(1), 1),
            HostHealth::Drained
        );

        // Plan wiring through the CLI's NodeV1 -> NodeCandidate seam.
        let candidate = super::node_v1_to_candidate(&active, "claude")
            .expect("the active operator converts to a candidate");
        let candidates = vec![candidate];
        let ckpt = r2_checkpoint_state(&origin_id, Some("nat-cli-op-7"));

        let hot = plan_recovery(
            &origin_id,
            HostHealth::Online {
                terminal_alive: true,
            },
            Some(&ckpt),
            &candidates,
            "claude",
            Attendance::Unattended,
            Some(BASE),
        );
        assert!(
            matches!(
                hot,
                RemoteRecoveryPlan::SameHostHotAdopt {
                    ref node_id,
                    ref job_id,
                    lease_epoch: 1,
                    turn_seq: 2,
                    native_session_id: Some(ref nat),
                } if node_id == &origin_id
                    && job_id == "agent-r24-pure-0001"
                    && nat == "nat-cli-op-7"
            ),
            "{hot:?}"
        );

        // R4-2: an UNATTENDED job whose terminal is dead but whose checkpoint
        // carries a native session id must NOT plan SameHostNativeResume —
        // the SQL runtime-2 contract requires unattended jobs to be
        // `prompt_mode='oneshot'` with a null resume id. It falls through to
        // the deterministic cross-host rank; with only the healthy origin
        // candidate present the failover target is that same node (a fresh
        // oneshot job, not a native resume).
        let unattended_failover = plan_recovery(
            &origin_id,
            HostHealth::Online {
                terminal_alive: false,
            },
            Some(&ckpt),
            &candidates,
            "claude",
            Attendance::Unattended,
            Some(BASE),
        );
        assert!(
            matches!(
                unattended_failover,
                RemoteRecoveryPlan::CrossHostCheckpointFailover {
                    ref target,
                    turn_seq: 2,
                    ..
                } if target.node_id == origin_id
            ),
            "unattended dead-terminal job must cross-host fail over, never native-resume: \
             {unattended_failover:?}"
        );

        // R2-4's headline: an attended job on its healthy operator node plans
        // same-host resume rather than NoEligibleNode / cross-host failover.
        let attended_resume = plan_recovery(
            &origin_id,
            HostHealth::Online {
                terminal_alive: false,
            },
            Some(&ckpt),
            &candidates,
            "claude",
            Attendance::Attended { node: "cli-op" },
            Some(BASE),
        );
        assert!(
            matches!(
                attended_resume,
                RemoteRecoveryPlan::SameHostNativeResume { .. }
            ),
            "healthy attended operator must resume on its own node: {attended_resume:?}"
        );
    }

    /// A grant/renewal beat advertising the runtime-2 spec sha, `free`
    /// agent_claude slots and the leases this node currently holds (echoed at
    /// their granted epochs so reconciliation renews rather than fences).
    fn r3_beat(free: u64, leases: &[(&str, i64)], tmpfs_free: u64) -> Value {
        let lease_list: Vec<Value> = leases
            .iter()
            .map(|(job_id, epoch)| {
                json!({"job_id": job_id, "lease_epoch": epoch,
                       "phase": "running", "elapsed_s": 5})
            })
            .collect();
        json!({"v": 1, "cell_id": "c0", "state": "idle",
               "spec_sha256": SPEC_SHA,
               "capacities": {"agent_claude": {"free": free, "total": 8}},
               "tmpfs_budget_mb": {"free": tmpfs_free, "total": 1_048_576},
               "leases": lease_list, "lease_results_pending": [],
               "warm_bases": [], "edge": "timer"})
    }

    /// The `(job_id, lease_epoch)` pairs of a beat answer's grants.
    fn r3_grant_pairs(answer: &Value) -> Vec<(String, i64)> {
        answer["grants"]
            .as_array()
            .expect("grants")
            .iter()
            .map(|grant| {
                (
                    grant["job_id"].as_str().expect("job id").to_string(),
                    grant["lease_epoch"].as_i64().expect("epoch"),
                )
            })
            .collect()
    }

    /// Record one durable checkpoint, optionally carrying the engine-native
    /// session id that drives same-host resume.
    fn r3_checkpoint(
        ledger: &Ledger,
        node: &str,
        job: &str,
        epoch: i64,
        turn: i64,
        key: &str,
        native: Option<&str>,
    ) {
        let mut payload = json!({
            "turn_seq": turn,
            "snapshot_digest": format!("sha256:{}", "aa".repeat(32)),
            "tree_digest": format!("sha256:{}", "bb".repeat(32)),
            "git_oid": "cc".repeat(20),
            "source_event_id": format!("evt-{key}"),
            "idempotency_key": format!("idem-{key}"),
            "summary": "R3 CLI recovery checkpoint",
        });
        if let Some(native) = native {
            payload["native_session_id"] = json!(native);
        }
        let res = ledger
            .store
            .node_gw_checkpoint(node, BOOT, job, epoch, &payload, |v| v["ok"] == true)
            .expect("checkpoint call");
        assert!(res.committed, "checkpoint committed: {}", res.answer);
    }

    /// The single successor id of `old` (the test asserts the count first).
    fn r3_successor_id(ledger: &Ledger, old: &str) -> String {
        ledger
            .admin()
            .query_one(
                "select job_id from spawn_remote_jobs \
                  where spec ->> 'recovered_from_job_id' = $1",
                &[&old],
            )
            .unwrap()
            .get(0)
    }

    /// The runtime-2 problem predicate verdict for a stored job row.
    fn r3_problem(ledger: &Ledger, job_id: &str) -> Option<String> {
        ledger
            .admin()
            .query_one(
                "select spawn_remote_agent_job_problem(to_jsonb(j)) \
                   from spawn_remote_jobs j where job_id = $1",
                &[&job_id],
            )
            .unwrap()
            .get(0)
    }

    /// R3-4 Case A: a LIVE leased attended job on its healthy operator plans
    /// `SameHostHotAdopt`; `recover_report` returns `Adopted` and the CLI
    /// printer exits 0 with NO SQL recover call, fence, successor or recovery
    /// event. The lease stays at epoch 1 on the operator, and a following
    /// beat echoing it renews the lease with an empty answer `fenced` list.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r3_cli_hot_adopt_live_lease_is_in_place_without_sql() {
        let ledger = Ledger::new("ra400_r3_hot");
        let op = ledger.node_agent_cell("cli-r3-hot-op", 81, "c0", 8);

        let marker = "r3-hot-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-r3-hot-op".into(),
                    "--prompt".into(),
                    marker.into(),
                    "--json".into(),
                ],
            )
            .expect("attended enqueue"),
            0
        );
        let old_id = ledger.job_id_by_prompt(marker);

        // Seq 2 grant beat (empty leases): the attended lease is granted epoch 1.
        let grant = ledger
            .store
            .node_gw_beat(&op, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("grant beat");
        assert!(grant.committed, "{}", grant.answer);
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(old_id.clone(), 1)]);
        r3_checkpoint(&ledger, &op, &old_id, 1, 1, "r3-hot", Some("nat-r3-hot-1"));

        // The seam reports the in-place adoption directly.
        let args = super::parse_recover_args(&["--job-id".into(), old_id.clone(), "--json".into()])
            .expect("args");
        let report = super::recover_report(&ledger.store, &args).expect("hot adopt report");
        match report {
            super::RecoverReport::Adopted {
                plan,
                old_job_id,
                node_id,
                lease_epoch,
                turn_seq,
            } => {
                assert_eq!(old_job_id, old_id);
                assert_eq!(node_id, op);
                assert_eq!(lease_epoch, 1);
                assert_eq!(turn_seq, 1);
                assert!(
                    matches!(plan, RemoteRecoveryPlan::SameHostHotAdopt { .. }),
                    "{plan:?}"
                );
            }
            other => panic!("expected Adopted, got {other:?}"),
        }

        // The rendered CLI path is Ok(0) and still writes nothing.
        assert_eq!(
            super::run_recover(
                &ledger.store,
                &["--job-id".into(), old_id.clone(), "--json".into()],
            )
            .expect("hot adopt cli"),
            0
        );
        assert_eq!(ledger.successor_count(&old_id), 0);
        let total_agent: i64 = ledger
            .admin()
            .query_one(
                "select count(*) from spawn_remote_jobs where kind = 'agent'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(total_agent, 1, "the adopted job is the only agent row");
        let row = ledger.job_row(&old_id);
        assert_eq!(row["state"], "leased");
        assert_eq!(row["lease_epoch"], 1);
        assert_eq!(row["node_id"], op);
        let recovery_events: i64 = ledger
            .admin()
            .query_one(
                "select count(*) from spawn_events \
                  where source_event_id like 'remote_job:%:recovery'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(recovery_events, 0, "Case A emits no recovery event");

        // Seq 3 beat echoes the held lease at epoch 1: it renews and the
        // answer's `fenced` (held-but-unknown) list is empty.
        let renew = ledger
            .store
            .node_gw_beat(
                &op,
                BOOT,
                3,
                &r3_beat(8, &[(old_id.as_str(), 1)], 16_384),
                |_| true,
            )
            .expect("renew beat");
        assert!(renew.committed, "{}", renew.answer);
        assert_eq!(
            renew.answer["fenced"],
            json!([]),
            "the echoed lease is held"
        );
        let renewed = renew.answer["renewed"].as_array().expect("renewed");
        assert!(
            renewed
                .iter()
                .any(|item| item["job_id"] == old_id && item["lease_epoch"] == 1),
            "the live lease must be renewed: {renewed:?}"
        );
        let after = ledger.job_row(&old_id);
        assert_eq!(after["state"], "leased");
        assert_eq!(after["lease_epoch"], 1);
        assert_eq!(after["node_id"], op);
    }

    /// R3-4 Case C + R3-5: a non-leased attended job with a native session
    /// resumes on its operator through the SQL recover (successor carries
    /// `prompt_mode=resume` and the native id); a retry naming a DIFFERENT
    /// target (even a ghost) is answered by the early canonical-dedup branch
    /// with the FIRST successor's target/plan.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r3_cli_native_resume_creates_successor_and_early_dedup_is_canonical() {
        let ledger = Ledger::new("ra400_r3_resume");
        let op = ledger.node_agent_cell("cli-r3-resume-op", 82, "c0", 8);
        let _peer = ledger.node_agent_cell("cli-r3-resume-peer", 83, "c0", 8);

        let marker = "r3-resume-marker-0002";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-r3-resume-op".into(),
                    "--prompt".into(),
                    marker.into(),
                    "--json".into(),
                ],
            )
            .expect("attended enqueue"),
            0
        );
        let old_id = ledger.job_id_by_prompt(marker);
        let grant = ledger
            .store
            .node_gw_beat(&op, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("grant beat");
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(old_id.clone(), 1)]);
        r3_checkpoint(
            &ledger,
            &op,
            &old_id,
            1,
            1,
            "r3-resume",
            Some("nat-r3-resume-1"),
        );
        // The operator's lease is gone (job back in the queue, e.g. after a
        // process restart): the requeue transition releases the epoch-1 lease
        // columns but keeps `lease_epoch = 1`, so the planner chooses
        // SameHostNativeResume (origin comes from the checkpoint) and the
        // recover fence advances the epoch to 2. The typed RemoteJob decoder
        // rejects a queued row that still carries node_id/lease timers.
        assert_eq!(
            ledger
                .admin()
                .execute(
                    "update spawn_remote_jobs \
                        set state = 'queued', \
                            node_id = null, \
                            lease_expires_ms = null, \
                            grace_until_ms = null, \
                            leased_at_ms = null \
                      where job_id = $1",
                    &[&old_id],
                )
                .unwrap(),
            1
        );

        let args = super::parse_recover_args(&["--job-id".into(), old_id.clone(), "--json".into()])
            .expect("args");
        let report = super::recover_report(&ledger.store, &args).expect("native resume report");
        let (plan, outcome, intended) = match report {
            super::RecoverReport::Recovered {
                plan,
                outcome,
                intended_target_id,
            } => (plan, outcome, intended_target_id),
            other => panic!("expected Recovered, got {other:?}"),
        };
        assert_eq!(intended, op);
        assert!(
            matches!(&plan, RemoteRecoveryPlan::SameHostNativeResume {
                node_id,
                resume_native_session_id,
                turn_seq,
                ..
            } if node_id.as_str() == op
                && resume_native_session_id == "nat-r3-resume-1"
                && *turn_seq == 1),
            "expected NativeResume on the operator: {plan:?}"
        );
        assert_eq!(outcome["ok"], true, "{outcome}");
        assert_eq!(outcome["dedup"], false);
        assert_eq!(outcome["target_node_id"], op);
        assert_eq!(outcome["recovery_plan"]["kind"], "same_host_native_resume");

        assert_eq!(ledger.successor_count(&old_id), 1);
        let succ_id = r3_successor_id(&ledger, &old_id);
        let succ = ledger.job_row(&succ_id);
        assert_eq!(succ["spec"]["inputs"]["terminal"], succ_id);
        assert_eq!(succ["spec"]["inputs"]["prompt_mode"], "resume");
        assert_eq!(
            succ["spec"]["inputs"]["resume_native_session_id"],
            "nat-r3-resume-1"
        );
        assert_eq!(
            succ["spec"]["recovery_plan"]["kind"],
            "same_host_native_resume"
        );
        assert_eq!(succ["spec"]["target_node_id"], op);
        assert_eq!(succ["attended_on"], "cli-r3-resume-op");
        assert!(r3_problem(&ledger, &succ_id).is_none());
        let old_row = ledger.job_row(&old_id);
        assert_eq!(old_row["state"], "cancelled");
        assert_eq!(
            old_row["lease_epoch"], 2,
            "the queued epoch-1 lease fences to 2"
        );
        assert!(old_row["node_id"].is_null());
        assert_eq!(
            ledger
                .admin()
                .query_one(
                    "select count(*) from spawn_events where source_event_id = $1",
                    &[&format!("remote_job:{succ_id}:recovery")],
                )
                .unwrap()
                .get::<_, i64>(0),
            1
        );

        // R3-5: a retry naming the PEER (a different target) hits the early
        // canonical-successor branch before checkpoint/planner/resolve.
        let dedup_args = super::parse_recover_args(&[
            "--job-id".into(),
            old_id.clone(),
            "--target-node".into(),
            "cli-r3-resume-peer".into(),
            "--json".into(),
        ])
        .expect("dedup args");
        let dedup = match super::recover_report(&ledger.store, &dedup_args)
            .expect("canonical dedup report")
        {
            super::RecoverReport::CanonicalDedup { response } => response,
            other => panic!("expected CanonicalDedup, got {other:?}"),
        };
        assert_eq!(dedup["ok"], true);
        assert_eq!(dedup["dedup"], true);
        assert_eq!(dedup["old_job_id"], old_id);
        assert_eq!(dedup["new_job_id"], succ_id);
        assert_eq!(
            dedup["target_node_id"], op,
            "canonical pin is the first successor's"
        );
        assert_eq!(dedup["fenced_epoch"], json!(2));
        assert_eq!(dedup["recovery_plan"]["kind"], "same_host_native_resume");
        assert_eq!(
            dedup["recovery_plan"]["resume_native_session_id"],
            "nat-r3-resume-1"
        );
        assert_eq!(dedup["checkpoint"]["job_id"], old_id);

        // A ghost target would fail resolution; the early dedup still wins and
        // the rendered CLI path exits 0.
        assert_eq!(
            super::run_recover(
                &ledger.store,
                &[
                    "--job-id".into(),
                    old_id.clone(),
                    "--target-node".into(),
                    "cli-r3-ghost".into(),
                    "--json".into(),
                ],
            )
            .expect("ghost-target retry dedups"),
            0
        );
        assert_eq!(ledger.successor_count(&old_id), 1);
        let total_agent: i64 = ledger
            .admin()
            .query_one(
                "select count(*) from spawn_remote_jobs where kind = 'agent'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(total_agent, 2, "old + exactly one resume successor");
    }

    /// R3-4 Case B: a live HotAdopt plan on origin A is overridden by an
    /// explicit `--target-node` naming healthy peer B. The CLI validates the
    /// durable digest, builds a CrossHostCheckpointFailover plan to B and the
    /// SQL commits one successor pinned to B with A appended to
    /// `excluded_nodes`; B's next beat grants the successor epoch 1. A retry
    /// naming A then returns the canonical B successor via early dedup.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r3_cli_explicit_override_hot_adopt_to_peer_is_case_b() {
        let ledger = Ledger::new("ra400_r3_caseb");
        let a = ledger.node_agent_cell("cli-r3b-a", 71, "c0", 8);
        let b = ledger.node_agent_cell("cli-r3b-b", 72, "c0", 8);
        assert_ne!(a, b);

        let marker = "r3-caseb-marker-0003";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--target-node".into(),
                    "cli-r3b-a".into(),
                    "--prompt".into(),
                    marker.into(),
                    "--json".into(),
                ],
            )
            .expect("pinned enqueue"),
            0
        );
        let old_id = ledger.job_id_by_prompt(marker);
        let grant = ledger
            .store
            .node_gw_beat(&a, BOOT, 2, &r3_beat(8, &[], 1_048_576), |_| true)
            .expect("grant beat A");
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(old_id.clone(), 1)]);
        r3_checkpoint(&ledger, &a, &old_id, 1, 1, "r3b", None);

        let args = super::parse_recover_args(&[
            "--job-id".into(),
            old_id.clone(),
            "--target-node".into(),
            "cli-r3b-b".into(),
            "--json".into(),
        ])
        .expect("args");
        let report = super::recover_report(&ledger.store, &args).expect("case B report");
        let (plan, outcome, intended) = match report {
            super::RecoverReport::Recovered {
                plan,
                outcome,
                intended_target_id,
            } => (plan, outcome, intended_target_id),
            other => panic!("expected Recovered, got {other:?}"),
        };
        assert_eq!(intended, b);
        assert!(
            matches!(&plan, RemoteRecoveryPlan::CrossHostCheckpointFailover { target, .. }
                if target.node_id == b && target.name == "cli-r3b-b"),
            "expected cross-host plan to B: {plan:?}"
        );
        assert_eq!(outcome["ok"], true, "{outcome}");
        assert_eq!(outcome["dedup"], false);
        assert_eq!(outcome["target_node_id"], b);
        assert_eq!(
            outcome["recovery_plan"]["kind"],
            "cross_host_checkpoint_failover"
        );
        assert_eq!(outcome["recovery_plan"]["target"]["node_id"], b);

        assert_eq!(ledger.successor_count(&old_id), 1);
        let succ_id = r3_successor_id(&ledger, &old_id);
        let succ = ledger.job_row(&succ_id);
        assert_eq!(succ["spec"]["inputs"]["terminal"], succ_id);
        assert_eq!(succ["spec"]["inputs"]["prompt_mode"], "oneshot");
        assert!(
            succ["spec"]["inputs"]
                .get("resume_native_session_id")
                .is_none()
        );
        assert_eq!(succ["spec"]["target_node_id"], b);
        assert_eq!(
            succ["spec"]["recovery_plan"]["kind"],
            "cross_host_checkpoint_failover"
        );
        assert_eq!(
            succ["excluded_nodes"],
            json!([a]),
            "the origin A is excluded"
        );
        assert!(r3_problem(&ledger, &succ_id).is_none());
        let old_row = ledger.job_row(&old_id);
        assert_eq!(old_row["state"], "cancelled");
        assert_eq!(old_row["lease_epoch"], 2);
        assert!(old_row["node_id"].is_null());

        // B's next beat grants the new pinned successor at epoch 1.
        let grant_b = ledger
            .store
            .node_gw_beat(&b, BOOT, 2, &r3_beat(8, &[], 1_048_576), |_| true)
            .expect("grant beat B");
        assert!(grant_b.committed, "{}", grant_b.answer);
        assert_eq!(r3_grant_pairs(&grant_b.answer), vec![(succ_id.clone(), 1)]);

        // A retry naming the ORIGIN A (now excluded from the successor's set)
        // still returns the canonical B successor via early dedup.
        let retry = super::recover_report(
            &ledger.store,
            &super::parse_recover_args(&[
                "--job-id".into(),
                old_id.clone(),
                "--target-node".into(),
                "cli-r3b-a".into(),
                "--json".into(),
            ])
            .unwrap(),
        )
        .expect("canonical retry");
        match retry {
            super::RecoverReport::CanonicalDedup { response } => {
                assert_eq!(response["new_job_id"], succ_id);
                assert_eq!(response["target_node_id"], b);
                assert_eq!(
                    response["recovery_plan"]["kind"],
                    "cross_host_checkpoint_failover"
                );
            }
            other => panic!("expected CanonicalDedup, got {other:?}"),
        }
        assert_eq!(ledger.successor_count(&old_id), 1);
        let total_agent: i64 = ledger
            .admin()
            .query_one(
                "select count(*) from spawn_remote_jobs where kind = 'agent'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(total_agent, 2);
    }

    /// R3-4 Case D: a resume-shaped ATTENDED predecessor (a prior Case C
    /// successor that later needs failover) is normalized for the cross-host
    /// branch: `prompt_mode` resets to `interactive` (attended) and the
    /// origin-bound native session id is stripped, so the SQL runtime-2 gate
    /// accepts the successor.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r3_cli_resume_predecessor_cross_host_normalizes_inputs_case_d() {
        let ledger = Ledger::new("ra400_r3_cased");
        let op = ledger.node_agent_cell("cli-r3d-op", 73, "c0", 8);

        // A valid attended resume job (the shape a Case C successor stores).
        let mut resume_job = agent_job("agent-r3d-resume-0001", Some("cli-r3d-op"));
        resume_job.spec["inputs"]["prompt_mode"] = json!("resume");
        resume_job.spec["inputs"]["resume_native_session_id"] = json!("nat-r3d-resume-1");
        ledger
            .store
            .remote_job_enqueue(&resume_job)
            .expect("enqueue the resume-shaped predecessor");
        let old_id = "agent-r3d-resume-0001";

        let grant = ledger
            .store
            .node_gw_beat(&op, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("grant beat");
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(old_id.to_string(), 1)]);
        r3_checkpoint(&ledger, &op, old_id, 1, 1, "r3d", Some("nat-r3d-resume-1"));
        // The predecessor is cancelled before the second recovery round; the
        // cancel transition releases the lease columns (the typed decoder
        // forbids node_id/lease timers on a cancelled row). The durable
        // checkpoint still names the origin, so the health seam classifies it
        // Fenced and the explicit target drives the cross-host branch.
        assert_eq!(
            ledger
                .admin()
                .execute(
                    "update spawn_remote_jobs \
                        set state = 'cancelled', \
                            node_id = null, \
                            lease_expires_ms = null, \
                            grace_until_ms = null \
                      where job_id = $1",
                    &[&old_id],
                )
                .unwrap(),
            1
        );

        let args = super::parse_recover_args(&[
            "--job-id".into(),
            old_id.into(),
            "--target-node".into(),
            "cli-r3d-op".into(),
            "--json".into(),
        ])
        .expect("args");
        let report = super::recover_report(&ledger.store, &args).expect("case D report");
        let (plan, outcome, intended) = match report {
            super::RecoverReport::Recovered {
                plan,
                outcome,
                intended_target_id,
            } => (plan, outcome, intended_target_id),
            other => panic!("expected Recovered, got {other:?}"),
        };
        assert_eq!(intended, op);
        assert!(
            matches!(plan, RemoteRecoveryPlan::CrossHostCheckpointFailover { .. }),
            "Case D must build a cross-host plan: {plan:?}"
        );
        assert_eq!(outcome["ok"], true, "{outcome}");
        assert_eq!(outcome["target_node_id"], op);

        let succ_id = r3_successor_id(&ledger, old_id);
        let succ = ledger.job_row(&succ_id);
        assert_eq!(succ["spec"]["inputs"]["terminal"], succ_id);
        assert_eq!(succ["spec"]["inputs"]["prompt_mode"], "interactive");
        assert!(
            succ["spec"]["inputs"]
                .get("resume_native_session_id")
                .is_none(),
            "the origin-bound native session id must be stripped: {}",
            succ["spec"]["inputs"]
        );
        assert!(r3_problem(&ledger, &succ_id).is_none());
        assert_eq!(succ["attended_on"], "cli-r3d-op");
    }

    /// R3-3 CLI half: a node the old job already excludes (a prior host
    /// fault) named as `--target-node` is refused by the CLI resolution seam
    /// BEFORE any SQL/fence; the old row stays dead-lettered and no successor
    /// exists. The health seam independently classifies the excluded origin
    /// as `Fenced`.
    #[test]
    fn r3_cli_excluded_origin_target_rejected_before_sql() {
        let ledger = Ledger::new("ra400_r3_excl");
        let fault = ledger.node_agent_cell("cli-r3x-fault", 75, "c0", 8);
        let _peer = ledger.node_agent_cell("cli-r3x-peer", 76, "c0", 8);

        let marker = "r3-excl-marker-0004";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--target-node".into(),
                    "cli-r3x-fault".into(),
                    "--prompt".into(),
                    marker.into(),
                    "--json".into(),
                ],
            )
            .expect("pinned enqueue"),
            0
        );
        let old_id = ledger.job_id_by_prompt(marker);
        let grant = ledger
            .store
            .node_gw_beat(&fault, BOOT, 2, &r3_beat(8, &[], 1_048_576), |_| true)
            .expect("grant beat");
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(old_id.clone(), 1)]);
        r3_checkpoint(&ledger, &fault, &old_id, 1, 1, "r3x", None);
        // Simulate the R2-3 pinned host-fault outcome: dead-lettered with the
        // faulting node appended to the exclusion set and the terminal lease
        // timers released (the typed RemoteJob decoder requires this shape;
        // node_id may stay because excluded_nodes is non-empty).
        assert_eq!(
            ledger
                .admin()
                .execute(
                    "update spawn_remote_jobs \
                        set state = 'dead_letter', \
                            lease_expires_ms = null, \
                            grace_until_ms = null, \
                            excluded_nodes = array_append(coalesce(excluded_nodes, '{}'), $1) \
                      where job_id = $2",
                    &[&fault, &old_id],
                )
                .unwrap(),
            1
        );

        let err = super::run_recover(
            &ledger.store,
            &[
                "--job-id".into(),
                old_id.clone(),
                "--target-node".into(),
                "cli-r3x-fault".into(),
                "--json".into(),
            ],
        )
        .expect_err("recover onto an excluded node is refused pre-SQL");
        assert!(
            err.contains("excluded from recovery") && err.contains("cli-r3x-fault"),
            "expected the exclusion refusal naming the target, got {err}"
        );
        let row = ledger.job_row(&old_id);
        assert_eq!(row["state"], "dead_letter");
        assert_eq!(row["excluded_nodes"], json!([fault]));
        assert_eq!(ledger.successor_count(&old_id), 0);
        let total_agent: i64 = ledger
            .admin()
            .query_one(
                "select count(*) from spawn_remote_jobs where kind = 'agent'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(total_agent, 1);

        // The health seam agrees: the excluded origin is Fenced even though
        // its node row is active.
        let nodes = ledger.store.nodes_v1().expect("nodes_v1");
        assert_eq!(
            super::origin_health_for_job(
                &nodes,
                &fault,
                &RemoteJobProgress::DeadLetter,
                std::slice::from_ref(&fault),
                1,
                Some(1),
                1,
            ),
            HostHealth::Fenced
        );
    }

    /// R3-4 Case D pure seam: cross-host input normalization resets a resume
    /// mode to the attendance-consistent fresh mode and always drops the
    /// origin-bound native session id; non-resume inputs pass through apart
    /// from the defensive session removal.
    #[test]
    fn r3_cross_host_inputs_normalizes_resume_state() {
        let attended_resume = json!({
            "engine": "claude", "terminal": "t1", "prompt_mode": "resume",
            "resume_native_session_id": "nat-1", "initial_prompt": "p",
        });
        let out = super::normalize_cross_host_inputs(Some(&attended_resume), true);
        assert_eq!(out["prompt_mode"], "interactive");
        assert!(out.get("resume_native_session_id").is_none());
        assert_eq!(out["engine"], "claude");

        let unattended_resume = json!({
            "engine": "claude", "terminal": "t2", "prompt_mode": "resume",
            "resume_native_session_id": "nat-2",
        });
        let out = super::normalize_cross_host_inputs(Some(&unattended_resume), false);
        assert_eq!(out["prompt_mode"], "oneshot");
        assert!(out.get("resume_native_session_id").is_none());

        let passthrough = json!({
            "engine": "claude", "prompt_mode": "oneshot",
            "resume_native_session_id": "stray",
        });
        let out = super::normalize_cross_host_inputs(Some(&passthrough), false);
        assert_eq!(out["prompt_mode"], "oneshot");
        assert!(out.get("resume_native_session_id").is_none());

        assert_eq!(super::normalize_cross_host_inputs(None, true), json!({}));
    }

    /// R3-4 argument parsing reads `--target-node` and `--job-id` in any
    /// order and rejects unknown flags.
    #[test]
    fn r3_parse_recover_args_reads_flags_in_any_order() {
        let args = super::parse_recover_args(&[
            "--target-node".into(),
            "n1".into(),
            "--job-id".into(),
            "j1".into(),
            "--json".into(),
        ])
        .expect("parsed");
        assert_eq!(args.job_id.as_deref(), Some("j1"));
        assert_eq!(args.target_node.as_deref(), Some("n1"));
        assert!(args.json_out);
        assert!(super::parse_recover_args(&["--bogus".into()]).is_err());
        assert!(super::parse_recover_args(&["--job-id".into()]).is_err());
    }

    /// #470: `command()` must validate `--job-id` shape (and the required
    /// recover id / known verb) BEFORE `open_store()`. These cases return a
    /// pure usage/format error with no database or store configuration, so
    /// they are deterministic in the ordinary bin test gate.
    #[test]
    fn command_validates_job_id_before_opening_store() {
        let command_err = |argv: &[&str]| -> String {
            let args: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
            super::command(&args).expect_err("pre-store validation must reject this invocation")
        };

        // Malformed job ids (spaces, path separators, dot-segments) are
        // format errors naming the id.
        for argv in [
            &["recover", "--job-id", "bad id!"][..],
            &["recover", "--job-id", "bad/id"],
            &["recover", "--job-id", ".."],
            &["status", "--job-id", "bad id"],
            &["status", "--job-id", "a/b"],
        ] {
            let err = command_err(argv);
            assert!(
                err.starts_with("invalid remote job id"),
                "{argv:?} must fail job-id shape validation before the store: {err}"
            );
        }

        // A 129-char id exceeds the path-segment grammar.
        let too_long = "a".repeat(129);
        assert!(super::preflight_command_args("recover", &["--job-id".into(), too_long]).is_err());

        // `recover` requires --job-id even before the store opens.
        let missing = command_err(&["recover"]);
        assert!(
            missing.contains("--job-id is required") && missing.contains(super::USAGE),
            "missing recover id must surface the usage error: {missing}"
        );

        // An unknown verb is a usage error before the store opens.
        let unknown = command_err(&["frobnicate"]);
        assert_eq!(unknown, super::USAGE);

        // Well-formed ids pass the pure preflight (the store-backed dispatch
        // is covered by the PG ledger tests below).
        assert!(
            super::preflight_command_args(
                "recover",
                &["--job-id".into(), JOB.into(), "--json".into()]
            )
            .is_ok()
        );
        assert!(super::preflight_command_args("status", &["--job-id".into(), "j1".into()]).is_ok());
        assert!(super::preflight_command_args("status", &["--json".into()]).is_ok());
        assert!(
            super::preflight_command_args(
                "enqueue",
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--prompt".into(),
                    "x".into()
                ]
            )
            .is_ok()
        );
        // The extracted status parser keeps its flag grammar.
        let parsed = super::parse_status_args(&["--job-id".into(), "j1".into(), "--json".into()])
            .expect("status args");
        assert_eq!(parsed.job_id.as_deref(), Some("j1"));
        assert!(parsed.json_out);
        assert!(super::parse_status_args(&["--bogus".into()]).is_err());
    }

    /// R2-2 CLI cell scoping: fleet enqueue inherits the winner's cell with no
    /// pin; an explicit unattended target is rank-gated, pinned and cell-bound;
    /// an attended target binds its cell; a stage-1 node fails the agent gate;
    /// cross-cell / drained / revoked recovery targets are refused by the CLI
    /// before any SQL fence and leave the old job queued; a fresh same-cell
    /// explicit target recovers end to end.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r2_cli_multi_cell_enqueue_and_recover_target_gates() {
        let ledger = Ledger::new("ra400_r2_cells");
        let cell_a = ledger.node_agent_cell("cli-cell-a", 61, "c0", 8);
        let cell_b = ledger.node_agent_cell("cli-cell-b", 62, "c1", 8);
        let cell_c = ledger.node_agent_cell("cli-cell-c", 63, "c0", 8);
        // Stage-1 spec only: no agent runtime/jail/capability spec.
        let bad = ledger.node("cli-cell-bad");
        assert_ne!(cell_a, cell_b);
        assert_ne!(cell_a, bad);

        // Fleet arm: name sort among equally-profiled winners picks cli-cell-a
        // (c0); the job carries c0 and NO target pin.
        let fleet_marker = "r2-cell-fleet-0001";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--prompt".into(),
                    fleet_marker.into(),
                    "--json".into(),
                ],
            )
            .expect("fleet enqueue"),
            0
        );
        let fleet_id = ledger.job_id_by_prompt(fleet_marker);
        let fleet_row = ledger.job_row(&fleet_id);
        assert_eq!(fleet_row["cell_id"], "c0");
        assert!(fleet_row["spec"].get("target_node_id").is_none());
        assert!(fleet_row["attended_on"].is_null());

        // Explicit unattended target in c1: rank gate passes, cell + pin set.
        let explicit_marker = "r2-cell-explicit-c1-0002";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--target-node".into(),
                    "cli-cell-b".into(),
                    "--prompt".into(),
                    explicit_marker.into(),
                    "--json".into(),
                ],
            )
            .expect("explicit c1 enqueue"),
            0
        );
        let explicit_id = ledger.job_id_by_prompt(explicit_marker);
        let explicit_row = ledger.job_row(&explicit_id);
        assert_eq!(explicit_row["cell_id"], "c1");
        assert_eq!(
            explicit_row["spec"]["target_node_id"].as_str(),
            Some(cell_b.as_str())
        );
        assert!(explicit_row["attended_on"].is_null());
        assert_eq!(explicit_row["spec"]["inputs"]["prompt_mode"], "oneshot");

        // Attended target in c1 keeps the operator name and the c1 cell.
        let att_marker = "r2-cell-att-c1-0003";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-cell-b".into(),
                    "--prompt".into(),
                    att_marker.into(),
                    "--json".into(),
                ],
            )
            .expect("attended c1 enqueue"),
            0
        );
        let att_id = ledger.job_id_by_prompt(att_marker);
        let att_row = ledger.job_row(&att_id);
        assert_eq!(att_row["cell_id"], "c1");
        assert_eq!(att_row["attended_on"], "cli-cell-b");
        assert_eq!(
            att_row["spec"]["target_node_id"].as_str(),
            Some(cell_b.as_str())
        );

        // A stage-1 node is not an eligible agent target: the CLI errors and
        // writes no job.
        let bad_marker = "r2-cell-bad-target-0004";
        let bad_err = super::run_enqueue(
            &ledger.store,
            &[
                "--engine".into(),
                "claude".into(),
                "--base-commit".into(),
                BASE.into(),
                "--target-node".into(),
                "cli-cell-bad".into(),
                "--prompt".into(),
                bad_marker.into(),
            ],
        )
        .expect_err("stage-1 node fails the agent gate");
        assert!(
            bad_err.contains("not eligible") || bad_err.contains("no parseable node spec"),
            "expected an eligibility/spec gate error, got {bad_err}"
        );
        assert!(ledger.admin().query_opt(
            "select 1 from spawn_remote_jobs where spec -> 'inputs' ->> 'initial_prompt' = $1",
            &[&bad_marker],
        ).unwrap().is_none());

        // Cross-cell recovery target is refused by the CLI cell check.
        let cross_err = super::run_recover(
            &ledger.store,
            &[
                "--job-id".into(),
                fleet_id.clone(),
                "--target-node".into(),
                "cli-cell-b".into(),
            ],
        )
        .expect_err("cross-cell recover refused");
        assert!(cross_err.contains("cannot cross cells"), "got {cross_err}");
        assert_eq!(ledger.job_row(&fleet_id)["state"], "queued");

        // Drain the fleet winner's node: the explicit recovery rank gate empties.
        assert!(
            ledger
                .store
                .node_admin("cli-cell-a", NodeAction::Drain)
                .expect("drain a")
        );
        let drain_err = super::run_recover(
            &ledger.store,
            &[
                "--job-id".into(),
                fleet_id.clone(),
                "--target-node".into(),
                "cli-cell-a".into(),
            ],
        )
        .expect_err("drained target refused");
        assert!(
            drain_err.contains("not an eligible recovery target"),
            "got {drain_err}"
        );
        assert_eq!(ledger.job_row(&fleet_id)["state"], "queued");

        // Revoke it too: still refused at the CLI gate, old job untouched.
        assert!(
            ledger
                .store
                .node_admin("cli-cell-a", NodeAction::Revoke)
                .expect("revoke a")
        );
        let revoke_err = super::run_recover(
            &ledger.store,
            &[
                "--job-id".into(),
                fleet_id.clone(),
                "--target-node".into(),
                "cli-cell-a".into(),
            ],
        )
        .expect_err("revoked target refused");
        assert!(
            revoke_err.contains("not an eligible recovery target"),
            "got {revoke_err}"
        );
        let fleet_after = ledger.job_row(&fleet_id);
        assert_eq!(fleet_after["state"], "queued");
        assert_eq!(fleet_after["lease_epoch"], 0);

        // The fleet job from the first scenario stays queued in c0 (the gate
        // probes above must leave it untouched); cancel it through the admin
        // connection so the positive C beat has exactly one c0 candidate.
        assert_eq!(
            ledger
                .admin()
                .execute(
                    "update spawn_remote_jobs set state = 'cancelled' where job_id = $1",
                    &[&fleet_id],
                )
                .unwrap(),
            1
        );

        // Positive explicit-target path inside c0 on the fresh healthy node C:
        // enqueue pinned to C, grant + checkpoint, CLI recover names C and the
        // SQL guard accepts (same cell, active, healthy).
        let pos_marker = "r2-cell-positive-0005";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--target-node".into(),
                    "cli-cell-c".into(),
                    "--prompt".into(),
                    pos_marker.into(),
                    "--json".into(),
                ],
            )
            .expect("positive c0 explicit enqueue"),
            0
        );
        let pos_id = ledger.job_id_by_prompt(pos_marker);
        // The oneshot job charges the 32 GiB L0 tmpfs tier; advertise a budget
        // that fits so `spawn_node_place` grants on L0 instead of spilling.
        let grant_beat = json!({"v": 1, "cell_id": "c0", "state": "idle",
                                "spec_sha256": SPEC_SHA,
                                "capacities": {"agent_claude": {"free": 8, "total": 8}},
                                "tmpfs_budget_mb": {"free": 1_048_576, "total": 1_048_576},
                                "leases": [], "lease_results_pending": [],
                                "warm_bases": [], "edge": "timer"});
        let grant_answer = ledger
            .store
            .node_gw_beat(&cell_c, BOOT, 2, &grant_beat, |_| true)
            .expect("grant beat c")
            .answer;
        let grants = grant_answer["grants"].as_array().expect("grants");
        assert_eq!(grants.len(), 1, "{grant_answer}");
        assert_eq!(grants[0]["job_id"].as_str(), Some(pos_id.as_str()));
        let ckpt_payload = json!({
            "turn_seq": 1,
            "snapshot_digest": format!("sha256:{}", "aa".repeat(32)),
            "tree_digest": format!("sha256:{}", "bb".repeat(32)),
            "git_oid": "cc".repeat(20),
            "source_event_id": "evt-r2-cell-pos",
            "idempotency_key": "idem-r2-cell-pos",
            "summary": "R2 cell positive"
        });
        let ckpt = ledger
            .store
            .node_gw_checkpoint(&cell_c, BOOT, &pos_id, 1, &ckpt_payload, |v| {
                v["ok"] == true
            })
            .expect("checkpoint");
        assert!(ckpt.committed, "{}", ckpt.answer);
        // R3-4 Case A: a LIVE leased job on its own healthy node with an
        // explicit target naming that same node is adopted in place with no
        // SQL successor. This tail exercises the cross-host successor path, so
        // project the job back to `queued` (lease gone: release the epoch-1
        // lease columns so the typed decoder accepts the row; the checkpoint
        // has no native session): the planner then selects CrossHost and the
        // explicit `--target-node cli-cell-c` drives the SQL recover below.
        assert_eq!(
            ledger
                .admin()
                .execute(
                    "update spawn_remote_jobs \
                        set state = 'queued', \
                            node_id = null, \
                            lease_expires_ms = null, \
                            grace_until_ms = null, \
                            leased_at_ms = null \
                      where job_id = $1",
                    &[&pos_id],
                )
                .unwrap(),
            1
        );
        assert_eq!(
            super::run_recover(
                &ledger.store,
                &[
                    "--job-id".into(),
                    pos_id.clone(),
                    "--target-node".into(),
                    "cli-cell-c".into(),
                    "--json".into(),
                ],
            )
            .expect("positive explicit recover"),
            0
        );
        assert_eq!(ledger.successor_count(&pos_id), 1);
        let succ_id: String = ledger
            .admin()
            .query_one(
                "select job_id from spawn_remote_jobs \
                  where spec ->> 'recovered_from_job_id' = $1",
                &[&pos_id],
            )
            .unwrap()
            .get(0);
        let succ = ledger.job_row(&succ_id);
        assert_eq!(succ["spec"]["inputs"]["terminal"], succ_id);
        assert_eq!(succ["cell_id"], "c0");
        assert_eq!(
            succ["spec"]["target_node_id"].as_str(),
            Some(cell_c.as_str())
        );
        assert_eq!(ledger.job_row(&pos_id)["state"], "cancelled");
    }

    // ── PR#400 R4 author round: the six CR R3 findings pinned ──────────────

    /// R4-1 pure seam: `origin_health_for_job` classifies the origin as
    /// `Online { terminal_alive: true }` ONLY when every conjunct holds —
    /// the current `Leased` holder is the checkpoint origin, the lease is
    /// strictly unexpired on the supplied ledger clock, and the checkpoint
    /// epoch matches the job's current lease epoch (`None` imposes no match).
    #[test]
    fn r4_1_origin_health_strict_live_lease_conjunction() {
        let origin = "a".repeat(64);
        let other = "b".repeat(64);
        let spec_value = serde_json::to_value(spec_of(
            "cli-r41-pure",
            4,
            8,
            &["os:linux", SANDBOX_LABEL],
            &PROBED,
        ))
        .expect("spec json");
        let node = health_node_fixture(
            &origin,
            "cli-r41-pure",
            NodeStatus::Active,
            false,
            false,
            false,
            Some(spec_value),
        );
        let nodes = vec![node];

        let live_on_origin = RemoteJobProgress::Leased {
            node_id: origin.clone(),
            leased_at_ms: 1000,
            lease_expires_ms: 5000,
        };
        // All four conjuncts hold: holder == origin, 5000 > 4000, epochs 3==3.
        assert_eq!(
            super::origin_health_for_job(&nodes, &origin, &live_on_origin, &[], 3, Some(3), 4000),
            HostHealth::Online {
                terminal_alive: true
            }
        );
        // A checkpoint without an epoch (`None`) imposes no epoch match.
        assert_eq!(
            super::origin_health_for_job(&nodes, &origin, &live_on_origin, &[], 3, None, 4000),
            HostHealth::Online {
                terminal_alive: true
            }
        );
        // Wrong current holder: checkpoint origin A while the job is leased to B.
        let live_on_b = RemoteJobProgress::Leased {
            node_id: other,
            leased_at_ms: 1000,
            lease_expires_ms: 5000,
        };
        assert_eq!(
            super::origin_health_for_job(&nodes, &origin, &live_on_b, &[], 2, Some(1), 4000),
            HostHealth::Online {
                terminal_alive: false
            }
        );
        // Expired lease on the origin: expiry equal to now is already expired
        // because the predicate is strict `*lease_expires_ms > now_ms`.
        let expired_at_boundary = RemoteJobProgress::Leased {
            node_id: origin.clone(),
            leased_at_ms: 1000,
            lease_expires_ms: 4000,
        };
        assert_eq!(
            super::origin_health_for_job(
                &nodes,
                &origin,
                &expired_at_boundary,
                &[],
                1,
                Some(1),
                4000
            ),
            HostHealth::Online {
                terminal_alive: false
            }
        );
        assert_eq!(
            super::origin_health_for_job(
                &nodes,
                &origin,
                &expired_at_boundary,
                &[],
                1,
                Some(1),
                4001
            ),
            HostHealth::Online {
                terminal_alive: false
            }
        );
        // Epoch mismatch: checkpoint from epoch 1, job now at epoch 2.
        assert_eq!(
            super::origin_health_for_job(&nodes, &origin, &live_on_origin, &[], 2, Some(1), 4000),
            HostHealth::Online {
                terminal_alive: false
            }
        );
        // Matching epochs but the clock has passed the expiry: still dead.
        assert_eq!(
            super::origin_health_for_job(&nodes, &origin, &live_on_origin, &[], 3, Some(3), 6000),
            HostHealth::Online {
                terminal_alive: false
            }
        );
    }

    /// R4-1 ledger half: a checkpoint produced by predecessor A at epoch 1
    /// while the job's current lease is held by successor B at epoch 2 must
    /// NOT HotAdopt A; and an expired epoch-1 lease on A likewise never
    /// HotAdopts. Both fall through to the SQL cross-host fresh-job path and
    /// commit exactly one successor, fencing the current epoch.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r4_1_ledger_superseded_holder_and_expired_lease_never_hot_adopt() {
        // Scenario 1: A (ckpt epoch 1) -> B (live lease epoch 2).
        let ledger = Ledger::new("ra400_r41_ab");
        let a = ledger.node_agent_cell("cli-r41ab-a", 90, "c0", 8);
        let b = ledger.node_agent_cell("cli-r41ab-b", 91, "c0", 8);
        // B advertises generous capacity before any ranking.
        let b_beat = ledger
            .store
            .node_gw_beat(&b, BOOT, 2, &r3_beat(8, &[], 1_048_576), |_| true)
            .expect("B capacity beat");
        assert!(b_beat.committed, "{}", b_beat.answer);

        let marker_ab = "r41-ab-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--target-node".into(),
                    "cli-r41ab-a".into(),
                    "--prompt".into(),
                    marker_ab.into(),
                    "--json".into(),
                ],
            )
            .expect("enqueue A-pinned unattended"),
            0
        );
        let old_ab = ledger.job_id_by_prompt(marker_ab);
        let grant_a = ledger
            .store
            .node_gw_beat(&a, BOOT, 2, &r3_beat(8, &[], 1_048_576), |_| true)
            .expect("grant beat A");
        assert_eq!(r3_grant_pairs(&grant_a.answer), vec![(old_ab.clone(), 1)]);
        r3_checkpoint(&ledger, &a, &old_ab, 1, 1, "r41ab", None);

        // Supersession: A's epoch-1 checkpoint is the latest, but the job's
        // projected current lease is held by B at epoch 2 with a live expiry.
        assert_eq!(
            ledger
                .admin()
                .execute(
                    "update spawn_remote_jobs \
                        set state = 'leased', node_id = $1, lease_epoch = 2, \
                            leased_at_ms = spawn_now_ms(), \
                            lease_expires_ms = \
                              (extract(epoch from clock_timestamp()) * 1000 + 120000)::bigint, \
                            grace_until_ms = null, grant_seq = 1 \
                      where job_id = $2",
                    &[&b, &old_ab],
                )
                .unwrap(),
            1
        );

        let args = super::parse_recover_args(&["--job-id".into(), old_ab.clone(), "--json".into()])
            .expect("args");
        let report = super::recover_report(&ledger.store, &args).expect("R4-1 AB report");
        match report {
            super::RecoverReport::Adopted { node_id, .. } => {
                panic!(
                    "A must not be HotAdopted while B holds the epoch-2 lease; adopted {node_id}"
                )
            }
            super::RecoverReport::Recovered { plan, outcome, .. } => {
                assert!(
                    matches!(plan, RemoteRecoveryPlan::CrossHostCheckpointFailover { .. }),
                    "superseded predecessor must cross-host fail over: {plan:?}"
                );
                assert_eq!(outcome["ok"], true, "{outcome}");
                assert_eq!(outcome["dedup"], false);
            }
            other @ super::RecoverReport::CanonicalDedup { .. } => {
                panic!("expected Recovered cross-host, got {other:?}")
            }
        }
        assert_eq!(ledger.successor_count(&old_ab), 1);
        let old_row = ledger.job_row(&old_ab);
        assert_eq!(old_row["state"], "cancelled");
        assert_eq!(
            old_row["lease_epoch"], 3,
            "the leased epoch-2 row fences to epoch 3"
        );

        // Scenario 2: A's own epoch-1 lease has already expired.
        let ledger2 = Ledger::new("ra400_r41_exp");
        let a2 = ledger2.node_agent_cell("cli-r41e-a", 92, "c0", 8);
        let marker_exp = "r41-exp-marker-0002";
        assert_eq!(
            super::run_enqueue(
                &ledger2.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--target-node".into(),
                    "cli-r41e-a".into(),
                    "--prompt".into(),
                    marker_exp.into(),
                    "--json".into(),
                ],
            )
            .expect("enqueue A-pinned unattended"),
            0
        );
        let old_exp = ledger2.job_id_by_prompt(marker_exp);
        let grant = ledger2
            .store
            .node_gw_beat(&a2, BOOT, 2, &r3_beat(8, &[], 1_048_576), |_| true)
            .expect("grant beat A");
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(old_exp.clone(), 1)]);
        r3_checkpoint(&ledger2, &a2, &old_exp, 1, 1, "r41exp", None);
        assert_eq!(
            ledger2
                .admin()
                .execute(
                    "update spawn_remote_jobs \
                        set state = 'leased', node_id = $1, lease_epoch = 1, \
                            leased_at_ms = spawn_now_ms() - 60000, \
                            lease_expires_ms = spawn_now_ms() - 5000, \
                            grace_until_ms = null \
                      where job_id = $2",
                    &[&a2, &old_exp],
                )
                .unwrap(),
            1
        );
        let args =
            super::parse_recover_args(&["--job-id".into(), old_exp.clone(), "--json".into()])
                .expect("args");
        let report = super::recover_report(&ledger2.store, &args).expect("R4-1 expired report");
        match report {
            super::RecoverReport::Adopted { node_id, .. } => {
                panic!("an expired lease must not be HotAdopted; adopted {node_id}")
            }
            super::RecoverReport::Recovered { plan, outcome, .. } => {
                assert!(
                    matches!(
                        plan,
                        RemoteRecoveryPlan::CrossHostCheckpointFailover { ref target, .. }
                            if target.node_id == a2
                    ),
                    "expired A starts a fresh cross-host/oneshot successor on A: {plan:?}"
                );
                assert_eq!(outcome["ok"], true, "{outcome}");
            }
            other @ super::RecoverReport::CanonicalDedup { .. } => {
                panic!("expected Recovered cross-host, got {other:?}")
            }
        }
        assert_eq!(ledger2.successor_count(&old_exp), 1);
        assert_eq!(ledger2.job_row(&old_exp)["state"], "cancelled");
        assert_eq!(ledger2.job_row(&old_exp)["lease_epoch"], 2);
    }

    /// R4-2 CLI ledger half: an UNATTENDED job whose latest checkpoint carries
    /// a native session id and whose lease is gone (queued) must plan
    /// `CrossHostCheckpointFailover` and commit a fresh `oneshot` successor
    /// with NO `resume_native_session_id`; the SQL runtime-2 predicate accepts
    /// it (no `bad_request`/problem).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r4_2_cli_unattended_native_checkpoint_uses_oneshot_cross_host() {
        let ledger = Ledger::new("ra400_r42_unatt");
        let op = ledger.node_agent_cell("cli-r42-op", 93, "c0", 8);

        let marker = "r42-unatt-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--target-node".into(),
                    "cli-r42-op".into(),
                    "--prompt".into(),
                    marker.into(),
                    "--json".into(),
                ],
            )
            .expect("unattended enqueue"),
            0
        );
        let old_id = ledger.job_id_by_prompt(marker);
        let grant = ledger
            .store
            .node_gw_beat(&op, BOOT, 2, &r3_beat(8, &[], 1_048_576), |_| true)
            .expect("grant beat");
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(old_id.clone(), 1)]);
        // The checkpoint remembers an engine-native session (the R3 shape that
        // used to wrongly drive SameHostNativeResume for unattended jobs).
        r3_checkpoint(&ledger, &op, &old_id, 1, 1, "r42", Some("nat-r42-unatt-1"));
        // Lease gone: back in the queue with lease columns released.
        assert_eq!(
            ledger
                .admin()
                .execute(
                    "update spawn_remote_jobs \
                        set state = 'queued', node_id = null, \
                            lease_expires_ms = null, grace_until_ms = null, \
                            leased_at_ms = null \
                      where job_id = $1",
                    &[&old_id],
                )
                .unwrap(),
            1
        );

        let args = super::parse_recover_args(&["--job-id".into(), old_id.clone(), "--json".into()])
            .expect("args");
        let report = super::recover_report(&ledger.store, &args).expect("R4-2 report");
        let (plan, outcome) = match report {
            super::RecoverReport::Recovered { plan, outcome, .. } => (plan, outcome),
            other => panic!("expected Recovered cross-host, got {other:?}"),
        };
        assert!(
            matches!(
                plan,
                RemoteRecoveryPlan::CrossHostCheckpointFailover { ref target, .. }
                    if target.node_id == op && target.name == "cli-r42-op"
            ),
            "unattended native checkpoint must cross-host to the healthy origin as oneshot: {plan:?}"
        );
        assert_eq!(outcome["ok"], true, "{outcome}");
        assert_eq!(
            outcome["recovery_plan"]["kind"],
            "cross_host_checkpoint_failover"
        );

        let succ_id = r3_successor_id(&ledger, &old_id);
        let succ = ledger.job_row(&succ_id);
        assert_eq!(succ["spec"]["inputs"]["prompt_mode"], "oneshot");
        assert!(
            succ["spec"]["inputs"]
                .get("resume_native_session_id")
                .is_none(),
            "cross-host oneshot successor must not carry the origin native session"
        );
        assert!(r3_problem(&ledger, &succ_id).is_none());
        assert_eq!(ledger.successor_count(&old_id), 1);
    }

    /// R4-4 CLI half: a node flagged `lost_recorded = true` while its row
    /// still says `active` (and its last beat advertised free slots) is
    /// rejected by the explicit-target rank gate before any SQL, and is
    /// filtered out of automatic ranking: with no alternative the seam errors
    /// `unrecoverable` before SQL; with a healthy peer the automatic failover
    /// lands on the peer and records the lost node in the exclusion set.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r4_4_cli_lost_node_rejected_explicit_and_automatic() {
        // Ledger 1: only the lost node — explicit target refused by the CLI
        // rank gate; automatic ranking has no eligible node; neither path
        // touches SQL.
        let ledger = Ledger::new("ra400_r44_explicit");
        let lost = ledger.node_agent_cell("cli-r44x-lost", 94, "c0", 8);
        let marker = "r44-lost-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--target-node".into(),
                    "cli-r44x-lost".into(),
                    "--prompt".into(),
                    marker.into(),
                    "--json".into(),
                ],
            )
            .expect("enqueue"),
            0
        );
        let old_id = ledger.job_id_by_prompt(marker);
        let grant = ledger
            .store
            .node_gw_beat(&lost, BOOT, 2, &r3_beat(8, &[], 1_048_576), |_| true)
            .expect("grant beat");
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(old_id.clone(), 1)]);
        r3_checkpoint(&ledger, &lost, &old_id, 1, 1, "r44x", None);
        assert_eq!(
            ledger
                .admin()
                .execute(
                    "update spawn_node_state set lost_recorded = true where node_id = $1",
                    &[&lost],
                )
                .unwrap(),
            1
        );

        let err = super::run_recover(
            &ledger.store,
            &[
                "--job-id".into(),
                old_id.clone(),
                "--target-node".into(),
                "cli-r44x-lost".into(),
                "--json".into(),
            ],
        )
        .expect_err("explicit lost target must be refused by the CLI rank gate");
        assert!(
            err.contains("not an eligible recovery target"),
            "expected the rank-gate refusal, got {err}"
        );
        assert_eq!(ledger.successor_count(&old_id), 0);
        assert_eq!(
            ledger.job_row(&old_id)["state"],
            "leased",
            "the refused explicit path performs no SQL mutation"
        );

        let auto_err = super::recover_report(
            &ledger.store,
            &super::parse_recover_args(&["--job-id".into(), old_id.clone()]).unwrap(),
        )
        .expect_err("automatic ranking with only a lost node is Unrecoverable");
        assert!(
            auto_err.contains("unrecoverable") || auto_err.contains("NoEligibleNode"),
            "expected unrecoverable/no-eligible-node, got {auto_err}"
        );
        assert_eq!(ledger.successor_count(&old_id), 0);

        // Ledger 2: lost origin + healthy peer — automatic ranking chooses the
        // healthy peer; the lost node is never the destination.
        let ledger2 = Ledger::new("ra400_r44_auto");
        let lost2 = ledger2.node_agent_cell("cli-r44a-lost", 95, "c0", 8);
        let healthy = ledger2.node_agent_cell("cli-r44a-ok", 96, "c0", 8);
        let healthy_beat = ledger2
            .store
            .node_gw_beat(&healthy, BOOT, 2, &r3_beat(8, &[], 1_048_576), |_| true)
            .expect("healthy capacity beat");
        assert!(healthy_beat.committed, "{}", healthy_beat.answer);
        let marker2 = "r44-auto-marker-0002";
        assert_eq!(
            super::run_enqueue(
                &ledger2.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--target-node".into(),
                    "cli-r44a-lost".into(),
                    "--prompt".into(),
                    marker2.into(),
                    "--json".into(),
                ],
            )
            .expect("enqueue on lost origin"),
            0
        );
        let old2 = ledger2.job_id_by_prompt(marker2);
        let grant2 = ledger2
            .store
            .node_gw_beat(&lost2, BOOT, 2, &r3_beat(8, &[], 1_048_576), |_| true)
            .expect("grant beat on lost");
        assert_eq!(r3_grant_pairs(&grant2.answer), vec![(old2.clone(), 1)]);
        r3_checkpoint(&ledger2, &lost2, &old2, 1, 1, "r44a", None);
        assert_eq!(
            ledger2
                .admin()
                .execute(
                    "update spawn_node_state set lost_recorded = true where node_id = $1",
                    &[&lost2],
                )
                .unwrap(),
            1
        );

        let report = super::recover_report(
            &ledger2.store,
            &super::parse_recover_args(&["--job-id".into(), old2.clone(), "--json".into()])
                .unwrap(),
        )
        .expect("automatic recovery onto the healthy peer");
        let (plan, outcome) = match report {
            super::RecoverReport::Recovered { plan, outcome, .. } => (plan, outcome),
            other => panic!("expected Recovered onto healthy peer, got {other:?}"),
        };
        assert!(
            matches!(
                plan,
                RemoteRecoveryPlan::CrossHostCheckpointFailover { ref target, .. }
                    if target.node_id == healthy && target.name == "cli-r44a-ok"
            ),
            "ranking must skip the lost node and pick the healthy peer: {plan:?}"
        );
        assert_eq!(outcome["target_node_id"], healthy);
        let succ_id = r3_successor_id(&ledger2, &old2);
        let succ = ledger2.job_row(&succ_id);
        assert_eq!(succ["spec"]["target_node_id"], healthy);
        assert_eq!(succ["excluded_nodes"], json!([lost2]));
        assert!(r3_problem(&ledger2, &succ_id).is_none());
    }

    /// R4-5 CLI half: the early `CanonicalDedup` report and a SQL race-dedup
    /// `Recovered { dedup: true }` report render the SAME unified
    /// `{ plan, recovery }` envelope for the canonical successor. The
    /// canonical successor here is created by an UNPINNED attended SQL
    /// recovery (R4-3), so its `target_node_id` is JSON null; both text
    /// renderings print `control` and never the losing caller's node id.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r4_5_dedup_envelopes_unified_and_unpinned_text_control() {
        let ledger = Ledger::new("ra400_r45_env");
        let op = ledger.node_agent_cell("cli-r45-op", 97, "c0", 8);
        let old_id = "agent-r45-env-0001";
        let mut job = agent_job(old_id, Some("cli-r45-op"));
        job.spec["inputs"]["prompt_mode"] = json!("interactive");
        ledger
            .store
            .remote_job_enqueue(&job)
            .expect("enqueue attended predecessor");

        let grant = ledger
            .store
            .node_gw_beat(&op, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("grant beat");
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(old_id.to_string(), 1)]);
        r3_checkpoint(&ledger, &op, old_id, 1, 1, "r45env", Some("nat-r45-env-1"));
        // Release the lease columns: the non-leased attended shape.
        assert_eq!(
            ledger
                .admin()
                .execute(
                    "update spawn_remote_jobs \
                        set state = 'queued', node_id = null, \
                            lease_expires_ms = null, grace_until_ms = null, \
                            leased_at_ms = null \
                      where job_id = $1",
                    &[&old_id],
                )
                .unwrap(),
            1
        );

        let canonical_plan = json!({
            "kind": "same_host_native_resume",
            "node_id": op,
            "resume_native_session_id": "nat-r45-env-1",
            "snapshot_digest": format!("sha256:{}", "aa".repeat(32)),
            "turn_seq": 1,
        });
        let rec_spec = json!({ "recovery_plan": canonical_plan });
        // First recovery via DIRECT SQL with NULL pin: the R4-3 unpinned
        // attended path resolves the operator node and commits the canonical
        // successor with no target_node_id in its spec/answer.
        let first = ledger
            .store
            .remote_job_recover(old_id, "agent-r45-env-succ-1", None, &rec_spec)
            .expect("unpinned SQL recover");
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(first["dedup"], false);
        assert!(
            first["target_node_id"].is_null(),
            "unpinned answer has null target"
        );
        assert_eq!(first["recovery_plan"]["kind"], "same_host_native_resume");
        let succ_id = "agent-r45-env-succ-1";
        let succ = ledger.job_row(succ_id);
        assert!(succ["spec"].get("target_node_id").is_none());
        assert_eq!(ledger.successor_count(old_id), 1);

        // The CLI seam's early canonical-dedup branch builds the report.
        let cd_report = super::recover_report(
            &ledger.store,
            &super::parse_recover_args(&["--job-id".into(), old_id.into(), "--json".into()])
                .unwrap(),
        )
        .expect("canonical dedup report");
        let env_cd = super::render_recover_json(&cd_report);
        let text_cd = super::render_recover_text(&cd_report);
        assert_eq!(env_cd.as_object().map(serde_json::Map::len), Some(2));
        assert_eq!(env_cd["plan"], canonical_plan);
        assert_eq!(env_cd["recovery"]["dedup"], true);
        assert_eq!(env_cd["recovery"]["new_job_id"], succ_id);
        assert_eq!(env_cd["recovery"]["old_job_id"], old_id);
        assert!(env_cd["recovery"]["target_node_id"].is_null());
        assert!(text_cd.contains("on control"), "{text_cd}");
        assert!(
            !text_cd.contains(&op),
            "canonical text must not name the operator id: {text_cd}"
        );

        // A racing retry reaches the SQL dedup branch and returns the SAME
        // canonical successor; wrap it as the Recovered(dedup:true) report
        // the CLI renderer handles on the race path. The losing caller's
        // intended pin is the operator id and must never leak into the text.
        let dedup_out = ledger
            .store
            .remote_job_recover(old_id, "agent-r45-env-race-2", None, &rec_spec)
            .expect("SQL dedup retry");
        assert_eq!(dedup_out["ok"], true);
        assert_eq!(dedup_out["dedup"], true);
        assert_eq!(dedup_out["new_job_id"], succ_id);
        assert!(dedup_out["target_node_id"].is_null());
        let plan: RemoteRecoveryPlan = serde_json::from_value(dedup_out["recovery_plan"].clone())
            .expect("canonical plan decodes");
        let rec_report = super::RecoverReport::Recovered {
            plan,
            outcome: dedup_out,
            intended_target_id: op.clone(),
        };
        let env_rec = super::render_recover_json(&rec_report);
        let text_rec = super::render_recover_text(&rec_report);
        assert_eq!(
            env_rec["plan"], env_cd["plan"],
            "envelope plan must be identical"
        );
        assert_eq!(
            env_rec["recovery"]["recovery_plan"], env_cd["recovery"]["recovery_plan"],
            "inner canonical plan must match"
        );
        assert_eq!(env_rec["recovery"]["new_job_id"], succ_id);
        assert_eq!(env_rec["recovery"]["dedup"], true);
        assert!(env_rec["recovery"]["target_node_id"].is_null());
        assert!(text_rec.contains("on control"), "{text_rec}");
        assert!(
            !text_rec.contains(&op),
            "dedup text must print control, not the loser's target {op}: {text_rec}"
        );
        // The two envelopes carry the same canonical identity core.
        let cd_core = json!({
            "plan": env_cd["plan"],
            "new_job_id": env_cd["recovery"]["new_job_id"],
            "dedup": env_cd["recovery"]["dedup"],
        });
        let rec_core = json!({
            "plan": env_rec["plan"],
            "new_job_id": env_rec["recovery"]["new_job_id"],
            "dedup": env_rec["recovery"]["dedup"],
        });
        assert_eq!(cd_core, rec_core);
    }

    /// R4-6 CLI half: an explicit `--target-node <origin>` on a LIVE
    /// adoptable HotAdopt lease succeeds with `Adopted` even when the
    /// origin's latest beat reports `free_engine_slots == 0` (the live lease
    /// occupies the slot; the explicit-target rank gate for a NEW job would
    /// otherwise reject it). Both the node-name and node-id spellings take
    /// the early path; the rendered CLI exits 0 and writes nothing.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r4_6_explicit_origin_zero_free_slots_still_adopts() {
        let ledger = Ledger::new("ra400_r46_zero");
        let op = ledger.node_agent_cell("cli-r46-op", 98, "c0", 8);

        let marker = "r46-zero-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-r46-op".into(),
                    "--prompt".into(),
                    marker.into(),
                    "--json".into(),
                ],
            )
            .expect("attended enqueue"),
            0
        );
        let old_id = ledger.job_id_by_prompt(marker);
        let grant = ledger
            .store
            .node_gw_beat(&op, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("grant beat");
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(old_id.clone(), 1)]);
        r3_checkpoint(&ledger, &op, &old_id, 1, 1, "r46", Some("nat-r46-1"));

        // The live lease occupies the engine slot: the renewal beat echoes the
        // epoch-1 lease and advertises ZERO free agent_claude slots.
        let zero = ledger
            .store
            .node_gw_beat(
                &op,
                BOOT,
                3,
                &r3_beat(0, &[(old_id.as_str(), 1)], 16_384),
                |_| true,
            )
            .expect("zero-free renewal beat");
        assert!(zero.committed, "{}", zero.answer);
        assert_eq!(zero.answer["fenced"], json!([]));

        // Name spelling of the explicit origin -> immediate Adopted.
        let args_name = super::parse_recover_args(&[
            "--job-id".into(),
            old_id.clone(),
            "--target-node".into(),
            "cli-r46-op".into(),
            "--json".into(),
        ])
        .expect("args name");
        let report = super::recover_report(&ledger.store, &args_name).expect("R4-6 name adopt");
        match report {
            super::RecoverReport::Adopted {
                plan,
                old_job_id,
                node_id,
                lease_epoch,
                turn_seq,
            } => {
                assert_eq!(old_job_id, old_id);
                assert_eq!(node_id, op);
                assert_eq!(lease_epoch, 1);
                assert_eq!(turn_seq, 1);
                assert!(
                    matches!(plan, RemoteRecoveryPlan::SameHostHotAdopt { .. }),
                    "{plan:?}"
                );
            }
            other => panic!("expected Adopted on zero-slot origin, got {other:?}"),
        }

        // Node-id spelling takes the same early path.
        let args_id = super::parse_recover_args(&[
            "--job-id".into(),
            old_id.clone(),
            "--target-node".into(),
            op.clone(),
            "--json".into(),
        ])
        .expect("args id");
        let report_id = super::recover_report(&ledger.store, &args_id).expect("R4-6 id adopt");
        assert!(
            matches!(report_id, super::RecoverReport::Adopted { .. }),
            "node-id spelling must also adopt: {report_id:?}"
        );

        // The rendered CLI path is Ok(0) and writes nothing.
        assert_eq!(
            super::run_recover(
                &ledger.store,
                &[
                    "--job-id".into(),
                    old_id.clone(),
                    "--target-node".into(),
                    "cli-r46-op".into(),
                    "--json".into(),
                ],
            )
            .expect("r46 cli"),
            0
        );
        assert_eq!(ledger.successor_count(&old_id), 0);
        let total_agent: i64 = ledger
            .admin()
            .query_one(
                "select count(*) from spawn_remote_jobs where kind = 'agent'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(total_agent, 1, "the adopted job is the only agent row");
        let row = ledger.job_row(&old_id);
        assert_eq!(row["state"], "leased");
        assert_eq!(row["lease_epoch"], 1);
        assert_eq!(row["node_id"], op);
        let recovery_events: i64 = ledger
            .admin()
            .query_one(
                "select count(*) from spawn_events \
                  where source_event_id like 'remote_job:%:recovery'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(recovery_events, 0, "Adopted emits no recovery event");
    }

    /// R5-1 (P1) CLI race pin: the seam samples the ledger clock BEFORE its
    /// job read, so a committed-but-expired lease makes the planner choose
    /// the Case C native-resume SQL arm with `require_lease_expired: true`.
    /// A heartbeat renewal on another connection holds the job row lock with
    /// an uncommitted future expiry; the recover call blocks on `FOR UPDATE`,
    /// the test observes that lock wait in `pg_locks`, then commits the
    /// renewal. READ COMMITTED re-reads the renewed row (EvalPlanQual) and
    /// the SQL guard returns `lease_still_live`; the seam converts it to
    /// `RecoverReport::Adopted` carrying the renewed node/epoch/turn and the
    /// checkpoint's native session id. Zero fencing/successors/events: the
    /// row stays leased at epoch 1 with a future expiry.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r5_cli_renewed_live_lease_race_becomes_adopted_without_fence() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let ledger = Ledger::new("ra400_r51_race");
        let op = ledger.node_agent_cell("cli-r51-race-op", 101, "c0", 8);
        let marker = "r51-race-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &ledger.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-r51-race-op".into(),
                    "--prompt".into(),
                    marker.into(),
                    "--json".into(),
                ],
            )
            .expect("attended enqueue"),
            0
        );
        let old_id = ledger.job_id_by_prompt(marker);
        let grant = ledger
            .store
            .node_gw_beat(&op, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("grant beat");
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(old_id.clone(), 1)]);
        r3_checkpoint(
            &ledger,
            &op,
            &old_id,
            1,
            1,
            "r51-race",
            Some("nat-r51-race-1"),
        );

        // The committed lease is stale/expired on the ledger clock: the
        // seam's pre-read classifies the origin Online with
        // `terminal_alive = false` and plans SameHostNativeResume (attended
        // + native checkpoint), i.e. the Case C SQL arm carrying the R5-1 flag.
        assert_eq!(
            ledger
                .admin()
                .execute(
                    "update spawn_remote_jobs \
                        set lease_expires_ms = spawn_now_ms() - 60000 \
                      where job_id = $1",
                    &[&old_id],
                )
                .unwrap(),
            1
        );

        let schema_name = ledger.schema.name().to_string();
        let db_url = ledger.schema.url().to_string();

        let report = std::thread::scope(|scope| {
            let (locked_tx, locked_rx) = mpsc::channel::<()>();
            let (commit_tx, commit_rx) = mpsc::channel::<()>();
            let (pid_tx, pid_rx) = mpsc::channel::<i32>();

            // The renewing heartbeat connection: lock the job row and apply
            // the renewal (uncommitted) before signalling the test.
            let renew_old = old_id.clone();
            let renew_schema = schema_name.clone();
            let renew_url = db_url.clone();
            let renewer = scope.spawn(move || {
                let mut client = postgres::Client::connect(&renew_url, postgres::NoTls)
                    .expect("renewer connect");
                client
                    .batch_execute(&format!("set search_path to {renew_schema}"))
                    .expect("renewer schema");
                let renew_pid: i32 = client
                    .query_one("select pg_backend_pid()", &[])
                    .expect("renewer pid")
                    .get(0);
                pid_tx.send(renew_pid).expect("renewer pid signal");
                client.batch_execute("begin").expect("renewer begin");
                assert_eq!(
                    client
                        .execute(
                            "select 1 from spawn_remote_jobs where job_id = $1 for update",
                            &[&renew_old],
                        )
                        .expect("renewer row lock"),
                    1
                );
                assert_eq!(
                    client
                        .execute(
                            "update spawn_remote_jobs \
                                set lease_expires_ms = spawn_now_ms() + 120000 \
                              where job_id = $1",
                            &[&renew_old],
                        )
                        .expect("renewal update"),
                    1
                );
                locked_tx.send(()).expect("locked signal");
                commit_rx
                    .recv_timeout(Duration::from_secs(30))
                    .expect("commit signal");
                client.batch_execute("commit").expect("renewer commit");
            });

            locked_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("renewer locked");
            let renew_pid = pid_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("renewer backend pid");

            // The CLI seam on a scoped thread borrowing the ledger store. Its
            // plain reads see the committed expired row; its recover call
            // blocks on the renewer's row lock inside the SQL function.
            let cli_old = old_id.clone();
            let cli = scope.spawn(|| {
                let args =
                    super::parse_recover_args(&["--job-id".into(), cli_old, "--json".into()])
                        .expect("race args");
                super::recover_report(&ledger.store, &args)
            });

            // Wait deterministically until the CLI's recover statement waits
            // on the renewer's transaction. Against a row the renewer has
            // UPDATEd but not committed, READ COMMITTED makes the blocked
            // FOR UPDATE wait on the renewer's transactionid lock: an
            // ungranted `transactionid` row whose xid matches the renewer's
            // granted xid lock (pid = renew_pid). A join through
            // pg_class/relation misses this wait because the transactionid
            // lock has no relation (verified against PG16 pg_locks).
            let mut watcher = ledger.admin();
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut saw_wait = false;
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
                let waiting: i64 = watcher
                    .query_one(
                        "select count(*) from pg_locks w \
                         where w.locktype = 'transactionid' and not w.granted \
                           and exists ( \
                             select 1 from pg_locks b \
                              where b.locktype = 'transactionid' and b.granted \
                                and b.transactionid = w.transactionid \
                                and b.pid = $1)",
                        &[&renew_pid],
                    )
                    .expect("lock poll")
                    .get(0);
                if waiting > 0 {
                    saw_wait = true;
                    break;
                }
            }
            if !saw_wait {
                // Best-effort diagnostics from the captured test output.
                let mut diag = ledger.admin();
                if let Ok(rows) = diag.query(
                    "select pid, locktype, granted, mode, coalesce(transactionid::text, '<null>') \
                       from pg_locks where not granted or pid = $1 order by pid",
                    &[&renew_pid],
                ) {
                    for row in &rows {
                        eprintln!(
                            "R5DIAG lock pid={} type={} granted={} mode={} xid={}",
                            row.get::<_, i32>(0),
                            row.get::<_, String>(1),
                            row.get::<_, bool>(2),
                            row.get::<_, String>(3),
                            row.get::<_, String>(4),
                        );
                    }
                }
                if let Ok(rows) = diag.query(
                    "select pid, state, coalesce(wait_event_type, ''), coalesce(wait_event, ''), \
                            left(regexp_replace(query, '[[:space:]]+', ' ', 'g'), 140) \
                       from pg_stat_activity \
                      where wait_event_type = 'Lock' \
                         or query like '%spawn_remote_job_recover%'",
                    &[],
                ) {
                    for row in &rows {
                        eprintln!(
                            "R5DIAG activity pid={} state={} wait={}/{} query={}",
                            row.get::<_, i32>(0),
                            row.get::<_, String>(1),
                            row.get::<_, String>(2),
                            row.get::<_, String>(3),
                            row.get::<_, String>(4),
                        );
                    }
                }
            }
            assert!(saw_wait, "the CLI recover blocked on the renewed row lock");

            // Release the renewal; the blocked FOR UPDATE re-reads the
            // committed live row and the SQL guard refuses the fence.
            commit_tx.send(()).expect("commit signal send");

            let report = cli.join().expect("cli thread");
            renewer.join().expect("renewer thread");
            report
        })
        .expect("recover_report must not panic");

        match report {
            super::RecoverReport::Adopted {
                plan,
                old_job_id: reported_old,
                node_id,
                lease_epoch,
                turn_seq,
            } => {
                assert_eq!(reported_old, old_id);
                assert_eq!(node_id, op);
                assert_eq!(lease_epoch, 1);
                assert_eq!(turn_seq, 1);
                match plan {
                    RemoteRecoveryPlan::SameHostHotAdopt {
                        node_id: plan_node,
                        job_id: plan_job,
                        lease_epoch: plan_epoch,
                        turn_seq: plan_turn,
                        native_session_id,
                    } => {
                        assert_eq!(plan_node, op);
                        assert_eq!(plan_job, old_id);
                        assert_eq!(plan_epoch, 1);
                        assert_eq!(plan_turn, 1);
                        assert_eq!(native_session_id.as_deref(), Some("nat-r51-race-1"));
                    }
                    other => panic!("expected SameHostHotAdopt plan, got {other:?}"),
                }
            }
            other => panic!("expected Adopted from the lease_still_live conversion, got {other:?}"),
        }

        // Zero mutation/fencing/successors/events: the renewed row is still
        // leased to the origin at epoch 1 with a future expiry.
        assert_eq!(ledger.successor_count(&old_id), 0);
        let row = ledger.job_row(&old_id);
        assert_eq!(row["state"], "leased");
        assert_eq!(row["lease_epoch"], 1);
        assert_eq!(row["node_id"], op);
        let now_ms: i64 = ledger
            .admin()
            .query_one("select spawn_now_ms()", &[])
            .unwrap()
            .get(0);
        assert!(
            row["lease_expires_ms"]
                .as_i64()
                .is_some_and(|expires| expires > now_ms),
            "the renewal must have committed a future expiry: {row}"
        );
        let recovery_events: i64 = ledger
            .admin()
            .query_one(
                "select count(*) from spawn_events \
                  where source_event_id like 'remote_job:%:recovery'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(
            recovery_events, 0,
            "lease_still_live emits no recovery event"
        );
    }

    /// R5-2 (P1) CLI pin: the explicit-origin HotAdopt match requires the
    /// named node to be the planned origin's exact id AND still enrolled in
    /// the old job's exact cell AND the attendance binding to name that same
    /// node. Moving the live origin to another cell makes the early Adopted
    /// match fail; the seam falls through to `resolve_explicit_recovery_target`,
    /// whose cell gate rejects with "recovery cannot cross cells" (no
    /// cross-cell adoption, zero writes). The same-cell explicit origin with
    /// `free_engine_slots == 0` still takes the early Adopted path because
    /// the live lease itself occupies the slot.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r5_cli_cross_cell_explicit_origin_refused_and_same_cell_zero_slots_adopts() {
        // ---- Ledger 1: the live attended origin is re-enrolled into c-other.
        let cross = Ledger::new("ra400_r52_cross");
        let xop = cross.node_agent_cell("cli-r52-xop", 111, "c0", 8);
        let xmarker = "r52-cross-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &cross.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-r52-xop".into(),
                    "--prompt".into(),
                    xmarker.into(),
                    "--json".into(),
                ],
            )
            .expect("cross attended enqueue"),
            0
        );
        let xid = cross.job_id_by_prompt(xmarker);
        let xgrant = cross
            .store
            .node_gw_beat(&xop, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("cross grant beat");
        assert_eq!(r3_grant_pairs(&xgrant.answer), vec![(xid.clone(), 1)]);
        r3_checkpoint(
            &cross,
            &xop,
            &xid,
            1,
            1,
            "r52-cross",
            Some("nat-r52-cross-1"),
        );
        // The live epoch-1 lease occupies the slot: a zero-free echo renews.
        let xzero = cross
            .store
            .node_gw_beat(
                &xop,
                BOOT,
                3,
                &r3_beat(0, &[(xid.as_str(), 1)], 16_384),
                |_| true,
            )
            .expect("cross zero-free renewal beat");
        assert!(xzero.committed, "{}", xzero.answer);
        assert_eq!(xzero.answer["fenced"], json!([]));
        // Cross-cell re-enrollment of the active origin while its lease lives.
        assert_eq!(
            cross
                .admin()
                .execute(
                    "update spawn_node_state set cell_id = 'c-other' where node_id = $1",
                    &[&xop],
                )
                .unwrap(),
            1
        );

        let xerr = super::recover_report(
            &cross.store,
            &super::parse_recover_args(&[
                "--job-id".into(),
                xid.clone(),
                "--target-node".into(),
                "cli-r52-xop".into(),
                "--json".into(),
            ])
            .expect("cross args"),
        )
        .expect_err("a cross-cell explicit origin must be refused");
        assert!(
            xerr.contains("recovery cannot cross cells"),
            "expected the cross-cell rejection, got: {xerr}"
        );
        let xrow = cross.job_row(&xid);
        assert_eq!(xrow["state"], "leased");
        assert_eq!(xrow["lease_epoch"], 1);
        assert_eq!(xrow["node_id"], xop);
        assert_eq!(cross.successor_count(&xid), 0);
        let xevents: i64 = cross
            .admin()
            .query_one(
                "select count(*) from spawn_events \
                  where source_event_id like 'remote_job:%:recovery'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(
            xevents, 0,
            "the cross-cell refusal writes no recovery event"
        );

        // ---- Ledger 2: same cell, zero free slots, explicit origin adopts.
        let same = Ledger::new("ra400_r52_same");
        let sop = same.node_agent_cell("cli-r52-sop", 112, "c0", 8);
        let smarker = "r52-same-marker-0002";
        assert_eq!(
            super::run_enqueue(
                &same.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-r52-sop".into(),
                    "--prompt".into(),
                    smarker.into(),
                    "--json".into(),
                ],
            )
            .expect("same-cell attended enqueue"),
            0
        );
        let sid = same.job_id_by_prompt(smarker);
        let sgrant = same
            .store
            .node_gw_beat(&sop, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("same grant beat");
        assert_eq!(r3_grant_pairs(&sgrant.answer), vec![(sid.clone(), 1)]);
        r3_checkpoint(&same, &sop, &sid, 1, 1, "r52-same", Some("nat-r52-same-1"));
        let szero = same
            .store
            .node_gw_beat(
                &sop,
                BOOT,
                3,
                &r3_beat(0, &[(sid.as_str(), 1)], 16_384),
                |_| true,
            )
            .expect("same zero-free renewal beat");
        assert!(szero.committed, "{}", szero.answer);
        assert_eq!(szero.answer["fenced"], json!([]));

        let report = super::recover_report(
            &same.store,
            &super::parse_recover_args(&[
                "--job-id".into(),
                sid.clone(),
                "--target-node".into(),
                "cli-r52-sop".into(),
                "--json".into(),
            ])
            .expect("same-cell args"),
        )
        .expect("same-cell zero-slot explicit origin must still adopt");
        match report {
            super::RecoverReport::Adopted {
                node_id,
                lease_epoch,
                turn_seq,
                ..
            } => {
                assert_eq!(node_id, sop);
                assert_eq!(lease_epoch, 1);
                assert_eq!(turn_seq, 1);
            }
            other => panic!("expected Adopted for the same-cell zero-slot origin, got {other:?}"),
        }
        assert_eq!(same.successor_count(&sid), 0);
        let srow = same.job_row(&sid);
        assert_eq!(srow["state"], "leased");
        assert_eq!(srow["lease_epoch"], 1);
        assert_eq!(srow["node_id"], sop);
    }

    /// R6-1B (PR#400 R6): the Case A `SameHostHotAdopt` return takes a SECOND
    /// clock sample after the job read. A lease live at the pre-read sample
    /// but at/past expiry at the confirmation must NOT be adopted on the stale
    /// verdict: the seam downgrades the origin to `Online { terminal_alive:
    /// false }`, re-plans and falls through to the locked SQL recover with
    /// `require_lease_expired: true`. Injectable clocks pin the
    /// `now_before < lease_expires_ms <= now_confirm` window deterministically
    /// (no 30 s sleep). Part A drives both SQL outcomes: a genuinely expired
    /// row fences + creates the successor; a still-live row answers
    /// `lease_still_live` and converts to Adopted. Part B races a
    /// lock-holding transaction that renews the lease AND commits a newer
    /// turn-2 checkpoint with a different native id; the Adopted report must
    /// pair SQL's `turn_seq = 2` with SQL's `native_session_id` (the same
    /// locked `v_ckpt` row), never the stale pre-lock CLI checkpoint's
    /// turn 1 / native id.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r6_cli_expired_between_read_and_confirm_falls_through_and_pairs_sql_native_id() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        // ---- Pure seam predicate: strict second-sample boundary ----------
        let leased = |expires: i64| RemoteJobProgress::Leased {
            node_id: "r6-origin".to_string(),
            leased_at_ms: 1000,
            lease_expires_ms: expires,
        };
        assert!(super::confirm_hot_adopt_live(&leased(5000), 4999));
        // Equality is already expired: the SQL guard uses the same strict
        // `lease_expires_ms > now` comparison.
        assert!(!super::confirm_hot_adopt_live(&leased(5000), 5000));
        assert!(!super::confirm_hot_adopt_live(&leased(5000), 5001));
        // Any non-Leased progress fails the confirmation.
        assert!(!super::confirm_hot_adopt_live(
            &RemoteJobProgress::Queued {
                queue_deadline_ms: None
            },
            0
        ));

        // ---- Part A1: window expires at confirm; SQL sees a really expired
        // lease and fences + creates the successor through Case C. ----------
        let a = Ledger::new("ra400_r6cli_a");
        let opa = a.node_agent_cell("cli-r6a-op", 131, "c0", 8);
        let marker_a = "r6cli-a-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &a.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-r6a-op".into(),
                    "--prompt".into(),
                    marker_a.into(),
                    "--json".into(),
                ],
            )
            .expect("Part A enqueue"),
            0
        );
        let ida = a.job_id_by_prompt(marker_a);
        let grant_a = a
            .store
            .node_gw_beat(&opa, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("Part A grant beat");
        assert!(grant_a.committed, "{}", grant_a.answer);
        assert_eq!(r3_grant_pairs(&grant_a.answer), vec![(ida.clone(), 1)]);
        r3_checkpoint(&a, &opa, &ida, 1, 1, "r6cli-a", Some("nat-r6a-exp-1"));

        // Age the committed lease past the REAL ledger clock so SQL's
        // post-lock guard takes the fence branch.
        assert_eq!(
            a.admin()
                .execute(
                    "update spawn_remote_jobs \
                        set lease_expires_ms = spawn_now_ms() - 5000 \
                      where job_id = $1",
                    &[&ida],
                )
                .unwrap(),
            1
        );
        let expires_a = a.job_row(&ida)["lease_expires_ms"]
            .as_i64()
            .expect("stored expiry");
        // The injected pre-read sample is well before the (already past)
        // expiry, so the initial classification is HotAdopt; the injected
        // confirmation sits exactly at the expiry and fails the strict check.
        let before_a = expires_a - 60_000;
        let args_a = super::parse_recover_args(&["--job-id".into(), ida.clone(), "--json".into()])
            .expect("Part A args");
        let report_a =
            super::recover_report_with_confirm(&a.store, &args_a, before_a, Some(expires_a))
                .expect("Part A1 seam must return a report");
        match report_a {
            super::RecoverReport::Recovered {
                plan,
                outcome,
                intended_target_id,
            } => {
                assert!(
                    matches!(plan, RemoteRecoveryPlan::SameHostNativeResume { .. }),
                    "re-planned attended origin must be SameHostNativeResume: {plan:?}"
                );
                assert_eq!(outcome["ok"], true, "{outcome}");
                assert_eq!(outcome["fenced_epoch"], 2);
                assert_eq!(intended_target_id, opa);
                let successor_id = a
                    .admin()
                    .query_one(
                        "select job_id from spawn_remote_jobs \
                          where spec ->> 'recovered_from_job_id' = $1",
                        &[&ida],
                    )
                    .unwrap()
                    .get::<_, String>(0);
                assert_eq!(outcome["new_job_id"], successor_id);
                let succ = a.job_row(&successor_id);
                assert_eq!(succ["spec"]["recovered_from_job_id"], ida);
                assert!(
                    succ["spec"].get("require_lease_expired").is_none(),
                    "the control flag must not be persisted: {succ}"
                );
            }
            other => panic!("Part A1 expected Recovered fence/successor, got {other:?}"),
        }
        assert_eq!(a.successor_count(&ida), 1);
        let row_a = a.job_row(&ida);
        assert_eq!(row_a["state"], "cancelled");
        assert_eq!(row_a["lease_epoch"], 2);
        assert!(row_a["node_id"].is_null());
        let events_a: i64 = a
            .admin()
            .query_one(
                "select count(*) from spawn_events \
                  where source_event_id like 'remote_job:%:recovery'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(
            events_a, 1,
            "the fence + enqueue emit exactly one recovery event"
        );

        // ---- Part A2: the confirmation window fails on an injected boundary
        // while the REAL row is still live; SQL's guard answers
        // lease_still_live and the CLI converts it to Adopted, pairing the
        // SQL-echoed turn/native ids. ---------------------------------------
        let b = Ledger::new("ra400_r6cli_b");
        let opb = b.node_agent_cell("cli-r6b-op", 132, "c0", 8);
        let marker_b = "r6cli-b-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &b.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-r6b-op".into(),
                    "--prompt".into(),
                    marker_b.into(),
                    "--json".into(),
                ],
            )
            .expect("Part B-live enqueue"),
            0
        );
        let idb = b.job_id_by_prompt(marker_b);
        let grant_b = b
            .store
            .node_gw_beat(&opb, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("Part B-live grant beat");
        assert_eq!(r3_grant_pairs(&grant_b.answer), vec![(idb.clone(), 1)]);
        r3_checkpoint(&b, &opb, &idb, 1, 1, "r6cli-b", Some("nat-r6b-live-1"));
        assert_eq!(
            b.admin()
                .execute(
                    "update spawn_remote_jobs \
                        set lease_expires_ms = spawn_now_ms() + 120000 \
                      where job_id = $1",
                    &[&idb],
                )
                .unwrap(),
            1
        );
        let expires_b = b.job_row(&idb)["lease_expires_ms"]
            .as_i64()
            .expect("live expiry");
        let before_b = expires_b - 30_000;
        let args_b = super::parse_recover_args(&["--job-id".into(), idb.clone(), "--json".into()])
            .expect("Part B-live args");
        let report_b =
            super::recover_report_with_confirm(&b.store, &args_b, before_b, Some(expires_b))
                .expect("Part A2 seam must return a report");
        match report_b {
            super::RecoverReport::Adopted {
                plan,
                node_id,
                lease_epoch,
                turn_seq,
                ..
            } => {
                assert_eq!(node_id, opb);
                assert_eq!(lease_epoch, 1);
                assert_eq!(turn_seq, 1);
                match plan {
                    RemoteRecoveryPlan::SameHostHotAdopt {
                        native_session_id, ..
                    } => {
                        assert_eq!(native_session_id.as_deref(), Some("nat-r6b-live-1"));
                    }
                    other => panic!("expected SameHostHotAdopt plan, got {other:?}"),
                }
            }
            other => panic!("Part A2 expected Adopted via SQL lease_still_live, got {other:?}"),
        }
        assert_eq!(b.successor_count(&idb), 0);
        let row_b = b.job_row(&idb);
        assert_eq!(row_b["state"], "leased");
        assert_eq!(row_b["lease_epoch"], 1);
        assert_eq!(row_b["node_id"], opb);

        // ---- Part B (race): a lock-holding tx renews the lease and commits
        // a turn-2 checkpoint with a NEW native id while the CLI seam has
        // already read the stale turn-1 checkpoint. The R6 injected clocks
        // force the second confirmation to fail, so the CLI reaches SQL and
        // blocks on the lock; after the commit SQL returns lease_still_live
        // with turn 2 / nat-r6c-new-2 and the adoption must pair exactly
        // those two SQL values. ---------------------------------------------
        let c = Ledger::new("ra400_r6cli_c");
        let opc = c.node_agent_cell("cli-r6c-op", 133, "c0", 8);
        let marker_c = "r6cli-c-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &c.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-r6c-op".into(),
                    "--prompt".into(),
                    marker_c.into(),
                    "--json".into(),
                ],
            )
            .expect("Part C enqueue"),
            0
        );
        let idc = c.job_id_by_prompt(marker_c);
        let grant_c = c
            .store
            .node_gw_beat(&opc, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("Part C grant beat");
        assert_eq!(r3_grant_pairs(&grant_c.answer), vec![(idc.clone(), 1)]);
        r3_checkpoint(&c, &opc, &idc, 1, 1, "r6cli-c", Some("nat-r6c-old-1"));
        assert_eq!(
            c.admin()
                .execute(
                    "update spawn_remote_jobs \
                        set lease_expires_ms = spawn_now_ms() + 30000 \
                      where job_id = $1",
                    &[&idc],
                )
                .unwrap(),
            1
        );
        let expires_c = c.job_row(&idc)["lease_expires_ms"]
            .as_i64()
            .expect("Part C expiry");
        // The CLI's in-memory progress copy carries this committed E_c; the
        // injected confirmation at exactly E_c fails the strict check. The
        // renewer's uncommitted +120 s renewal is invisible to the CLI read.
        let before_c = expires_c - 10_000;
        let confirm_c = Some(expires_c);
        let digest_c1 = format!("sha256:{}", "f".repeat(64));
        let digest_c2 = format!("sha256:{}", "0".repeat(64));

        let report_c = std::thread::scope(|scope| {
            let (locked_tx, locked_rx) = mpsc::channel::<()>();
            let (proceed_tx, proceed_rx) = mpsc::channel::<()>();
            let (pid_tx, pid_rx) = mpsc::channel::<i32>();

            // The renewer/CKPT tx: lock the job, renew the lease, insert the
            // newer turn-2 checkpoint (same epoch 1, different native id),
            // all uncommitted until the CLI is observed waiting.
            let ren_old = idc.clone();
            let ren_node = opc.clone();
            let ren_schema = c.schema.name().to_string();
            let ren_url = c.schema.url().to_string();
            let ren_d1 = digest_c1.clone();
            let ren_d2 = digest_c2.clone();
            let renewer = scope.spawn(move || {
                let mut client =
                    postgres::Client::connect(&ren_url, postgres::NoTls).expect("renewer connect");
                client
                    .batch_execute(&format!("set search_path to {ren_schema}"))
                    .expect("renewer schema");
                let ren_pid: i32 = client
                    .query_one("select pg_backend_pid()", &[])
                    .expect("renewer pid")
                    .get(0);
                pid_tx.send(ren_pid).expect("renewer pid signal");
                client.batch_execute("begin").expect("renewer begin");
                assert_eq!(
                    client
                        .execute(
                            "select 1 from spawn_remote_jobs where job_id = $1 for update",
                            &[&ren_old],
                        )
                        .expect("renewer row lock"),
                    1
                );
                assert_eq!(
                    client
                        .execute(
                            "update spawn_remote_jobs \
                                set lease_expires_ms = spawn_now_ms() + 120000 \
                              where job_id = $1",
                            &[&ren_old],
                        )
                        .expect("renewal update"),
                    1
                );
                assert_eq!(
                    client
                        .execute(
                            "insert into spawn_remote_checkpoints \
                                (job_id, lease_epoch, turn_seq, node_id, \
                                 snapshot_digest, tree_digest, native_session_id, \
                                 source_event_id, idempotency_key, recorded_at_ms) \
                             values ($1, 1, 2, $2, $3, $4, 'nat-r6c-new-2', \
                                     'evt-r6c-new2', 'idem-r6c-new2', spawn_now_ms())",
                            &[&ren_old, &ren_node, &ren_d1, &ren_d2],
                        )
                        .expect("turn-2 checkpoint insert"),
                    1
                );
                locked_tx.send(()).expect("locked signal");
                proceed_rx
                    .recv_timeout(Duration::from_secs(30))
                    .expect("proceed signal");
                client.batch_execute("commit").expect("renewer commit");
            });

            locked_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("renewer locked");
            let ren_pid = pid_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("renewer pid");

            // The R6 seam on a scoped thread: its plain reads see the
            // committed turn-1 checkpoint and E_c; the injected confirmation
            // fails; the Case C SQL call blocks on the renewer's lock.
            let cli_old = idc.clone();
            let cli = scope.spawn(|| {
                let args =
                    super::parse_recover_args(&["--job-id".into(), cli_old, "--json".into()])
                        .expect("Part C args");
                super::recover_report_with_confirm(&c.store, &args, before_c, confirm_c)
            });

            // Deterministic lock-wait observation (ungranted transactionid
            // joined to the renewer's granted xid lock; no relation entry).
            let mut watcher = c.admin();
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut saw_wait = false;
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
                let waiting: i64 = watcher
                    .query_one(
                        "select count(*) from pg_locks w \
                         where w.locktype = 'transactionid' and not w.granted \
                           and exists ( \
                             select 1 from pg_locks b \
                              where b.locktype = 'transactionid' and b.granted \
                                and b.transactionid = w.transactionid \
                                and b.pid = $1)",
                        &[&ren_pid],
                    )
                    .expect("lock poll")
                    .get(0);
                if waiting > 0 {
                    saw_wait = true;
                    break;
                }
            }
            if !saw_wait {
                let mut diag = c.admin();
                if let Ok(rows) = diag.query(
                    "select pid, state, coalesce(wait_event_type, ''), coalesce(wait_event, ''), \
                            left(regexp_replace(query, '[[:space:]]+', ' ', 'g'), 140) \
                       from pg_stat_activity \
                      where wait_event_type = 'Lock' or query like '%spawn_remote_job_recover%'",
                    &[],
                ) {
                    for row in &rows {
                        eprintln!(
                            "R6CLI_DIAG pid={} state={} wait={}/{} query={}",
                            row.get::<_, i32>(0),
                            row.get::<_, String>(1),
                            row.get::<_, String>(2),
                            row.get::<_, String>(3),
                            row.get::<_, String>(4),
                        );
                    }
                }
            }
            assert!(
                saw_wait,
                "the R6 seam's SQL recover blocked on the renewer lock"
            );

            proceed_tx.send(()).expect("proceed send");
            let report = cli.join().expect("CLI thread joined");
            renewer.join().expect("renewer thread joined");
            report
        })
        .expect("Part C seam must return a report");

        // Capture the full Debug rendering before the match moves the report
        // fields out; the stale CLI checkpoint native id must never appear.
        let report_debug = format!("{report_c:?}");
        assert!(
            !report_debug.contains("nat-r6c-old-1"),
            "the stale CLI checkpoint native id must not leak into the adoption: {report_debug}"
        );

        match report_c {
            super::RecoverReport::Adopted {
                plan,
                old_job_id,
                node_id,
                lease_epoch,
                turn_seq,
            } => {
                assert_eq!(old_job_id, idc);
                assert_eq!(node_id, opc);
                assert_eq!(lease_epoch, 1);
                // The SQL outcome's newer turn wins over the CLI's stale
                // pre-lock checkpoint read (turn 1).
                assert_eq!(turn_seq, 2);
                match plan {
                    RemoteRecoveryPlan::SameHostHotAdopt {
                        node_id: plan_node,
                        job_id: plan_job,
                        lease_epoch: plan_epoch,
                        turn_seq: plan_turn,
                        native_session_id,
                    } => {
                        assert_eq!(plan_node, opc);
                        assert_eq!(plan_job, idc);
                        assert_eq!(plan_epoch, 1);
                        assert_eq!(plan_turn, 2);
                        // The native id is paired with the SAME SQL-locked
                        // turn-2 row, never the stale nat-r6c-old-1.
                        assert_eq!(native_session_id.as_deref(), Some("nat-r6c-new-2"));
                    }
                    other => {
                        panic!("expected SameHostHotAdopt plan paired from SQL, got {other:?}")
                    }
                }
            }
            other => panic!("Part C expected Adopted paired with SQL turn2/nat-new, got {other:?}"),
        }

        // Zero mutation: the renewed lease is still epoch 1 on the origin,
        // no successor and no recovery event; the latest checkpoint is the
        // turn-2 row the SQL guard echoed.
        assert_eq!(c.successor_count(&idc), 0);
        let row_c = c.job_row(&idc);
        assert_eq!(row_c["state"], "leased");
        assert_eq!(row_c["lease_epoch"], 1);
        assert_eq!(row_c["node_id"], opc);
        let latest = c
            .admin()
            .query_one(
                "select turn_seq, native_session_id from spawn_remote_checkpoints \
                  where job_id = $1 \
                  order by recorded_at_ms desc, lease_epoch desc, turn_seq desc limit 1",
                &[&idc],
            )
            .unwrap();
        assert_eq!(latest.get::<_, i64>(0), 2);
        assert_eq!(
            latest.get::<_, Option<String>>(1),
            Some("nat-r6c-new-2".to_string())
        );
        let events_c: i64 = c
            .admin()
            .query_one(
                "select count(*) from spawn_events \
                  where source_event_id like 'remote_job:%:recovery'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(
            events_c, 0,
            "lease_still_live performs no recovery write/event"
        );
    }

    /// R7-1 (PR#400 R7 P1): when the OLD JOB ITSELF holds the origin's last
    /// engine slot (a zero-free beat echoing its live lease), the R6-1B
    /// confirmation can fail on injected clocks while the real row is renewed
    /// and live. The seam must credit the holding origin's occupied slot in
    /// BOTH the planner candidates and `resolve_explicit_recovery_target`, so
    /// an explicit `--target-node <origin>` passes the closed rank gate and
    /// the SQL `require_lease_expired` guard answers `lease_still_live` ->
    /// `Adopted` with zero fencing and zero successors. A non-holding
    /// zero-slot peer is still rejected before SQL, and a cross-cell origin
    /// is still refused by the cell gate.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r7_cli_same_origin_zero_slots_reaches_sql_renewal_guard_and_adopts() {
        // ---- Part 1: the holding origin is the cell's full node; the
        // zero-free renewal beat advertises `free_engine_slots == 0` because
        // THIS job occupies the last slot. The injected confirmation sits at
        // the cached expiry (the strict check fails -> downgrade/re-plan),
        // while the real row carries a future expiry so SQL's post-lock guard
        // returns `lease_still_live`. ---------------------------------------
        let main = Ledger::new("ra400_r7_main");
        let op = main.node_agent_cell("cli-r7-origin", 141, "c0", 8);
        let marker_main = "r7-main-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &main.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-r7-origin".into(),
                    "--prompt".into(),
                    marker_main.into(),
                    "--json".into(),
                ],
            )
            .expect("R7 main attended enqueue"),
            0
        );
        let id = main.job_id_by_prompt(marker_main);
        let grant = main
            .store
            .node_gw_beat(&op, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("R7 main grant beat");
        assert!(grant.committed, "{}", grant.answer);
        assert_eq!(r3_grant_pairs(&grant.answer), vec![(id.clone(), 1)]);
        r3_checkpoint(&main, &op, &id, 1, 1, "r7-main", Some("nat-r7-main-1"));
        // The live epoch-1 lease occupies the origin's last slot: a zero-free
        // echo renews and persists `agent_claude.free = 0`.
        let zero = main
            .store
            .node_gw_beat(
                &op,
                BOOT,
                3,
                &r3_beat(0, &[(id.as_str(), 1)], 16_384),
                |_| true,
            )
            .expect("R7 main zero-free renewal beat");
        assert!(zero.committed, "{}", zero.answer);
        assert_eq!(zero.answer["fenced"], json!([]));
        // The real row is renewed to a future ledger-clock expiry (the
        // heartbeat-renewed lease the SQL guard must see under the lock).
        assert_eq!(
            main.admin()
                .execute(
                    "update spawn_remote_jobs \
                        set lease_expires_ms = spawn_now_ms() + 120000 \
                      where job_id = $1",
                    &[&id],
                )
                .unwrap(),
            1
        );
        let expires = main.job_row(&id)["lease_expires_ms"]
            .as_i64()
            .expect("R7 main live expiry");
        // The injected pre-read sample is before the cached expiry (initial
        // HotAdopt classification); the confirmation at exactly the cached
        // expiry fails the strict `lease_expires_ms > now_confirm` check.
        let before = expires - 60_000;
        let args = super::parse_recover_args(&[
            "--job-id".into(),
            id.clone(),
            "--target-node".into(),
            "cli-r7-origin".into(),
            "--json".into(),
        ])
        .expect("R7 main args");
        let report = super::recover_report_with_confirm(&main.store, &args, before, Some(expires))
            .expect("R7 main seam must convert SQL lease_still_live to Adopted");
        match report {
            super::RecoverReport::Adopted {
                plan,
                node_id,
                lease_epoch,
                turn_seq,
                ..
            } => {
                assert_eq!(node_id, op);
                assert_eq!(lease_epoch, 1);
                assert_eq!(turn_seq, 1);
                match plan {
                    RemoteRecoveryPlan::SameHostHotAdopt {
                        node_id: plan_node,
                        lease_epoch: plan_epoch,
                        turn_seq: plan_turn,
                        native_session_id,
                        ..
                    } => {
                        assert_eq!(plan_node, op);
                        assert_eq!(plan_epoch, 1);
                        assert_eq!(plan_turn, 1);
                        assert_eq!(native_session_id.as_deref(), Some("nat-r7-main-1"));
                    }
                    other => panic!("R7 main expected SQL-paired SameHostHotAdopt, got {other:?}"),
                }
            }
            other => panic!("R7 main expected Adopted via the SQL renewal guard, got {other:?}"),
        }
        // Zero fencing and zero successors: the guard returned before any
        // recovery write; the job is still the live epoch-1 lease on op.
        assert_eq!(main.successor_count(&id), 0);
        let row = main.job_row(&id);
        assert_eq!(row["state"], "leased");
        assert_eq!(row["lease_epoch"], 1);
        assert_eq!(row["node_id"], op);
        let events: i64 = main
            .admin()
            .query_one(
                "select count(*) from spawn_events \
                  where source_event_id like 'remote_job:%:recovery'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(events, 0, "lease_still_live performs no recovery event");

        // ---- Part 2: a DIFFERENT node that also advertises zero free slots
        // but does NOT hold the old job gets NO slot credit: the explicit
        // rank gate rejects it before any SQL call. The job is enqueued
        // unattended (no `--attendance attended`) but pinned at enqueue to
        // the holding origin uo (the same deterministic grant shape as
        // R4-2), so its epoch-1 lease lands on uo; the recovery request then
        // names the FULL PEER uz. With unattended attendance the runtime-2
        // gate stays open for the Linux probed peer and the empty rank is
        // specifically the `free_engine_slots > 0` rule. --------------------
        let other = Ledger::new("ra400_r7_other");
        let uo = other.node_agent_cell("cli-r7u-origin", 145, "c0", 8);
        let uz = other.node_agent_cell("cli-r7u-full", 146, "c0", 0);
        assert_ne!(uo, uz, "the two cell peers must be distinct nodes");
        let marker_other = "r7u-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &other.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--target-node".into(),
                    "cli-r7u-origin".into(),
                    "--prompt".into(),
                    marker_other.into(),
                    "--json".into(),
                ],
            )
            .expect("R7 other unattended enqueue pinned to the holding origin"),
            0
        );
        let uid = other.job_id_by_prompt(marker_other);
        // The pinned enqueue target is uo; its seq-2 grant beat places the
        // unattended job there at lease epoch 1. An unattended agent job costs
        // one `agent_claude` slot PLUS 32 GiB of L0 tmpfs (`cost`
        // `{"agent_claude":1,"tmpfs_mb":32768}`), so the grant beat must
        // advertise enough tmpfs free (the attended Parts 1/3 carry no tmpfs
        // cost and can use the small 16 GiB probe budget).
        let grant_u = other
            .store
            .node_gw_beat(&uo, BOOT, 2, &r3_beat(8, &[], 1_048_576), |_| true)
            .expect("R7 other grant beat");
        assert_eq!(r3_grant_pairs(&grant_u.answer), vec![(uid.clone(), 1)]);
        r3_checkpoint(&other, &uo, &uid, 1, 1, "r7u", None);
        // The holding origin's own lease fills its last slot: zero-free echo
        // (the agent_claude free=0 is what the recovery rank reads; the ample
        // tmpfs budget keeps the beat a coherent ready probe).
        let zero_u = other
            .store
            .node_gw_beat(
                &uo,
                BOOT,
                3,
                &r3_beat(0, &[(uid.as_str(), 1)], 1_048_576),
                |_| true,
            )
            .expect("R7 other origin zero beat");
        assert!(zero_u.committed, "{}", zero_u.answer);
        assert_eq!(zero_u.answer["fenced"], json!([]));
        let args_other = super::parse_recover_args(&[
            "--job-id".into(),
            uid.clone(),
            "--target-node".into(),
            "cli-r7u-full".into(),
            "--json".into(),
        ])
        .expect("R7 other args");
        let other_err = super::recover_report(&other.store, &args_other)
            .expect_err("a non-holding zero-slot node must be rejected before SQL");
        assert!(
            other_err.contains("not an eligible recovery target"),
            "expected the closed rank-gate rejection, got: {other_err}"
        );
        assert!(
            other_err.contains("cli-r7u-full"),
            "the rejection must name the requested peer: {other_err}"
        );
        assert_eq!(other.successor_count(&uid), 0);
        let other_events: i64 = other
            .admin()
            .query_one(
                "select count(*) from spawn_events \
                  where source_event_id like 'remote_job:%:recovery'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(other_events, 0, "the pre-SQL rejection writes no event");
        assert_eq!(other.job_row(&uid)["state"], "leased");

        // ---- Part 3: a cross-cell re-enrollment of the named origin is
        // still refused by the cell gate BEFORE the slot credit/rank. ------
        let cross = Ledger::new("ra400_r7_cross");
        let co = cross.node_agent_cell("cli-r7-cross-op", 147, "c0", 8);
        let marker_cross = "r7-cross-marker-0001";
        assert_eq!(
            super::run_enqueue(
                &cross.store,
                &[
                    "--engine".into(),
                    "claude".into(),
                    "--base-commit".into(),
                    BASE.into(),
                    "--attendance".into(),
                    "attended".into(),
                    "--target-node".into(),
                    "cli-r7-cross-op".into(),
                    "--prompt".into(),
                    marker_cross.into(),
                    "--json".into(),
                ],
            )
            .expect("R7 cross attended enqueue"),
            0
        );
        let cid = cross.job_id_by_prompt(marker_cross);
        let grant_c = cross
            .store
            .node_gw_beat(&co, BOOT, 2, &r3_beat(8, &[], 16_384), |_| true)
            .expect("R7 cross grant beat");
        assert_eq!(r3_grant_pairs(&grant_c.answer), vec![(cid.clone(), 1)]);
        r3_checkpoint(&cross, &co, &cid, 1, 1, "r7-cross", Some("nat-r7-cross-1"));
        let zero_c = cross
            .store
            .node_gw_beat(
                &co,
                BOOT,
                3,
                &r3_beat(0, &[(cid.as_str(), 1)], 16_384),
                |_| true,
            )
            .expect("R7 cross zero beat");
        assert!(zero_c.committed, "{}", zero_c.answer);
        assert_eq!(zero_c.answer["fenced"], json!([]));
        assert_eq!(
            cross
                .admin()
                .execute(
                    "update spawn_node_state set cell_id = 'c-other' where node_id = $1",
                    &[&co],
                )
                .unwrap(),
            1
        );
        let cross_err = super::recover_report(
            &cross.store,
            &super::parse_recover_args(&[
                "--job-id".into(),
                cid.clone(),
                "--target-node".into(),
                "cli-r7-cross-op".into(),
                "--json".into(),
            ])
            .expect("R7 cross args"),
        )
        .expect_err("a cross-cell explicit origin must be refused");
        assert!(
            cross_err.contains("recovery cannot cross cells"),
            "expected the cross-cell rejection, got: {cross_err}"
        );
        assert_eq!(cross.successor_count(&cid), 0);
        let cross_events: i64 = cross
            .admin()
            .query_one(
                "select count(*) from spawn_events \
                  where source_event_id like 'remote_job:%:recovery'",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(cross_events, 0);
    }

    /// R7-2 (PR#400 R7 P2): `recover_report` validates the required
    /// `--job-id` and returns the usage error BEFORE sampling the ledger
    /// clock. The missing-id contract is asserted through the production
    /// wrapper with an empty parsed argument set and the default args.
    #[test]
    fn r7_recover_missing_job_id_is_usage_error_before_clock() {
        let ledger = Ledger::new("ra400_r7_nojob");
        let empty_args = super::parse_recover_args(&[]).expect("empty args parse");
        assert!(empty_args.job_id.is_none());
        let err = super::recover_report(&ledger.store, &empty_args)
            .expect_err("missing --job-id must be a usage error");
        assert!(
            err.contains("--job-id is required"),
            "expected the required-job-id message, got: {err}"
        );
        assert!(
            err.contains(super::USAGE),
            "the usage text must accompany the error, got: {err}"
        );
        let default_err = super::recover_report(&ledger.store, &super::RecoverArgs::default())
            .expect_err("default RecoverArgs lacks a job id");
        assert!(default_err.contains("--job-id is required"));
    }
}
