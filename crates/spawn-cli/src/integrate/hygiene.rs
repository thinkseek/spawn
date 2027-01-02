//! Pre-gate contract hygiene, secret scanning, and Merkle impact analysis.

use std::collections::BTreeMap;
use std::path::Path;

use spawn_host::LocalWorkspaceStore;
use spawn_postgres::PostgresStore;

use super::{D6SnapshotLookup, Judge};
use crate::sources::{self, StrErr as _};

pub(super) struct PreGateHygieneRequest<'a> {
    pub(super) store: &'a PostgresStore,
    pub(super) repo: &'a LocalWorkspaceStore,
    pub(super) mirror: &'a Path,
    pub(super) task_id: i64,
    pub(super) main: &'a str,
    pub(super) candidate: &'a str,
}

pub(super) enum PreGateHygieneOutcome {
    Pass {
        impacted: Vec<String>,
        changed_paths: Vec<String>,
    },
    Rejected(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PreGateHygieneViolation {
    pub(super) invariant: &'static str,
    pub(super) path: Option<spawn_core::coord::RepoPath>,
    pub(super) detail: String,
}

// Pre-gate secret scan rules. Graft's exact pre-receive rule definitions are
// not stored in this repo (only `privacy_violation / github-pat` is referenced
// in `integrate/upstream.rs`). These rules cover the documented Graft classes
// (`github-pat`, `aws-access-key`, `openai-sk`, `private-key`) plus the
// provider-token shapes from `spawn-postgres::swe_redact` and
// `spawn_core::redact::elided_sk_key_len`. Prose/log rules (`stray-key-row`,
// `bearer-token`, `url-userinfo`, `credential-header`, `json-secret-key`,
// `credential-flag`, `secret-assignment`) are intentionally omitted to avoid
// false positives on source code and redaction tests.
const PRIVACY_RULE_NAMES: [&str; 9] = [
    "private-key",
    "github-pat",
    "aws-access-key",
    "openai-sk",
    "slack-token",
    "gitlab-pat",
    "google-oauth-token",
    "google-api-key",
    "jwt",
];

fn is_secret_boundary(bytes: &[u8], at: usize) -> bool {
    at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'-')
}

fn secret_run_len(bytes: &[u8], pred: impl Fn(u8) -> bool) -> usize {
    bytes.iter().take_while(|&&b| pred(b)).count()
}

fn has_pem_private_key_header(text: &str) -> bool {
    let mut at = 0;
    while let Some(rel) = text[at..].find("-----BEGIN ") {
        let after = &text[at + rel + "-----BEGIN ".len()..];
        at += rel + 1;
        let label_len = after
            .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == ' '))
            .unwrap_or(after.len());
        let name = &after[..label_len];
        if name
            .strip_suffix(" BLOCK")
            .unwrap_or(name)
            .ends_with("PRIVATE KEY")
            && after[label_len..].starts_with("-----")
        {
            return true;
        }
    }
    false
}

fn is_jwt_at(bytes: &[u8]) -> bool {
    let Some(mut rest) = bytes.strip_prefix(b"eyJ") else {
        return false;
    };
    let b64u = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    for idx in 0..3 {
        let len = secret_run_len(rest, b64u);
        if len < 10 {
            return false;
        }
        if idx < 2 {
            if rest.get(len) != Some(&b'.') {
                return false;
            }
            rest = &rest[len + 1..];
        }
    }
    true
}

