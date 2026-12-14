//! CLI wiring for `spawn remote-agent checkpoint <capture|verify|drill>`.

use std::path::PathBuf;

use serde_json::json;
use spawn_cas::{CommitActor, Digest, Store};
use spawn_host::{
    CaptureCheckpointRequest, CasMerkleStore, CheckpointCandidate, CheckpointTaskContext,
    D6RefKind, InMemoryRefLedger, VerificationProgressItem, VerificationStepStatus,
    capture_verifiable_checkpoint, run_checkpoint_restore_drill, verify_checkpoint_migration_ready,
    verify_materialized_workspace,
};

use crate::open_store;
use crate::sources::BorrowedPgRefLedger;
use crate::verify::now_ms;

const CHECKPOINT_USAGE: &str = concat!(
    "usage: spawn remote-agent checkpoint capture --cas-dir <dir> --workspace <dir> --project <name> --ref <name> --goal <text> [--base-snapshot <sha256:...>] [--base-tree <sha256:...>] [--expected-ref <sha256:...>] [--task-id <n>] [--mission-id <id>] [--engine <eng>] [--model <model>] [--constraint <text>] [--check <name:status>] [--offline]\n",
    "       spawn remote-agent checkpoint verify --cas-dir <dir> --snapshot <sha256:...> [--tree <sha256:...>] [--context-bundle <sha256:...>] [--transcript-tail <sha256:...>] [--workspace <dir>]\n",
    "       spawn remote-agent checkpoint drill --cas-dir <dir> --target-dir <dir> [--job-id <id> | --candidate <snap,tree[,ctx]>...]"
);

pub(super) fn run(args: &[String]) -> Result<i32, String> {
    match args.split_first() {
        Some((sub, rest)) if sub == "capture" => run_capture(rest),
        Some((sub, rest)) if sub == "verify" => run_verify(rest),
        Some((sub, rest)) if sub == "drill" => run_drill(rest),
        _ => Err(CHECKPOINT_USAGE.to_string()),
    }
}

fn next_val(iter: &mut std::slice::Iter<'_, String>, flag: &str) -> Result<String, String> {
    iter.next()
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}\n{CHECKPOINT_USAGE}"))
}

fn req_flag<T>(val: Option<T>, flag: &str) -> Result<T, String> {
    val.ok_or_else(|| format!("{flag} is required\n{CHECKPOINT_USAGE}"))
}

fn parse_digest_flag(raw: Option<String>, flag: &str) -> Result<Option<Digest>, String> {
    raw.map(|s| Digest::parse(&s).map_err(|e| format!("invalid {flag} {s:?}: {e}")))
        .transpose()
}

fn print_pretty(v: &impl serde::Serialize) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(v).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn parse_check_item(raw: &str) -> Result<VerificationProgressItem, String> {
    let (name, status_raw) = raw.rsplit_once(':').ok_or_else(|| {
        format!("--check expects <name>:<passed|failed|pending|skipped>, got {raw:?}")
    })?;
    let status = match status_raw {
        "passed" => VerificationStepStatus::Passed {},
        "failed" => VerificationStepStatus::Failed {},
        "pending" => VerificationStepStatus::Pending {},
        "skipped" => VerificationStepStatus::Skipped {},
        _ => {
            return Err(format!(
                "invalid --check status {status_raw:?} (expected passed|failed|pending|skipped)"
            ));
        }
    };
    Ok(VerificationProgressItem {
        name: name.to_string(),
        status,
        evidence_digest: None,
    })
}

#[derive(Default)]
struct CaptureFlags {
    cas_dir: Option<PathBuf>,
    workspace: Option<PathBuf>,
    project: Option<String>,
    ref_name: Option<String>,
    goal: Option<String>,
    base_snapshot: Option<String>,
    base_tree: Option<String>,
    expected_ref: Option<String>,
    task_id: Option<i64>,
    mission_id: Option<String>,
    engine: Option<String>,
    model: Option<String>,
    constraints: Vec<String>,
    checks: Vec<VerificationProgressItem>,
    offline: bool,
}

