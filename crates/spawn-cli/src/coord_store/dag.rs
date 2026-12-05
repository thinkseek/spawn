//! Live coordination DAG adapters shared across `deliver`, `coord_view`,
//! `serve`, `integrate`, and `coord_cli` (`spawn context preflight`).
//!
//! Translates live database/board inputs and the workspace `Cargo.toml` graph
//! into validated [`spawn_core::coord::dag::DagPlan`] values and runs the pure
//! Layer 1/Layer 2 kernels (`plan_waves`, `analyze_critical_path`,
//! `audit_leases`, `impacted_by_paths`). Keeps zero upward dependencies on
//! `coord_cli`, `deliver`, or `integrate`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use serde::Serialize;
use spawn_core::coord::dag::{
    DAG_SCHEMA_VERSION, DagBudget, DagLeaseKind, DagLeaseSpec, DagPlan, MAX_DAG_DEPTH,
    MAX_DAG_FANOUT, MAX_DAG_NODES, MAX_DAG_REWORK, NodeKind, NodeSpec, analyze_critical_path,
    audit_leases, impacted_by_paths, plan_waves,
};
use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath, RepoPath, leases_conflict};
use spawn_core::id::CommitId;
use spawn_host::agent_files::read_regular;
use spawn_host::tree_path::TreePath;

/// Maximum open tasks folded into a single [`LiveDagProjection`] so the
/// underlying [`DagPlan`] stays within `MAX_DAG_NODES` (leaving room for the
/// synthetic root and fan-out shard nodes).
const MAX_VIEW_DAG_TASKS: usize = 240;

/// Maximum bytes read from a single `Cargo.toml` when constructing the
/// workspace crate DAG (1 MiB).
pub(crate) const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// A contracted open task submitted to [`wave_ready_assigned`].
pub(crate) struct WaveCandidate<'a> {
    pub(crate) id: i64,
    pub(crate) source: &'a str,
    pub(crate) base_commit: &'a CommitId,
    pub(crate) leases: &'a [FileLockLease],
    /// Already in flight (`Delivered`, `Reported`, `Revise`, gated `Accepted`,
    /// or `Landing`) — its active leases block new wave-0 candidates.
    pub(crate) in_flight: bool,
    /// Eligible `Assigned` task queued for immediate delivery on this pass.
    pub(crate) candidate_assigned: bool,
}

fn synthetic_commit() -> CommitId {
    CommitId::new("0000000000000000000000000000000000000000").expect("valid synthetic commit")
}

fn valid_dag_commit(commit: &CommitId) -> CommitId {
    if spawn_core::coord::dag::validate_commit_id("base_commit", commit).is_ok() {
        commit.clone()
    } else {
        synthetic_commit()
    }
}

fn task_node_id(id: i64) -> String {
    if id >= 0 {
        format!("task-{id:019}")
    } else {
        let abs = id.unsigned_abs();
        format!("task-neg-{abs:019}")
    }
}

fn to_dag_lease(lease: &FileLockLease) -> DagLeaseSpec {
    let (kind, path) = match &lease.path {
        LeasePath::File(p) => (DagLeaseKind::File, p.as_str().to_owned()),
        LeasePath::Dir(p) => (DagLeaseKind::Dir, p.as_str().to_owned()),
    };
    DagLeaseSpec {
        path,
        kind,
        mode: lease.mode,
    }
}

fn any_lease_conflict(left: &[FileLockLease], right: &[FileLockLease]) -> bool {
    left.iter()
        .any(|l| right.iter().any(|r| leases_conflict(l, r)))
}

