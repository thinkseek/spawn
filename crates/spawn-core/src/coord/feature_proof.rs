//! Pure 1-to-1 Feature Map verification chain proofs and bottom-up rollup.
//!
//! Each leaf capability in a Feature Map binds one or more signed task proofs
//! (`Base -> changed_files -> independent verification -> ProofHash`). Parent
//! nodes (domains / initiatives) roll up strictly from their direct children and
//! `ProductionOnly` dependency edges, producing one [`FeatureChainStatus`] per
//! feature and one deterministic mission-level root proof hash when the entire
//! tree is verified.
//!
//! Pure values only: no filesystem, clock, network, or database access.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::digest::Sha256;

const LEAF_PROOF_DOMAIN: &[u8] = b"spawn-feature-leaf-proof-v1";
const ROLLUP_PROOF_DOMAIN: &[u8] = b"spawn-feature-rollup-proof-v1";
const MISSION_ROOT_DOMAIN: &[u8] = b"spawn-feature-mission-root-v1";

/// One task's chain-verified execution proof mapped onto a Feature Map node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeafChainProof {
    /// Task identifier producing this proof.
    pub task_id: i64,
    /// Contract baseline commit.
    pub base_commit: String,
    /// Candidate commit sealed in `task.reported`.
    pub candidate_commit: String,
    /// Repository-relative production files changed by the task's handoff.
    pub changed_files: Vec<String>,
    /// Canonical `sha256:...` digest of the task's held contract.
    pub contract_digest: String,
    /// Canonical `sha256:...` digest of the task's sealed handoff.
    pub handoff_digest: String,
    /// Verifier binary/scenario digest when gated.
    pub verifier_digest: Option<String>,
    /// Recorded gate verdict (`accepted`, `rejected`, or `none`).
    pub gate_verdict: String,
    /// Attestation kind (`gate_and_review`, `gate`, `review`, or `unverified`).
    pub attestation_kind: String,
    /// Verifier or reviewer identity that signed acceptance.
    pub attested_by: String,
    /// Whether the required cryptographic signature is present on the record.
    pub has_signature: bool,
    /// Deterministic SHA-256 chain proof binding base, scope, and attestation.
    pub proof_hash: Sha256,
}

impl LeafChainProof {
    /// Whether this leaf proof carries every required cryptographic binding.
    pub fn is_complete_signed(&self) -> bool {
        self.has_signature
            && !self.base_commit.is_empty()
            && !self.candidate_commit.is_empty()
            && !self.contract_digest.is_empty()
            && !self.handoff_digest.is_empty()
            && self.attestation_kind != "unverified"
    }
}

/// Verification chain status derived 1-to-1 for a single Feature Map node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FeatureChainStatus {
    /// Every required child and production dependency and this node's own proof
    /// (for leaves) carry complete chain proofs, yielding `proof_hash`.
    Verified {
        /// Deterministic SHA-256 hash chaining this node's proofs and children.
        proof_hash: Sha256,
        /// Representative baseline commit (single or earliest verified leaf base).
        base_commit: Option<String>,
        /// Sorted, deduplicated production files covered across this node/subtree.
        changed_files: Vec<String>,
        /// Direct child feature identifiers that rolled up into this proof.
        verified_children: Vec<String>,
        /// Leaf task proofs mapped directly to this feature.
        leaf_proofs: Vec<LeafChainProof>,
        /// In-tree `ProductionOnly` dependencies required before this node.
        production_dependencies: Vec<String>,
    },
    /// At least one direct proof, child rollup, or production dependency is missing.
    Pending {
        /// Human-readable reason explaining why this node is not yet chain-verified.
        reason: String,
        /// Direct child feature identifiers still pending chain verification.
        missing_children: Vec<String>,
        /// In-tree `ProductionOnly` dependencies still pending chain verification.
        unverified_dependencies: Vec<String>,
        /// Any partial/unsigned leaf proofs attached to this feature.
        partial_leaf_proofs: Vec<LeafChainProof>,
        /// In-tree `ProductionOnly` dependencies declared for this node.
        production_dependencies: Vec<String>,
    },
}

impl FeatureChainStatus {
    /// Whether this status is [`FeatureChainStatus::Verified`].
    pub const fn is_verified(&self) -> bool {
        matches!(self, Self::Verified { .. })
    }