fn match_secret_rule_at(bytes: &[u8], at: usize) -> Option<usize> {
    let tok = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let tail = &bytes[at..];
    let has_prefixed = |prefixes: &[&str], min_len: usize, pred: &dyn Fn(u8) -> bool| {
        prefixes.iter().any(|p| {
            tail.strip_prefix(p.as_bytes())
                .is_some_and(|rest| secret_run_len(rest, pred) >= min_len)
        })
    };
    match bytes[at] {
        b'g' if has_prefixed(
            &["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_"],
            20,
            &tok,
        ) =>
        {
            Some(1)
        }
        b'g' if has_prefixed(&["glpat-"], 20, &tok) => Some(5),
        b'A' if tail.get(..20).is_some_and(|k| {
            (k.starts_with(b"AKIA") || k.starts_with(b"ASIA"))
                && k[4..]
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && tail.get(20).is_none_or(|&n| !n.is_ascii_alphanumeric())
        }) =>
        {
            Some(2)
        }
        b'A' if has_prefixed(&["AIza"], 30, &tok) => Some(7),
        b's' if has_prefixed(&["sk-"], 16, &tok)
            || spawn_core::redact::elided_sk_key_len(tail).is_some() =>
        {
            Some(3)
        }
        b'x' if has_prefixed(
            &["xoxb-", "xoxa-", "xoxp-", "xoxr-", "xoxs-"],
            10,
            &|b: u8| b.is_ascii_alphanumeric() || b == b'-',
        ) =>
        {
            Some(4)
        }
        b'y' if has_prefixed(&["ya29."], 20, &|b: u8| tok(b) || b == b'.') => Some(6),
        b'e' if is_jwt_at(tail) => Some(8),
        _ => None,
    }
}

pub(super) fn scan_privacy_secrets(content: &str) -> Vec<&'static str> {
    let mut seen = [false; PRIVACY_RULE_NAMES.len()];
    seen[0] = has_pem_private_key_header(content);
    let bytes = content.as_bytes();
    for (at, &b) in bytes.iter().enumerate() {
        if !matches!(b, b'g' | b'A' | b's' | b'x' | b'y' | b'e') || !is_secret_boundary(bytes, at) {
            continue;
        }
        if let Some(idx) = match_secret_rule_at(bytes, at) {
            seen[idx] = true;
        }
    }
    PRIVACY_RULE_NAMES
        .iter()
        .zip(seen)
        .filter_map(|(&name, hit)| hit.then_some(name))
        .collect()
}

fn collect_privacy_violations(
    sources: &[spawn_core::coord::ProductionSource],
    out: &mut Vec<PreGateHygieneViolation>,
) {
    for src in sources {
        for rule in scan_privacy_secrets(&src.content) {
            out.push(PreGateHygieneViolation {
                invariant: "privacy",
                path: Some(src.path.clone()),
                detail: format!("{rule} in {}", src.path.as_str()),
            });
        }
    }
}