fn greedy_wave_ready(candidates: &[&WaveCandidate<'_>]) -> Vec<i64> {
    let mut chosen: Vec<&WaveCandidate<'_>> = Vec::new();
    for &cand in candidates {
        if !chosen
            .iter()
            .any(|resident| any_lease_conflict(cand.leases, resident.leases))
        {
            chosen.push(cand);
        }
    }
    chosen.into_iter().map(|c| c.id).collect()
}

fn append_sharded_nodes(nodes: &mut Vec<NodeSpec>, root_id: &str, children: Vec<NodeSpec>) {
    if children.len() <= MAX_DAG_FANOUT {
        for mut child in children {
            child.parent = Some(root_id.to_owned());
            child.layer = 1;
            nodes.push(child);
        }
        return;
    }
    let root_base = nodes
        .first()
        .map_or_else(synthetic_commit, |n| n.base_commit.clone());
    for (shard_idx, chunk) in children.chunks(MAX_DAG_FANOUT).enumerate() {
        let shard_id = format!("shard-{shard_idx:03}");
        nodes.push(NodeSpec {
            id: shard_id.clone(),
            parent: Some(root_id.to_owned()),
            layer: 1,
            kind: NodeKind::DomainCore,
            depends_on: Vec::new(),
            leases: Vec::new(),
            base_commit: root_base.clone(),
        });
        for child in chunk {
            let mut placed = child.clone();
            placed.parent = Some(shard_id.clone());
            placed.layer = 2;
            nodes.push(placed);
        }
    }
}

fn source_wave_ready(candidates: &[&WaveCandidate<'_>]) -> Vec<i64> {
    if candidates.is_empty() {
        return Vec::new();
    }
    if candidates.len() > MAX_VIEW_DAG_TASKS {
        return greedy_wave_ready(candidates);
    }

    let root_base = valid_dag_commit(candidates[0].base_commit);
    let mut id_map = BTreeMap::new();
    let mut task_nodes = Vec::with_capacity(candidates.len());
    for cand in candidates {
        let node_id = task_node_id(cand.id);
        id_map.insert(node_id.clone(), cand.id);
        task_nodes.push(NodeSpec {
            id: node_id,
            parent: None,
            layer: 1,
            kind: NodeKind::LeafUnit,
            depends_on: Vec::new(),
            leases: cand.leases.iter().map(to_dag_lease).collect(),
            base_commit: valid_dag_commit(cand.base_commit),
        });
    }

    let mut nodes = vec![NodeSpec {
        id: "root".to_owned(),
        parent: None,
        layer: 0,
        kind: NodeKind::ContractRoot,
        depends_on: Vec::new(),
        leases: Vec::new(),
        base_commit: root_base.clone(),
    }];
    append_sharded_nodes(&mut nodes, "root", task_nodes);

    let plan = DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "dispatch-frontier".to_owned(),
        root_base,
        budget: DagBudget {
            max_depth: MAX_DAG_DEPTH,
            max_fanout: MAX_DAG_FANOUT,
            max_nodes: MAX_DAG_NODES,
            max_rework: MAX_DAG_REWORK,
        },
        nodes,
    };

    match plan_waves(&plan) {
        Ok(schedule) => schedule
            .waves
            .into_iter()
            .find_map(|wave| {
                let ids: Vec<i64> = wave
                    .nodes
                    .iter()
                    .filter_map(|node_id| id_map.get(node_id).copied())
                    .collect();
                (!ids.is_empty()).then_some(ids)
            })
            .unwrap_or_default(),
        Err(_) => greedy_wave_ready(candidates),
    }
}

/// Select the conflict-free wave-0 frontier of `Assigned` contracted tasks
/// using `spawn_core::coord::dag::plan_waves`.
///
/// Tasks are grouped per mission `source`: any `Assigned` task whose leases
/// conflict with an already in-flight task on the same `source` waits behind
/// it, and among the remaining `Assigned` candidates on that `source` only the
/// first executable wave enters the returned set.
pub(crate) fn wave_ready_assigned(items: &[WaveCandidate<'_>]) -> BTreeSet<i64> {
    let mut by_source: BTreeMap<&str, Vec<&WaveCandidate<'_>>> = BTreeMap::new();
    for item in items {
        by_source.entry(item.source).or_default().push(item);
    }
    let mut ready = BTreeSet::new();
    for group in by_source.into_values() {
        let active: Vec<&WaveCandidate<'_>> = group
            .iter()
            .copied()
            .filter(|item| item.in_flight)
            .collect();
        let mut waiting: Vec<&WaveCandidate<'_>> = group
            .iter()
            .copied()
            .filter(|item| item.candidate_assigned)
            .filter(|cand| {
                !active
                    .iter()
                    .any(|running| any_lease_conflict(cand.leases, running.leases))
            })
            .collect();
        waiting.sort_by_key(|item| item.id);
        waiting.dedup_by_key(|item| item.id);
        ready.extend(source_wave_ready(&waiting));
    }
    ready
}

/// One open task's graph inputs supplied by `coord_view` / `serve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewDagTask {
    pub(crate) id: i64,
    pub(crate) predecessor: Option<i64>,
    pub(crate) dependencies: Vec<i64>,
    pub(crate) leases: Vec<DagLeaseSpec>,
}

/// Deterministic wave schedule, critical path, and lease audit projected from
/// live open tasks for coordinator views and `/api/context/digest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct LiveDagProjection {
    pub(crate) node_count: usize,
    pub(crate) truncated_tasks: usize,
    pub(crate) wave_count: usize,
    pub(crate) max_wave_width: usize,
    pub(crate) critical_path_len: usize,
    pub(crate) critical_path_tasks: Vec<i64>,
    pub(crate) waves: Vec<Vec<i64>>,
    pub(crate) lease_conflicts: Vec<(i64, i64)>,
}