    /// Hash of this node when verified, else `None`.
    pub const fn proof_hash(&self) -> Option<Sha256> {
        match self {
            Self::Verified { proof_hash, .. } => Some(*proof_hash),
            Self::Pending { .. } => None,
        }
    }
}

/// Caller-supplied Feature Map tree node for [`compute_feature_tree_chain_proofs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureChainNodeInput {
    /// Stable feature identifier matching the Feature Map row.
    pub id: String,
    /// Optional parent feature identifier within the tree.
    pub parent: Option<String>,
    /// Whether this feature is a domain container (`kind == "domain"`).
    pub is_domain: bool,
    /// `ProductionOnly` dependency feature identifiers (`depends_on`, filtered).
    pub production_dependencies: Vec<String>,
    /// Direct task chain proofs matched to this feature.
    pub leaf_proofs: Vec<LeafChainProof>,
}

fn push_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(bytes);
}

fn push_opt_str(buf: &mut Vec<u8>, value: Option<&str>) {
    match value {
        None => push_len_prefixed(buf, &[0]),
        Some(text) => {
            push_len_prefixed(buf, &[1]);
            push_len_prefixed(buf, text.as_bytes());
        }
    }
}

/// Deterministic SHA-256 hash of a leaf task's chain proof.
#[allow(clippy::too_many_arguments)]
pub fn compute_leaf_proof_hash(
    task_id: i64,
    base_commit: &str,
    candidate_commit: &str,
    changed_files: &[String],
    contract_digest: &str,
    handoff_digest: &str,
    verifier_digest: Option<&str>,
    attestation_kind: &str,
) -> Sha256 {
    let sorted_files: BTreeSet<&str> = changed_files.iter().map(String::as_str).collect();
    let mut preimage = Vec::new();
    push_len_prefixed(&mut preimage, LEAF_PROOF_DOMAIN);
    push_len_prefixed(&mut preimage, &task_id.to_be_bytes());
    push_len_prefixed(&mut preimage, base_commit.as_bytes());
    push_len_prefixed(&mut preimage, candidate_commit.as_bytes());
    push_len_prefixed(
        &mut preimage,
        &u64::try_from(sorted_files.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    for file in sorted_files {
        push_len_prefixed(&mut preimage, file.as_bytes());
    }
    push_len_prefixed(&mut preimage, contract_digest.as_bytes());
    push_len_prefixed(&mut preimage, handoff_digest.as_bytes());
    push_opt_str(&mut preimage, verifier_digest);
    push_len_prefixed(&mut preimage, attestation_kind.as_bytes());
    Sha256::of(&preimage)
}

/// Deterministic SHA-256 rollup hash chaining a feature's leaf proofs, child
/// proofs, and production dependency proofs.
pub fn compute_rollup_proof_hash(
    feature_id: &str,
    leaf_hashes: &[Sha256],
    child_hashes: &[(String, Sha256)],
    dep_hashes: &[(String, Sha256)],
) -> Sha256 {
    let mut leaves = leaf_hashes.to_vec();
    leaves.sort();
    leaves.dedup();
    let children: BTreeMap<&str, &Sha256> = child_hashes
        .iter()
        .map(|(id, h)| (id.as_str(), h))
        .collect();
    let deps: BTreeMap<&str, &Sha256> = dep_hashes.iter().map(|(id, h)| (id.as_str(), h)).collect();

    let mut preimage = Vec::new();
    push_len_prefixed(&mut preimage, ROLLUP_PROOF_DOMAIN);
    push_len_prefixed(&mut preimage, feature_id.as_bytes());
    push_len_prefixed(
        &mut preimage,
        &u64::try_from(leaves.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    for h in leaves {
        push_len_prefixed(&mut preimage, h.as_bytes());
    }
    push_len_prefixed(
        &mut preimage,
        &u64::try_from(children.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    for (id, h) in children {
        push_len_prefixed(&mut preimage, id.as_bytes());
        push_len_prefixed(&mut preimage, h.as_bytes());
    }
    push_len_prefixed(
        &mut preimage,
        &u64::try_from(deps.len()).unwrap_or(u64::MAX).to_be_bytes(),
    );
    for (id, h) in deps {
        push_len_prefixed(&mut preimage, id.as_bytes());
        push_len_prefixed(&mut preimage, h.as_bytes());
    }
    Sha256::of(&preimage)
}

/// Compute 1-to-1 [`FeatureChainStatus`] bottom-up across the Feature Map tree.
pub fn compute_feature_tree_chain_proofs(
    nodes: &[FeatureChainNodeInput],
) -> BTreeMap<String, FeatureChainStatus> {
    let by_id: BTreeMap<&str, &FeatureChainNodeInput> =
        nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut children_of: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for node in nodes {
        children_of.entry(node.id.as_str()).or_default();
        if let Some(parent) = &node.parent
            && by_id.contains_key(parent.as_str())
            && parent != &node.id
        {
            children_of
                .entry(parent.as_str())
                .or_default()
                .push(node.id.clone());
        }
    }
    for kids in children_of.values_mut() {
        kids.sort();
        kids.dedup();
    }

    let mut memo: BTreeMap<String, FeatureChainStatus> = BTreeMap::new();
    let mut visiting: BTreeSet<String> = BTreeSet::new();
    for node in nodes {
        eval_node(&node.id, &by_id, &children_of, &mut visiting, &mut memo);
    }
    memo
}

fn sorted_in_tree_deps(
    node: &FeatureChainNodeInput,
    by_id: &BTreeMap<&str, &FeatureChainNodeInput>,
) -> Vec<String> {
    let deps: BTreeSet<String> = node
        .production_dependencies
        .iter()
        .filter(|dep| dep.as_str() != node.id && by_id.contains_key(dep.as_str()))
        .cloned()
        .collect();
    deps.into_iter().collect()
}

fn collect_dep_statuses(
    deps: &[String],
    by_id: &BTreeMap<&str, &FeatureChainNodeInput>,
    children_of: &BTreeMap<&str, Vec<String>>,
    visiting: &mut BTreeSet<String>,
    memo: &mut BTreeMap<String, FeatureChainStatus>,
) -> (Vec<(String, Sha256)>, Vec<String>) {
    let mut dep_hashes = Vec::new();
    let mut unverified_deps = Vec::new();
    for dep in deps {
        let status = eval_node(dep, by_id, children_of, visiting, memo);
        if let Some(h) = status.proof_hash() {
            dep_hashes.push((dep.clone(), h));
        } else {
            unverified_deps.push(dep.clone());
        }
    }
    (dep_hashes, unverified_deps)
}

fn eval_node(
    id: &str,
    by_id: &BTreeMap<&str, &FeatureChainNodeInput>,
    children_of: &BTreeMap<&str, Vec<String>>,
    visiting: &mut BTreeSet<String>,
    memo: &mut BTreeMap<String, FeatureChainStatus>,
) -> FeatureChainStatus {
    if let Some(cached) = memo.get(id) {
        return cached.clone();
    }
    let Some(node) = by_id.get(id).copied() else {
        return FeatureChainStatus::Pending {
            reason: format!("unknown feature node {id}"),
            missing_children: Vec::new(),
            unverified_dependencies: Vec::new(),
            partial_leaf_proofs: Vec::new(),
            production_dependencies: Vec::new(),
        };
    };
    let deps = sorted_in_tree_deps(node, by_id);
    if !visiting.insert(id.to_string()) {
        return FeatureChainStatus::Pending {
            reason: "production dependency cycle".to_string(),
            missing_children: Vec::new(),
            unverified_dependencies: deps.clone(),
            partial_leaf_proofs: node.leaf_proofs.clone(),
            production_dependencies: deps,
        };
    }

    let kids = children_of.get(id).cloned().unwrap_or_default();
    let mut child_hashes = Vec::new();
    let mut missing_children = Vec::new();
    let mut all_files: BTreeSet<String> = BTreeSet::new();
    let mut bases: BTreeSet<String> = BTreeSet::new();

    for kid in &kids {
        let kid_status = eval_node(kid, by_id, children_of, visiting, memo);
        match kid_status {
            FeatureChainStatus::Verified {
                proof_hash,
                base_commit,
                changed_files,
                ..
            } => {
                child_hashes.push((kid.clone(), proof_hash));
                all_files.extend(changed_files);
                if let Some(base) = base_commit {
                    bases.insert(base);
                }
            }
            FeatureChainStatus::Pending { .. } => {
                missing_children.push(kid.clone());
            }
        }
    }

    let (dep_hashes, unverified_dependencies) =
        collect_dep_statuses(&deps, by_id, children_of, visiting, memo);
    visiting.remove(id);

    let signed_leaves: Vec<LeafChainProof> = node
        .leaf_proofs
        .iter()
        .filter(|leaf| leaf.is_complete_signed())
        .cloned()
        .collect();
    for leaf in &signed_leaves {
        bases.insert(leaf.base_commit.clone());
        all_files.extend(leaf.changed_files.iter().cloned());
    }

    let status = resolve_node_status(
        node,
        &kids,
        signed_leaves,
        missing_children,
        unverified_dependencies,
        &child_hashes,
        &dep_hashes,
        deps,
        bases,
        all_files,
    );
    memo.insert(id.to_string(), status.clone());
    status
}

#[allow(clippy::too_many_arguments)]
fn resolve_node_status(
    node: &FeatureChainNodeInput,
    kids: &[String],
    signed_leaves: Vec<LeafChainProof>,
    missing_children: Vec<String>,
    unverified_dependencies: Vec<String>,
    child_hashes: &[(String, Sha256)],
    dep_hashes: &[(String, Sha256)],
    deps: Vec<String>,
    bases: BTreeSet<String>,
    all_files: BTreeSet<String>,
) -> FeatureChainStatus {
    let has_kids = !kids.is_empty();
    let needs_leaf = !has_kids && !node.is_domain;
    if has_kids && !missing_children.is_empty() {
        return FeatureChainStatus::Pending {
            reason: format!(
                "waiting on child chain proofs: {}",
                missing_children.join(", ")
            ),
            missing_children,
            unverified_dependencies,
            partial_leaf_proofs: node.leaf_proofs.clone(),
            production_dependencies: deps,
        };
    }
    if needs_leaf && signed_leaves.is_empty() {
        let reason = if node.leaf_proofs.is_empty() {
            "no signed task chain proof bound to this capability".to_string()
        } else {
            "task chain proof is missing required signature or sealed handoff".to_string()
        };
        return FeatureChainStatus::Pending {
            reason,
            missing_children,
            unverified_dependencies,
            partial_leaf_proofs: node.leaf_proofs.clone(),
            production_dependencies: deps,
        };
    }
    if !unverified_dependencies.is_empty() {
        return FeatureChainStatus::Pending {
            reason: format!(
                "waiting on production dependencies: {}",
                unverified_dependencies.join(", ")
            ),
            missing_children,
            unverified_dependencies,
            partial_leaf_proofs: node.leaf_proofs.clone(),
            production_dependencies: deps,
        };
    }
    if !has_kids && node.is_domain && signed_leaves.is_empty() {
        return FeatureChainStatus::Pending {
            reason: "domain has no verified children or bound chain proof".to_string(),
            missing_children,
            unverified_dependencies,
            partial_leaf_proofs: node.leaf_proofs.clone(),
            production_dependencies: deps,
        };
    }

    let leaf_hashes: Vec<Sha256> = signed_leaves.iter().map(|leaf| leaf.proof_hash).collect();
    let verified_children: Vec<String> = child_hashes.iter().map(|(id, _)| id.clone()).collect();
    let proof_hash = compute_rollup_proof_hash(&node.id, &leaf_hashes, child_hashes, dep_hashes);
    FeatureChainStatus::Verified {
        proof_hash,
        base_commit: bases.into_iter().next(),
        changed_files: all_files.into_iter().collect(),
        verified_children,
        leaf_proofs: signed_leaves,
        production_dependencies: deps,
    }
}

/// Deterministic mission root proof hash when every node in `statuses` is verified.
pub fn compute_mission_root_proof_hash(
    statuses: &BTreeMap<String, FeatureChainStatus>,
) -> Option<Sha256> {
    if statuses.is_empty() || !statuses.values().all(FeatureChainStatus::is_verified) {
        return None;
    }
    let mut preimage = Vec::new();
    push_len_prefixed(&mut preimage, MISSION_ROOT_DOMAIN);
    push_len_prefixed(
        &mut preimage,
        &u64::try_from(statuses.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    for (id, status) in statuses {
        if let Some(hash) = status.proof_hash() {
            push_len_prefixed(&mut preimage, id.as_bytes());
            push_len_prefixed(&mut preimage, hash.as_bytes());
        }
    }
    Some(Sha256::of(&preimage))
}
