//! Offline sub-50ms coordination preflight: validates a [`DagPlan`], slices
//! changed DAG nodes, checks contract leases, protected paths, `ADR-013`, and
//! optional feature-registry coverage, and computes impacted workspace crates
//! with zero database, Cargo subprocess, or environment reads.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use spawn_core::coord::dag::{
    DagPlan, analyze_critical_path, audit_leases, impacted_nodes, plan_waves,
};
use spawn_core::coord::{
    Invariant, ProtectedList, RECORD_CAP, RepoPath, Sha256, find_test_env_in_production,
    is_documentation_path, is_pure_binary_asset,
};
use spawn_core::feature_coverage::{FeatureRegistry, InventoryEntry, scan_coverage};
use spawn_host::agent_files::read_regular;
use spawn_host::tree_path::TreePath;

use crate::coord_store::dag::{WorkspaceImpact, compute_workspace_impact};

use super::input::{ContractInput, read_capped};

/// Usage text for `spawn context preflight`.
pub(crate) const PREFLIGHT_USAGE: &str = "usage: spawn context preflight [--plan <file|->] [--changed-node <id>] [--contract <file>] [--protected <file>] [--touched <p1,p2,...>] [--repo-root <dir>]
      (offline coordination and crate-impact preflight with zero DB, Cargo, or env reads;
       emits {ok, elapsed_ms, elapsed_us, dag, dag_impact, workspace_impact, violations}
       and exits 0 when clear or 1 on violations)";

const MAX_DAG_BYTES: usize = 16 * 1024 * 1024;
const MAX_SOURCE_BYTES: usize = 1024 * 1024;
const MAX_REGISTRY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Default)]
struct PreflightArgs {
    plan: Option<String>,
    changed_node: Option<String>,
    contract: Option<PathBuf>,
    protected: Option<PathBuf>,
    touched: Vec<RepoPath>,
    repo_root: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct DagPreflightSummary {
    plan_id: String,
    node_count: usize,
    wave_count: usize,
    max_wave_width: usize,
    critical_path_len: usize,
    critical_path: Vec<String>,
    lease_conflict_count: usize,
}

#[derive(Debug, Serialize)]
struct DagImpactSummary {
    origin: String,
    impacted: Vec<String>,
    unchanged: BTreeSet<String>,
}

#[derive(Debug, Serialize)]
struct PreflightViolation {
    check: &'static str,
    code: String,
    path: Option<String>,
    message: String,
}

#[derive(Debug, Serialize)]
struct PreflightResponse {
    ok: bool,
    elapsed_ms: u64,
    elapsed_us: u64,
    dag: Option<DagPreflightSummary>,
    dag_impact: Option<DagImpactSummary>,
    workspace_impact: Option<WorkspaceImpact>,
    violations: Vec<PreflightViolation>,
}

fn take_flag_value(
    rest: &[String],
    index: &mut usize,
    flag: &str,
    slot: &mut Option<String>,
) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate {flag} flag\n{PREFLIGHT_USAGE}"));
    }
    let Some(val) = rest.get(*index + 1) else {
        return Err(format!("missing value for {flag}\n{PREFLIGHT_USAGE}"));
    };
    *slot = Some(val.clone());
    *index += 2;
    Ok(())
}

fn parse_touched_list(raw: &str) -> Result<Vec<RepoPath>, String> {
    if raw.trim().is_empty() {
        return Err(format!(
            "--touched must name at least one path\n{PREFLIGHT_USAGE}"
        ));
    }
    let mut seen = BTreeSet::new();
    let mut paths = Vec::new();
    for segment in raw.split(',') {
        let trimmed = segment.trim();
        let repo_path = RepoPath::new(trimmed)
            .map_err(|error| format!("invalid --touched path {trimmed:?}: {error}"))?;
        if seen.insert(repo_path.clone()) {
            paths.push(repo_path);
        }
    }
    Ok(paths)
}

