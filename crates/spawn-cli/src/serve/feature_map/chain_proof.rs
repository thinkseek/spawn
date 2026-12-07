//! 1-to-1 Feature Map chain verification proof builder and bottom-up rollup.
//!
//! Binds each contracted task's `(base_commit, changed_files, attestation)`
//! from `mission["tasks"][*]["chain"]` onto the mission's [`Spec`] tree while
//! excluding test-only dependency edges, then rolls proofs bottom-up via
//! [`spawn_core::coord::compute_feature_tree_chain_proofs`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::coord::{
    FeatureChainNodeInput, FeatureChainStatus, LeafChainProof, Sha256, TrustPolicy,
    compute_feature_tree_chain_proofs, compute_leaf_proof_hash, compute_mission_root_proof_hash,
};
use spawn_core::feature_deps::is_test_only_path;

use super::model::Spec;

/// Mission-level chain verification summary merged into `mission["graph"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChainSummary {
    pub(super) production_edges: usize,
    pub(super) excluded_test_edges: usize,
    pub(super) verified_count: usize,
    pub(super) pending_count: usize,
    pub(super) root_proof_hash: Option<String>,
}

struct ParsedTaskProof {
    objective: Option<u32>,
    changed_files_set: BTreeSet<String>,
    proof: LeafChainProof,
}

fn opt_nonempty_str(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn bool_field(map: &serde_json::Map<String, Value>, key: &str) -> bool {
    map.get(key).and_then(Value::as_bool) == Some(true)
}

fn determine_attestation(
    gate_verdict: Option<&str>,
    gate_verifier: Option<&str>,
    gate_signed: bool,
    review_by: Option<&str>,
    review_signed: bool,
    gated_mission: bool,
) -> (&'static str, bool, String) {
    if gate_verdict == Some("accepted") && (review_by.is_some() || review_signed) {
        let who = match (gate_verifier, review_by) {
            (Some(g), Some(r)) => format!("{g}+{r}"),
            (Some(g), None) => g.to_string(),
            (None, Some(r)) => r.to_string(),
            (None, None) => String::new(),
        };
        return ("gate_and_review", gate_signed && review_signed, who);
    }
    if gate_verdict == Some("accepted") {
        return (
            "gate",
            gate_signed,
            gate_verifier.unwrap_or_default().to_string(),
        );
    }
    if review_by.is_some() || review_signed {
        return (
            "review",
            review_signed && !gated_mission,
            review_by.unwrap_or_default().to_string(),
        );
    }
    ("unverified", false, String::new())
}

fn parse_task_chain(task: &Value, gated_mission: bool) -> Option<ParsedTaskProof> {
    let task_id = task.get("id").and_then(Value::as_i64)?;
    let chain = task.get("chain").and_then(Value::as_object)?;
    let objective = task
        .get("objective")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());

    let contract_digest = opt_nonempty_str(chain, "contract_digest").unwrap_or_default();
    let base_commit = opt_nonempty_str(chain, "base_commit").unwrap_or_default();
    let handoff_digest = opt_nonempty_str(chain, "handoff_digest").unwrap_or_default();
    let candidate_commit = opt_nonempty_str(chain, "commit").unwrap_or_default();
    let verifier_digest = opt_nonempty_str(chain, "verifier_digest");

    let changed_files_set: BTreeSet<String> = chain
        .get("touched")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| s.trim_start_matches("./").to_string())
        .filter(|path| !path.is_empty() && !is_test_only_path(path))
        .collect();
    let changed_files: Vec<String> = changed_files_set.iter().cloned().collect();

    let gate_verdict = opt_nonempty_str(chain, "gate_verdict");
    let gate_verifier = opt_nonempty_str(chain, "gate_verifier");
    let gate_signed = bool_field(chain, "gate_signed");
    let review_by = opt_nonempty_str(chain, "review_by");
    let review_signed = bool_field(chain, "review_signed");

    let (kind_str, has_signature, attested_by) = determine_attestation(
        gate_verdict.as_deref(),
        gate_verifier.as_deref(),
        gate_signed,
        review_by.as_deref(),
        review_signed,
        gated_mission,
    );

    let proof_hash = compute_leaf_proof_hash(
        task_id,
        &base_commit,
        &candidate_commit,
        &changed_files,
        &contract_digest,
        &handoff_digest,
        verifier_digest.as_deref(),
        kind_str,
    );

    Some(ParsedTaskProof {
        objective,
        changed_files_set,
        proof: LeafChainProof {
            task_id,
            base_commit,
            candidate_commit,
            changed_files,
            contract_digest,
            handoff_digest,
            verifier_digest,
            gate_verdict: gate_verdict.unwrap_or_else(|| "none".to_string()),
            attestation_kind: kind_str.to_string(),
            attested_by,
            has_signature,
            proof_hash,
        },
    })
}

