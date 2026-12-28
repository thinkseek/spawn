//! Offline sub-50ms coordination preflight (zero DB, Cargo, or env reads).

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use spawn_core::coord::dag::{
    DagPlan, analyze_critical_path, audit_leases, impacted_nodes, plan_waves,
};
use spawn_core::coord::{
    IntentReceipt, Invariant, ProtectedList, RECORD_CAP, RepoPath, Sha256,
    find_test_env_in_production, is_documentation_path, is_pure_binary_asset, verify_intent_chain,
};
use spawn_core::feature_coverage::{FeatureRegistry, InventoryEntry, scan_coverage};
use spawn_core::stage_progress::{GateStage, GateStageProgress};
use spawn_host::agent_files::read_regular;
use spawn_host::tree_path::TreePath;

use super::intent_cmd::{contract_intent_violations, read_intent_chain, violation_parts};
use super::revision::ContractInput;
use super::{print_json, read_capped, read_source_capped};
use crate::coord_store::dag::{WorkspaceImpact, compute_workspace_impact};

pub(crate) const PREFLIGHT_USAGE: &str = "usage: spawn context preflight [--plan <file|->] [--changed-node <id>] [--contract <file>] [--protected <file>] [--touched <p1,p2,...>] [--repo-root <dir>] [--git-base <ref>] [--intent <file|->]
      (offline coordination, intent, and crate-impact preflight with zero DB, Cargo, or env reads;
       with --repo-root and no --touched it auto-discovers changed/untracked paths via git
       and checks docs/feature-map/registry.json coverage; emits
       {ok, stage_progress, elapsed_ms, elapsed_us, dag, dag_impact, workspace_impact, violations}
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
    git_base: Option<String>,
    intent: Option<String>,
}

impl PreflightArgs {
    fn is_offline_spec_only(&self) -> bool {
        (self.plan.is_some() || self.intent.is_some())
            && self.touched.is_empty()
            && self.contract.is_none()
            && self.protected.is_none()
            && self.repo_root.is_none()
            && self.git_base.is_none()
    }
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

impl PreflightViolation {
    fn new(
        check: &'static str,
        code: impl Into<String>,
        path: Option<&str>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            check,
            code: code.into(),
            path: path.map(str::to_owned),
            message: message.into(),
        }
    }
}

#[derive(Debug, Serialize)]
struct PreflightResponse {
    ok: bool,
    stage_progress: GateStageProgress,
    elapsed_ms: u64,
    elapsed_us: u64,
    dag: Option<DagPreflightSummary>,
    dag_impact: Option<DagImpactSummary>,
    workspace_impact: Option<WorkspaceImpact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    intent: Option<IntentReceipt>,
    violations: Vec<PreflightViolation>,
}

fn parse_touched_list(raw: &str) -> Result<Vec<RepoPath>, String> {
    if raw.trim().is_empty() {
        return Err(format!(
            "--touched must name at least one path\n{PREFLIGHT_USAGE}"
        ));
    }
    let (mut seen, mut paths) = (BTreeSet::new(), Vec::new());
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
    let (
        mut plan,
        mut changed_node,
        mut contract,
        mut protected,
        mut touched_raw,
        mut repo_root,
        mut git_base,
        mut intent,
    ) = (None, None, None, None, None, None, None, None);
    let mut index = 0;
    while index < rest.len() {
        let arg = rest[index].as_str();
        let slot = match arg {
            "-h" | "--help" => return Err(PREFLIGHT_USAGE.to_string()),
            "--plan" => &mut plan,
            "--changed-node" => &mut changed_node,
            "--contract" => &mut contract,
            "--protected" => &mut protected,
            "--touched" => &mut touched_raw,
            "--repo-root" => &mut repo_root,
            "--git-base" => &mut git_base,
            "--intent" => &mut intent,
            _ => return Err(format!("unexpected argument {arg:?}\n{PREFLIGHT_USAGE}")),
        };
        if slot.is_some() {
            return Err(format!("duplicate {arg} flag\n{PREFLIGHT_USAGE}"));
        }
        let val = rest
            .get(index + 1)
            .ok_or_else(|| format!("missing value for {arg}\n{PREFLIGHT_USAGE}"))?;
        *slot = Some(val.clone());
        index += 2;
    }
    if changed_node.is_some() && plan.is_none() {
        return Err(format!("--changed-node requires --plan\n{PREFLIGHT_USAGE}"));
    }
    if plan.as_deref() == Some("-") && intent.as_deref() == Some("-") {
        return Err(format!(
            "cannot read both --plan and --intent from stdin\n{PREFLIGHT_USAGE}"
        ));
    }
    let args = PreflightArgs {
        plan,
        changed_node,
        contract: contract.map(PathBuf::from),
        protected: protected.map(PathBuf::from),
        touched: touched_raw
            .as_deref()
            .map(parse_touched_list)
            .transpose()?
            .unwrap_or_default(),
        repo_root: repo_root.map(PathBuf::from),
        git_base,
        intent,
    };
    if args.plan.is_none()
        && args.contract.is_none()
        && args.protected.is_none()
        && args.touched.is_empty()
        && args.repo_root.is_none()
        && args.git_base.is_none()
        && args.intent.is_none()
    {
        return Err(PREFLIGHT_USAGE.to_string());
    }
    Ok(args)
}