fn parse_args(rest: &[String]) -> Result<PreflightArgs, String> {
    let mut args = PreflightArgs::default();
    let mut plan = None;
    let mut changed_node = None;
    let mut contract = None;
    let mut protected = None;
    let mut touched_raw = None;
    let mut repo_root = None;
    let mut index = 0usize;

    while index < rest.len() {
        let arg = rest[index].as_str();
        match arg {
            "-h" | "--help" => return Err(PREFLIGHT_USAGE.to_string()),
            "--plan" => take_flag_value(rest, &mut index, "--plan", &mut plan)?,
            "--changed-node" => {
                take_flag_value(rest, &mut index, "--changed-node", &mut changed_node)?;
            }
            "--contract" => take_flag_value(rest, &mut index, "--contract", &mut contract)?,
            "--protected" => take_flag_value(rest, &mut index, "--protected", &mut protected)?,
            "--touched" => take_flag_value(rest, &mut index, "--touched", &mut touched_raw)?,
            "--repo-root" => take_flag_value(rest, &mut index, "--repo-root", &mut repo_root)?,
            _ => return Err(format!("unexpected argument {arg:?}\n{PREFLIGHT_USAGE}")),
        }
    }

    if changed_node.is_some() && plan.is_none() {
        return Err(format!("--changed-node requires --plan\n{PREFLIGHT_USAGE}"));
    }
    args.plan = plan;
    args.changed_node = changed_node;
    args.contract = contract.map(PathBuf::from);
    args.protected = protected.map(PathBuf::from);
    if let Some(raw) = touched_raw {
        args.touched = parse_touched_list(&raw)?;
    }
    args.repo_root = repo_root.map(PathBuf::from);
    if args.plan.is_none()
        && args.contract.is_none()
        && args.protected.is_none()
        && args.touched.is_empty()
    {
        return Err(PREFLIGHT_USAGE.to_string());
    }
    Ok(args)
}

fn read_source(source: &str, cap: usize, what: &str) -> Result<Vec<u8>, String> {
    if source == "-" {
        read_capped(std::io::stdin().lock(), cap, what)
    } else {
        let file = File::open(source).map_err(|error| format!("read {source}: {error}"))?;
        read_capped(file, cap, what)
    }
}

fn evaluate_dag(
    source: &str,
    changed_node: Option<&str>,
    violations: &mut Vec<PreflightViolation>,
) -> Result<(Option<DagPreflightSummary>, Option<DagImpactSummary>), String> {
    let bytes = read_source(source, MAX_DAG_BYTES, "a dag plan")?;
    let plan: DagPlan = serde_json::from_slice(&bytes)
        .map_err(|error| format!("dag plan JSON refused: {error}"))?;
    let schedule = match plan_waves(&plan) {
        Ok(schedule) => schedule,
        Err(err) => {
            violations.push(PreflightViolation {
                check: "dag",
                code: err.wire_code().to_owned(),
                path: None,
                message: err.to_string(),
            });
            return Ok((None, None));
        }
    };
    let critical = analyze_critical_path(&plan).map_err(|err| err.to_string())?;
    let leases = audit_leases(&plan).map_err(|err| err.to_string())?;
    let summary = DagPreflightSummary {
        plan_id: schedule.plan_id,
        node_count: schedule.node_count,
        wave_count: schedule.wave_count,
        max_wave_width: schedule.max_wave_width,
        critical_path_len: schedule.critical_path_len,
        critical_path: critical.bottleneck_path,
        lease_conflict_count: leases.conflicting_pairs.len(),
    };
    let impact = match changed_node {
        Some(node) => match impacted_nodes(&plan, node) {
            Ok(sliced) => {
                let mut impacted = vec![sliced.origin.clone()];
                impacted.extend(sliced.downstream);
                Some(DagImpactSummary {
                    origin: sliced.origin,
                    impacted,
                    unchanged: sliced.unaffected,
                })
            }
            Err(err) => {
                violations.push(PreflightViolation {
                    check: "dag_impact",
                    code: err.wire_code().to_owned(),
                    path: None,
                    message: err.to_string(),
                });
                None
            }
        },
        None => None,
    };
    Ok((Some(summary), impact))
}

struct LoadedContractContext {
    contract: Option<ContractInput>,
    protected_lists: Vec<ProtectedList>,
    loaded_digests: BTreeSet<Sha256>,
}

fn load_contract_and_protected(
    contract_path: Option<&Path>,
    protected_path: Option<&Path>,
) -> Result<LoadedContractContext, String> {
    let contract = match contract_path {
        Some(path) => Some(ContractInput::read(path)?),
        None => None,
    };
    let mut lists = Vec::new();
    let mut loaded_digests = BTreeSet::new();
    if let Some(path) = protected_path {
        let file = File::open(path).map_err(|error| format!("read {}: {error}", path.display()))?;
        let bytes = read_capped(file, RECORD_CAP, "a protected list")
            .map_err(|error| format!("{}: {error}", path.display()))?;
        loaded_digests.insert(Sha256::of(&bytes));
        lists.push(ProtectedList::parse(&bytes)?);
    }
    if let (Some(c_path), Some(c)) = (contract_path, contract.as_ref()) {
        let dir = c_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Some(protected_bytes) = c.protected_bytes(dir)? {
            loaded_digests.insert(protected_bytes.digest);
            lists.push(ProtectedList::parse(&protected_bytes.bytes)?);
        }
    }
    Ok(LoadedContractContext {
        contract,
        protected_lists: lists,
        loaded_digests,
    })
}