fn is_test_only_spec(spec: &Spec) -> bool {
    !spec.files.is_empty() && spec.files.iter().all(|path| is_test_only_path(path))
}

fn match_task_proofs_for_spec(spec: &Spec, task_proofs: &[ParsedTaskProof]) -> Vec<LeafChainProof> {
    let prod_files: BTreeSet<&str> = spec
        .files
        .iter()
        .map(String::as_str)
        .filter(|path| !is_test_only_path(path))
        .collect();
    let mut matched = Vec::new();
    for entry in task_proofs {
        let objective_matches = entry
            .objective
            .is_some_and(|obj| spec.objectives.contains(&obj));
        let file_matches = !prod_files.is_empty()
            && entry
                .changed_files_set
                .iter()
                .any(|changed| prod_files.contains(changed.as_str()));
        if objective_matches || file_matches {
            matched.push(entry.proof.clone());
        }
    }
    matched
}

/// Derive 1-to-1 chain verification proofs across all `specs` in `mission`,
/// rolling verified leaves up through the Feature Map tree and attaching
/// `chain_verified` + `chain_proof` onto each aligned row in `features`.
pub(super) fn attach_chain_proofs(
    specs: &[Spec],
    mission: &Value,
    features: &mut [Value],
) -> ChainSummary {
    let gated_mission = !mission["gate"].is_null();
    let mut task_proofs: Vec<ParsedTaskProof> = mission["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|task| parse_task_chain(task, gated_mission))
        .collect();
    task_proofs.sort_by_key(|item| item.proof.task_id);

    let known_ids: BTreeSet<&str> = specs.iter().map(|s| s.id.as_str()).collect();
    let test_only_ids: BTreeSet<&str> = specs
        .iter()
        .filter(|s| is_test_only_spec(s))
        .map(|s| s.id.as_str())
        .collect();

    let mut production_edges = 0usize;
    let mut excluded_test_edges = 0usize;
    let mut inputs = Vec::with_capacity(specs.len());

    for spec in specs {
        let mut prod_deps = Vec::new();
        for rel in &spec.relations {
            if rel.kind != "depends_on" {
                continue;
            }
            if test_only_ids.contains(spec.id.as_str())
                || test_only_ids.contains(rel.target.as_str())
            {
                excluded_test_edges += 1;
                continue;
            }
            if known_ids.contains(rel.target.as_str()) && rel.target != spec.id {
                production_edges += 1;
                prod_deps.push(rel.target.clone());
            }
        }
        inputs.push(FeatureChainNodeInput {
            id: spec.id.clone(),
            parent: spec.parent.clone(),
            is_domain: spec.kind == "domain",
            production_dependencies: prod_deps,
            leaf_proofs: match_task_proofs_for_spec(spec, &task_proofs),
        });
    }

    let statuses: BTreeMap<String, FeatureChainStatus> = compute_feature_tree_chain_proofs(&inputs);
    let root_proof_hash = compute_mission_root_proof_hash(&statuses).map(|h| h.to_string());
    let verified_count = statuses.values().filter(|s| s.is_verified()).count();
    let pending_count = statuses.len().saturating_sub(verified_count);

    for (spec, row) in specs.iter().zip(features.iter_mut()) {
        let Some(status) = statuses.get(&spec.id) else {
            continue;
        };
        if let Some(fields) = row.as_object_mut() {
            fields.insert("chain_verified".to_string(), json!(status.is_verified()));
            fields.insert(
                "chain_proof".to_string(),
                serde_json::to_value(status).unwrap_or(Value::Null),
            );
        }
    }

    ChainSummary {
        production_edges,
        excluded_test_edges,
        verified_count,
        pending_count,
        root_proof_hash,
    }
}

/// Merge `chain` rollup statistics into the mission's `graph` JSON object.
pub(super) fn merge_into_graph(mut graph: Value, chain: &ChainSummary) -> Value {
    if let Some(obj) = graph.as_object_mut() {
        obj.insert(
            "production_edges".to_string(),
            json!(chain.production_edges),
        );
        obj.insert(
            "excluded_test_edges".to_string(),
            json!(chain.excluded_test_edges),
        );
        obj.insert(
            "chain_verified_count".to_string(),
            json!(chain.verified_count),
        );
        obj.insert(
            "chain_pending_count".to_string(),
            json!(chain.pending_count),
        );
        obj.insert("root_proof_hash".to_string(), json!(chain.root_proof_hash));
    }
    graph
}

const SINGLE_TRUTH_NODE_DOMAIN: &[u8] = b"spawn-single-truth-node-v1";
const SINGLE_TRUTH_ROOT_DOMAIN: &[u8] = b"spawn-single-truth-mission-root-v1";

/// Closed-ADT single-truth verdict attached to each feature node under `"single_truth"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum FeatureTruth {
    /// Feature has no `verification` atomic proposition in the registry.
    Undefined {},
    /// Feature is defined (`verification` present) but lacks a cryptographically
    /// verified candidate or has unverified children / production dependencies.
    Unproven {
        reason: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        missing_children: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unverified_dependencies: Vec<String>,
    },
    /// Candidate commit and all production dependencies/children pass cryptographic `verify_chain`.
    Verified { commit: String, proof_hash: String },
    /// Cryptographically verified commit matches the live deploy anchor head.
    Live {
        commit: String,
        proof_hash: String,
        deploy_event: i64,
    },
    /// Legacy projection claims `live == true` without cryptographic chain proof.
    UnverifiedLiveDrift { deploy_event: i64, reason: String },
}

