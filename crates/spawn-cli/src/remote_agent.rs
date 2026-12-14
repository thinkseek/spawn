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
    use spawn_core::node_proto::result::{ResultMeta, split_body};
    use spawn_core::node_proto::spec::{Holds, NodeSpec};

    use super::*;

    const GO_PUSH: &str = r#"{"v":1,"cell_id":"c0","terminal":"t7","fidelity":"session_enriched","latest_key":"k-2","events":[{"source_event_id":"n252:t7:k-1","kind":{"name":"agent.observed","detail":{"terminal_address":"t7","engine":"claude","native_session_id":"nat-1","fidelity":"session_enriched","origins":["herdr_pty","native_session"],"event_kind":"tool_started","summary":"Bash: cargo test","observed_at_ms":1764400000000,"metadata":{"tool_name":"Bash"}}}},{"source_event_id":"n252:t7:k-2","kind":{"name":"agent.observed","detail":{"terminal_address":"t7","engine":"claude","native_session_id":"nat-1","fidelity":"session_enriched","origins":["native_session"],"event_kind":"model_usage","observed_at_ms":1764400000000,"metadata":{"message_id":"msg_01","model":"claude-opus-5-5","input_tokens":1200,"output_tokens":340,"cache_write_tokens":5000,"cache_read_tokens":80000}}}}]}"#;
    const AGENT_GRANT_V2: &str = r#"{"v":1,"job_id":"agent-0123456789abcdef","lease_epoch":1,"node_id":"3f6c1b2e9d8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e","kind":"agent","expires_ms":1793771200000,"attempt":1,"cost":{"agent_claude":1,"tmpfs_mb":32768},"timeout_s":14400,"inputs":{"engine":"claude","terminal":"agent-0123456789abcdef","workspace":{"repo":"spawn","base":"5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c"},"prompt_mode":"oneshot","initial_prompt":"Fix the flaky test.\n\nCommit your work; write .spawn/report.md.","model":"claude-opus-5-5"},"env":{"SPAWN_EXECUTION_ID":"agent-0123456789abcdef","SPAWN_MISSION_ID":"7","SPAWN_TASK_ID":"42"},"requires":{},"artifact_urls":[]}"#;
    const GO_RESULT_META_AGENT: &str = r#"{"v":1,"job_id":"agent-0123456789abcdef","lease_epoch":1,"exit_code":0,"signal":null,"timed_out":false,"self_fenced":false,"seconds":812,"verdict_raw":null,"stdout_bytes":5,"log_bytes":5,"log_sha256":"d117fa006ba9208500b2930ce69cbde436c647afa917cb7396a9bc9111a46dd2","env":{"host":"n252","toolchain":"","node":"n252","tier":"tmpfs-bwrap"},"agent_return":{"base":"5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c","head":"9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e0d","bundle_bytes":1234,"bundle_sha256":"1e6ed65d77d6364eeaed5a745ba5c4985ae2b700dd85d7cf7f027bdf294a33fc","report":"Fixed the flaky test.\n"}}"#;
    const JOB: &str = "agent-0123456789abcdef";
    const BASE: &str = "5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c";

    const PROBED: [(&str, &str); 5] = [
        ("spawn-node", "ar5c"),
        (HERDR_VERSION, "0.4.1"),
        (AGENT_RUNTIME, AGENT_RUNTIME_VERSION),
        (AGENT_JAIL, "bwrap 0.9.0"),
        (CONTEXT_PACK, CONTEXT_PACK_VERSION),
    ];

    fn spec_of(
        name: &str,
        sandbox: u64,
        engine: u64,
        labels: &[&str],
        versions: &[(&str, &str)],
    ) -> NodeSpec {
        let vers: serde_json::Map<String, Value> = versions
            .iter()
            .map(|(k, v)| ((*k).to_string(), json!(v)))
            .collect();
        let body = json!({
            "v": 1, "name": name, "cell_id": "c0", "labels": labels,
            "resources_total": {"cores": 192, "mem_mb": 2_062_000, "disk_mb": 3_600_000},
            "capacities_total": {SANDBOX_POOL: sandbox, "agent_claude": engine},
            "tmpfs_budget_mb": 1_048_576, "holds": {}, "versions": vers
        });
        NodeSpec::parse(body.to_string().as_bytes()).unwrap()
    }

    fn assert_wire_result_and_recovery_plan() {
        let mut body = Vec::from(GO_RESULT_META_AGENT.as_bytes());
        body.push(b'\n');
        body.extend_from_slice(b"done\n");
        let (meta_line, log_tail) = split_body(&body).unwrap();
        let parsed: ResultMeta = serde_json::from_slice(meta_line).unwrap();
        assert_eq!((parsed.job_id.as_str(), log_tail), (JOB, &b"done\n"[..]));
        let push = NodeAgentEventsPush::parse(GO_PUSH.as_bytes()).unwrap();
        assert_eq!(push.events.len(), 2);
        assert!(ledger_payload(&push.events).is_ok());

        let ck = RemoteCheckpointState {
            job_id: JOB.into(),
            lease_epoch: 1,
            node_id: "node-n252".into(),
            turn_seq: 3,
            snapshot_digest: format!("sha256:{}", "11".repeat(32)),
            tree_digest: format!("sha256:{}", "22".repeat(32)),
            context_bundle_digest: None,
            transcript_tail_digest: None,
            native_session_id: Some("nat-1".into()),
            summary: None,
            recorded_at_ms: 1_000,
        };
        assert!(matches!(
            plan_recovery(
                "node-n252",
                HostHealth::Online {
                    terminal_alive: true
                },
                Some(&ck),
                &[],
                "claude",
                Attendance::Unattended,
                None,
            ),
            RemoteRecoveryPlan::SameHostHotAdopt { .. }
        ));
    }

    #[test]
    fn remote_agent_eligibility_wire_fixtures_and_recovery_plan_contract() {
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
        for (from, to) in [
            (r#""repo":"spawn""#, r#""repo":"../spawn""#),
            (r#","tmpfs_mb":32768"#, ""),
            (r#""engine":"claude""#, r#""engine":"gemini""#),
        ] {
            assert!(agent::read_grant(AGENT_GRANT_V2.replace(from, to).as_bytes()).is_err());
        }
        assert_wire_result_and_recovery_plan();
    }

    #[test]
    fn remote_agent_cli_arg_parsing_and_job_id_validation_contract() {
        assert!(validate_job_id_shape("agent-0123456789ab").is_ok());
        assert!(validate_job_id_shape("../bad").is_err());
        let id = next_job_id("agent");
        assert!(id.starts_with("agent-") && validate_job_id_shape(&id).is_ok());

        let args = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let st = parse_status_args(&args(&["--job-id", "agent-0123456789ab", "--json"])).unwrap();
        assert_eq!(
            (st.job_id.as_deref(), st.json_out),
            (Some("agent-0123456789ab"), true)
        );
        let rec = parse_recover_args(&args(&[
            "--job-id",
            "agent-0123456789ab",
            "--target-node",
            "n252",
            "--json",
        ]))
        .unwrap();
        assert_eq!(
            (
                rec.job_id.as_deref(),
                rec.target_node.as_deref(),
                rec.json_out
            ),
            (Some("agent-0123456789ab"), Some("n252"), true)
        );
        let enq = parse_enqueue_args(&args(&[
            "--engine",
            "claude",
            "--workspace-repo",
            "spawn",
            "--base-commit",
            BASE,
            "--prompt",
            "hi",
        ]))
        .unwrap();
        assert_eq!(
            (enq.engine.as_deref(), enq.workspace_repo.as_deref()),
            (Some("claude"), Some("spawn"))
        );
    }
}