fn check_required_protected_lists(
    contract: Option<&ContractInput>,
    loaded_digests: &BTreeSet<Sha256>,
    violations: &mut Vec<PreflightViolation>,
) {
    let Some(contract) = contract else {
        return;
    };
    for invariant in &contract.invariants {
        if let Invariant::ProtectedPathsUntouched { list } = invariant
            && !loaded_digests.contains(list)
        {
            violations.push(PreflightViolation {
                check: "protected_paths_untouched",
                code: "missing_protected_list".to_owned(),
                path: None,
                message: format!(
                    "contract declares protected_paths_untouched ({list}) but matching protected list bytes were not supplied"
                ),
            });
        }
    }
}

fn check_scope_and_protected(
    touched: &[RepoPath],
    contract: Option<&ContractInput>,
    protected_lists: &[ProtectedList],
    violations: &mut Vec<PreflightViolation>,
) {
    if let Some(contract) = contract {
        let enforce_leases = !contract.leases.is_empty()
            || contract.invariants.contains(&Invariant::LeasesRespected {});
        if enforce_leases {
            for path in touched {
                if path.as_str() == spawn_core::coord::handoff::HANDOFF_PATH {
                    continue;
                }
                if !contract.leases.iter().any(|lease| lease.path.covers(path)) {
                    violations.push(PreflightViolation {
                        check: "leases_respected",
                        code: "touched_outside_scope".to_owned(),
                        path: Some(path.as_str().to_owned()),
                        message: format!("touched {} outside contract leases", path.as_str()),
                    });
                }
            }
        }
    }
    for path in touched {
        if path.as_str() == spawn_core::coord::handoff::HANDOFF_PATH {
            continue;
        }
        if protected_lists
            .iter()
            .any(|protected| protected.protects(path.as_str()))
        {
            violations.push(PreflightViolation {
                check: "protected_paths_untouched",
                code: "protected_path_touched".to_owned(),
                path: Some(path.as_str().to_owned()),
                message: format!("touched protected path {}", path.as_str()),
            });
        }
    }
}

fn scan_touched_sources(
    repo_root: &Path,
    touched: &[RepoPath],
    violations: &mut Vec<PreflightViolation>,
) -> Vec<InventoryEntry> {
    let mut inventory = Vec::new();
    let limit = u64::try_from(MAX_SOURCE_BYTES).unwrap_or(u64::MAX);
    for path in touched {
        let tree_path = TreePath::from(path.as_str());
        match read_regular(repo_root, &tree_path, limit) {
            Ok(None) => {}
            Ok(Some((bytes, meta, more))) => {
                inventory.push(InventoryEntry {
                    path: path.as_str().to_owned(),
                    tracked: true,
                    size_bytes: meta.len(),
                    sha256: None,
                });
                if is_documentation_path(path) || is_pure_binary_asset(path) {
                    continue;
                }
                if more {
                    violations.push(PreflightViolation {
                        check: "adr_013",
                        code: "source_too_large".to_owned(),
                        path: Some(path.as_str().to_owned()),
                        message: format!(
                            "production source {} exceeds {MAX_SOURCE_BYTES} bytes",
                            path.as_str()
                        ),
                    });
                    continue;
                }
                if let Ok(text) = std::str::from_utf8(&bytes)
                    && let Some(variable) = find_test_env_in_production(path, text)
                {
                    violations.push(PreflightViolation {
                        check: "adr_013",
                        code: "test_env_in_production".to_owned(),
                        path: Some(path.as_str().to_owned()),
                        message: format!(
                            "production source {} references test env {variable} (ADR-013)",
                            path.as_str()
                        ),
                    });
                }
            }
            Err(error) => {
                violations.push(PreflightViolation {
                    check: "source_read",
                    code: "unsafe_or_unreadable_path".to_owned(),
                    path: Some(path.as_str().to_owned()),
                    message: error.to_string(),
                });
            }
        }
    }
    inventory
}