/// Cryptographically verified task proof backed by [`crate::coord_cli::verify_task_chain`].
#[derive(Debug, Clone)]
pub(super) struct VerifiedTaskProof {
    pub(super) task_id: i64,
    pub(super) objective: Option<u32>,
    pub(super) changed_files_set: BTreeSet<String>,
    pub(super) commit: String,
    pub(super) proof_hash: String,
}

/// Cryptographically rejected task failure captured for diagnostics (never promoted to verified).
#[derive(Debug, Clone)]
pub(super) struct RejectedTaskProof {
    pub(super) task_id: i64,
    pub(super) objective: Option<u32>,
    pub(super) touched_files_set: BTreeSet<String>,
    pub(super) reason: String,
}

/// Per-mission cryptographic verification context computed from PG + D6 CAS + TrustPolicy.
#[derive(Debug, Clone, Default)]
pub(super) struct SingleTruthContext {
    pub(super) verified_tasks: Vec<VerifiedTaskProof>,
    pub(super) rejected_tasks: Vec<RejectedTaskProof>,
    pub(super) verification_error: Option<String>,
}

/// Mission-level summary across the closed [`FeatureTruth`] variants.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SingleTruthSummary {
    pub(super) undefined: usize,
    pub(super) unproven: usize,
    pub(super) verified: usize,
    pub(super) live: usize,
    pub(super) unverified_live_drift: usize,
    pub(super) root_proof_hash: Option<String>,
}

fn push_len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