pub(super) fn evaluate_pre_gate_contract_hygiene(
    contract: &spawn_core::coord::TaskContract,
    merkle_changes: &[spawn_core::coord::MerkleFileChange],
    protected_lists: &BTreeMap<spawn_core::coord::Sha256, spawn_core::coord::ProtectedList>,
    production_sources: &[spawn_core::coord::ProductionSource],
    registry_json: Option<&[u8]>,
) -> Vec<PreGateHygieneViolation> {
    use spawn_core::coord::{Invariant, MerkleFileChange, find_test_env_in_production};

    let mut violations = Vec::new();
    for change in merkle_changes {
        let path = change.path();
        if !contract.leases.iter().any(|l| l.path.covers(path)) {
            violations.push(PreGateHygieneViolation {
                invariant: "leases_respected",
                path: Some(path.clone()),
                detail: format!("modified {} outside contract leases", path.as_str()),
            });
        }
    }
    for inv in &contract.invariants {
        let Invariant::ProtectedPathsUntouched { list } = inv else {
            continue;
        };
        let Some(protected) = protected_lists.get(list) else {
            violations.push(PreGateHygieneViolation {
                invariant: "protected_paths_untouched",
                path: None,
                detail: format!("protected list {list} missing from CAS"),
            });
            continue;
        };
        for path in merkle_changes
            .iter()
            .map(spawn_core::coord::MerkleFileChange::path)
            .filter(|p| protected.protects(p.as_str()))
        {
            violations.push(PreGateHygieneViolation {
                invariant: "protected_paths_untouched",
                path: Some(path.clone()),
                detail: format!("touched protected path {}", path.as_str()),
            });
        }
    }
    if contract
        .invariants
        .contains(&Invariant::RegistryCoversFiles {})
    {
        let registry_rel = "docs/feature-map/registry.json";
        let registry_path = spawn_core::coord::RepoPath::new(registry_rel).ok();
        match registry_json {
            None => violations.push(PreGateHygieneViolation {
                invariant: "registry_covers_files",
                path: registry_path,
                detail: format!("contract declares registry_covers_files but {registry_rel} is absent from the candidate tree"),
            }),
            Some(bytes) => match serde_json::from_slice::<spawn_core::feature_coverage::FeatureRegistry>(bytes) {
                Err(error) => violations.push(PreGateHygieneViolation {
                    invariant: "registry_covers_files",
                    path: registry_path,
                    detail: format!("parse {registry_rel}: {error}"),
                }),
                Ok(registry) => {
                    let inventory: Vec<spawn_core::feature_coverage::InventoryEntry> = merkle_changes
                        .iter()
                        .filter(|c| !matches!(c, MerkleFileChange::Deleted { .. }))
                        .map(|c| spawn_core::feature_coverage::InventoryEntry {
                            path: c.path().as_str().to_owned(),
                            tracked: true,
                            size_bytes: 0,
                            sha256: None,
                        })
                        .collect();
                    for finding in
                        spawn_core::feature_coverage::scan_coverage(&registry, &inventory, 0)
                            .unassociated_files
                    {
                        let path = spawn_core::coord::RepoPath::new(&finding.path)
                            .ok()
                            .or_else(|| registry_path.clone());
                        violations.push(PreGateHygieneViolation {
                            invariant: "registry_covers_files",
                            path,
                            detail: finding.reason,
                        });
                    }
                }
            },
        }
    }
    for src in production_sources {
        if let Some(var) = find_test_env_in_production(&src.path, &src.content) {
            violations.push(PreGateHygieneViolation {
                invariant: "no_build_time_code",
                path: Some(src.path.clone()),
                detail: format!(
                    "production source {} references test env {var} (ADR-013)",
                    src.path.as_str()
                ),
            });
        }
    }
    collect_privacy_violations(production_sources, &mut violations);
    violations
}

pub(super) fn format_hygiene_violations(violations: &[PreGateHygieneViolation]) -> String {
    let (privacy, other): (Vec<_>, Vec<_>) =
        violations.iter().partition(|v| v.invariant == "privacy");
    let shown: Vec<String> = other
        .iter()
        .take(5)
        .map(|v| match &v.path {
            Some(p) => format!("[{}] {}: {}", v.invariant, p.as_str(), v.detail),
            None => format!("[{}] {}", v.invariant, v.detail),
        })
        .collect();
    let header = if other.is_empty() {
        format!(
            "pre-gate contract hygiene violation: {} privacy violation(s):",
            privacy.len()
        )
    } else {
        match other.len().saturating_sub(5) {
            0 => format!("pre-gate contract hygiene violation: {}", shown.join("; ")),
            extra => format!(
                "pre-gate contract hygiene violation: {}; (+{extra} more)",
                shown.join("; ")
            ),
        }
    };
    if privacy.is_empty() {
        return header;
    }
    let lines: Vec<String> = privacy
        .iter()
        .map(|v| format!("privacy: {}", v.detail))
        .collect();
    format!("{header}\n{}", lines.join("\n"))
}

fn compute_impact(
    changes: &[spawn_core::coord::MerkleFileChange],
    read_manifest: impl FnMut(&str) -> Result<Option<String>, String>,
) -> Vec<String> {
    let touched: Vec<_> = changes.iter().map(|c| c.path().clone()).collect();
    if touched.is_empty() {
        return Vec::new();
    }
    match crate::coord_store::dag::compute_workspace_impact_with_reader(read_manifest, &touched) {
        Ok(impact) if !impact.root_wide => impact.impacted_crates,
        _ => Vec::new(),
    }
}