fn evaluate_dag(
    source: &str,
    changed_node: Option<&str>,
    violations: &mut Vec<PreflightViolation>,
) -> Result<(Option<DagPreflightSummary>, Option<DagImpactSummary>), String> {
    let bytes = read_source_capped(source, MAX_DAG_BYTES, "a dag plan")?;
    let plan: DagPlan = serde_json::from_slice(&bytes)
        .map_err(|error| format!("dag plan JSON refused: {error}"))?;
    let schedule = match plan_waves(&plan) {
        Ok(s) => s,
        Err(err) => {
            violations.push(PreflightViolation::new(
                "dag",
                err.wire_code(),
                None,
                err.to_string(),
            ));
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
    let impact = changed_node.and_then(|node| match impacted_nodes(&plan, node) {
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
            violations.push(PreflightViolation::new(
                "dag_impact",
                err.wire_code(),
                None,
                err.to_string(),
            ));
            None
        }
    });
    Ok((Some(summary), impact))
}

type LoadedInputs = (Option<ContractInput>, Vec<ProtectedList>, BTreeSet<Sha256>);

fn load_contract_and_protected(
    contract_path: Option<&Path>,
    protected_path: Option<&Path>,
) -> Result<LoadedInputs, String> {
    let contract = contract_path.map(ContractInput::read).transpose()?;
    let (mut lists, mut loaded_digests) = (Vec::new(), BTreeSet::new());
    if let Some(path) = protected_path {
        let file = File::open(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let bytes = read_capped(file, RECORD_CAP, "a protected list")
            .map_err(|e| format!("{}: {e}", path.display()))?;
        loaded_digests.insert(Sha256::of(&bytes));
        lists.push(ProtectedList::parse(&bytes)?);
    }
    if let (Some(c_path), Some(c)) = (contract_path, contract.as_ref()) {
        let dir = c_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Some(pb) = c.protected_bytes(dir)? {
            loaded_digests.insert(pb.digest);
            lists.push(ProtectedList::parse(&pb.bytes)?);
        }
    }
    Ok((contract, lists, loaded_digests))
}

fn check_scope_and_protected(
    touched: &[RepoPath],
    contract: Option<&ContractInput>,
    protected_lists: &[ProtectedList],
    violations: &mut Vec<PreflightViolation>,
) {
    let enforce_leases = contract.is_some_and(|c| {
        !c.leases.is_empty() || c.invariants.contains(&Invariant::LeasesRespected {})
    });
    for path in touched {
        if path.as_str() == spawn_core::coord::handoff::HANDOFF_PATH {
            continue;
        }
        if enforce_leases
            && let Some(c) = contract
            && !c.leases.iter().any(|l| l.path.covers(path))
        {
            violations.push(PreflightViolation::new(
                "leases_respected",
                "touched_outside_scope",
                Some(path.as_str()),
                format!("touched {} outside contract leases", path.as_str()),
            ));
        }
        if protected_lists.iter().any(|p| p.protects(path.as_str())) {
            violations.push(PreflightViolation::new(
                "protected_paths_untouched",
                "protected_path_touched",
                Some(path.as_str()),
                format!("touched protected path {}", path.as_str()),
            ));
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
        match read_regular(repo_root, &TreePath::from(path.as_str()), limit) {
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
                    violations.push(PreflightViolation::new(
                        "adr_013",
                        "source_too_large",
                        Some(path.as_str()),
                        format!(
                            "production source {} exceeds {MAX_SOURCE_BYTES} bytes",
                            path.as_str()
                        ),
                    ));
                } else if let Ok(text) = std::str::from_utf8(&bytes)
                    && let Some(var) = find_test_env_in_production(path, text)
                {
                    violations.push(PreflightViolation::new(
                        "adr_013",
                        "test_env_in_production",
                        Some(path.as_str()),
                        format!(
                            "production source {} references test env {var} (ADR-013)",
                            path.as_str()
                        ),
                    ));
                }
            }
            Err(error) => violations.push(PreflightViolation::new(
                "source_read",
                "unsafe_or_unreadable_path",
                Some(path.as_str()),
                error.to_string(),
            )),
        }
    }
    inventory
}

/// Path-only inventory for auto-discovered changes: registry association needs
/// no file contents, and avoiding the ADR content lexer keeps the 1-command L1
/// under its sub-50 ms budget.
fn inventory_from_paths(repo_root: &Path, paths: &[RepoPath]) -> Vec<InventoryEntry> {
    paths
        .iter()
        .map(|path| InventoryEntry {
            path: path.as_str().to_owned(),
            tracked: true,
            size_bytes: std::fs::metadata(repo_root.join(path.as_str())).map_or(0, |m| m.len()),
            sha256: None,
        })
        .collect()
}

fn check_registry_coverage(
    repo_root: &Path,
    contract: Option<&ContractInput>,
    inventory: &[InventoryEntry],
    violations: &mut Vec<PreflightViolation>,
    auto: bool,
) -> Result<(), String> {
    let declared =
        contract.is_some_and(|c| c.invariants.contains(&Invariant::RegistryCoversFiles {}));
    if !declared && !auto {
        return Ok(());
    }
    let rel = "docs/feature-map/registry.json";
    let reg_limit = u64::try_from(MAX_REGISTRY_BYTES).unwrap_or(u64::MAX);
    let Some((bytes, _, more)) = read_regular(repo_root, &TreePath::from(rel), reg_limit)
        .map_err(|e| format!("read {rel}: {e}"))?
    else {
        // Automatic mode only enforces when the registry is present; an
        // explicit contract invariant still turns a missing file into a violation.
        if declared {
            violations.push(PreflightViolation::new(
                "registry_covers_files",
                "missing_feature_registry",
                Some(rel),
                "contract declares registry_covers_files but docs/feature-map/registry.json is missing",
            ));
        }
        return Ok(());
    };
    if more {
        return Err(format!("{rel} exceeds {MAX_REGISTRY_BYTES} bytes"));
    }
    let registry: FeatureRegistry =
        serde_json::from_slice(&bytes).map_err(|e| format!("parse {rel}: {e}"))?;
    if auto {
        // Fast changed-path membership: canonical git paths and registry paths
        // are already normalized, so a set lookup plus boundary exclusions is
        // equivalent to the full scan for this small inventory.
        let registered: BTreeSet<&str> = registry
            .features
            .iter()
            .flat_map(|f| f.files.iter().map(String::as_str))
            .collect();
        for entry in inventory {
            let excluded =
                spawn_core::feature_coverage::match_exclusion(&registry.boundary, &entry.path)
                    .is_some();
            if !registered.contains(entry.path.as_str()) && !excluded {
                violations.push(PreflightViolation::new(
                    "registry_covers_files",
                    "unregistered_file",
                    Some(&entry.path),
                    "changed file has no feature association in the registry",
                ));
            }
        }
        return Ok(());
    }
    if !inventory.is_empty() {
        for finding in scan_coverage(&registry, inventory, 0).unassociated_files {
            violations.push(PreflightViolation::new(
                "registry_covers_files",
                "unregistered_file",
                Some(&finding.path),
                finding.reason,
            ));
        }
    }
    Ok(())
}

/// Run a git command in `root`, returning its stdout or a concise error.
fn git_capture(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let rendered = args.join(" ");
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|e| format!("git {rendered}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {rendered}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

/// Parse `git status --porcelain -z` into present, non-deleted repo paths.
/// Rename/copy records carry a second NUL-terminated original path, which is
/// consumed and discarded because coverage targets the new path.
fn parse_porcelain_z(bytes: &[u8]) -> Vec<String> {
    let tokens: Vec<&[u8]> = bytes.split(|b| *b == 0).filter(|t| !t.is_empty()).collect();
    let mut paths = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];
        if token.len() >= 4 {
            let (x, y) = (token[0], token[1]);
            let renamed = matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C');
            let deleted = x == b'D' || y == b'D';
            if !deleted && let Ok(path) = std::str::from_utf8(&token[3..]) {
                paths.push(path.to_owned());
            }
            if renamed {
                i += 1; // skip the original (source) path token
            }
        }
        i += 1;
    }
    paths
}

/// Auto-discover changed/untracked paths: working-tree status plus, when
/// `git_base` is supplied, the committed `base...HEAD` diff. Deleted paths
/// are filtered out by the diff-filter and the status parser.
fn discover_changed_paths(root: &Path, git_base: Option<&str>) -> Result<Vec<RepoPath>, String> {
    let status = git_capture(
        root,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
    )?;
    let mut raw = parse_porcelain_z(&status);
    if let Some(base) = git_base {
        let spec = format!("{base}...HEAD");
        let diff = git_capture(
            root,
            &["diff", "--name-only", "-z", "--diff-filter=ACMR", &spec],
        )?;
        raw.extend(
            diff.split(|b| *b == 0)
                .filter(|p| !p.is_empty())
                .filter_map(|p| std::str::from_utf8(p).ok().map(str::to_owned)),
        );
    }
    let mut seen = BTreeSet::new();
    let mut paths = Vec::new();
    for candidate in raw {
        let Ok(path) = RepoPath::new(&candidate) else {
            continue;
        };
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn evaluate_intent(
    source: &str,
    violations: &mut Vec<PreflightViolation>,
) -> Result<Option<IntentReceipt>, String> {
    match verify_intent_chain(&read_intent_chain(source)?, true) {
        Ok(receipt) => Ok(Some(receipt)),
        Err(ivs) => {
            for v in &ivs {
                let (code, node, msg) = violation_parts(v);
                violations.push(PreflightViolation::new(
                    "intent",
                    code,
                    node.as_deref(),
                    msg,
                ));
            }
            Ok(None)
        }
    }
}

fn check_contract_invariants(
    contract: &ContractInput,
    loaded_digests: &BTreeSet<Sha256>,
    violations: &mut Vec<PreflightViolation>,
) {
    if let Some(spec) = &contract.intent {
        for (code, node, msg) in contract_intent_violations(spec, &contract.acceptance) {
            violations.push(PreflightViolation::new(
                "contract_intent",
                code,
                node.as_deref(),
                msg,
            ));
        }
    }
    for inv in &contract.invariants {
        if let Invariant::ProtectedPathsUntouched { list } = inv
            && !loaded_digests.contains(list)
        {
            violations.push(PreflightViolation::new(
                "protected_paths_untouched",
                "missing_protected_list",
                None,
                format!(
                    "contract declares protected_paths_untouched ({list}) but matching protected list bytes were not supplied"
                ),
            ));
        }
    }
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let args = parse_args(rest)?;
    let started = Instant::now();
    let repo_root = args.repo_root.as_deref().unwrap_or_else(|| Path::new("."));
    let mut violations = Vec::new();
    let (dag, dag_impact) = match args.plan.as_deref() {
        Some(source) => evaluate_dag(source, args.changed_node.as_deref(), &mut violations)?,
        None => (None, None),
    };
    let intent_receipt = match args.intent.as_deref() {
        Some(source) => evaluate_intent(source, &mut violations)?,
        None => None,
    };
    let (contract, protected_lists, loaded_digests) =
        load_contract_and_protected(args.contract.as_deref(), args.protected.as_deref())?;
    if let Some(c) = &contract {
        check_contract_invariants(c, &loaded_digests, &mut violations);
    }
    let workspace_impact = if args.is_offline_spec_only() {
        None
    } else if args.touched.is_empty() {
        let discovered = discover_changed_paths(repo_root, args.git_base.as_deref())?;
        if discovered.is_empty() {
            None
        } else {
            check_scope_and_protected(
                &discovered,
                contract.as_ref(),
                &protected_lists,
                &mut violations,
            );
            let inventory = inventory_from_paths(repo_root, &discovered);
            check_registry_coverage(
                repo_root,
                contract.as_ref(),
                &inventory,
                &mut violations,
                true,
            )?;
            repo_root
                .join("Cargo.toml")
                .is_file()
                .then(|| compute_workspace_impact(repo_root, &discovered).ok())
                .flatten()
        }
    } else {
        check_scope_and_protected(
            &args.touched,
            contract.as_ref(),
            &protected_lists,
            &mut violations,
        );
        let inventory = scan_touched_sources(repo_root, &args.touched, &mut violations);
        check_registry_coverage(
            repo_root,
            contract.as_ref(),
            &inventory,
            &mut violations,
            false,
        )?;
        repo_root
            .join("Cargo.toml")
            .is_file()
            .then(|| compute_workspace_impact(repo_root, &args.touched).ok())
            .flatten()
    };
    let elapsed = started.elapsed();
    let stage_progress = if violations.is_empty() {
        GateStageProgress::accepted()
    } else {
        GateStageProgress {
            reached: GateStage::ContractHygiene {},
            failed_checks: violations.len(),
        }
    };
    let response = PreflightResponse {
        ok: violations.is_empty(),
        stage_progress,
        elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        elapsed_us: u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
        dag,
        dag_impact,
        workspace_impact,
        intent: intent_receipt,
        violations,
    };
    let code = i32::from(!response.ok);
    print_json(&response);
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath, Text};

    #[test]
    fn check_scope_and_protected_ignores_handoff_packet() {
        let contract = ContractInput {
            goal: Text::new("update api doc").expect("g"),
            source: None,
            base: None,
            non_goals: Vec::new(),
            leases: BTreeSet::from([FileLockLease {
                path: LeasePath::File(RepoPath::new("docs/api.md").expect("p")),
                mode: LeaseMode::Exclusive,
            }]),
            invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
            protected: None,
            acceptance: Vec::new(),
            split_from: None,
            intent: None,
        };
        let protected = ProtectedList::parse(b".spawn/\nsecret.txt\n").expect("prot");
        let handoff = RepoPath::new(spawn_core::coord::handoff::HANDOFF_PATH).expect("hp");
        let mut vs = Vec::new();
        check_scope_and_protected(
            &[handoff.clone(), RepoPath::new("docs/api.md").expect("p")],
            Some(&contract),
            std::slice::from_ref(&protected),
            &mut vs,
        );
        assert!(vs.is_empty());
        check_scope_and_protected(
            &[
                handoff,
                RepoPath::new("src/outside.rs").expect("o"),
                RepoPath::new("secret.txt").expect("s"),
            ],
            Some(&contract),
            &[protected],
            &mut vs,
        );
        assert!(
            !vs.iter()
                .any(|v| v.path.as_deref() == Some(spawn_core::coord::handoff::HANDOFF_PATH))
        );
        assert!(
            vs.iter().any(|v| v.code == "touched_outside_scope"
                && v.path.as_deref() == Some("src/outside.rs"))
        );
        assert!(
            vs.iter()
                .any(|v| v.code == "protected_path_touched"
                    && v.path.as_deref() == Some("secret.txt"))
        );
    }

    #[test]
    fn porcelain_z_parser_keeps_present_paths_and_skips_deletes_and_rename_origins() {
        let raw = b" M src/a.rs\0?? src/new.rs\0D  old/gone.rs\0R  src/renamed.rs\0src/orig.rs\0";
        assert_eq!(
            parse_porcelain_z(raw),
            vec!["src/a.rs", "src/new.rs", "src/renamed.rs"]
        );
    }
}