fn compute_single_truth_node_hash(
    id: &str,
    own_proof_hash: Option<&str>,
    children: &[String],
    deps: &[String],
    proven: &BTreeMap<String, (String, String)>,
) -> String {
    let mut preimage = Vec::new();
    push_len_prefixed(&mut preimage, SINGLE_TRUTH_NODE_DOMAIN);
    push_len_prefixed(&mut preimage, id.as_bytes());
    push_len_prefixed(&mut preimage, own_proof_hash.unwrap_or_default().as_bytes());
    push_len_prefixed(
        &mut preimage,
        &u64::try_from(children.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    for kid in children {
        push_len_prefixed(&mut preimage, kid.as_bytes());
        if let Some((_, hash)) = proven.get(kid) {
            push_len_prefixed(&mut preimage, hash.as_bytes());
        }
    }
    push_len_prefixed(
        &mut preimage,
        &u64::try_from(deps.len()).unwrap_or(u64::MAX).to_be_bytes(),
    );
    for dep in deps {
        push_len_prefixed(&mut preimage, dep.as_bytes());
        if let Some((_, hash)) = proven.get(dep) {
            push_len_prefixed(&mut preimage, hash.as_bytes());
        }
    }
    Sha256::of(&preimage).to_string()
}

fn compute_single_truth_mission_root_hash(proven_entries: &[(String, String)]) -> Option<String> {
    if proven_entries.is_empty() {
        return None;
    }
    let mut sorted = proven_entries.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut preimage = Vec::new();
    push_len_prefixed(&mut preimage, SINGLE_TRUTH_ROOT_DOMAIN);
    push_len_prefixed(
        &mut preimage,
        &u64::try_from(sorted.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    for (id, hash) in &sorted {
        push_len_prefixed(&mut preimage, id.as_bytes());
        push_len_prefixed(&mut preimage, hash.as_bytes());
    }
    Some(Sha256::of(&preimage).to_string())
}

fn task_raw_touched_prod(task: &Value) -> BTreeSet<String> {
    task.get("chain")
        .and_then(|c| c.get("touched"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| s.trim_start_matches("./").to_string())
        .filter(|path| !path.is_empty() && !is_test_only_path(path))
        .collect()
}

/// Cryptographically verify every contracted task in `mission` using `verify_task_chain`.
/// Never trusts bare `gate_signed` / `review_signed` booleans; fails closed when
/// `trust` or `cas_dir` is unavailable.
pub(super) fn verify_mission_tasks_crypto(
    store: &spawn_postgres::PostgresStore,
    mission: &Value,
    cas_dir: Option<&Path>,
    trust: Option<&TrustPolicy>,
    config_error: Option<&str>,
) -> SingleTruthContext {
    let mut ctx = SingleTruthContext::default();
    let Some(tasks) = mission.get("tasks").and_then(Value::as_array) else {
        return ctx;
    };
    let contracted: Vec<&Value> = tasks
        .iter()
        .filter(|task| task.get("chain").and_then(Value::as_object).is_some())
        .collect();
    if contracted.is_empty() {
        return ctx;
    }
    if let Some(err) = config_error {
        ctx.verification_error = Some(err.to_string());
        return ctx;
    }
    let Some(trust) = trust else {
        ctx.verification_error =
            Some("SPAWN_TRUST_ANCHORS_FILE is not configured for chain verification".to_string());
        return ctx;
    };
    let Some(cas_dir) = cas_dir else {
        ctx.verification_error =
            Some("D6 CAS store directory is unavailable for chain verification".to_string());
        return ctx;
    };

    for task in contracted {
        let Some(task_id) = task.get("id").and_then(Value::as_i64) else {
            continue;
        };
        let objective = task
            .get("objective")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let fallback_touched = task_raw_touched_prod(task);
        match crate::coord_cli::verify_task_chain(store, cas_dir, task_id, None, trust) {
            Ok((bundle, receipt)) => {
                let link = &bundle.links.as_slice()[0];
                let changed_files_set: BTreeSet<String> = link
                    .merkle_changes
                    .iter()
                    .map(|change| change.path().as_str().to_string())
                    .filter(|path| !is_test_only_path(path))
                    .collect();
                ctx.verified_tasks.push(VerifiedTaskProof {
                    task_id,
                    objective,
                    changed_files_set,
                    commit: link.result.commit.as_str().to_string(),
                    proof_hash: receipt.chain_digest.to_string(),
                });
            }
            Err(reason) => {
                ctx.rejected_tasks.push(RejectedTaskProof {
                    task_id,
                    objective,
                    touched_files_set: fallback_touched,
                    reason,
                });
            }
        }
    }
    ctx.verified_tasks.sort_by_key(|p| p.task_id);
    ctx
}

fn spec_prod_files(spec: &Spec) -> BTreeSet<&str> {
    spec.files
        .iter()
        .map(String::as_str)
        .filter(|path| !is_test_only_path(path))
        .collect()
}

fn match_verified_for_spec<'a>(
    spec: &Spec,
    verified_tasks: &'a [VerifiedTaskProof],
) -> Option<&'a VerifiedTaskProof> {
    let prod_files = spec_prod_files(spec);
    verified_tasks
        .iter()
        .filter(|entry| {
            let objective_matches = entry
                .objective
                .is_some_and(|obj| spec.objectives.contains(&obj));
            let file_matches = !prod_files.is_empty()
                && entry
                    .changed_files_set
                    .iter()
                    .any(|changed| prod_files.contains(changed.as_str()));
            objective_matches || file_matches
        })
        .max_by_key(|entry| entry.task_id)
}

fn match_rejected_reason(spec: &Spec, ctx: &SingleTruthContext) -> Option<String> {
    let prod_files = spec_prod_files(spec);
    if let Some(rej) = ctx
        .rejected_tasks
        .iter()
        .filter(|entry| {
            let objective_matches = entry
                .objective
                .is_some_and(|obj| spec.objectives.contains(&obj));
            let file_matches = !prod_files.is_empty()
                && entry
                    .touched_files_set
                    .iter()
                    .any(|touched| prod_files.contains(touched.as_str()));
            objective_matches || file_matches
        })
        .max_by_key(|entry| entry.task_id)
    {
        return Some(format!("task #{}: {}", rej.task_id, rej.reason));
    }
    ctx.verification_error.clone()
}

struct SingleTruthGraph {
    children_by_parent: BTreeMap<String, Vec<String>>,
    prod_deps_by_id: BTreeMap<String, Vec<String>>,
}

fn build_single_truth_graph(specs: &[Spec]) -> SingleTruthGraph {
    let known_ids: BTreeSet<&str> = specs.iter().map(|s| s.id.as_str()).collect();
    let test_only_ids: BTreeSet<&str> = specs
        .iter()
        .filter(|s| is_test_only_spec(s))
        .map(|s| s.id.as_str())
        .collect();
    let mut children_by_parent: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut prod_deps_by_id: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for spec in specs {
        if let Some(parent) = spec.parent.as_deref()
            && known_ids.contains(parent)
            && parent != spec.id
        {
            children_by_parent
                .entry(parent.to_string())
                .or_default()
                .push(spec.id.clone());
        }
        let mut deps = Vec::new();
        for rel in &spec.relations {
            if rel.kind != "depends_on" {
                continue;
            }
            if test_only_ids.contains(spec.id.as_str())
                || test_only_ids.contains(rel.target.as_str())
            {
                continue;
            }
            if known_ids.contains(rel.target.as_str()) {
                deps.push(rel.target.clone());
            }
        }
        deps.sort();
        deps.dedup();
        prod_deps_by_id.insert(spec.id.clone(), deps);
    }
    for kids in children_by_parent.values_mut() {
        kids.sort();
        kids.dedup();
    }
    SingleTruthGraph {
        children_by_parent,
        prod_deps_by_id,
    }
}

fn solve_least_fixed_point(
    specs: &[Spec],
    graph: &SingleTruthGraph,
    own_verified: &BTreeMap<String, (String, String)>,
) -> BTreeMap<String, (String, String)> {
    // Least-fixed-point induction guarantees dependency cycles never self-certify.
    let mut proven: BTreeMap<String, (String, String)> = BTreeMap::new();
    for _ in 0..=specs.len() {
        let mut changed = false;
        for spec in specs {
            if proven.contains_key(&spec.id) {
                continue;
            }
            let children = graph
                .children_by_parent
                .get(&spec.id)
                .map_or(&[][..], Vec::as_slice);
            let deps = graph
                .prod_deps_by_id
                .get(&spec.id)
                .map_or(&[][..], Vec::as_slice);
            if !children.iter().all(|kid| proven.contains_key(kid))
                || !deps.iter().all(|dep| proven.contains_key(dep))
            {
                continue;
            }
            if spec.kind == "domain" {
                if !children.is_empty() {
                    let commit = children
                        .iter()
                        .filter_map(|kid| proven.get(kid).map(|(c, _)| c.clone()))
                        .max()
                        .unwrap_or_default();
                    let proof_hash =
                        compute_single_truth_node_hash(&spec.id, None, children, deps, &proven);
                    proven.insert(spec.id.clone(), (commit, proof_hash));
                    changed = true;
                }
            } else if let Some((commit, own_hash)) = own_verified.get(&spec.id) {
                let proof_hash = if children.is_empty() && deps.is_empty() {
                    own_hash.clone()
                } else {
                    compute_single_truth_node_hash(
                        &spec.id,
                        Some(own_hash),
                        children,
                        deps,
                        &proven,
                    )
                };
                proven.insert(spec.id.clone(), (commit.clone(), proof_hash));
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    proven
}

fn has_defined_descendant(
    id: &str,
    spec_by_id: &BTreeMap<&str, &Spec>,
    children_by_parent: &BTreeMap<String, Vec<String>>,
    proven: &BTreeMap<String, (String, String)>,
) -> bool {
    let mut stack = vec![id];
    let mut visited = BTreeSet::new();
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) {
            continue;
        }
        if cur != id
            && let Some(child_spec) = spec_by_id.get(cur)
            && (child_spec.verification.is_some() || proven.contains_key(cur))
        {
            return true;
        }
        if let Some(kids) = children_by_parent.get(cur) {
            for kid in kids {
                stack.push(kid.as_str());
            }
        }
    }
    false
}

fn parse_live_anchor(live_anchor: Option<&Value>) -> Option<(i64, String)> {
    let anchor = live_anchor?;
    if anchor.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let deploy_event = anchor.get("event").and_then(Value::as_i64)?;
    let head = anchor
        .get("head")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|h| !h.is_empty())?
        .to_string();
    Some((deploy_event, head))
}

fn derive_node_base_truth(
    spec: &Spec,
    ctx: &SingleTruthContext,
    own_verified: &BTreeMap<String, (String, String)>,
    proven: &BTreeMap<String, (String, String)>,
    spec_by_id: &BTreeMap<&str, &Spec>,
    graph: &SingleTruthGraph,
) -> FeatureTruth {
    if let Some((commit, proof_hash)) = proven.get(&spec.id) {
        return FeatureTruth::Verified {
            commit: commit.clone(),
            proof_hash: proof_hash.clone(),
        };
    }
    let children = graph
        .children_by_parent
        .get(&spec.id)
        .map_or(&[][..], Vec::as_slice);
    let deps = graph
        .prod_deps_by_id
        .get(&spec.id)
        .map_or(&[][..], Vec::as_slice);
    let missing_children: Vec<String> = children
        .iter()
        .filter(|kid| !proven.contains_key(kid.as_str()))
        .cloned()
        .collect();
    let unverified_dependencies: Vec<String> = deps
        .iter()
        .filter(|dep| !proven.contains_key(dep.as_str()))
        .cloned()
        .collect();

    if spec.kind == "domain" {
        if spec.verification.is_none()
            && !has_defined_descendant(&spec.id, spec_by_id, &graph.children_by_parent, proven)
        {
            return FeatureTruth::Undefined {};
        }
        let reason = if !missing_children.is_empty() {
            format!("missing verified children: {}", missing_children.join(", "))
        } else if !unverified_dependencies.is_empty() {
            format!(
                "unverified dependencies: {}",
                unverified_dependencies.join(", ")
            )
        } else {
            "domain has no verified child features".to_string()
        };
        return FeatureTruth::Unproven {
            reason,
            missing_children,
            unverified_dependencies,
        };
    }
    if spec.verification.is_none() {
        return FeatureTruth::Undefined {};
    }
    let reason = if let Some(rej) = match_rejected_reason(spec, ctx) {
        rej
    } else if own_verified.contains_key(&spec.id) {
        if !unverified_dependencies.is_empty() {
            format!(
                "unverified dependencies: {}",
                unverified_dependencies.join(", ")
            )
        } else if !missing_children.is_empty() {
            format!("missing verified children: {}", missing_children.join(", "))
        } else {
            "dependency cycle prevented proof".to_string()
        }
    } else {
        "no cryptographically verified task for feature".to_string()
    };
    FeatureTruth::Unproven {
        reason,
        missing_children,
        unverified_dependencies,
    }
}

fn reconcile_with_live_anchor(
    base_truth: FeatureTruth,
    legacy_live: bool,
    anchor_info: Option<&(i64, String)>,
) -> FeatureTruth {
    match base_truth {
        FeatureTruth::Verified { commit, proof_hash } => match anchor_info {
            Some((deploy_event, anchor_head)) if anchor_head == &commit => FeatureTruth::Live {
                commit,
                proof_hash,
                deploy_event: *deploy_event,
            },
            _ => FeatureTruth::Verified { commit, proof_hash },
        },
        other if legacy_live => {
            let deploy_event = anchor_info.map_or(0, |(ev, _)| *ev);
            let reason = match &other {
                FeatureTruth::Undefined {} => {
                    "legacy feature reports live=true without verification spec or chain proof"
                        .to_string()
                }
                FeatureTruth::Unproven { reason, .. } => {
                    format!("legacy feature reports live=true despite unproven chain: {reason}")
                }
                _ => String::new(),
            };
            FeatureTruth::UnverifiedLiveDrift {
                deploy_event,
                reason,
            }
        }
        other => other,
    }
}

/// Derive closed-ADT [`FeatureTruth`] for every node via bottom-up least-fixed-point
/// induction over `parent` containment and `ProductionOnly` `depends_on` edges, then
/// reconcile against `live_anchor` and attach `"single_truth"` to each feature row.
pub(super) fn attach_single_truth(
    specs: &[Spec],
    live_anchor: Option<&Value>,
    ctx: &SingleTruthContext,
    features: &mut [Value],
) -> SingleTruthSummary {
    let graph = build_single_truth_graph(specs);
    let spec_by_id: BTreeMap<&str, &Spec> = specs.iter().map(|s| (s.id.as_str(), s)).collect();
    let own_verified: BTreeMap<String, (String, String)> = specs
        .iter()
        .filter_map(|spec| {
            if spec.kind == "domain" || spec.verification.is_none() {
                return None;
            }
            match_verified_for_spec(spec, &ctx.verified_tasks).map(|proof| {
                (
                    spec.id.clone(),
                    (proof.commit.clone(), proof.proof_hash.clone()),
                )
            })
        })
        .collect();
    let proven = solve_least_fixed_point(specs, &graph, &own_verified);
    let anchor_info = parse_live_anchor(live_anchor);

    let mut summary = SingleTruthSummary::default();
    let mut verified_hashes: Vec<(String, String)> = Vec::new();
    for (spec, row) in specs.iter().zip(features.iter_mut()) {
        let base_truth =
            derive_node_base_truth(spec, ctx, &own_verified, &proven, &spec_by_id, &graph);
        let legacy_live = row.get("live").and_then(Value::as_bool) == Some(true);
        let final_truth = reconcile_with_live_anchor(base_truth, legacy_live, anchor_info.as_ref());

        match &final_truth {
            FeatureTruth::Undefined {} => summary.undefined += 1,
            FeatureTruth::Unproven { .. } => summary.unproven += 1,
            FeatureTruth::Verified { proof_hash, .. } | FeatureTruth::Live { proof_hash, .. } => {
                if matches!(final_truth, FeatureTruth::Verified { .. }) {
                    summary.verified += 1;
                } else {
                    summary.live += 1;
                }
                verified_hashes.push((spec.id.clone(), proof_hash.clone()));
            }
            FeatureTruth::UnverifiedLiveDrift { .. } => summary.unverified_live_drift += 1,
        }
        if let Some(fields) = row.as_object_mut() {
            fields.insert(
                "single_truth".to_string(),
                serde_json::to_value(&final_truth).unwrap_or(Value::Null),
            );
        }
    }

    if !specs.is_empty()
        && summary.undefined == 0
        && summary.unproven == 0
        && summary.unverified_live_drift == 0
    {
        summary.root_proof_hash = compute_single_truth_mission_root_hash(&verified_hashes);
    }

    summary
}

/// Merge closed-ADT `single_truth_counts` and `single_truth_root_proof_hash`
/// into the mission's `graph` JSON object.
pub(super) fn merge_single_truth_into_graph(
    mut graph: Value,
    summary: &SingleTruthSummary,
) -> Value {
    if let Some(obj) = graph.as_object_mut() {
        obj.insert(
            "single_truth_counts".to_string(),
            json!({
                "undefined": summary.undefined,
                "unproven": summary.unproven,
                "verified": summary.verified,
                "live": summary.live,
                "unverified_live_drift": summary.unverified_live_drift,
            }),
        );
        obj.insert(
            "single_truth_root_proof_hash".to_string(),
            json!(summary.root_proof_hash),
        );
    }
    graph
}
