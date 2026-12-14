//! Live coordination DAG adapters shared across `deliver`, `coord_view`, `serve`,
//! `integrate`, and `coord_cli`.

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

const MAX_VIEW_DAG_TASKS: usize = 240;
pub(crate) const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

pub(crate) struct WaveCandidate<'a> {
    pub(crate) id: i64,
    pub(crate) source: &'a str,
    pub(crate) base_commit: &'a CommitId,
    pub(crate) leases: &'a [FileLockLease],
    pub(crate) in_flight: bool,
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
        format!("task-neg-{:019}", id.unsigned_abs())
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
            .any(|r| any_lease_conflict(cand.leases, r.leases))
        {
            chosen.push(cand);
        }
    }
    chosen.into_iter().map(|c| c.id).collect()
}

fn sharded_plan(
    plan_id: &str,
    root_id: &str,
    root_base: CommitId,
    children: Vec<NodeSpec>,
) -> DagPlan {
    let mut nodes = vec![NodeSpec {
        id: root_id.to_owned(),
        parent: None,
        layer: 0,
        kind: NodeKind::ContractRoot,
        depends_on: Vec::new(),
        leases: Vec::new(),
        base_commit: root_base.clone(),
    }];
    if children.len() <= MAX_DAG_FANOUT {
        for mut child in children {
            child.parent = Some(root_id.to_owned());
            child.layer = 1;
            nodes.push(child);
        }
    } else {
        for (idx, chunk) in children.chunks(MAX_DAG_FANOUT).enumerate() {
            let shard_id = format!("shard-{idx:03}");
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
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: plan_id.to_owned(),
        root_base,
        budget: DagBudget {
            max_depth: MAX_DAG_DEPTH,
            max_fanout: MAX_DAG_FANOUT,
            max_nodes: MAX_DAG_NODES,
            max_rework: MAX_DAG_REWORK,
        },
        nodes,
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
    let task_nodes: Vec<NodeSpec> = candidates
        .iter()
        .map(|cand| {
            let node_id = task_node_id(cand.id);
            id_map.insert(node_id.clone(), cand.id);
            NodeSpec {
                id: node_id,
                parent: None,
                layer: 1,
                kind: NodeKind::LeafUnit,
                depends_on: Vec::new(),
                leases: cand.leases.iter().map(to_dag_lease).collect(),
                base_commit: valid_dag_commit(cand.base_commit),
            }
        })
        .collect();
    let plan = sharded_plan("dispatch-frontier", "root", root_base, task_nodes);
    match plan_waves(&plan) {
        Ok(schedule) => schedule
            .waves
            .into_iter()
            .find_map(|w| {
                let ids: Vec<i64> = w
                    .nodes
                    .iter()
                    .filter_map(|id| id_map.get(id).copied())
                    .collect();
                (!ids.is_empty()).then_some(ids)
            })
            .unwrap_or_default(),
        Err(_) => greedy_wave_ready(candidates),
    }
}

pub(crate) fn wave_ready_assigned(items: &[WaveCandidate<'_>]) -> BTreeSet<i64> {
    let mut by_source: BTreeMap<&str, Vec<&WaveCandidate<'_>>> = BTreeMap::new();
    for item in items {
        by_source.entry(item.source).or_default().push(item);
    }
    let mut ready = BTreeSet::new();
    for group in by_source.into_values() {
        let active: Vec<_> = group.iter().copied().filter(|i| i.in_flight).collect();
        let mut waiting: Vec<_> = group
            .iter()
            .copied()
            .filter(|i| {
                i.candidate_assigned
                    && !active
                        .iter()
                        .any(|r| any_lease_conflict(i.leases, r.leases))
            })
            .collect();
        waiting.sort_by_key(|i| i.id);
        waiting.dedup_by_key(|i| i.id);
        ready.extend(source_wave_ready(&waiting));
    }
    ready
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewDagTask {
    pub(crate) id: i64,
    pub(crate) predecessor: Option<i64>,
    pub(crate) dependencies: Vec<i64>,
    pub(crate) leases: Vec<DagLeaseSpec>,
}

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
    let (mut seen, mut queue) = (BTreeSet::new(), VecDeque::from([from]));
    while let Some(cur) = queue.pop_front() {
        if cur == target {
            return true;
        }
        if seen.insert(cur)
            && let Some(nexts) = edges.get(&cur)
        {
            queue.extend(nexts.iter().copied().filter(|n| !seen.contains(n)));
        }
    }
    false
}

fn build_view_waits(
    sorted: &[&ViewDagTask],
    included: &BTreeSet<i64>,
) -> BTreeMap<i64, BTreeSet<i64>> {
    let mut waits_on: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    for &task in sorted {
        let raw_deps: BTreeSet<i64> = task
            .predecessor
            .into_iter()
            .chain(task.dependencies.iter().copied())
            .filter(|&d| d != task.id && included.contains(&d))
            .collect();
        for dep in raw_deps {
            if !reaches(dep, task.id, &waits_on) {
                waits_on.entry(task.id).or_default().insert(dep);
            }
        }
    }
    waits_on
}

pub(crate) fn project_view_dag(tasks: &[ViewDagTask]) -> Option<LiveDagProjection> {
    if tasks.is_empty() {
        return None;
    }
    let mut sorted: Vec<&ViewDagTask> = tasks.iter().collect();
    sorted.sort_by_key(|t| t.id);
    sorted.dedup_by_key(|t| t.id);
    let truncated_tasks = sorted.len().saturating_sub(MAX_VIEW_DAG_TASKS);
    sorted.truncate(MAX_VIEW_DAG_TASKS);
    let included: BTreeSet<i64> = sorted.iter().map(|t| t.id).collect();
    let waits_on = build_view_waits(&sorted, &included);

    let root_base = synthetic_commit();
    let mut id_map = BTreeMap::new();
    let task_nodes: Vec<NodeSpec> = sorted
        .iter()
        .map(|&task| {
            let node_id = task_node_id(task.id);
            id_map.insert(node_id.clone(), task.id);
            let depends_on = waits_on
                .get(&task.id)
                .map(|ds| ds.iter().map(|&d| task_node_id(d)).collect())
                .unwrap_or_default();
            let leases = task
                .leases
                .iter()
                .filter(|s| s.to_file_lock_lease().is_ok())
                .cloned()
                .collect();
            NodeSpec {
                id: node_id,
                parent: None,
                layer: 1,
                kind: NodeKind::LeafUnit,
                depends_on,
                leases,
                base_commit: root_base.clone(),
            }
        })
        .collect();
    let plan = sharded_plan("coordinator-view", "view-root", root_base, task_nodes);
    let (schedule, crit, audit) = (
        plan_waves(&plan).ok()?,
        analyze_critical_path(&plan).ok()?,
        audit_leases(&plan).ok()?,
    );
    let waves: Vec<Vec<i64>> = schedule
        .waves
        .into_iter()
        .filter_map(|w| {
            let real: Vec<i64> = w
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
        .filter_map(|(l, r)| {
            let (a, b) = (id_map.get(l).copied()?, id_map.get(r).copied()?);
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
    let Some((bytes, _, more)) = read_regular(repo_root, &TreePath::from(rel), limit)
        .map_err(|e| format!("read {rel}: {e}"))?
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
    crate::toml_parser::parse(text).map_err(|e| format!("parse {rel}: {e}"))
}

fn is_root_wide_path(path: &RepoPath) -> bool {
    let raw = path.as_str();
    matches!(
        raw,
        "Cargo.toml" | "Cargo.lock" | "rustfmt.toml" | "clippy.toml" | ".clippy.toml" | ".cargo"
    ) || raw.starts_with(".cargo/")
}

struct ParsedMember {
    package_name: String,
    member_rel: String,
    build_deps: BTreeSet<String>,
    dev_deps: BTreeSet<String>,
}

fn collect_table_deps(
    obj: &serde_json::Map<String, serde_json::Value>,
    build_deps: &mut BTreeSet<String>,
    dev_deps: &mut BTreeSet<String>,
) {
    for (section, is_dev) in [
        ("dependencies", false),
        ("build-dependencies", false),
        ("dev-dependencies", true),
    ] {
        let Some(map) = obj.get(section).and_then(serde_json::Value::as_object) else {
            continue;
        };
        let out = if is_dev {
            &mut *dev_deps
        } else {
            &mut *build_deps
        };
        for (alias, spec) in map {
            let pkg = spec
                .get("package")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or(alias.as_str());
            out.insert(pkg.to_owned());
        }
    }
}

fn parse_manifest_deps(manifest: &serde_json::Value) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut build_deps, mut dev_deps) = (BTreeSet::new(), BTreeSet::new());
    if let Some(obj) = manifest.as_object() {
        collect_table_deps(obj, &mut build_deps, &mut dev_deps);
        if let Some(targets) = obj.get("target").and_then(serde_json::Value::as_object) {
            for t in targets.values().filter_map(serde_json::Value::as_object) {
                collect_table_deps(t, &mut build_deps, &mut dev_deps);
            }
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
    let root = parse_manifest_toml("Cargo.toml", &root_text)?;
    let members = root
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "Cargo.toml has no [workspace].members array".to_owned())?;
    let (mut parsed, mut pkg_names) = (Vec::with_capacity(members.len()), BTreeSet::new());
    for entry in members {
        let Some(rel) = entry.as_str() else { continue };
        let member_rel = rel.trim().trim_end_matches('/').to_owned();
        if RepoPath::new(&member_rel).is_err() {
            continue;
        }
        let manifest_rel = format!("{member_rel}/Cargo.toml");
        let text = read_manifest(&manifest_rel)?
            .ok_or_else(|| format!("workspace member manifest {manifest_rel} is missing"))?;
        let manifest = parse_manifest_toml(&manifest_rel, &text)?;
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
        .map(|m| {
            let pkg = m.package_name;
            let depends_on = m
                .build_deps
                .into_iter()
                .filter(|d| *d != pkg && pkg_names.contains(d))
                .collect();
            for dev_dep in m.dev_deps {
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
                    path: m.member_rel,
                    kind: DagLeaseKind::Dir,
                    mode: LeaseMode::Shared,
                }],
                base_commit: root_base.clone(),
            }
        })
        .collect();
    Ok((
        sharded_plan("workspace-crates", "workspace", root_base, crate_nodes),
        dev_dependents,
    ))
}

fn is_synthetic_workspace_id(id: &str) -> bool {
    id == "workspace" || id.starts_with("shard-")
}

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
        return Ok(WorkspaceImpact {
            root_wide: true,
            impacted_crates: all_crates.iter().cloned().collect(),
            direct_crates: all_crates,
            downstream_crates: BTreeSet::new(),
            unaffected_crates: Vec::new(),
            recommended_fast_commands: vec!["cargo test --workspace --locked".to_owned()],
        });
    }
    let sliced = impacted_by_paths(&plan, touched).map_err(|e| e.to_string())?;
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
            downstream_crates.extend(
                users
                    .iter()
                    .filter(|u| !direct_crates.contains(*u))
                    .cloned(),
            );
        }
    }
    let impacted_set: BTreeSet<String> = direct_crates.union(&downstream_crates).cloned().collect();
    let impacted_crates: Vec<String> = impacted_set.iter().cloned().collect();
    let unaffected_crates: Vec<String> = all_crates.difference(&impacted_set).cloned().collect();
    let recommended_fast_commands = impacted_crates
        .iter()
        .map(|c| format!("cargo test -p {c} --locked"))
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

pub(crate) fn compute_workspace_impact(
    repo_root: &Path,
    touched: &[RepoPath],
) -> Result<WorkspaceImpact, String> {
    compute_workspace_impact_with_reader(|rel| read_manifest_from_fs(repo_root, rel), touched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit() -> CommitId {
        CommitId::new("a".repeat(40)).unwrap()
    }

    fn dir_lock(path: &str, mode: LeaseMode) -> FileLockLease {
        FileLockLease {
            path: LeasePath::Dir(RepoPath::new(path).unwrap()),
            mode,
        }
    }

    #[test]
    fn wave_ready_and_view_dag_projection_contract() {
        let base = commit();
        let (l1, l2, l3) = (
            [dir_lock("crates/a", LeaseMode::Exclusive)],
            [dir_lock("crates/a/sub", LeaseMode::Exclusive)],
            [dir_lock("crates/b", LeaseMode::Exclusive)],
        );
        let mk = |id, source, leases, in_flight, candidate_assigned| WaveCandidate {
            id,
            source,
            base_commit: &base,
            leases,
            in_flight,
            candidate_assigned,
        };
        assert_eq!(
            wave_ready_assigned(&[
                mk(1, "/repo/a", &l1, false, true),
                mk(2, "/repo/a", &l2, false, true),
                mk(3, "/repo/a", &l3, false, true),
                mk(4, "/repo/other", &l1, false, true),
            ])
            .into_iter()
            .collect::<Vec<_>>(),
            [1, 3, 4]
        );
        assert_eq!(
            wave_ready_assigned(&[
                mk(1, "/repo/a", &l1, true, false),
                mk(2, "/repo/a", &l2, false, true),
                mk(3, "/repo/a", &l3, false, true),
            ])
            .into_iter()
            .collect::<Vec<_>>(),
            [3]
        );
        let shared = [dir_lock("docs", LeaseMode::Shared)];
        let many: Vec<_> = (1..=70)
            .map(|id| mk(id, "/repo/a", &shared, false, true))
            .collect();
        assert_eq!(wave_ready_assigned(&many).len(), 70);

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
        let first = project_view_dag(&forward).unwrap();
        forward.reverse();
        assert_eq!(first, project_view_dag(&forward).unwrap());
        assert_eq!((first.node_count, first.truncated_tasks), (200, 0));
        assert!(
            first.wave_count >= 2
                && first.critical_path_len >= 2
                && first.lease_conflicts.is_empty()
        );
    }

    #[test]
    fn workspace_impact_isolation_downstream_renamed_dev_deps_and_symlinks() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap();
        let cli = compute_workspace_impact(
            repo_root,
            &[RepoPath::new("crates/spawn-cli/src/main.rs").unwrap()],
        )
        .unwrap();
        assert!(!cli.root_wide && cli.impacted_crates == ["spawn-cli"]);
        assert!(cli.unaffected_crates.iter().any(|c| c == "spawn-core"));
        assert!(cli.unaffected_crates.iter().any(|c| c == "spawn-postgres"));

        let core = compute_workspace_impact(
            repo_root,
            &[RepoPath::new("crates/spawn-core/src/coord/dag/proof.rs").unwrap()],
        )
        .unwrap();
        assert!(core.direct_crates.contains("spawn-core"));
        assert!(
            core.downstream_crates.contains("spawn-cli")
                && core.downstream_crates.contains("spawn-postgres")
        );
        assert!(core.unaffected_crates.iter().any(|c| c == "spawn-cas"));
        assert!(core.unaffected_crates.iter().any(|c| c == "spawn-kdf"));

        let manifests = BTreeMap::from([
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/a\", \"crates/b\", \"crates/c\", \"crates/d\"]\n",
            ),
            (
                "crates/a/Cargo.toml",
                "[package]\nname = \"pkg-a\"\nversion = \"0.1.0\"\n[dev-dependencies]\npkg-b = { path = \"../b\" }\n",
            ),
            (
                "crates/b/Cargo.toml",
                "[package]\nname = \"pkg-b\"\nversion = \"0.1.0\"\n[target.'cfg(unix)'.dependencies]\nrenamed = { package = \"pkg-a\", version = \"0.1\" }\n",
            ),
            (
                "crates/c/Cargo.toml",
                "[package]\nname = \"pkg-c\"\nversion = \"0.1.0\"\n[dev-dependencies]\npkg-b = { path = \"../b\" }\n",
            ),
            (
                "crates/d/Cargo.toml",
                "[package]\nname = \"pkg-d\"\nversion = \"0.1.0\"\n",
            ),
        ]);
        let impact = compute_workspace_impact_with_reader(
            |rel| Ok(manifests.get(rel).map(|s| (*s).to_owned())),
            &[RepoPath::new("crates/a/src/lib.rs").unwrap()],
        )
        .unwrap();
        assert!(
            impact.direct_crates.contains("pkg-a")
                && impact.downstream_crates.contains("pkg-b")
                && impact.downstream_crates.contains("pkg-c")
        );
        assert!(impact.unaffected_crates.iter().any(|c| c == "pkg-d"));

        #[cfg(unix)]
        {
            let tmp = std::env::temp_dir().join(format!("spawn-dag-sym-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(tmp.join("real_member")).unwrap();
            std::fs::write(
                tmp.join("real_member/Cargo.toml"),
                "[package]\nname=\"x\"\n",
            )
            .unwrap();
            std::fs::write(
                tmp.join("Cargo.toml"),
                "[workspace]\nmembers = [\"sym_member\"]\n",
            )
            .unwrap();
            std::os::unix::fs::symlink(tmp.join("real_member"), tmp.join("sym_member")).unwrap();
            let err =
                compute_workspace_impact(&tmp, &[RepoPath::new("sym_member/src/lib.rs").unwrap()])
                    .unwrap_err();
            assert!(
                err.contains("sym_member") || err.contains("symlink"),
                "{err}"
            );
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }
}
