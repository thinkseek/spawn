//! Remote `JobKind::Agent` control plane: `spawn remote-agent` (`enqueue` / `status` / `recover` / `checkpoint`).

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
    NodeOutage, NodeStatus, NodeV1, PostgresStore, RemoteCheckpointRow, RemoteJob, RemoteJobKind,
    RemoteJobProgress, RemoteJobSpec,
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
const DEFAULT_TMPFS_MB: i64 = 32_768;
const DEFAULT_WORKSPACE_REPO: &str = "spawn";

struct Placement {
    attended_on: Option<String>,
    cell_id: Option<String>,
    target_node_id: Option<String>,
    prompt_mode: PromptMode,
    tmpfs_mb: i64,
    eligible_count: usize,
    preferred: Option<RecoveryTarget>,
}

#[derive(Debug, Clone)]
pub(crate) struct RemoteAgentJobSpec {
    pub(crate) job_id: String,
    pub(crate) cell_id: Option<String>,
    pub(crate) priority: Option<i32>,
    pub(crate) mission_id: Option<i64>,
    pub(crate) task_id: Option<i64>,
    pub(crate) agent_id: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) attended_on: Option<String>,
    pub(crate) timeout_s: u64,
    pub(crate) inputs: AgentInputs,
    pub(crate) env: OrderedMap<String>,
    pub(crate) requires: BTreeMap<String, String>,
    pub(crate) base_commit: Option<String>,
    pub(crate) target_node_id: Option<String>,
    pub(crate) max_attempts: Option<i32>,
    pub(crate) queue_wait_ms: Option<i64>,
    pub(crate) tmpfs_mb: i64,
}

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
    spec.inputs
        .workspace
        .as_ref()
        .ok_or_else(|| "agent inputs require a runtime-2 workspace {repo, base}".to_string())?
        .validate()
        .map_err(|e| e.to_string())?;
    if spec.inputs.terminal.as_deref() != Some(spec.job_id.as_str()) {
        return Err("agent inputs.terminal must equal the job id (agent runtime 2)".to_string());
    }
    let mut cost = BTreeMap::from([(format!("agent_{}", spec.inputs.engine), 1_i64)]);
    if spec.attended_on.is_none() {
        cost.insert(TMPFS_MB.to_string(), spec.tmpfs_mb.max(1));
    }
    let grant_cost = cost
        .iter()
        .map(|(k, v)| {
            u64::try_from(*v)
                .map(|amount| (k.clone(), amount))
                .map_err(|_| format!("agent cost {k} must be non-negative, got {v}"))
        })
        .collect::<Result<OrderedMap<u64>, String>>()?;
    let probe_grant = Grant {
        v: VERSION,
        job_id: spec.job_id.clone(),
        lease_epoch: 1,
        node_id: "0".repeat(64),
        kind: JobKind::Agent,
        expires_ms: 1_800_000_000_000,
        attempt: Some(1),
        cost: Some(grant_cost),
        timeout_s: Some(spec.timeout_s),
        inputs: Some(GrantInputs::Agent(spec.inputs.clone())),
        env: (!spec.env.is_empty()).then(|| spec.env.clone()),
        requires: None,
        artifact_urls: None,
    };
    if read_grant(&probe_grant.to_bytes()).map_err(|e| e.to_string())? != probe_grant {
        return Err("agent grant probe failed strict read-back equality".to_string());
    }
    let mut payload = json!({
        "timeout_s": spec.timeout_s,
        "inputs": spec.inputs,
        "env": spec.env,
        "requires": spec.requires,
    });
    if let Some(obj) = payload.as_object_mut() {
        if let (Some(a), Some(s)) = (&spec.agent_id, &spec.session_id) {
            obj.insert("agent_id".to_string(), json!(a));
            obj.insert("session_id".to_string(), json!(s));
        }
        if let Some(t) = &spec.target_node_id {
            obj.insert("target_node_id".to_string(), json!(t));
        }
    }
    store
        .remote_job_enqueue(&RemoteJobSpec {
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
        })
        .map_err(|e| e.to_string())
}