fn reaches(from: i64, target: i64, edges: &BTreeMap<i64, BTreeSet<i64>>) -> bool {
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::from([from]);
    while let Some(cur) = queue.pop_front() {
        if cur == target {
            return true;
        }
        if !seen.insert(cur) {
            continue;
        }
        if let Some(nexts) = edges.get(&cur) {
            for &next in nexts {
                if !seen.contains(&next) {
                    queue.push_back(next);
                }
            }
        }
    }
    false
}

fn sanitize_dag_lease(spec: &DagLeaseSpec) -> Option<DagLeaseSpec> {
    spec.to_file_lock_lease().ok().map(|_| spec.clone())
}

fn build_view_waits(
    sorted: &[&ViewDagTask],
    included: &BTreeSet<i64>,
) -> BTreeMap<i64, BTreeSet<i64>> {
    let mut waits_on: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    for &task in sorted {
        let mut raw_deps = BTreeSet::new();
        if let Some(pred) = task.predecessor
            && pred != task.id
            && included.contains(&pred)
        {
            raw_deps.insert(pred);
        }
        for &dep in &task.dependencies {
            if dep != task.id && included.contains(&dep) {
                raw_deps.insert(dep);
            }
        }
        for dep in raw_deps {
            if !reaches(dep, task.id, &waits_on) {
                waits_on.entry(task.id).or_default().insert(dep);
            }
        }
    }
    waits_on
}

fn build_view_plan(
    sorted: &[&ViewDagTask],
    waits_on: &BTreeMap<i64, BTreeSet<i64>>,
) -> (DagPlan, BTreeMap<String, i64>) {
    let root_base = synthetic_commit();
    let mut id_map = BTreeMap::new();
    let mut task_nodes = Vec::with_capacity(sorted.len());
    for &task in sorted {
        let node_id = task_node_id(task.id);
        id_map.insert(node_id.clone(), task.id);
        let depends_on = waits_on
            .get(&task.id)
            .map(|deps| deps.iter().map(|&d| task_node_id(d)).collect())
            .unwrap_or_default();
        let leases = task.leases.iter().filter_map(sanitize_dag_lease).collect();
        task_nodes.push(NodeSpec {
            id: node_id,
            parent: None,
            layer: 1,
            kind: NodeKind::LeafUnit,
            depends_on,
            leases,
            base_commit: root_base.clone(),
        });
    }

    let mut nodes = vec![NodeSpec {
        id: "view-root".to_owned(),
        parent: None,
        layer: 0,
        kind: NodeKind::ContractRoot,
        depends_on: Vec::new(),
        leases: Vec::new(),
        base_commit: root_base.clone(),
    }];
    append_sharded_nodes(&mut nodes, "view-root", task_nodes);

    let plan = DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "coordinator-view".to_owned(),
        root_base,
        budget: DagBudget {
            max_depth: MAX_DAG_DEPTH,
            max_fanout: MAX_DAG_FANOUT,
            max_nodes: MAX_DAG_NODES,
            max_rework: MAX_DAG_REWORK,
        },
        nodes,
    };
    (plan, id_map)
}