fn read_git_blob_capped(
    mirror: &Path,
    spec: &str,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let size_bytes = sources::git_bytes(
        mirror,
        &["cat-file", "-s", spec],
        &format!("unreadable git object for {label} ({spec})"),
    )?;
    let size: usize = std::str::from_utf8(&size_bytes)
        .unwrap_or_default()
        .trim()
        .parse()
        .map_err(|_| format!("invalid git object size for {label} ({spec})"))?;
    if size > max_bytes {
        return Err(format!(
            "{label} is {size} bytes, exceeding the {max_bytes}-byte hygiene limit"
        ));
    }
    let blob = sources::git_bytes(
        mirror,
        &["cat-file", "blob", spec],
        &format!("failed reading git blob {label} ({spec})"),
    )?;
    if blob.len() > max_bytes {
        return Err(format!("{label} exceeded {max_bytes}-byte hygiene limit"));
    }
    Ok(blob)
}

fn read_git_candidate_manifest(
    mirror: &Path,
    candidate: &str,
    rel: &str,
) -> Result<Option<String>, String> {
    let stdout = sources::git_bytes(
        mirror,
        &["ls-tree", "-z", candidate, "--", rel],
        &format!("git ls-tree failed for {rel}"),
    )?;
    if stdout.is_empty() {
        return Ok(None);
    }
    let rec = stdout
        .split(|&b| b == 0)
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let line = std::str::from_utf8(rec).map_err(|_| format!("{rel} git ls-tree not UTF-8"))?;
    let mut parts = line
        .split('\t')
        .next()
        .unwrap_or_default()
        .split_whitespace();
    let (Some(mode), Some(kind), Some(oid)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!("malformed ls-tree entry for {rel}"));
    };
    if kind != "blob" || !matches!(mode, "100644" | "100755") {
        return Err(format!("manifest {rel} has non-regular mode {mode}/{kind}"));
    }
    let bytes = read_git_blob_capped(
        mirror,
        oid,
        crate::coord_store::dag::MAX_MANIFEST_BYTES,
        rel,
    )?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| format!("manifest {rel} is not valid UTF-8"))
}

fn parse_git_file_mode(
    mode: &str,
    path: &spawn_core::coord::RepoPath,
) -> Result<Option<spawn_core::coord::FileMode>, String> {
    use spawn_core::coord::FileMode;
    match mode {
        "000000" => Ok(None),
        "100644" => Ok(Some(FileMode::Regular)),
        "100755" => Ok(Some(FileMode::Executable)),
        other => Err(format!(
            "unsupported non-regular git Merkle entry mode {other} at {path}"
        )),
    }
}

fn parse_git_diff_entry(
    mirror: &Path,
    header: &str,
    path: spawn_core::coord::RepoPath,
) -> Result<
    (
        spawn_core::coord::MerkleFileChange,
        Option<spawn_core::coord::ProductionSource>,
        Option<spawn_core::coord::ProductionSource>,
    ),
    String,
> {
    use spawn_core::coord::{MerkleFileChange, ProductionSource, Sha256, is_documentation_path};

    let parts: Vec<&str> = header
        .strip_prefix(':')
        .ok_or_else(|| format!("unexpected git diff header {header:?}"))?
        .split_whitespace()
        .collect();
    let [old_mode, new_mode, old_oid, new_oid, status] = parts.as_slice() else {
        return Err(format!("malformed git diff header {header:?}"));
    };
    let (base_mode, res_mode) = (
        parse_git_file_mode(old_mode, &path)?,
        parse_git_file_mode(new_mode, &path)?,
    );
    if *status == "D" {
        let _ = base_mode.ok_or_else(|| format!("deleted git path {path} missing old mode"))?;
        return Ok((
            MerkleFileChange::Deleted {
                path,
                base_blob: Sha256::of(old_oid.as_bytes()),
            },
            None,
            None,
        ));
    }
    if !matches!(*status, "A" | "M") {
        return Err(format!("unsupported git diff status {status:?} at {path}"));
    }
    let need_source = !spawn_core::coord::is_pure_binary_asset(&path);
    let doc_path = is_documentation_path(&path);
    let (result_blob, source, doc_source) = if need_source {
        let bytes = read_git_blob_capped(
            mirror,
            new_oid,
            crate::coord_store::keys::MAX_SOURCE_BLOB_BYTES,
            path.as_str(),
        )?;
        let content = String::from_utf8(bytes)
            .map_err(|_| format!("production file {path} is not valid UTF-8"))?;
        let blob = Sha256::of(content.as_bytes());
        if doc_path {
            (
                blob,
                None,
                Some(ProductionSource {
                    path: path.clone(),
                    content,
                }),
            )
        } else {
            (
                blob,
                Some(ProductionSource {
                    path: path.clone(),
                    content,
                }),
                None,
            )
        }
    } else {
        (Sha256::of(new_oid.as_bytes()), None, None)
    };
    let change = if *status == "A" {
        MerkleFileChange::Added { path, result_blob }
    } else if old_oid == new_oid {
        let bm = base_mode.ok_or_else(|| format!("modified path {path} missing base mode"))?;
        let rm = res_mode.ok_or_else(|| format!("modified path {path} missing result mode"))?;
        if bm == rm {
            return Err(format!("git diff reported no-op change at {path}"));
        }
        MerkleFileChange::ModeChanged {
            path,
            blob: result_blob,
            base_mode: bm,
            result_mode: rm,
        }
    } else {
        MerkleFileChange::Modified {
            path,
            base_blob: Sha256::of(old_oid.as_bytes()),
            result_blob,
        }
    };
    Ok((change, source, doc_source))
}

