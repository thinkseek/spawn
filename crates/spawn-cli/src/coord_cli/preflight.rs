//! Offline sub-50ms coordination preflight (zero DB, Cargo, or env reads).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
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
use super::{MAX_REGISTRY_BYTES, print_json};
use crate::coord_store::dag::{WorkspaceImpact, compute_workspace_impact};

pub(crate) const PREFLIGHT_USAGE: &str = "usage: spawn context preflight [--contract <file>] [--protected <file>] [--touched <p1,p2,...>] [--repo-root <dir>] [--git-base <ref>] [--intent <file|->]
      (offline coordination, intent, and crate-impact preflight with zero DB, Cargo, or env reads;
       with --repo-root and no --touched it auto-discovers changed/untracked paths via git
       and checks docs/feature-map/registry.json coverage; emits
       {ok, stage_progress, elapsed_ms, elapsed_us, workspace_impact, violations}
       and exits 0 when clear or 1 on violations)";

const MAX_SOURCE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Default)]
pub(super) struct PreflightArgs {
    contract: Option<PathBuf>,
    protected: Option<PathBuf>,
    touched: Vec<RepoPath>,
    repo_root: Option<PathBuf>,
    git_base: Option<String>,
    intent: Option<String>,
}

impl PreflightArgs {
    fn is_offline_spec_only(&self) -> bool {
        self.intent.is_some()
            && self.touched.is_empty()
            && self.contract.is_none()
            && self.protected.is_none()
            && self.repo_root.is_none()
            && self.git_base.is_none()
    }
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

pub(super) fn parse_args(rest: &[String]) -> Result<PreflightArgs, String> {
    let (mut contract, mut protected, mut touched_raw, mut repo_root, mut git_base, mut intent) =
        (None, None, None, None, None, None);
    let mut index = 0;
    while index < rest.len() {
        let arg = rest[index].as_str();
        let slot = match arg {
            "-h" | "--help" => return Err(PREFLIGHT_USAGE.to_string()),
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
    if matches!(git_base.as_deref(), Some(base) if base.starts_with('-')) {
        return Err(format!(
            "--git-base must not start with '-'\n{PREFLIGHT_USAGE}"
        ));
    }
    let args = PreflightArgs {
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
    if args.contract.is_none()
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

type LoadedInputs = (Option<ContractInput>, Vec<ProtectedList>, BTreeSet<Sha256>);

fn load_contract_and_protected(
    contract_path: Option<&Path>,
    protected_path: Option<&Path>,
) -> Result<LoadedInputs, String> {
    let contract = contract_path.map(ContractInput::read).transpose()?;
    let (mut lists, mut loaded_digests) = (Vec::new(), BTreeSet::new());
    if let Some(path) = protected_path {
        let bytes = super::read_regular_file_capped(path, RECORD_CAP, "a protected list")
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

/// Run a git command in `root`, returning bounded stdout or a concise error.
fn git_capture(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    super::git_capture_bounded(Some(root), args, MAX_REGISTRY_BYTES)
}

/// Parse `git status --porcelain -z` into present, non-deleted repo paths.
/// Rename/copy records carry a second NUL-terminated original path, which is
/// consumed and discarded because coverage targets the new path.
pub(super) fn parse_porcelain_z(bytes: &[u8]) -> Result<Vec<String>, String> {
    let tokens: Vec<&[u8]> = bytes.split(|b| *b == 0).filter(|t| !t.is_empty()).collect();
    let mut paths = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];
        if token.len() < 4 || token[2] != b' ' {
            return Err("git status returned a malformed porcelain entry".to_string());
        }
        let (x, y) = (token[0], token[1]);
        let renamed = matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C');
        let deleted = x == b'D' || y == b'D';
        let path = std::str::from_utf8(&token[3..])
            .map_err(|_| "git status returned a path that is not UTF-8".to_string())?;
        if !deleted {
            paths.push(path.to_owned());
        }
        if renamed {
            i += 1; // skip the original (source) path token
            let origin = tokens
                .get(i)
                .ok_or("git status rename entry is missing its source")?;
            std::str::from_utf8(origin)
                .map_err(|_| "git status returned a non-UTF-8 rename path".to_string())?;
        }
        i += 1;
    }
    Ok(paths)
}

/// Auto-discover changed/untracked paths: working-tree status plus, when
/// `git_base` is supplied, the committed `base...HEAD` diff. Deleted paths
/// are filtered out by the diff-filter and the status parser.
pub(super) fn discover_changed_paths(
    root: &Path,
    git_base: Option<&str>,
) -> Result<Vec<RepoPath>, String> {
    let status = git_capture(
        root,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
    )?;
    let mut raw = parse_porcelain_z(&status)?;
    if let Some(base) = git_base {
        if base.starts_with('-') {
            return Err(format!("git base {base:?} must not start with '-'"));
        }
        let spec = format!("{base}...HEAD");
        let args = [
            "diff",
            "--no-ext-diff",
            "--name-only",
            "-z",
            "--diff-filter=ACMR",
            "--end-of-options",
            &spec,
        ];
        let diff = git_capture(root, &args)?;
        for path in diff.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            raw.push(
                std::str::from_utf8(path)
                    .map_err(|_| "git diff returned a path that is not UTF-8".to_string())?
                    .to_owned(),
            );
        }
    }
    let mut seen = BTreeSet::new();
    let mut paths = Vec::new();
    for candidate in raw {
        let path = RepoPath::new(&candidate)
            .map_err(|error| format!("changed path {candidate:?}: {error}"))?;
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
            parse_porcelain_z(raw).expect("parse"),
            vec!["src/a.rs", "src/new.rs", "src/renamed.rs"]
        );
    }

    #[test]
    #[rustfmt::skip]
    fn preflight_git_ignores_repo_fsmonitor_hook() {
        let sc = crate::test_scratch::TestScratch::new("preflight", "fsmonitor");
        let (repo, marker, hook) = (sc.path().join("repo"), sc.path().join("hook-ran"), sc.path().join("fsmonitor.sh"));
        std::fs::create_dir_all(&repo).unwrap();
        let repo_s = repo.to_str().unwrap();
        crate::sources::test_git(&["init", "-q", repo_s]).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\nprintf '1\\n0\\n\\0'\n", marker.display())).unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        crate::sources::test_git(&["-C", repo_s, "config", "core.fsmonitor", hook.to_str().unwrap()]).unwrap();
        std::fs::write(repo.join("new.txt"), b"new").unwrap();
        let _ = crate::sources::controller_git().arg("-C").arg(&repo).arg("status").output();
        assert!(marker.exists(), "plain status must trigger the hook");
        std::fs::remove_file(&marker).unwrap();
        assert_eq!(command(&["--repo-root".to_string(), repo_s.to_string()]), Ok(0));
        assert!(!marker.exists(), "preflight must not run repo-local fsmonitor");
    }
}