/// Project live open tasks onto `spawn_core::coord::dag` to extract execution
/// waves, the critical path, and any intra-wave lease conflicts.
///
/// Always deterministic regardless of slice input order, caps at
/// `MAX_VIEW_DAG_TASKS`, and safely ignores cyclic or out-of-range edges.
pub(crate) fn project_view_dag(tasks: &[ViewDagTask]) -> Option<LiveDagProjection> {
    if tasks.is_empty() {
        return None;
    }
    let mut sorted: Vec<&ViewDagTask> = tasks.iter().collect();
    sorted.sort_by_key(|task| task.id);
    sorted.dedup_by_key(|task| task.id);

    let truncated_tasks = sorted.len().saturating_sub(MAX_VIEW_DAG_TASKS);
    sorted.truncate(MAX_VIEW_DAG_TASKS);
    let included: BTreeSet<i64> = sorted.iter().map(|t| t.id).collect();
    let waits_on = build_view_waits(&sorted, &included);
    let (plan, id_map) = build_view_plan(&sorted, &waits_on);

    let schedule = plan_waves(&plan).ok()?;
    let crit = analyze_critical_path(&plan).ok()?;
    let audit = audit_leases(&plan).ok()?;

    let waves: Vec<Vec<i64>> = schedule
        .waves
        .into_iter()
        .filter_map(|wave| {
            let real: Vec<i64> = wave
                .nodes
                .iter()
                .filter_map(|id| id_map.get(id).copied())
                .collect();
            (!real.is_empty()).then_some(real)
        })
        .collect();
    let max_wave_width = waves.iter().map(Vec::len).max().unwrap_or(0);
    let critical_path_tasks: Vec<i64> = crit
        .bottleneck_path
        .iter()
        .filter_map(|id| id_map.get(id).copied())
        .collect();
    let mut lease_conflicts: Vec<(i64, i64)> = audit
        .conflicting_pairs
        .iter()
        .filter_map(|(left, right)| {
            let a = id_map.get(left).copied()?;
            let b = id_map.get(right).copied()?;
            Some(if a <= b { (a, b) } else { (b, a) })
        })
        .collect();
    lease_conflicts.sort_unstable();
    lease_conflicts.dedup();

    Some(LiveDagProjection {
        node_count: sorted.len(),
        truncated_tasks,
        wave_count: waves.len(),
        max_wave_width,
        critical_path_len: critical_path_tasks.len(),
        critical_path_tasks,
        waves,
        lease_conflicts,
    })
}

/// Workspace crate blast radius and targeted test recommendations derived from
/// `[workspace]` manifests via `spawn_core::coord::dag::impacted_by_paths`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct WorkspaceImpact {
    pub(crate) root_wide: bool,
    pub(crate) direct_crates: BTreeSet<String>,
    pub(crate) downstream_crates: BTreeSet<String>,
    pub(crate) impacted_crates: Vec<String>,
    pub(crate) unaffected_crates: Vec<String>,
    pub(crate) recommended_fast_commands: Vec<String>,
}

fn read_manifest_from_fs(repo_root: &Path, rel: &str) -> Result<Option<String>, String> {
    let limit = u64::try_from(MAX_MANIFEST_BYTES).unwrap_or(u64::MAX);
    let Some((bytes, _meta, more)) = read_regular(repo_root, &TreePath::from(rel), limit)
        .map_err(|error| format!("read {rel}: {error}"))?
    else {
        return Ok(None);
    };
    if more {
        return Err(format!(
            "{rel} exceeds {MAX_MANIFEST_BYTES} byte manifest cap"
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| format!("{rel} is not valid UTF-8"))
}

fn parse_manifest_toml(rel: &str, text: &str) -> Result<serde_json::Value, String> {
    if text.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "{rel} exceeds {MAX_MANIFEST_BYTES} byte manifest cap"
        ));
    }
    crate::toml_parser::parse(text).map_err(|error| format!("parse {rel}: {error}"))
}

fn is_root_wide_path(path: &RepoPath) -> bool {
    let raw = path.as_str();
    matches!(
        raw,
        "Cargo.toml" | "Cargo.lock" | "rustfmt.toml" | "clippy.toml" | ".clippy.toml"
    ) || raw == ".cargo"
        || raw.starts_with(".cargo/")
}