fn parse_capture_flags(args: &[String]) -> Result<CaptureFlags, String> {
    let mut f = CaptureFlags::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--cas-dir" => f.cas_dir = Some(PathBuf::from(next_val(&mut iter, "--cas-dir")?)),
            "--workspace" => f.workspace = Some(PathBuf::from(next_val(&mut iter, "--workspace")?)),
            "--project" => f.project = Some(next_val(&mut iter, "--project")?),
            "--ref" => f.ref_name = Some(next_val(&mut iter, "--ref")?),
            "--goal" => f.goal = Some(next_val(&mut iter, "--goal")?),
            "--base-snapshot" => f.base_snapshot = Some(next_val(&mut iter, "--base-snapshot")?),
            "--base-tree" => f.base_tree = Some(next_val(&mut iter, "--base-tree")?),
            "--expected-ref" => f.expected_ref = Some(next_val(&mut iter, "--expected-ref")?),
            "--task-id" => {
                let raw = next_val(&mut iter, "--task-id")?;
                f.task_id = Some(
                    raw.parse()
                        .map_err(|_| format!("invalid --task-id: {raw}"))?,
                );
            }
            "--mission-id" => f.mission_id = Some(next_val(&mut iter, "--mission-id")?),
            "--engine" => f.engine = Some(next_val(&mut iter, "--engine")?),
            "--model" => f.model = Some(next_val(&mut iter, "--model")?),
            "--constraint" => f.constraints.push(next_val(&mut iter, "--constraint")?),
            "--check" => f
                .checks
                .push(parse_check_item(&next_val(&mut iter, "--check")?)?),
            "--offline" => f.offline = true,
            other => return Err(format!("unknown flag {other}\n{CHECKPOINT_USAGE}")),
        }
    }
    Ok(f)
}

fn run_capture(args: &[String]) -> Result<i32, String> {
    let f = parse_capture_flags(args)?;
    let cas_dir = req_flag(f.cas_dir, "--cas-dir")?;
    let workspace = req_flag(f.workspace, "--workspace")?;
    let project = req_flag(f.project, "--project")?;
    let ref_name = req_flag(f.ref_name, "--ref")?;
    let goal = req_flag(f.goal, "--goal")?;
    let base_snapshot = parse_digest_flag(f.base_snapshot, "--base-snapshot")?;
    let base_tree = parse_digest_flag(f.base_tree, "--base-tree")?;
    let expected_ref = parse_digest_flag(f.expected_ref, "--expected-ref")?;
    let store = CasMerkleStore::open(&cas_dir)
        .map_err(|e| format!("open CAS {}: {e}", cas_dir.display()))?;
    let req = CaptureCheckpointRequest {
        project: &project,
        ref_name: &ref_name,
        ref_kind: D6RefKind::Branch,
        workspace_dir: &workspace,
        base_snapshot: base_snapshot.as_ref(),
        base_tree: base_tree.as_ref(),
        main_tree: base_tree.as_ref(),
        expected_ref: expected_ref.as_ref(),
        actor: CommitActor::Human {
            id: "spawn-cli".to_string(),
        },
        message: goal.clone(),
        task_context: CheckpointTaskContext {
            task_id: f.task_id,
            mission_id: f.mission_id,
            goal,
            constraints: f.constraints,
            data_boundary: None,
            engine: f.engine,
            model: f.model,
        },
        verification_progress: f.checks,
        max_file_bytes: None,
        now_ms: now_ms(),
    };
    let captured = if f.offline {
        capture_verifiable_checkpoint(&store, &InMemoryRefLedger::new(), &req)
    } else {
        let pg = open_store()?;
        capture_verifiable_checkpoint(&store, &BorrowedPgRefLedger::new(&pg), &req)
    }
    .map_err(|e| format!("capture checkpoint: {e}"))?;
    print_pretty(&captured)?;
    Ok(0)
}