pub(crate) fn node_v1_to_candidate(node: &NodeV1, engine: &str) -> Option<NodeCandidate> {
    let node_id = node.node_id.clone()?;
    let spec: NodeSpec = serde_json::from_value(node.spec.clone()?).ok()?;
    let pool = spawn_core::node_proto::agent::engine_pool(engine);
    let free_engine_slots = node
        .capacities
        .as_ref()
        .and_then(|c| c.get(pool.as_str())?.get("free")?.as_u64())
        .unwrap_or_else(|| spec.capacities_total.get(&pool).copied().unwrap_or(0));
    Some(NodeCandidate {
        node_id,
        name: node.name.clone(),
        eligibility: NodeEligibility::from_flags(
            node.status == NodeStatus::Active && node.outage == NodeOutage::Clear,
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
    use ring::rand::{SecureRandom as _, SystemRandom};
    let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut bytes = [0u8; 8];
    let _ = SystemRandom::new().fill(&mut bytes);
    format!(
        "{prefix}-{}-{}-{seq:02x}-{:016x}",
        now_ms(),
        std::process::id(),
        u64::from_be_bytes(bytes)
    )
}

fn take_flag_value(iter: &mut std::slice::Iter<'_, String>, flag: &str) -> Result<String, String> {
    iter.next()
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
}

fn find_node<'a>(nodes: &'a [NodeV1], wanted: &str) -> Result<(&'a NodeV1, String), String> {
    let node = nodes
        .iter()
        .find(|n| n.name == wanted || n.node_id.as_deref() == Some(wanted))
        .ok_or_else(|| format!("target node {wanted:?} not found"))?;
    let node_id = node
        .node_id
        .clone()
        .ok_or_else(|| format!("target node {wanted:?} lacks a node id"))?;
    Ok((node, node_id))
}

#[derive(Debug, Default)]
struct EnqueueArgs {
    engine: Option<String>,
    attendance: Option<String>,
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

fn resolve_enqueue_placement(
    nodes: &[NodeV1],
    engine: &str,
    base: &str,
    attended: bool,
    target_node: Option<&str>,
) -> Result<Placement, String> {
    if attended || target_node.is_some() {
        let wanted = target_node.ok_or_else(|| {
            format!("--attendance attended requires --target-node <name-or-id>\n{USAGE}")
        })?;
        let (node, node_id) = find_node(nodes, wanted)?;
        let candidate = node_v1_to_candidate(node, engine)
            .ok_or_else(|| format!("target node {wanted:?} has no parseable node spec"))?;
        let attendance = if attended {
            Attendance::Attended { node: &node.name }
        } else {
            Attendance::Unattended
        };
        let ranked = rank_nodes_for_agent(&[candidate], engine, attendance, Some(base), None);
        if ranked.is_empty() {
            return Err(if attended {
                format!(
                    "node {:?} is not eligible for an attended {engine} job (needs spawn-hc, \
                     agent-runtime 2 and a positive agent_{engine} capacity)",
                    node.name
                )
            } else {
                format!(
                    "node {:?} is not eligible for an unattended {engine} job (active, not \
                     drained or degraded, namespace-jailed agent-runtime 2 with a free \
                     agent_{engine} slot)",
                    node.name
                )
            });
        }
        return Ok(Placement {
            attended_on: attended.then(|| node.name.clone()),
            cell_id: Some(node.cell_id.clone()),
            target_node_id: Some(node_id),
            prompt_mode: if attended {
                PromptMode::Interactive
            } else {
                PromptMode::Oneshot
            },
            tmpfs_mb: if attended { 0 } else { DEFAULT_TMPFS_MB },
            eligible_count: 1,
            preferred: ranked.into_iter().next(),
        });
    }
    let candidates: Vec<NodeCandidate> = nodes
        .iter()
        .filter_map(|n| node_v1_to_candidate(n, engine))
        .collect();
    let ranked = rank_nodes_for_agent(
        &candidates,
        engine,
        Attendance::Unattended,
        Some(base),
        None,
    );
    let eligible_count = ranked.len();
    let preferred = ranked.first().cloned();
    let cell_id = preferred.as_ref().and_then(|target| {
        nodes
            .iter()
            .find(|n| n.node_id.as_deref() == Some(target.node_id.as_str()))
            .map(|n| n.cell_id.clone())
    });
    Ok(Placement {
        attended_on: None,
        cell_id,
        target_node_id: None,
        prompt_mode: PromptMode::Oneshot,
        tmpfs_mb: DEFAULT_TMPFS_MB,
        eligible_count,
        preferred,
    })
}

fn run_enqueue(store: &PostgresStore, args: &[String]) -> Result<i32, String> {
    let parsed = parse_enqueue_args(args)?;
    let engine = parsed.engine.as_deref().unwrap_or_default();
    let attended = parsed.attendance.as_deref() == Some("attended");
    let base = parsed.base_commit.clone().ok_or_else(|| {
        format!("--base-commit <40-hex> is required for the runtime-2 workspace\n{USAGE}")
    })?;
    let nodes = store.nodes_v1().map_err(|e| e.to_string())?;
    let job_id = next_job_id("agent");
    let p = resolve_enqueue_placement(
        &nodes,
        engine,
        &base,
        attended,
        parsed.target_node.as_deref(),
    )?;
    let spec = RemoteAgentJobSpec {
        job_id: job_id.clone(),
        cell_id: p.cell_id,
        priority: None,
        mission_id: None,
        task_id: None,
        agent_id: None,
        session_id: None,
        attended_on: p.attended_on.clone(),
        timeout_s: 3600,
        inputs: AgentInputs {
            structured_driver: false,
            driver_kind: None,
            session_id: None,
            engine: engine.to_string(),
            terminal: Some(job_id.clone()),
            workspace: Some(AgentWorkspace {
                repo: parsed
                    .workspace_repo
                    .unwrap_or_else(|| DEFAULT_WORKSPACE_REPO.to_string()),
                base: base.clone(),
            }),
            working_dir: None,
            prompt_mode: Some(p.prompt_mode),
            initial_prompt: Some(
                parsed
                    .prompt
                    .unwrap_or_else(|| "Run assigned task".to_string()),
            ),
            resume_native_session_id: None,
            model: parsed.model,
            execution_profile: None,
            turn_timeout_s: Some(900),
            herdr_session: None,
            context_digest: None,
            native_resume: None,
        },
        env: OrderedMap::default(),
        requires: BTreeMap::new(),
        base_commit: Some(base),
        target_node_id: p.target_node_id,
        max_attempts: Some(2),
        queue_wait_ms: Some(60_000),
        tmpfs_mb: p.tmpfs_mb,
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
                "workspace_repo": spec.inputs.workspace.as_ref().map(|w| w.repo.clone()),
                "attended_on": p.attended_on,
                "preferred_target": p.preferred,
                "eligible_count": p.eligible_count,
            })
        );
    } else {
        let target_label = p
            .attended_on
            .or_else(|| p.preferred.map(|t| t.name))
            .unwrap_or_else(|| "any".to_string());
        println!(
            "enqueued {job_id} (engine={engine}, target={target_label}, eligible={})",
            p.eligible_count
        );
    }
    Ok(0)
}