struct ParsedMember {
    package_name: String,
    member_rel: String,
    build_deps: BTreeSet<String>,
    dev_deps: BTreeSet<String>,
}

fn collect_dep_table(
    table: Option<&serde_json::Map<String, serde_json::Value>>,
    out: &mut BTreeSet<String>,
) {
    let Some(map) = table else {
        return;
    };
    for (alias, spec) in map {
        let pkg = spec
            .get("package")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(alias.as_str());
        out.insert(pkg.to_owned());
    }
}

fn parse_manifest_deps(manifest: &serde_json::Value) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut build_deps = BTreeSet::new();
    let mut dev_deps = BTreeSet::new();
    collect_dep_table(
        manifest
            .get("dependencies")
            .and_then(serde_json::Value::as_object),
        &mut build_deps,
    );
    collect_dep_table(
        manifest
            .get("build-dependencies")
            .and_then(serde_json::Value::as_object),
        &mut build_deps,
    );
    collect_dep_table(
        manifest
            .get("dev-dependencies")
            .and_then(serde_json::Value::as_object),
        &mut dev_deps,
    );
    if let Some(targets) = manifest
        .get("target")
        .and_then(serde_json::Value::as_object)
    {
        for target_table in targets.values() {
            let Some(obj) = target_table.as_object() else {
                continue;
            };
            collect_dep_table(
                obj.get("dependencies")
                    .and_then(serde_json::Value::as_object),
                &mut build_deps,
            );
            collect_dep_table(
                obj.get("build-dependencies")
                    .and_then(serde_json::Value::as_object),
                &mut build_deps,
            );
            collect_dep_table(
                obj.get("dev-dependencies")
                    .and_then(serde_json::Value::as_object),
                &mut dev_deps,
            );
        }
    }
    (build_deps, dev_deps)
}

fn read_parsed_members<F>(
    read_manifest: &mut F,
) -> Result<(Vec<ParsedMember>, BTreeSet<String>), String>
where
    F: FnMut(&str) -> Result<Option<String>, String>,
{
    let root_text =
        read_manifest("Cargo.toml")?.ok_or_else(|| "Cargo.toml is missing".to_owned())?;
    let root_manifest = parse_manifest_toml("Cargo.toml", &root_text)?;
    let members = root_manifest
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "Cargo.toml has no [workspace].members array".to_owned())?;
    let mut parsed = Vec::with_capacity(members.len());
    let mut pkg_names = BTreeSet::new();
    for entry in members {
        let Some(rel) = entry.as_str() else {
            continue;
        };
        let member_rel = rel.trim().trim_end_matches('/').to_owned();
        if RepoPath::new(&member_rel).is_err() {
            continue;
        }
        let manifest_rel = format!("{member_rel}/Cargo.toml");
        let manifest_text = read_manifest(&manifest_rel)?
            .ok_or_else(|| format!("workspace member manifest {manifest_rel} is missing"))?;
        let manifest = parse_manifest_toml(&manifest_rel, &manifest_text)?;
        let Some(package_name) = manifest
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned)
        else {
            continue;
        };
        let (build_deps, dev_deps) = parse_manifest_deps(&manifest);
        pkg_names.insert(package_name.clone());
        parsed.push(ParsedMember {
            package_name,
            member_rel,
            build_deps,
            dev_deps,
        });
    }
    if parsed.is_empty() {
        return Err("workspace Cargo.toml yielded no valid member crates".to_owned());
    }
    Ok((parsed, pkg_names))
}