fn run_verify(args: &[String]) -> Result<i32, String> {
    let (mut cas_dir, mut snapshot_raw, mut tree_raw, mut ctx_raw, mut tail_raw, mut workspace) =
        (None, None, None, None, None, None);
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--cas-dir" => cas_dir = Some(PathBuf::from(next_val(&mut iter, "--cas-dir")?)),
            "--snapshot" => snapshot_raw = Some(next_val(&mut iter, "--snapshot")?),
            "--tree" => tree_raw = Some(next_val(&mut iter, "--tree")?),
            "--context-bundle" => ctx_raw = Some(next_val(&mut iter, "--context-bundle")?),
            "--transcript-tail" => tail_raw = Some(next_val(&mut iter, "--transcript-tail")?),
            "--workspace" => workspace = Some(PathBuf::from(next_val(&mut iter, "--workspace")?)),
            other => return Err(format!("unknown flag {other}\n{CHECKPOINT_USAGE}")),
        }
    }
    let cas_dir = req_flag(cas_dir, "--cas-dir")?;
    let snapshot = req_flag(parse_digest_flag(snapshot_raw, "--snapshot")?, "--snapshot")?;
    let expected_tree = parse_digest_flag(tree_raw, "--tree")?;
    let ctx_digest = parse_digest_flag(ctx_raw, "--context-bundle")?;
    let tail_digest = parse_digest_flag(tail_raw, "--transcript-tail")?;
    let cas = Store::open(&cas_dir).map_err(|e| format!("open CAS {}: {e}", cas_dir.display()))?;
    let verification = verify_checkpoint_migration_ready(
        &cas,
        &snapshot,
        expected_tree.as_ref(),
        ctx_digest.as_ref(),
        tail_digest.as_ref(),
    );
    let materialized = if let Some(ws) = workspace.as_deref() {
        let tree = expected_tree
            .or_else(|| {
                verification
                    .tree_digest
                    .as_deref()
                    .and_then(|d| Digest::parse(d).ok())
            })
            .ok_or("cannot verify materialized workspace without valid tree digest")?;
        Some(
            verify_materialized_workspace(&cas, &tree, ws)
                .map_err(|e| format!("verify materialized workspace: {e}"))?,
        )
    } else {
        None
    };
    let ok = verification.is_migration_allowed()
        && materialized
            .as_ref()
            .is_none_or(spawn_host::MaterializedVerification::is_clean);
    print_pretty(&json!({ "ok": ok, "verification": verification, "materialized": materialized }))?;
    Ok(i32::from(!ok))
}

fn parse_candidate_spec(raw: &str, idx: usize) -> Result<CheckpointCandidate, String> {
    let parts: Vec<&str> = raw.split(',').collect();
    if !(2..=3).contains(&parts.len()) {
        return Err(format!(
            "--candidate expects <snapshot_digest>,<tree_digest>[,<context_bundle_digest>], got {raw:?}"
        ));
    }
    Ok(CheckpointCandidate {
        turn_seq: Some((idx + 1) as u64),
        lease_epoch: Some(1),
        snapshot_digest: parts[0].to_string(),
        tree_digest: parts[1].to_string(),
        context_bundle_digest: parts.get(2).map(|s| (*s).to_string()),
        transcript_tail_digest: None,
        recorded_at_ms: now_ms(),
    })
}

fn run_drill(args: &[String]) -> Result<i32, String> {
    let (mut cas_dir, mut target_dir, mut job_id, mut raw_candidates) =
        (None, None, None, Vec::new());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--cas-dir" => cas_dir = Some(PathBuf::from(next_val(&mut iter, "--cas-dir")?)),
            "--target-dir" => {
                target_dir = Some(PathBuf::from(next_val(&mut iter, "--target-dir")?));
            }
            "--job-id" => job_id = Some(next_val(&mut iter, "--job-id")?),
            "--candidate" => raw_candidates.push(next_val(&mut iter, "--candidate")?),
            other => return Err(format!("unknown flag {other}\n{CHECKPOINT_USAGE}")),
        }
    }
    let cas_dir = req_flag(cas_dir, "--cas-dir")?;
    let target_dir = req_flag(target_dir, "--target-dir")?;
    let candidates = if let Some(jid) = job_id.as_deref() {
        open_store()?
            .remote_job_checkpoints(jid)
            .map_err(|e| format!("load checkpoints for {jid}: {e}"))?
            .iter()
            .map(super::handoff::row_to_candidate)
            .collect()
    } else if !raw_candidates.is_empty() {
        raw_candidates
            .iter()
            .enumerate()
            .map(|(i, raw)| parse_candidate_spec(raw, i))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        return Err(format!(
            "either --job-id or --candidate is required\n{CHECKPOINT_USAGE}"
        ));
    };
    let store = CasMerkleStore::open(&cas_dir)
        .map_err(|e| format!("open CAS {}: {e}", cas_dir.display()))?;
    let report = run_checkpoint_restore_drill(&store, &candidates, &target_dir)
        .map_err(|e| format!("restore drill failed: {e}"))?;
    print_pretty(&report)?;
    Ok(0)
}