type HygieneData = (
    Vec<spawn_core::coord::MerkleFileChange>,
    Vec<spawn_core::coord::ProductionSource>,
    Vec<spawn_core::coord::ProductionSource>,
    Vec<String>,
    Option<Vec<u8>>,
);

fn git_fallback_merkle_and_impact(req: &PreGateHygieneRequest<'_>) -> Result<HygieneData, String> {
    let _hold = sources::hold_safe_mirror(req.mirror).se()?;
    let stdout = sources::git_bytes(
        req.mirror,
        &[
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            req.main,
            req.candidate,
        ],
        "git diff --raw failed",
    )?;
    let (mut changes, mut prod_sources, mut doc_sources) = (Vec::new(), Vec::new(), Vec::new());
    let mut fields = stdout.split(|&b| b == 0);
    while let Some(header_raw) = fields.next() {
        if header_raw.is_empty() {
            continue;
        }
        let header =
            std::str::from_utf8(header_raw).map_err(|_| "git diff header is not valid UTF-8")?;
        let path_str = std::str::from_utf8(fields.next().ok_or("truncated git diff -z output")?)
            .map_err(|_| "git diff path is not valid UTF-8")?;
        let path = spawn_core::coord::RepoPath::new(path_str)
            .ctx(format_args!("invalid repo path {path_str:?}"))?;
        let (change, source, doc_source) = parse_git_diff_entry(req.mirror, header, path)?;
        changes.push(change);
        if let Some(src) = source {
            prod_sources.push(src);
        }
        if let Some(src) = doc_source {
            doc_sources.push(src);
        }
    }
    let impacted = compute_impact(&changes, |rel| {
        read_git_candidate_manifest(req.mirror, req.candidate, rel)
    });
    let registry_json = match read_git_candidate_manifest(
        req.mirror,
        req.candidate,
        "docs/feature-map/registry.json",
    ) {
        Ok(Some(text)) => Some(text.into_bytes()),
        Ok(None) | Err(_) => None,
    };
    Ok((changes, prod_sources, doc_sources, impacted, registry_json))
}

fn read_d6_doc_sources(
    cas: &spawn_host::CasMerkleStore,
    cand_tree: &str,
    text_changes: &[spawn_core::coord::MerkleFileChange],
) -> Vec<spawn_core::coord::ProductionSource> {
    text_changes
        .iter()
        .filter(|c| {
            matches!(
                c,
                spawn_core::coord::MerkleFileChange::Added { .. }
                    | spawn_core::coord::MerkleFileChange::Modified { .. }
            ) && spawn_core::coord::is_documentation_path(c.path())
        })
        .filter_map(|c| {
            crate::coord_store::keys::read_d6_tree_text_file(
                cas,
                cand_tree,
                c.path(),
                crate::coord_store::keys::MAX_SOURCE_BLOB_BYTES,
            )
            .ok()
            .flatten()
            .map(|content| spawn_core::coord::ProductionSource {
                path: c.path().clone(),
                content,
            })
        })
        .collect()
}