fn build_workspace_crate_dag<F>(
    mut read_manifest: F,
) -> Result<(DagPlan, BTreeMap<String, BTreeSet<String>>), String>
where
    F: FnMut(&str) -> Result<Option<String>, String>,
{
    let (parsed, pkg_names) = read_parsed_members(&mut read_manifest)?;
    let mut dev_dependents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let root_base = synthetic_commit();
    let crate_nodes: Vec<NodeSpec> = parsed
        .into_iter()
        .map(|member| {
            let pkg = member.package_name;
            let depends_on = member
                .build_deps
                .into_iter()
                .filter(|dep| *dep != pkg && pkg_names.contains(dep))
                .collect();
            for dev_dep in member.dev_deps {
                if dev_dep != pkg && pkg_names.contains(&dev_dep) {
                    dev_dependents
                        .entry(dev_dep)
                        .or_default()
                        .insert(pkg.clone());
                }
            }
            NodeSpec {
                id: pkg,
                parent: None,
                layer: 1,
                kind: NodeKind::DomainCore,
                depends_on,
                leases: vec![DagLeaseSpec {
                    path: member.member_rel,
                    kind: DagLeaseKind::Dir,
                    mode: LeaseMode::Shared,
                }],
                base_commit: root_base.clone(),
            }
        })
        .collect();

    let mut nodes = vec![NodeSpec {
        id: "workspace".to_owned(),
        parent: None,
        layer: 0,
        kind: NodeKind::ContractRoot,
        depends_on: Vec::new(),
        leases: Vec::new(),
        base_commit: root_base.clone(),
    }];
    append_sharded_nodes(&mut nodes, "workspace", crate_nodes);
    let plan = DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: "workspace-crates".to_owned(),
        root_base,
        budget: DagBudget {
            max_depth: MAX_DAG_DEPTH,
            max_fanout: MAX_DAG_FANOUT,
            max_nodes: MAX_DAG_NODES,
            max_rework: MAX_DAG_REWORK,
        },
        nodes,
    };
    Ok((plan, dev_dependents))
}

fn is_synthetic_workspace_id(id: &str) -> bool {
    id == "workspace" || id.starts_with("shard-")
}

/// Compute which workspace crates are directly or transitively impacted by
/// `touched` paths using manifests read through `read_manifest`.
pub(crate) fn compute_workspace_impact_with_reader<F>(
    read_manifest: F,
    touched: &[RepoPath],
) -> Result<WorkspaceImpact, String>
where
    F: FnMut(&str) -> Result<Option<String>, String>,
{
    let (plan, dev_dependents) = build_workspace_crate_dag(read_manifest)?;
    let all_crates: BTreeSet<String> = plan
        .nodes
        .iter()
        .map(|n| n.id.clone())
        .filter(|id| !is_synthetic_workspace_id(id))
        .collect();

    if touched.iter().any(is_root_wide_path) {
        let impacted_crates: Vec<String> = all_crates.iter().cloned().collect();
        return Ok(WorkspaceImpact {
            root_wide: true,
            direct_crates: all_crates,
            downstream_crates: BTreeSet::new(),
            impacted_crates,
            unaffected_crates: Vec::new(),
            recommended_fast_commands: vec!["cargo test --workspace --locked".to_owned()],
        });
    }

    let sliced = impacted_by_paths(&plan, touched).map_err(|error| error.to_string())?;
    let direct_crates: BTreeSet<String> = sliced
        .origins
        .into_iter()
        .filter(|id| !is_synthetic_workspace_id(id))
        .collect();
    let mut downstream_crates: BTreeSet<String> = sliced
        .downstream
        .into_iter()
        .filter(|id| !is_synthetic_workspace_id(id))
        .collect();
    let affected: Vec<String> = direct_crates.union(&downstream_crates).cloned().collect();
    for pkg in &affected {
        if let Some(users) = dev_dependents.get(pkg) {
            for user in users {
                if !direct_crates.contains(user) {
                    downstream_crates.insert(user.clone());
                }
            }
        }
    }
    let impacted_set: BTreeSet<String> = direct_crates.union(&downstream_crates).cloned().collect();
    let impacted_crates: Vec<String> = impacted_set.iter().cloned().collect();
    let unaffected_crates: Vec<String> = all_crates.difference(&impacted_set).cloned().collect();
    let recommended_fast_commands = impacted_crates
        .iter()
        .map(|crate_name| format!("cargo test -p {crate_name} --locked"))
        .collect();

    Ok(WorkspaceImpact {
        root_wide: false,
        direct_crates,
        downstream_crates,
        impacted_crates,
        unaffected_crates,
        recommended_fast_commands,
    })
}