fn job_summary_json(job: &RemoteJob) -> Value {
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
    if let Some(id) = parsed.job_id {
        let job = store.remote_job(&id).map_err(|e| e.to_string())?;
        let ckpt = store
            .remote_job_latest_checkpoint(&id)
            .map_err(|e| e.to_string())?;
        if parsed.json_out {
            println!(
                "{}",
                json!({ "job": job.as_ref().map(job_summary_json), "latest_checkpoint": ckpt })
            );
        } else if let Some(job) = job {
            println!(
                "{} epoch={} state={:?} ckpt_turn={}",
                job.job_id,
                job.lease_epoch,
                job.progress,
                ckpt.as_ref().map_or(0, |c| c.turn_seq)
            );
        } else {
            return Err(format!("remote job {id:?} not found"));
        }
        return Ok(0);
    }
    let jobs = store
        .remote_jobs_recent(RemoteJobKind::Agent, 20)
        .map_err(|e| e.to_string())?;
    let nodes = store.nodes_v1().map_err(|e| e.to_string())?;
    if parsed.json_out {
        println!(
            "{}",
            json!({
                "jobs": jobs.iter().map(job_summary_json).collect::<Vec<_>>(),
                "nodes": nodes.iter().map(|n| json!({
                    "name": n.name, "node_id": n.node_id, "status": format!("{:?}", n.status),
                    "drained": n.drained, "degraded": n.degraded,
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

fn origin_health_for_job(
    nodes: &[NodeV1],
    origin_id: &str,
    old_job: &RemoteJob,
    ckpt_lease_epoch: Option<i64>,
    now_ms: i64,
) -> HostHealth {
    if old_job.excluded_nodes.iter().any(|id| id == origin_id) {
        return HostHealth::Fenced;
    }
    match nodes
        .iter()
        .find(|n| n.node_id.as_deref() == Some(origin_id))
    {
        None => HostHealth::LostOrRevoked,
        Some(n)
            if n.status != NodeStatus::Active || n.outage != NodeOutage::Clear || n.degraded =>
        {
            HostHealth::LostOrRevoked
        }
        Some(n) if n.drained => HostHealth::Drained,
        Some(_) if matches!(old_job.progress, RemoteJobProgress::Cancelled) => HostHealth::Fenced,
        Some(_) => HostHealth::Online {
            terminal_alive: matches!(
                &old_job.progress,
                RemoteJobProgress::Leased { node_id, lease_expires_ms, .. }
                if node_id == origin_id
                    && *lease_expires_ms > now_ms
                    && ckpt_lease_epoch.is_none_or(|e| e == old_job.lease_epoch)
            ),
        },
    }
}

fn confirm_hot_adopt_live(progress: &RemoteJobProgress, now_confirm_ms: i64) -> bool {
    matches!(
        progress,
        RemoteJobProgress::Leased { lease_expires_ms, .. } if *lease_expires_ms > now_confirm_ms
    )
}

struct RecoverTargetCtx<'a> {
    nodes: &'a [NodeV1],
    old_job: &'a RemoteJob,
    engine: &'a str,
    attendance: Attendance<'a>,
    currently_leased_origin: Option<&'a str>,
    needs_context_pack: bool,
}

impl RecoverTargetCtx<'_> {
    fn resolve_explicit(&self, wanted: &str) -> Result<String, String> {
        let old_job_id = &self.old_job.job_id;
        let job_cell = &self.old_job.cell_id;
        let (node, node_id) = find_node(self.nodes, wanted)?;
        if &node.cell_id != job_cell {
            return Err(format!(
                "target node {wanted:?} is in cell {:?} but job {old_job_id} is in cell \
                 {job_cell:?}; recovery cannot cross cells",
                node.cell_id
            ));
        }
        if self.old_job.excluded_nodes.iter().any(|id| id == &node_id) {
            return Err(format!(
                "target node {wanted:?} ({node_id}) is excluded from recovery for job \
                 {old_job_id} after a prior host fault; refusing to recover onto it"
            ));
        }
        let mut candidate = node_v1_to_candidate(node, self.engine)
            .ok_or_else(|| format!("target node {wanted:?} has no parseable node spec"))?;
        if self.needs_context_pack && !supports_context_pack(&candidate.spec) {
            return Err(format!(
                "target node {wanted:?} ({node_id}) unpacks no context pack \
                 (versions[context-pack] != 1) and job {old_job_id} carries one; refusing to \
                 recover onto it"
            ));
        }
        if self.currently_leased_origin == Some(node_id.as_str()) {
            candidate.free_engine_slots = candidate.free_engine_slots.max(1);
        }
        let ranked = rank_nodes_for_agent(
            &[candidate],
            self.engine,
            self.attendance,
            self.old_job.base_commit.as_deref(),
            None,
        );
        if ranked.is_empty() {
            return Err(format!(
                "target node {wanted:?} is not an eligible recovery target for {} job \
                 {old_job_id} (it must be active, not drained/degraded, in cell {job_cell:?} and \
                 satisfy the attendance and runtime-2 gates)",
                self.engine
            ));
        }
        Ok(node_id)
    }
}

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
                let turn = raw.parse::<u64>().ok().filter(|&n| n >= 1).ok_or_else(|| {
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

#[derive(Debug)]
pub(crate) enum RecoverReport {
    Adopted {
        plan: RemoteRecoveryPlan,
        old_job_id: String,
        node_id: String,
        lease_epoch: u64,
        turn_seq: u64,
    },
    Recovered {
        plan: RemoteRecoveryPlan,
        outcome: Value,
        intended_target_id: String,
    },
    CanonicalDedup {
        response: Value,
    },
}

pub(crate) fn recover_report(
    store: &PostgresStore,
    args: &RecoverArgs,
) -> Result<RecoverReport, String> {
    if args.job_id.is_none() {
        return Err(format!("--job-id is required\n{USAGE}"));
    }
    let now_before_ms = store.now_ms().map_err(|e| e.to_string())?;
    recover_report_with_confirm(store, args, now_before_ms, None)
}

fn execute_sql_recover(
    store: &PostgresStore,
    old_job_id: &str,
    target_node: String,
    plan: RemoteRecoveryPlan,
    mut rec_spec: Value,
    require_lease_expired: bool,
) -> Result<RecoverReport, String> {
    if require_lease_expired {
        rec_spec["require_lease_expired"] = json!(true);
    }
    let new_job_id = next_job_id("agent-rec");
    let outcome = store
        .remote_job_recover(old_job_id, &new_job_id, Some(&target_node), &rec_spec)
        .map_err(|e| e.to_string())?;
    if outcome["ok"] != true {
        if outcome["error"] == "lease_still_live" {
            return lease_still_live_adoption(&outcome, old_job_id);
        }
        return Err(recover_rejected_error(&outcome));
    }
    Ok(RecoverReport::Recovered {
        plan,
        outcome,
        intended_target_id: target_node,
    })
}

fn check_canonical_dedup(
    store: &PostgresStore,
    old_job: &RemoteJob,
) -> Result<Option<RecoverReport>, String> {
    let Some(existing) = store
        .remote_job_recovery_successor(&old_job.job_id)
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let ckpt_row = store
        .remote_job_latest_checkpoint(&old_job.job_id)
        .map_err(|e| e.to_string())?;
    let response = json!({
        "ok": true,
        "dedup": true,
        "old_job_id": old_job.job_id,
        "new_job_id": existing.job_id,
        "target_node_id": existing.spec.get("target_node_id").cloned().unwrap_or(Value::Null),
        "fenced_epoch": old_job.lease_epoch,
        "checkpoint": serde_json::to_value(&ckpt_row).unwrap_or(Value::Null),
        "recovery_plan": existing.spec.get("recovery_plan").cloned().unwrap_or(Value::Null),
    });
    Ok(Some(RecoverReport::CanonicalDedup { response }))
}

fn build_recovery_candidates(
    nodes: &[NodeV1],
    old_job: &RemoteJob,
    engine: &str,
    needs_context_pack: bool,
    currently_leased_origin: Option<&str>,
) -> Vec<NodeCandidate> {
    let mut candidates: Vec<NodeCandidate> = nodes
        .iter()
        .filter(|n| {
            n.cell_id == old_job.cell_id
                && n.node_id
                    .as_deref()
                    .is_none_or(|id| !old_job.excluded_nodes.iter().any(|ex| ex == id))
        })
        .filter_map(|n| node_v1_to_candidate(n, engine))
        .filter(|c| !needs_context_pack || supports_context_pack(&c.spec))
        .collect();
    if let Some(leased) = currently_leased_origin {
        for c in candidates.iter_mut().filter(|c| c.node_id == leased) {
            c.free_engine_slots = c.free_engine_slots.max(1);
        }
    }
    candidates
}

fn try_hot_adopt(
    store: &PostgresStore,
    nodes: &[NodeV1],
    old_job: &RemoteJob,
    args: &RecoverArgs,
    plan: &RemoteRecoveryPlan,
    confirm_now_ms: Option<i64>,
) -> Result<(Option<RecoverReport>, bool), String> {
    let RemoteRecoveryPlan::SameHostHotAdopt {
        node_id,
        lease_epoch,
        turn_seq,
        ..
    } = plan
    else {
        return Ok((None, false));
    };
    let same_hot_origin = match args.target_node.as_deref() {
        None => true,
        Some(wanted) => nodes.iter().any(|n| {
            (n.name == wanted || n.node_id.as_deref() == Some(wanted))
                && n.node_id.as_deref() == Some(node_id.as_str())
                && n.cell_id == old_job.cell_id
                && old_job.attended_on.as_deref().is_none_or(|a| n.name == a)
        }),
    };
    if !same_hot_origin {
        return Ok((None, false));
    }
    let now_confirm = match confirm_now_ms {
        Some(ms) => ms,
        None => store.now_ms().map_err(|e| e.to_string())?,
    };
    if confirm_hot_adopt_live(&old_job.progress, now_confirm) {
        return Ok((
            Some(RecoverReport::Adopted {
                plan: plan.clone(),
                old_job_id: old_job.job_id.clone(),
                node_id: node_id.clone(),
                lease_epoch: *lease_epoch,
                turn_seq: *turn_seq,
            }),
            false,
        ));
    }
    Ok((None, true))
}

fn recover_native_resume(
    store: &PostgresStore,
    old_job: &RemoteJob,
    plan: RemoteRecoveryPlan,
    host_node: String,
    native_session_id: &str,
    require_expired: bool,
) -> Result<RecoverReport, String> {
    let mut inputs = old_job
        .spec
        .get("inputs")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let Some(obj) = inputs.as_object_mut() {
        obj.insert("prompt_mode".to_string(), json!("resume"));
        obj.insert(
            "resume_native_session_id".to_string(),
            json!(native_session_id),
        );
    }
    let rec_spec = json!({ "inputs": inputs, "recovery_plan": plan });
    execute_sql_recover(
        store,
        &old_job.job_id,
        host_node,
        plan,
        rec_spec,
        require_expired,
    )
}

fn load_recoverable_job(
    store: &PostgresStore,
    args: &RecoverArgs,
) -> Result<Result<RemoteJob, RecoverReport>, String> {
    let old_job_id = args
        .job_id
        .as_deref()
        .ok_or_else(|| format!("--job-id is required\n{USAGE}"))?;
    let old_job = store
        .remote_job(old_job_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("remote job {old_job_id:?} not found"))?;
    if matches!(old_job.progress, RemoteJobProgress::Completed { .. }) {
        return Err("recover rejected: \"already_succeeded\"".to_string());
    }
    if let Some(dedup) = check_canonical_dedup(store, &old_job)? {
        return Ok(Err(dedup));
    }
    Ok(Ok(old_job))
}

fn recover_report_with_confirm(
    store: &PostgresStore,
    args: &RecoverArgs,
    now_before_ms: i64,
    confirm_now_ms: Option<i64>,
) -> Result<RecoverReport, String> {
    let old_job = match load_recoverable_job(store, args)? {
        Ok(job) => job,
        Err(dedup) => return Ok(dedup),
    };
    let selected_ckpt = handoff::select_recoverable_checkpoint(
        store,
        &old_job.job_id,
        args.checkpoint_turn,
        args.cas_dir.as_deref(),
    )?;
    let ckpt_row = selected_ckpt.as_ref().map(|s| &s.row);
    let engine = args
        .target_engine
        .as_deref()
        .or_else(|| old_job.spec["inputs"]["engine"].as_str())
        .unwrap_or("claude");
    let attendance = match old_job.attended_on.as_deref() {
        Some(node) => Attendance::Attended { node },
        None => Attendance::Unattended,
    };
    let nodes = store.nodes_v1().map_err(|e| e.to_string())?;
    let needs_context_pack = old_job.spec["inputs"]["context_digest"].is_string();
    let ckpt_state = ckpt_row.map(checkpoint_row_to_state).transpose()?;
    let origin_id = ckpt_state
        .as_ref()
        .map(|c| c.node_id.as_str())
        .or_else(|| old_job.progress.node_id())
        .unwrap_or_default();
    let currently_leased_origin = match &old_job.progress {
        RemoteJobProgress::Leased { node_id, .. } if node_id == origin_id => Some(node_id.as_str()),
        _ => None,
    };
    let candidates = build_recovery_candidates(
        &nodes,
        &old_job,
        engine,
        needs_context_pack,
        currently_leased_origin,
    );
    let mut origin_health = origin_health_for_job(
        &nodes,
        origin_id,
        &old_job,
        ckpt_row.map(|r| r.lease_epoch),
        now_before_ms,
    );
    let make_plan = |health| {
        plan_recovery(
            origin_id,
            health,
            ckpt_state.as_ref(),
            &candidates,
            engine,
            attendance,
            old_job.base_commit.as_deref(),
        )
    };
    let mut plan = make_plan(origin_health);
    let (adopted, downgrade) = try_hot_adopt(store, &nodes, &old_job, args, &plan, confirm_now_ms)?;
    if let Some(adopted) = adopted {
        return Ok(adopted);
    }
    if downgrade {
        origin_health = HostHealth::Online {
            terminal_alive: false,
        };
        plan = make_plan(origin_health);
    }
    let ctx = RecoverTargetCtx {
        nodes: &nodes,
        old_job: &old_job,
        engine,
        attendance,
        currently_leased_origin,
        needs_context_pack,
    };
    finish_recovery(
        store,
        &ctx,
        args,
        origin_id,
        origin_health,
        (plan, ckpt_state.as_ref(), selected_ckpt.as_ref()),
    )
}

fn finish_recovery(
    store: &PostgresStore,
    ctx: &RecoverTargetCtx<'_>,
    args: &RecoverArgs,
    origin_id: &str,
    origin_health: HostHealth,
    (plan, ckpt_state, selected_ckpt): (
        RemoteRecoveryPlan,
        Option<&RemoteCheckpointState>,
        Option<&handoff::SelectedCheckpoint>,
    ),
) -> Result<RecoverReport, String> {
    let explicit_target_id = args
        .target_node
        .as_deref()
        .map(|w| ctx.resolve_explicit(w))
        .transpose()?;
    let require_expired = matches!(
        origin_health,
        HostHealth::Online {
            terminal_alive: false
        }
    ) && (args.target_node.is_none()
        || explicit_target_id.as_deref() == Some(origin_id));
    let switched = args.target_engine.is_some() || args.target_model.is_some();
    if let RemoteRecoveryPlan::SameHostNativeResume {
        node_id,
        resume_native_session_id,
        ..
    } = &plan
        && !switched
        && ctx.old_job.attended_on.is_some()
        && explicit_target_id
            .as_deref()
            .is_none_or(|t| t == node_id.as_str())
    {
        let (host_node, sid) = (node_id.clone(), resume_native_session_id.clone());
        return recover_native_resume(store, ctx.old_job, plan, host_node, &sid, require_expired);
    }
    recover_cross_host(
        store,
        ctx.old_job,
        ctx.nodes,
        args,
        (&plan, explicit_target_id, ckpt_state, selected_ckpt),
        (ctx.engine, switched, require_expired),
    )
}

fn recover_cross_host(
    store: &PostgresStore,
    old_job: &RemoteJob,
    nodes: &[NodeV1],
    args: &RecoverArgs,
    state: (
        &RemoteRecoveryPlan,
        Option<String>,
        Option<&RemoteCheckpointState>,
        Option<&handoff::SelectedCheckpoint>,
    ),
    opts: (&str, bool, bool),
) -> Result<RecoverReport, String> {
    let (plan, explicit_target_id, ckpt_state, selected_ckpt) = state;
    let (engine, switched, require_expired) = opts;
    let old_job_id = &old_job.job_id;
    let destination_id = match explicit_target_id {
        Some(id) => id,
        None => match plan {
            RemoteRecoveryPlan::CrossHostCheckpointFailover { target, .. } => {
                target.node_id.clone()
            }
            RemoteRecoveryPlan::SameHostHotAdopt { .. }
            | RemoteRecoveryPlan::SameHostNativeResume { .. } => {
                return Err("recovery plan did not select a cross-host destination".to_string());
            }
            RemoteRecoveryPlan::Unrecoverable { reason } => {
                return Err(format!("job {old_job_id} unrecoverable: {reason:?}"));
            }
        },
    };
    let ckpt = ckpt_state.ok_or_else(|| {
        format!("job {old_job_id} has no durable checkpoint; cannot cross-host recover")
    })?;
    spawn_core::node_proto::cas_sync::check_sha256_digest(&ckpt.snapshot_digest)
        .map_err(|e| format!("checkpoint snapshot_digest is not a valid sha256 digest: {e}"))?;
    let destination = nodes
        .iter()
        .find(|n| n.node_id.as_deref() == Some(destination_id.as_str()))
        .ok_or_else(|| format!("resolved recovery target {destination_id:?} vanished"))?;
    let cross_plan = cross_host_plan_for(ckpt, destination, old_job.base_commit.as_deref());
    let inputs =
        normalize_cross_host_inputs(old_job.spec.get("inputs"), old_job.attended_on.is_some());
    let mut rec_spec = json!({ "inputs": inputs, "recovery_plan": cross_plan });
    if let Some(selected) = selected_ckpt {
        let envelope = if switched {
            let tgt_model = args
                .target_model
                .as_deref()
                .or_else(|| old_job.spec["inputs"]["model"].as_str())
                .unwrap_or("default");
            let approved = store
                .latest_approved_checkpoint_handoff(
                    old_job.task_id,
                    old_job_id,
                    &selected.row.snapshot_digest,
                )
                .map_err(|e| e.to_string())?;
            Some(handoff::build_and_validate_handoff(
                old_job,
                approved.as_ref(),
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
            envelope.as_ref(),
            args.target_engine.as_deref(),
            args.target_model.as_deref(),
        );
    }
    execute_sql_recover(
        store,
        old_job_id,
        destination_id,
        cross_plan,
        rec_spec,
        require_expired,
    )
}

fn cross_host_plan_for(
    ckpt: &RemoteCheckpointState,
    destination: &NodeV1,
    base_commit: Option<&str>,
) -> RemoteRecoveryPlan {
    let warm_hit = base_commit.is_some_and(|b| destination.warm_bases.iter().any(|w| w == b));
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

fn normalize_cross_host_inputs(old_inputs: Option<&Value>, attended: bool) -> Value {
    let mut inputs = old_inputs.cloned().unwrap_or_else(|| json!({}));
    if let Some(obj) = inputs.as_object_mut() {
        if obj.get("prompt_mode").and_then(Value::as_str) == Some("resume") {
            obj.insert(
                "prompt_mode".to_string(),
                json!(if attended { "interactive" } else { "oneshot" }),
            );
        }
        obj.remove("resume_native_session_id");
    }
    inputs
}

fn recover_rejected_error(outcome: &Value) -> String {
    match outcome.get("problem").and_then(Value::as_str) {
        Some(problem) => format!("recover rejected: {} ({problem})", outcome["error"]),
        None => format!("recover rejected: {}", outcome["error"]),
    }
}

fn lease_still_live_adoption(outcome: &Value, old_job_id: &str) -> Result<RecoverReport, String> {
    let node_id = outcome["node_id"]
        .as_str()
        .ok_or_else(|| format!("lease_still_live response missing string node_id: {outcome}"))?
        .to_string();
    let get_u64 = |k: &str| {
        outcome[k]
            .as_i64()
            .and_then(|v| u64::try_from(v).ok())
            .ok_or_else(|| format!("lease_still_live response missing non-negative {k}: {outcome}"))
    };
    let lease_epoch = get_u64("lease_epoch")?;
    let turn_seq = get_u64("turn_seq")?;
    let native_session_id = outcome["native_session_id"].as_str().map(str::to_string);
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

fn recovery_envelope(plan: Option<&RemoteRecoveryPlan>, recovery: &Value) -> Value {
    let plan_value = if recovery["dedup"].as_bool().unwrap_or(false) {
        recovery
            .get("recovery_plan")
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        plan.and_then(|p| serde_json::to_value(p).ok())
            .unwrap_or(Value::Null)
    };
    json!({ "plan": plan_value, "recovery": recovery })
}

pub(crate) fn render_recover_json(report: &RecoverReport) -> Value {
    match report {
        RecoverReport::Adopted {
            plan,
            old_job_id,
            node_id,
            lease_epoch,
            turn_seq,
        } => json!({
            "plan": plan, "adopted": true, "job_id": old_job_id,
            "node_id": node_id, "lease_epoch": lease_epoch, "turn_seq": turn_seq,
        }),
        RecoverReport::CanonicalDedup { response } => recovery_envelope(None, response),
        RecoverReport::Recovered { plan, outcome, .. } => recovery_envelope(Some(plan), outcome),
    }
}

pub(crate) fn render_recover_text(report: &RecoverReport) -> String {
    match report {
        RecoverReport::Adopted {
            old_job_id,
            node_id,
            lease_epoch,
            turn_seq,
            ..
        } => format!(
            "adopted {old_job_id} in place on {node_id} (lease_epoch={lease_epoch}, turn_seq={turn_seq})"
        ),
        RecoverReport::CanonicalDedup { response } => format!(
            "recovered {} -> {} (dedup: existing successor) on {}",
            response["old_job_id"].as_str().unwrap_or("?"),
            response["new_job_id"].as_str().unwrap_or("?"),
            response["target_node_id"].as_str().unwrap_or("control"),
        ),
        RecoverReport::Recovered {
            outcome,
            intended_target_id,
            ..
        } => {
            let dedup = outcome["dedup"].as_bool().unwrap_or(false);
            let old = outcome["old_job_id"].as_str().unwrap_or("?");
            let new = outcome["new_job_id"].as_str().unwrap_or("?");
            let target = outcome["target_node_id"].as_str().unwrap_or(if dedup {
                "control"
            } else {
                intended_target_id
            });
            if dedup {
                format!("recovered {old} -> {new} (dedup: existing successor) on {target}")
            } else {
                format!("recovered {old} -> {new} on {target}")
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

fn validate_job_id_shape(id: &str) -> Result<(), String> {
    if is_job_id(id) {
        Ok(())
    } else {
        Err(format!("invalid remote job id {id:?}"))
    }
}

fn preflight_command_args(verb: &str, rest: &[String]) -> Result<(), String> {
    match verb {
        "status" => {
            if let Some(id) = parse_status_args(rest)?.job_id.as_deref() {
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
        "enqueue" => Ok(()),
        _ => Err(USAGE.to_string()),
    }
}

pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    let Some((verb, rest)) = args.split_first() else {
        return Err(USAGE.to_string());
    };
    if verb == "checkpoint" {
        return checkpoint_cli::run(rest);
    }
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
                structured_driver: false,
                driver_kind: None,
                session_id: None,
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
                execution_profile: None,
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

#[cfg(test)]
#[path = "remote_agent_tests.rs"]
mod audit_tests;
