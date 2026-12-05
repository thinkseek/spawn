//! 1-to-1 Feature Map chain verification proof builder and bottom-up rollup.
//!
//! Binds each contracted task's `(base_commit, changed_files, attestation)`
//! from `mission["tasks"][*]["chain"]` onto the mission's [`Spec`] tree while
//! excluding test-only dependency edges, then rolls proofs bottom-up via
//! [`spawn_core::coord::compute_feature_tree_chain_proofs`].

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use spawn_core::coord::{
    FeatureChainNodeInput, FeatureChainStatus, LeafChainProof, compute_feature_tree_chain_proofs,
    compute_leaf_proof_hash, compute_mission_root_proof_hash,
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