/// Compute which workspace crates are directly or transitively impacted by
/// `touched` paths, leaving unrelated crates in `unaffected_crates`.
pub(crate) fn compute_workspace_impact(
    repo_root: &Path,
    touched: &[RepoPath],
) -> Result<WorkspaceImpact, String> {
    compute_workspace_impact_with_reader(|rel| read_manifest_from_fs(repo_root, rel), touched)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use spawn_core::coord::dag::{DagLeaseKind, DagLeaseSpec};
    use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath, RepoPath};
    use spawn_core::id::CommitId;

    use super::{
        ViewDagTask, WaveCandidate, compute_workspace_impact, project_view_dag, wave_ready_assigned,
    };

    fn commit() -> CommitId {
        CommitId::new("a".repeat(40)).expect("commit")
    }

    fn dir_lock(path: &str, mode: LeaseMode) -> FileLockLease {
        FileLockLease {
            path: LeasePath::Dir(RepoPath::new(path).expect("repo path")),
            mode,
        }
    }

    #[test]
    fn wave_ready_gates_exclusive_collisions_and_active_leases() {
        let base = commit();
        let l1 = [dir_lock("crates/a", LeaseMode::Exclusive)];
        let l2 = [dir_lock("crates/a/sub", LeaseMode::Exclusive)];
        let l3 = [dir_lock("crates/b", LeaseMode::Exclusive)];

        let items = [
            WaveCandidate {
                id: 1,
                source: "/repo/a",
                base_commit: &base,
                leases: &l1,
                in_flight: false,
                candidate_assigned: true,
            },
            WaveCandidate {
                id: 2,
                source: "/repo/a",
                base_commit: &base,
                leases: &l2,
                in_flight: false,
                candidate_assigned: true,
            },
            WaveCandidate {
                id: 3,
                source: "/repo/a",
                base_commit: &base,
                leases: &l3,
                in_flight: false,
                candidate_assigned: true,
            },
            WaveCandidate {
                id: 4,
                source: "/repo/other",
                base_commit: &base,
                leases: &l1,
                in_flight: false,
                candidate_assigned: true,
            },
        ];
        let ready = wave_ready_assigned(&items);
        assert_eq!(ready.into_iter().collect::<Vec<_>>(), [1, 3, 4]);

        let with_active = [
            WaveCandidate {
                id: 1,
                source: "/repo/a",
                base_commit: &base,
                leases: &l1,
                in_flight: true,
                candidate_assigned: false,
            },
            WaveCandidate {
                id: 2,
                source: "/repo/a",
                base_commit: &base,
                leases: &l2,
                in_flight: false,
                candidate_assigned: true,
            },
            WaveCandidate {
                id: 3,
                source: "/repo/a",
                base_commit: &base,
                leases: &l3,
                in_flight: false,
                candidate_assigned: true,
            },
        ];
        let after_active = wave_ready_assigned(&with_active);
        assert_eq!(after_active.into_iter().collect::<Vec<_>>(), [3]);
    }

    #[test]
    fn wave_ready_allows_shared_and_over_sixty_four_sharded_tasks() {
        let base = commit();
        let shared = [dir_lock("docs", LeaseMode::Shared)];
        let items: Vec<WaveCandidate<'_>> = (1..=70)
            .map(|id| WaveCandidate {
                id,
                source: "/repo/a",
                base_commit: &base,
                leases: &shared,
                in_flight: false,
                candidate_assigned: true,
            })
            .collect();
        let ready = wave_ready_assigned(&items);
        assert_eq!(ready.len(), 70);
    }

    #[test]
    fn view_dag_projection_is_deterministic_and_handles_two_hundred_tasks() {
        let mut forward: Vec<ViewDagTask> = (1..=200)
            .map(|id| ViewDagTask {
                id,
                predecessor: (id % 25 == 0).then_some(id - 10),
                dependencies: (id % 6 == 0).then_some(id - 1).into_iter().collect(),
                leases: vec![DagLeaseSpec {
                    path: format!("crates/area_{id}"),
                    kind: DagLeaseKind::Dir,
                    mode: LeaseMode::Exclusive,
                }],
            })
            .collect();
        let first = project_view_dag(&forward).expect("200-task projection");
        forward.reverse();
        let second = project_view_dag(&forward).expect("reversed projection");
        assert_eq!(first, second);
        assert_eq!(first.node_count, 200);
        assert_eq!(first.truncated_tasks, 0);
        assert!(first.wave_count >= 2);
        assert!(first.critical_path_len >= 2);
        assert!(first.lease_conflicts.is_empty());
    }

    #[test]
    fn workspace_impact_isolates_spawn_cli_from_core_and_propagates_core_downstream() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("repo root");

        let cli_only = compute_workspace_impact(
            repo_root,
            &[RepoPath::new("crates/spawn-cli/src/main.rs").expect("cli path")],
        )
        .expect("cli impact");
        assert!(!cli_only.root_wide);
        assert_eq!(cli_only.impacted_crates, ["spawn-cli"]);
        assert!(cli_only.unaffected_crates.iter().any(|c| c == "spawn-core"));
        assert!(
            cli_only
                .unaffected_crates
                .iter()
                .any(|c| c == "spawn-postgres")
        );

        let core_change = compute_workspace_impact(
            repo_root,
            &[RepoPath::new("crates/spawn-core/src/coord/dag/proof.rs").expect("core path")],
        )
        .expect("core impact");
        assert!(core_change.direct_crates.contains("spawn-core"));
        assert!(core_change.downstream_crates.contains("spawn-cli"));
        assert!(core_change.downstream_crates.contains("spawn-postgres"));
        assert!(
            core_change
                .unaffected_crates
                .iter()
                .any(|c| c == "spawn-cas")
        );
        assert!(
            core_change
                .unaffected_crates
                .iter()
                .any(|c| c == "spawn-kdf")
        );
    }

    #[test]
    fn workspace_impact_handles_renamed_dev_target_deps_and_blocks_symlinks() {
        use std::collections::BTreeMap;

        let manifests: BTreeMap<&str, &str> = BTreeMap::from([
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/a\", \"crates/b\", \"crates/c\", \"crates/d\"]\n",
            ),
            (
                "crates/a/Cargo.toml",
                "[package]\nname = \"pkg-a\"\nversion = \"0.1.0\"\n\
                 [dev-dependencies]\npkg-b = { path = \"../b\" }\n",
            ),
            (
                "crates/b/Cargo.toml",
                "[package]\nname = \"pkg-b\"\nversion = \"0.1.0\"\n\
                 [target.'cfg(unix)'.dependencies]\nrenamed = { package = \"pkg-a\", version = \"0.1\" }\n",
            ),
            (
                "crates/c/Cargo.toml",
                "[package]\nname = \"pkg-c\"\nversion = \"0.1.0\"\n\
                 [dev-dependencies]\npkg-b = { path = \"../b\" }\n",
            ),
            (
                "crates/d/Cargo.toml",
                "[package]\nname = \"pkg-d\"\nversion = \"0.1.0\"\n",
            ),
        ]);
        let impact = super::compute_workspace_impact_with_reader(
            |rel| Ok(manifests.get(rel).map(|s| (*s).to_owned())),
            &[RepoPath::new("crates/a/src/lib.rs").expect("path")],
        )
        .expect("impact");
        assert!(impact.direct_crates.contains("pkg-a"));
        assert!(impact.downstream_crates.contains("pkg-b"));
        assert!(impact.downstream_crates.contains("pkg-c"));
        assert!(impact.unaffected_crates.iter().any(|c| c == "pkg-d"));

        #[cfg(unix)]
        {
            let tmp = std::env::temp_dir().join(format!("spawn-dag-sym-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(tmp.join("real_member")).expect("real");
            std::fs::write(
                tmp.join("real_member/Cargo.toml"),
                "[package]\nname=\"x\"\n",
            )
            .expect("w");
            std::fs::write(
                tmp.join("Cargo.toml"),
                "[workspace]\nmembers = [\"sym_member\"]\n",
            )
            .expect("root w");
            std::os::unix::fs::symlink(tmp.join("real_member"), tmp.join("sym_member"))
                .expect("sym");
            let sym_err = super::compute_workspace_impact(
                &tmp,
                &[RepoPath::new("sym_member/src/lib.rs").expect("p")],
            )
            .expect_err("symlink workspace member dir must be refused");
            assert!(
                sym_err.contains("sym_member") || sym_err.contains("symlink"),
                "{sym_err}"
            );
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }
}