pub(super) fn try_pre_gate_contract_hygiene(
    req: &PreGateHygieneRequest<'_>,
) -> Result<PreGateHygieneOutcome, String> {
    let cas = req.repo.d6_workspace().store().as_ref();
    let reject = |msg: String| {
        PreGateHygieneOutcome::Rejected(format!("pre-gate contract hygiene violation: {msg}"))
    };
    let data = match (
        Judge::lookup_d6_snapshot(req.repo.d6_workspace(), req.main)?,
        Judge::lookup_d6_snapshot(req.repo.d6_workspace(), req.candidate)?,
    ) {
        (D6SnapshotLookup::Found(base_snap), D6SnapshotLookup::Found(cand_snap)) => {
            let cand_tree = cand_snap.tree.to_string();
            let changes = crate::coord_store::keys::compute_d6_merkle_changes(
                cas,
                &base_snap.tree.to_string(),
                &cand_tree,
            )?;
            let impacted = compute_impact(&changes, |rel| {
                let path = spawn_core::coord::RepoPath::new(rel).se()?;
                crate::coord_store::keys::read_d6_tree_text_file(
                    cas,
                    &cand_tree,
                    &path,
                    crate::coord_store::dag::MAX_MANIFEST_BYTES,
                )
            });
            let text_changes: Vec<_> = changes
                .iter()
                .filter(|c| !spawn_core::coord::is_pure_binary_asset(c.path()))
                .cloned()
                .collect();
            let registry_path = spawn_core::coord::RepoPath::new("docs/feature-map/registry.json")
                .expect("static registry path is valid");
            let registry_json = match crate::coord_store::keys::read_d6_tree_text_file(
                cas,
                &cand_tree,
                &registry_path,
                crate::coord_store::dag::MAX_MANIFEST_BYTES,
            ) {
                Ok(Some(text)) => Some(text.into_bytes()),
                Ok(None) | Err(_) => None,
            };
            let doc_sources = read_d6_doc_sources(cas, &cand_tree, &text_changes);
            crate::coord_store::keys::read_d6_production_sources(
                cas,
                req.task_id,
                &cand_tree,
                &text_changes,
            )
            .map(|prod_sources| (changes, prod_sources, doc_sources, impacted, registry_json))
        }
        _ => git_fallback_merkle_and_impact(req),
    };
    let (merkle_changes, prod_sources, doc_sources, impacted, registry_json) = match data {
        Ok(v) => v,
        Err(msg) => return Ok(reject(msg)),
    };
    let changed_paths: Vec<String> = merkle_changes
        .iter()
        .map(|c| c.path().as_str().to_owned())
        .collect();
    let Some(held) = req.store.task_contract_held(req.task_id).se()? else {
        let mut privacy = Vec::new();
        collect_privacy_violations(&prod_sources, &mut privacy);
        collect_privacy_violations(&doc_sources, &mut privacy);
        return Ok(if privacy.is_empty() {
            PreGateHygieneOutcome::Pass {
                impacted,
                changed_paths,
            }
        } else {
            PreGateHygieneOutcome::Rejected(format_hygiene_violations(&privacy))
        });
    };
    let protected_lists = match crate::coord_store::protected::load_lists_for_contract(
        cas.cas().root(),
        &held.contract,
    ) {
        Ok(lists) => lists,
        Err(msg) => return Ok(reject(msg)),
    };
    let mut violations = evaluate_pre_gate_contract_hygiene(
        &held.contract,
        &merkle_changes,
        &protected_lists,
        &prod_sources,
        registry_json.as_deref(),
    );
    collect_privacy_violations(&doc_sources, &mut violations);
    Ok(if violations.is_empty() {
        PreGateHygieneOutcome::Pass {
            impacted,
            changed_paths,
        }
    } else {
        PreGateHygieneOutcome::Rejected(format_hygiene_violations(&violations))
    })
}