fn check_registry_coverage(
    repo_root: &Path,
    contract: Option<&ContractInput>,
    inventory: &[InventoryEntry],
    violations: &mut Vec<PreflightViolation>,
) -> Result<(), String> {
    let Some(contract) = contract else {
        return Ok(());
    };
    if !contract
        .invariants
        .contains(&Invariant::RegistryCoversFiles {})
    {
        return Ok(());
    }
    let reg_limit = u64::try_from(MAX_REGISTRY_BYTES).unwrap_or(u64::MAX);
    let Some((bytes, _, more)) = read_regular(
        repo_root,
        &TreePath::from("docs/feature-map/registry.json"),
        reg_limit,
    )
    .map_err(|error| format!("read docs/feature-map/registry.json: {error}"))?
    else {
        violations.push(PreflightViolation {
            check: "registry_covers_files",
            code: "missing_feature_registry".to_owned(),
            path: Some("docs/feature-map/registry.json".to_owned()),
            message:
                "contract declares registry_covers_files but docs/feature-map/registry.json is missing"
                    .to_owned(),
        });
        return Ok(());
    };
    if more {
        return Err(format!(
            "docs/feature-map/registry.json exceeds {MAX_REGISTRY_BYTES} bytes"
        ));
    }
    let registry: FeatureRegistry = serde_json::from_slice(&bytes)
        .map_err(|error| format!("parse docs/feature-map/registry.json: {error}"))?;
    if inventory.is_empty() {
        return Ok(());
    }
    let report = scan_coverage(&registry, inventory, 0);
    for finding in report.unassociated_files {
        violations.push(PreflightViolation {
            check: "registry_covers_files",
            code: "unregistered_file".to_owned(),
            path: Some(finding.path),
            message: finding.reason,
        });
    }
    Ok(())
}

/// Execute `spawn context preflight ...`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let args = parse_args(rest)?;
    let started = Instant::now();
    let repo_root = args.repo_root.as_deref().unwrap_or_else(|| Path::new("."));
    let mut violations = Vec::new();

    let (dag, dag_impact) = match args.plan.as_deref() {
        Some(source) => evaluate_dag(source, args.changed_node.as_deref(), &mut violations)?,
        None => (None, None),
    };
    let LoadedContractContext {
        contract,
        protected_lists,
        loaded_digests,
    } = load_contract_and_protected(args.contract.as_deref(), args.protected.as_deref())?;
    check_required_protected_lists(contract.as_ref(), &loaded_digests, &mut violations);

    let workspace_impact = if args.touched.is_empty() {
        None
    } else {
        check_scope_and_protected(
            &args.touched,
            contract.as_ref(),
            &protected_lists,
            &mut violations,
        );
        let inventory = scan_touched_sources(repo_root, &args.touched, &mut violations);
        check_registry_coverage(repo_root, contract.as_ref(), &inventory, &mut violations)?;
        if repo_root.join("Cargo.toml").is_file() {
            compute_workspace_impact(repo_root, &args.touched).ok()
        } else {
            None
        }
    };

    let elapsed = started.elapsed();
    let response = PreflightResponse {
        ok: violations.is_empty(),
        elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        elapsed_us: u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
        dag,
        dag_impact,
        workspace_impact,
        violations,
    };
    let code = i32::from(!response.ok);
    println!(
        "{}",
        serde_json::to_string_pretty(&response).unwrap_or_default()
    );
    Ok(code)
}

#[cfg(test)]
mod tests {
    use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath, Text};

    use super::*;

    #[test]
    fn check_scope_and_protected_ignores_handoff_packet() {
        let contract = ContractInput {
            goal: Text::new("update api doc").expect("goal"),
            source: None,
            base: None,
            non_goals: Vec::new(),
            leases: BTreeSet::from([FileLockLease {
                path: LeasePath::File(RepoPath::new("docs/api.md").expect("lease")),
                mode: LeaseMode::Exclusive,
            }]),
            invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
            protected: None,
            acceptance: Vec::new(),
            split_from: None,
        };
        let protected = ProtectedList::parse(b".spawn/\nsecret.txt\n").expect("protected list");
        let handoff =
            RepoPath::new(spawn_core::coord::handoff::HANDOFF_PATH).expect("handoff path");
        let allowed = RepoPath::new("docs/api.md").expect("allowed path");

        let mut violations = Vec::new();
        check_scope_and_protected(
            &[handoff.clone(), allowed],
            Some(&contract),
            std::slice::from_ref(&protected),
            &mut violations,
        );
        assert!(
            violations.is_empty(),
            "handoff must not trigger scope or protected violations: {violations:?}"
        );

        let outside = RepoPath::new("src/outside.rs").expect("outside path");
        let secret = RepoPath::new("secret.txt").expect("secret path");
        let mut violations = Vec::new();
        check_scope_and_protected(
            &[handoff, outside, secret],
            Some(&contract),
            &[protected],
            &mut violations,
        );
        assert!(
            !violations
                .iter()
                .any(|v| v.path.as_deref() == Some(spawn_core::coord::handoff::HANDOFF_PATH)),
            "handoff must never appear in preflight violations: {violations:?}"
        );
        assert!(
            violations.iter().any(|v| v.code == "touched_outside_scope"
                && v.path.as_deref() == Some("src/outside.rs")),
            "real out-of-scope file must still fail: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|v| v.code == "protected_path_touched"
                    && v.path.as_deref() == Some("secret.txt")),
            "real protected file must still fail: {violations:?}"
        );
    }
}
