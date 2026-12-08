//! `spawn context export-chain --tasks <id1[,id2,...]> [--cas-dir <dir>]`:
//! assemble a verifiable [`ChainBundle`] JSON directly from persisted
//! PostgreSQL coordination records (`coord_contracts`, `spawn_events`,
//! `spawn_snapshots`) and D6 CAS trees for consumption by
//! `spawn context verify-chain --trust-anchors <file> -`.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use spawn_core::coord::{
    BaseRef, Canonical, ChainAttestation, ChainBundle, ChainLink, ChainReceipt, ChainViolation,
    Invariant, MergeCandidateBinding, MerkleFileChange, NonEmpty, ProductionSource, ProofInputs,
    ProtectedList, RepoPath, ResultMerge, Sha256, SplitEdge, TaskContract, Text, TrustPolicy,
    compute_proof_digest,
};
use spawn_postgres::{PostgresStore, TaskAcceptanceEvidence, TaskChainEvidence};

use super::verify_chain::MAX_CHAIN_BUNDLE_BYTES;
use crate::coord_store::cas::ContextCas;
use crate::coord_store::keys::{
    compute_d6_merkle_changes, open_existing_d6_cas, read_d6_production_sources,
};

/// Usage text for `spawn context export-chain`.
pub(crate) const EXPORT_CHAIN_USAGE: &str =
    "usage: spawn context export-chain --tasks <id1[,id2,...]> [--cas-dir <dir>]
      (assembles a self-contained ChainBundle JSON from persisted PG contracts, sealed
       handoffs, signed acceptance records, D6 Merkle diffs/sources, and protected lists
       for `spawn context verify-chain --trust-anchors <file> -`)";

/// Assemble a [`ChainBundle`] from persisted [`TaskChainEvidence`] slices,
/// base-to-result Merkle diffs, D6 production source snapshots, digest-verified
/// protected-path lists, non-link parent/sibling contracts, and [`SplitEdge`]s.
pub(crate) fn build_bundle(
    evidences: &[TaskChainEvidence],
    merkle_by_task: &[Vec<MerkleFileChange>],
    sources_by_task: &[Vec<ProductionSource>],
    protected_lists: BTreeMap<Sha256, String>,
    parent_contracts: Vec<TaskContract>,
    splits: Vec<SplitEdge>,
) -> Result<ChainBundle, String> {
    if evidences.is_empty() {
        return Err("at least one task is required to export a chain bundle".to_string());
    }
    if evidences.len() != merkle_by_task.len() || evidences.len() != sources_by_task.len() {
        return Err(format!(
            "evidence count ({}) does not match merkle ({}) / source ({}) slices",
            evidences.len(),
            merkle_by_task.len(),
            sources_by_task.len()
        ));
    }
    let anchor = evidences[0].held.contract.base.clone();
    let mut links = Vec::with_capacity(evidences.len());
    for ((evidence, merkle_changes), sources) in
        evidences.iter().zip(merkle_by_task).zip(sources_by_task)
    {
        let task = evidence.held.contract.task;
        let producer = Text::new(&evidence.producer)
            .map_err(|error| format!("task {task} producer {:?}: {error}", evidence.producer))?;
        let attestation = attestation_for(evidence)?;
        let result = BaseRef {
            commit: evidence.result_commit.clone(),
            snapshot: evidence.result_snapshot,
        };
        let result_merge = merge_binding_for(evidence)?;
        let proof = compute_proof_digest(&ProofInputs {
            contract: &evidence.held.digest,
            handoff: &evidence.handoff_digest,
            result: &result,
            result_merge: &result_merge,
            producer: &producer,
            attestation: &attestation,
            merkle_changes,
            sources,
        })
        .map_err(|error| format!("task {task} proof digest: {error}"))?;
        links.push(ChainLink {
            contract: evidence.held.contract.clone(),
            handoff: evidence.handoff.clone(),
            result,
            result_merge,
            producer,
            attestation,
            proof,
            merkle_changes: merkle_changes.clone(),
            touched_production_sources: sources.clone(),
        });
    }
    let links = NonEmpty::new(links).map_err(|error| format!("chain links: {error}"))?;
    Ok(ChainBundle {
        anchor,
        links,
        parent_contracts,
        splits,
        protected_paths: Vec::new(),
        protected_lists,
    })
}

fn merge_binding_for(evidence: &TaskChainEvidence) -> Result<ResultMerge, String> {
    if evidence.result_commit == evidence.handoff.commit {
        if evidence.judged_base == evidence.held.contract.base {
            return Ok(ResultMerge::Direct {});
        }
        return Ok(ResultMerge::Rebased {
            judged_base: evidence.judged_base.clone(),
        });
    }
    let result_parents = NonEmpty::new(evidence.result_parents.clone()).map_err(|error| {
        format!(
            "task {} merge result parents: {error}",
            evidence.held.contract.task
        )
    })?;
    Ok(ResultMerge::Merged(MergeCandidateBinding {
        base_snapshot: evidence.held.contract.base.snapshot,
        judged_base: evidence.judged_base.clone(),
        handoff_commit: evidence.handoff.commit.clone(),
        handoff_snapshot: evidence.handoff_snapshot,
        result_parents,
    }))
}

fn attestation_for(evidence: &TaskChainEvidence) -> Result<ChainAttestation, String> {
    let task = evidence.held.contract.task;
    match &evidence.acceptance {
        TaskAcceptanceEvidence::Unverified => Ok(ChainAttestation::Unverified {}),
        TaskAcceptanceEvidence::Gate {
            verifier,
            verifier_digest,
            evidence_digest,
            signature,
        } => Ok(ChainAttestation::Gate {
            verifier: Text::new(verifier)
                .map_err(|error| format!("task {task} verifier {verifier:?}: {error}"))?,
            verifier_digest: *verifier_digest,
            evidence_digest: *evidence_digest,
            signature: Text::new(signature)
                .map_err(|error| format!("task {task} gate signature: {error}"))?,
        }),
        TaskAcceptanceEvidence::Review {
            reviewer,
            evidence_digest,
            signature,
        } => Ok(ChainAttestation::Review {
            reviewer: Text::new(reviewer)
                .map_err(|error| format!("task {task} reviewer {reviewer:?}: {error}"))?,
            evidence_digest: *evidence_digest,
            signature: Text::new(signature)
                .map_err(|error| format!("task {task} review signature: {error}"))?,
        }),
        TaskAcceptanceEvidence::GateAndReview {
            verifier,
            verifier_digest,
            gate_evidence_digest,
            gate_signature,
            reviewer,
            review_evidence_digest,
            review_signature,
        } => Ok(ChainAttestation::GateAndReview {
            verifier: Text::new(verifier)
                .map_err(|error| format!("task {task} verifier {verifier:?}: {error}"))?,
            verifier_digest: *verifier_digest,
            gate_evidence_digest: *gate_evidence_digest,
            gate_signature: Text::new(gate_signature)
                .map_err(|error| format!("task {task} gate signature: {error}"))?,
            reviewer: Text::new(reviewer)
                .map_err(|error| format!("task {task} reviewer {reviewer:?}: {error}"))?,
            review_evidence_digest: *review_evidence_digest,
            review_signature: Text::new(review_signature)
                .map_err(|error| format!("task {task} review signature: {error}"))?,
        }),
    }
}

fn parse_tasks(raw: &str) -> Result<Vec<i64>, String> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        let id: i64 = trimmed
            .parse()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| format!("--tasks expects positive task ids, not {part:?}"))?;
        if !seen.insert(id) {
            return Err(format!("duplicate task id {id} in --tasks"));
        }
        ids.push(id);
    }
    if ids.is_empty() {
        return Err("--tasks requires at least one task id".to_string());
    }
    Ok(ids)
}

fn load_protected_lists(
    context_cas: &ContextCas,
    evidences: &[TaskChainEvidence],
) -> Result<BTreeMap<Sha256, String>, String> {
    let mut out = BTreeMap::new();
    for evidence in evidences {
        let task = evidence.held.contract.task;
        for invariant in &evidence.held.contract.invariants {
            let Invariant::ProtectedPathsUntouched { list } = invariant else {
                continue;
            };
            if out.contains_key(list) {
                continue;
            }
            let bytes = context_cas
                .get(list)?
                .ok_or_else(|| format!("task {task} protected list {list} is missing from CAS"))?;
            let actual = Sha256::of(&bytes);
            if actual != *list {
                return Err(format!(
                    "protected list {list} hashes to {actual} in context CAS"
                ));
            }
            let _ = ProtectedList::parse(&bytes)
                .map_err(|error| format!("protected list {list} invalid: {error}"))?;
            let text = String::from_utf8(bytes)
                .map_err(|_| format!("protected list {list} is not valid UTF-8"))?;
            out.insert(*list, text);
        }
    }
    Ok(out)
}

#[cfg(test)]
std::thread_local! {
    static TEST_TRUST_POLICY: std::cell::RefCell<Option<TrustPolicy>> =
        const { std::cell::RefCell::new(None) };
}

/// Temporarily bind `trust` as the current thread's trust policy in unit tests,
/// avoiding process-wide `env::set_var` (which is forbidden unsafe code).
#[cfg(test)]
pub(crate) fn with_test_trust_policy<T>(trust: &TrustPolicy, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<TrustPolicy>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_TRUST_POLICY.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let prev = TEST_TRUST_POLICY.with(|slot| slot.borrow_mut().replace(trust.clone()));
    let _reset = Reset(prev);
    f()
}

/// Derive a 32-byte Ed25519 public key from `seed` for unit tests outside `coord_cli`
/// (e.g. `integrate::landing` which cannot reference `spawn_node_proto`).
#[cfg(test)]
pub(crate) fn test_ed25519_public_key(seed: &[u8; 32]) -> [u8; 32] {
    spawn_node_proto::SigningKey::from_seed(seed)
        .expect("ed25519 seed")
        .public_key()
        .0
}

/// Sign `msg` with the Ed25519 key derived from `seed`, returning unpadded base64url.
#[cfg(test)]
pub(crate) fn test_ed25519_sign_b64u(seed: &[u8; 32], msg: &[u8]) -> String {
    spawn_node_proto::SigningKey::from_seed(seed)
        .expect("ed25519 seed")
        .sign_b64u(msg)
}

/// Load the out-of-bundle Ed25519 trust policy from `SPAWN_TRUST_ANCHORS_FILE`
/// when configured. Returns `Ok(None)` when unset; fails closed on unreadable
/// or invalid trust policy files.
pub(crate) fn configured_trust_policy() -> Result<Option<TrustPolicy>, String> {
    #[cfg(test)]
    if let Some(trust) = TEST_TRUST_POLICY.with(|slot| slot.borrow().clone()) {
        return Ok(Some(trust));
    }
    let Some(raw) = crate::config::env_value("SPAWN_TRUST_ANCHORS_FILE") else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    crate::coord_store::keys::load_trust_policy(std::path::Path::new(trimmed)).map(Some)
}

fn format_chain_violations(violations: &[ChainViolation]) -> String {
    const MAX_SHOWN: usize = 4;
    let shown: Vec<String> = violations
        .iter()
        .take(MAX_SHOWN)
        .map(|violation| {
            serde_json::to_string(violation).unwrap_or_else(|_| format!("{violation:?}"))
        })
        .collect();
    if violations.len() > MAX_SHOWN {
        format!(
            "{} (+{} more)",
            shown.join("; "),
            violations.len() - MAX_SHOWN
        )
    } else {
        shown.join("; ")
    }
}

/// Classification of a coordination chain verification failure: cryptographic
/// policy/signature/merkle rejections are deterministic for a fixed
/// `(task, contract, handoff, verifier, gate, trust, cas_dir)` tuple, whereas
/// database and CAS storage I/O failures are transient and never cached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskChainVerifyError {
    Cryptographic(String),
    Transient(String),
}

impl TaskChainVerifyError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::Cryptographic(msg) | Self::Transient(msg) => msg,
        }
    }
}

fn crypto_refuse(task_id: i64, msg: impl std::fmt::Display) -> TaskChainVerifyError {
    TaskChainVerifyError::Cryptographic(format!("verify_chain refused task #{task_id}: {msg}"))
}

fn verify_bundle_against_trust(
    task_id: i64,
    bundle: &ChainBundle,
    trust: &TrustPolicy,
) -> Result<ChainReceipt, TaskChainVerifyError> {
    spawn_core::coord::verify_chain(bundle, trust, crate::coord_store::keys::verify_ed25519_raw)
        .map_err(|violations| crypto_refuse(task_id, format_chain_violations(&violations)))
}

fn cross_bind_link(
    task_id: i64,
    evidence: &TaskChainEvidence,
    link: &ChainLink,
) -> Result<(), TaskChainVerifyError> {
    if link.contract.task != task_id {
        return Err(crypto_refuse(
            task_id,
            format!(
                "persisted ChainBundle contract binds task #{}, not #{task_id}",
                link.contract.task
            ),
        ));
    }
    let contract_digest = link
        .contract
        .digest()
        .map_err(|error| crypto_refuse(task_id, format!("persisted contract digest: {error}")))?;
    if contract_digest != evidence.held.digest {
        return Err(crypto_refuse(
            task_id,
            format!(
                "persisted contract digest {contract_digest} does not match PG {}",
                evidence.held.digest
            ),
        ));
    }
    let handoff_digest = link
        .handoff
        .digest()
        .map_err(|error| crypto_refuse(task_id, format!("persisted handoff digest: {error}")))?;
    if handoff_digest != evidence.handoff_digest {
        return Err(crypto_refuse(
            task_id,
            format!(
                "persisted handoff digest {handoff_digest} does not match PG {}",
                evidence.handoff_digest
            ),
        ));
    }
    if link.result.commit != evidence.result_commit
        || link.result.snapshot != evidence.result_snapshot
    {
        return Err(crypto_refuse(
            task_id,
            format!(
                "persisted result {}:{} does not match PG {}:{}",
                link.result.commit.as_str(),
                link.result.snapshot,
                evidence.result_commit.as_str(),
                evidence.result_snapshot
            ),
        ));
    }
    let expected_merge =
        merge_binding_for(evidence).map_err(|error| crypto_refuse(task_id, error))?;
    if link.result_merge != expected_merge {
        return Err(crypto_refuse(
            task_id,
            "persisted result_merge does not match live PG evidence",
        ));
    }
    if link.producer.as_str() != evidence.producer {
        return Err(crypto_refuse(
            task_id,
            format!(
                "persisted producer {:?} does not match PG {:?}",
                link.producer.as_str(),
                evidence.producer
            ),
        ));
    }
    let expected_attestation =
        attestation_for(evidence).map_err(|error| crypto_refuse(task_id, error))?;
    if link.attestation != expected_attestation {
        return Err(crypto_refuse(
            task_id,
            "persisted attestation does not match live PG evidence",
        ));
    }
    Ok(())
}

fn cross_bind_split_provenance(
    task_id: i64,
    bundle: &ChainBundle,
    expected_parents: &[TaskContract],
    expected_splits: &[SplitEdge],
) -> Result<(), TaskChainVerifyError> {
    let mut actual_splits: BTreeMap<Sha256, &SplitEdge> = BTreeMap::new();
    for edge in &bundle.splits {
        if actual_splits.insert(edge.parent_contract, edge).is_some() {
            return Err(crypto_refuse(
                task_id,
                format!(
                    "persisted ChainBundle contains duplicate SplitEdge for {}",
                    edge.parent_contract
                ),
            ));
        }
    }
    let mut exp_splits: BTreeMap<Sha256, &SplitEdge> = BTreeMap::new();
    for edge in expected_splits {
        exp_splits.insert(edge.parent_contract, edge);
    }
    if actual_splits.len() != exp_splits.len()
        || actual_splits
            .iter()
            .any(|(parent, edge)| exp_splits.get(parent) != Some(edge))
    {
        return Err(crypto_refuse(
            task_id,
            "persisted ChainBundle splits do not match live PG coord_splits",
        ));
    }

    let mut link_digests = BTreeSet::new();
    for link in bundle.links.iter() {
        let digest = link.contract.digest().map_err(|error| {
            crypto_refuse(task_id, format!("persisted link contract digest: {error}"))
        })?;
        link_digests.insert(digest);
    }
    let mut actual_parents: BTreeMap<Sha256, &TaskContract> = BTreeMap::new();
    for contract in &bundle.parent_contracts {
        let digest = contract.digest().map_err(|error| {
            crypto_refuse(
                task_id,
                format!("persisted parent contract digest: {error}"),
            )
        })?;
        if link_digests.contains(&digest) {
            return Err(crypto_refuse(
                task_id,
                format!("persisted ChainBundle parent_contracts duplicates link {digest}"),
            ));
        }
        if actual_parents.insert(digest, contract).is_some() {
            return Err(crypto_refuse(
                task_id,
                format!("persisted ChainBundle parent_contracts duplicates {digest}"),
            ));
        }
    }
    let mut exp_parents: BTreeMap<Sha256, &TaskContract> = BTreeMap::new();
    for contract in expected_parents {
        let digest = contract.digest().map_err(|error| {
            crypto_refuse(task_id, format!("PG parent contract digest: {error}"))
        })?;
        exp_parents.insert(digest, contract);
    }
    if actual_parents.len() != exp_parents.len()
        || actual_parents
            .iter()
            .any(|(digest, contract)| exp_parents.get(digest) != Some(contract))
    {
        return Err(crypto_refuse(
            task_id,
            "persisted ChainBundle parent_contracts do not match live PG coord_contracts",
        ));
    }
    Ok(())
}

fn cross_bind_persisted_bundle(
    task_id: i64,
    evidence: &TaskChainEvidence,
    expected_parents: &[TaskContract],
    expected_splits: &[SplitEdge],
    bundle: &ChainBundle,
) -> Result<(), TaskChainVerifyError> {
    let [link] = bundle.links.as_slice() else {
        return Err(crypto_refuse(
            task_id,
            format!(
                "persisted ChainBundle has {} links, expected 1",
                bundle.links.len()
            ),
        ));
    };
    cross_bind_link(task_id, evidence, link)?;
    cross_bind_split_provenance(task_id, bundle, expected_parents, expected_splits)
}

fn decode_persisted_bundle(
    task_id: i64,
    raw_bundle: &serde_json::Value,
) -> Result<ChainBundle, TaskChainVerifyError> {
    let raw_bytes = serde_json::to_vec(raw_bundle).map_err(|error| {
        crypto_refuse(
            task_id,
            format!("persisted ChainBundle serialization: {error}"),
        )
    })?;
    if raw_bytes.len() > MAX_CHAIN_BUNDLE_BYTES {
        return Err(crypto_refuse(
            task_id,
            format!(
                "persisted ChainBundle is {} bytes, exceeding the {MAX_CHAIN_BUNDLE_BYTES}-byte limit",
                raw_bytes.len()
            ),
        ));
    }
    serde_json::from_slice(&raw_bytes).map_err(|error| {
        crypto_refuse(task_id, format!("malformed persisted ChainBundle: {error}"))
    })
}

#[cfg(test)]
fn verify_persisted_bundle_against_evidence(
    task_id: i64,
    evidence: &TaskChainEvidence,
    expected_parents: &[TaskContract],
    expected_splits: &[SplitEdge],
    persisted_digest: &str,
    raw_bundle: &serde_json::Value,
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
    let bundle = decode_persisted_bundle(task_id, raw_bundle)?;
    cross_bind_persisted_bundle(
        task_id,
        evidence,
        expected_parents,
        expected_splits,
        &bundle,
    )?;
    let receipt = verify_bundle_against_trust(task_id, &bundle, trust)?;
    if receipt.chain_digest.to_string() != persisted_digest {
        return Err(crypto_refuse(
            task_id,
            format!(
                "persisted chain_digest {persisted_digest} does not match verified {}",
                receipt.chain_digest
            ),
        ));
    }
    Ok((bundle, receipt))
}

/// Serialize `bundle` within [`MAX_CHAIN_BUNDLE_BYTES`] and upsert it in
/// `coord_chain_bundles` for thin control-plane verification.
pub(crate) fn persist_verified_chain_bundle(
    store: &PostgresStore,
    task_id: i64,
    bundle: &ChainBundle,
    receipt: &ChainReceipt,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(bundle)
        .map_err(|error| format!("serialize chain bundle for task #{task_id}: {error}"))?;
    if bytes.len() > MAX_CHAIN_BUNDLE_BYTES {
        return Err(format!(
            "chain bundle for task #{task_id} is {} bytes, exceeding the {MAX_CHAIN_BUNDLE_BYTES}-byte limit",
            bytes.len()
        ));
    }
    let bundle_val: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("decode chain bundle JSON for task #{task_id}: {error}"))?;
    store
        .save_chain_bundle(task_id, &receipt.chain_digest.to_string(), &bundle_val)
        .map_err(|error| format!("persist chain bundle for task #{task_id}: {error}"))
}

fn validate_ordered_task_ids(ordered_task_ids: &[i64]) -> Result<(), TaskChainVerifyError> {
    if ordered_task_ids.is_empty() {
        return Err(TaskChainVerifyError::Cryptographic(
            "verify_mission_chain requires at least one task id".to_string(),
        ));
    }
    let mut seen = HashSet::with_capacity(ordered_task_ids.len());
    for &task_id in ordered_task_ids {
        if task_id <= 0 {
            return Err(crypto_refuse(task_id, "task id must be positive"));
        }
        if !seen.insert(task_id) {
            return Err(crypto_refuse(
                task_id,
                "duplicate task id in mission chain sequence",
            ));
        }
    }
    Ok(())
}

fn verify_mission_chain_cas(
    cas_dir: &std::path::Path,
    ordered_task_ids: &[i64],
    evidences: &[TaskChainEvidence],
    expected_parents: Vec<TaskContract>,
    expected_splits: Vec<SplitEdge>,
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
    let cas_merkle = open_existing_d6_cas(cas_dir).map_err(TaskChainVerifyError::Transient)?;
    let context_cas = ContextCas::open(cas_dir).map_err(TaskChainVerifyError::Transient)?;
    let mut merkle_by_task = Vec::with_capacity(evidences.len());
    let mut sources_by_task = Vec::with_capacity(evidences.len());
    for (&task_id, evidence) in ordered_task_ids.iter().zip(evidences) {
        let merkle_changes = compute_d6_merkle_changes(
            &cas_merkle,
            &evidence.judged_base_tree,
            &evidence.result_tree,
        )
        .map_err(TaskChainVerifyError::Transient)?;
        let sources = read_d6_production_sources(
            &cas_merkle,
            task_id,
            &evidence.result_tree,
            &merkle_changes,
        )
        .map_err(TaskChainVerifyError::Transient)?;
        merkle_by_task.push(merkle_changes);
        sources_by_task.push(sources);
    }
    let protected_lists =
        load_protected_lists(&context_cas, evidences).map_err(TaskChainVerifyError::Transient)?;
    let bundle = build_bundle(
        evidences,
        &merkle_by_task,
        &sources_by_task,
        protected_lists,
        expected_parents,
        expected_splits,
    )
    .map_err(TaskChainVerifyError::Transient)?;
    let receipt = verify_bundle_against_trust(ordered_task_ids[0], &bundle, trust)?;
    Ok((bundle, receipt))
}

fn verify_mission_chain_thin(
    store: &PostgresStore,
    ordered_task_ids: &[i64],
    evidences: &[TaskChainEvidence],
    expected_parents: Vec<TaskContract>,
    expected_splits: Vec<SplitEdge>,
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
    let mut links = Vec::with_capacity(ordered_task_ids.len());
    let mut protected_paths_set: BTreeSet<RepoPath> = BTreeSet::new();
    let mut protected_lists: BTreeMap<Sha256, String> = BTreeMap::new();
    for (&task_id, evidence) in ordered_task_ids.iter().zip(evidences) {
        let (persisted_digest, raw_bundle) = store
            .get_chain_bundle(task_id)
            .map_err(|error| {
                TaskChainVerifyError::Transient(format!(
                    "chain bundle query for task #{task_id}: {error}"
                ))
            })?
            .ok_or_else(|| {
                TaskChainVerifyError::Transient(format!(
                    "task #{task_id} has no persisted ChainBundle for thin control-plane verification"
                ))
            })?;
        let (task_parents, task_splits) = store
            .get_split_provenance_for_contracts(&[evidence.held.digest])
            .map_err(|error| {
                TaskChainVerifyError::Transient(format!(
                    "split provenance query for task #{task_id}: {error}"
                ))
            })?;
        let single_bundle = decode_persisted_bundle(task_id, &raw_bundle)?;
        cross_bind_persisted_bundle(
            task_id,
            evidence,
            &task_parents,
            &task_splits,
            &single_bundle,
        )?;
        let _: Sha256 = persisted_digest.parse().map_err(|error| {
            crypto_refuse(
                task_id,
                format!("invalid persisted chain_digest {persisted_digest:?}: {error}"),
            )
        })?;
        if ordered_task_ids.len() == 1
            || single_bundle.links[0].judged_base() == &single_bundle.links[0].contract.base
        {
            let single_receipt = verify_bundle_against_trust(task_id, &single_bundle, trust)?;
            if single_receipt.chain_digest.to_string() != persisted_digest {
                return Err(crypto_refuse(
                    task_id,
                    format!(
                        "persisted chain_digest {persisted_digest} does not match verified {}",
                        single_receipt.chain_digest
                    ),
                ));
            }
            if ordered_task_ids.len() == 1 {
                return Ok((single_bundle, single_receipt));
            }
        }
        protected_paths_set.extend(single_bundle.protected_paths);
        for (list_digest, list_body) in single_bundle.protected_lists {
            if let Some(existing) = protected_lists.get(&list_digest)
                && existing != &list_body
            {
                return Err(crypto_refuse(
                    task_id,
                    format!("conflicting protected_lists payload for {list_digest}"),
                ));
            }
            protected_lists.insert(list_digest, list_body);
        }
        links.push(single_bundle.links[0].clone());
    }

    let links = NonEmpty::new(links)
        .map_err(|error| crypto_refuse(ordered_task_ids[0], format!("chain links: {error}")))?;
    let combined = ChainBundle {
        anchor: links[0].contract.base.clone(),
        links,
        parent_contracts: expected_parents,
        splits: expected_splits,
        protected_paths: protected_paths_set.into_iter().collect(),
        protected_lists,
    };
    let receipt = verify_bundle_against_trust(ordered_task_ids[0], &combined, trust)?;
    Ok((combined, receipt))
}

fn verify_mission_chain_inner(
    store: &PostgresStore,
    cas_dir: Option<&std::path::Path>,
    ordered_task_ids: &[i64],
    expected_single_candidate: Option<&str>,
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
    validate_ordered_task_ids(ordered_task_ids)?;
    let maybe_evidences = store
        .task_chain_evidences(ordered_task_ids)
        .map_err(|error| {
            TaskChainVerifyError::Transient(format!("chain evidence query: {error}"))
        })?;
    let mut evidences = Vec::with_capacity(ordered_task_ids.len());
    for (&task_id, opt_ev) in ordered_task_ids.iter().zip(maybe_evidences) {
        let ev = opt_ev.ok_or_else(|| {
            TaskChainVerifyError::Transient(format!(
                "task #{task_id} has no contract or sealed handoff"
            ))
        })?;
        evidences.push(ev);
    }
    if let Some(cand) = expected_single_candidate
        && ordered_task_ids.len() == 1
        && evidences[0].result_commit.as_str() != cand
    {
        return Err(crypto_refuse(
            ordered_task_ids[0],
            format!(
                "chain result commit {} does not match landing candidate {cand}",
                evidences[0].result_commit.as_str()
            ),
        ));
    }

    let link_digests: Vec<Sha256> = evidences.iter().map(|ev| ev.held.digest).collect();
    let (expected_parents, expected_splits) = store
        .get_split_provenance_for_contracts(&link_digests)
        .map_err(|error| {
            TaskChainVerifyError::Transient(format!("split provenance query: {error}"))
        })?;

    if let Some(dir) = cas_dir.filter(|d| d.join(spawn_cas::CAS_MARKER).is_file()) {
        return verify_mission_chain_cas(
            dir,
            ordered_task_ids,
            &evidences,
            expected_parents,
            expected_splits,
            trust,
        );
    }
    verify_mission_chain_thin(
        store,
        ordered_task_ids,
        &evidences,
        expected_parents,
        expected_splits,
        trust,
    )
}

/// Assemble (from PG + local D6 CAS) or load (from PG `coord_chain_bundles` on
/// a thin control plane without local D6 CAS) and cryptographically verify an
/// ordered multi-link mission chain `[0..n]` in ONE [`spawn_core::coord::verify_chain`]
/// call so any continuity break, split tampering, or snapshot equivocation
/// fails closed.
#[allow(dead_code)]
pub(crate) fn verify_mission_chain_classified(
    store: &PostgresStore,
    cas_dir: Option<&std::path::Path>,
    ordered_task_ids: &[i64],
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
    verify_mission_chain_inner(store, cas_dir, ordered_task_ids, None, trust)
}

/// Assemble (from PG + local D6 CAS) or load (from PG `coord_chain_bundles` on
/// a thin control plane without local D6 CAS) and cryptographically verify
/// `task_id`'s coordination chain against `trust`, distinguishing deterministic
/// cryptographic rejections from transient PG/CAS I/O errors.
pub(crate) fn verify_task_chain_classified(
    store: &PostgresStore,
    cas_dir: Option<&std::path::Path>,
    task_id: i64,
    expected_candidate: Option<&str>,
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
    verify_mission_chain_inner(store, cas_dir, &[task_id], expected_candidate, trust)
}

/// Assemble or load and cryptographically verify `task_id`'s coordination chain
/// against `trust`. Refuses candidate mismatches or any
/// `spawn_core::coord::verify_chain` violation fail-closed.
pub(crate) fn verify_task_chain(
    store: &PostgresStore,
    cas_dir: Option<&std::path::Path>,
    task_id: i64,
    expected_candidate: Option<&str>,
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), String> {
    verify_task_chain_classified(store, cas_dir, task_id, expected_candidate, trust)
        .map_err(TaskChainVerifyError::into_message)
}

/// Execute `spawn context export-chain --tasks ...`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let flags = crate::Flags::parse(rest)?;
    for name in flags.names() {
        if !matches!(name, "tasks" | "cas-dir") {
            return Err(format!("unknown flag --{name}\n{EXPORT_CHAIN_USAGE}"));
        }
    }
    let raw_tasks = flags
        .get("tasks")
        .ok_or_else(|| format!("--tasks is required\n{EXPORT_CHAIN_USAGE}"))?;
    let task_ids = parse_tasks(&raw_tasks)?;
    let cas_dir = ContextCas::locate(flags.get("cas-dir").as_deref())?;
    let cas_merkle = open_existing_d6_cas(&cas_dir)?;
    let context_cas = ContextCas::open(&cas_dir)?;
    let store = crate::open_store()?;
    let maybe_evidences = store
        .task_chain_evidences(&task_ids)
        .map_err(|error| format!("chain evidence query: {error}"))?;
    let mut evidences = Vec::with_capacity(task_ids.len());
    let mut merkle_by_task = Vec::with_capacity(task_ids.len());
    let mut sources_by_task = Vec::with_capacity(task_ids.len());
    for (id, opt_ev) in task_ids.into_iter().zip(maybe_evidences) {
        let evidence =
            opt_ev.ok_or_else(|| format!("task {id} has no contract or sealed handoff"))?;
        let merkle_changes = compute_d6_merkle_changes(
            &cas_merkle,
            &evidence.judged_base_tree,
            &evidence.result_tree,
        )?;
        let sources =
            read_d6_production_sources(&cas_merkle, id, &evidence.result_tree, &merkle_changes)?;
        evidences.push(evidence);
        merkle_by_task.push(merkle_changes);
        sources_by_task.push(sources);
    }
    let protected_lists = load_protected_lists(&context_cas, &evidences)?;
    let link_digests: Vec<Sha256> = evidences.iter().map(|ev| ev.held.digest).collect();
    let (parent_contracts, splits) = store
        .get_split_provenance_for_contracts(&link_digests)
        .map_err(|error| format!("split provenance query: {error}"))?;
    let bundle = build_bundle(
        &evidences,
        &merkle_by_task,
        &sources_by_task,
        protected_lists,
        parent_contracts,
        splits,
    )?;
    let json = serde_json::to_string_pretty(&bundle).map_err(|error| error.to_string())?;
    if json.len() + 1 > MAX_CHAIN_BUNDLE_BYTES {
        return Err(format!(
            "exported chain bundle is {} bytes, exceeding the {MAX_CHAIN_BUNDLE_BYTES}-byte limit",
            json.len() + 1
        ));
    }
    println!("{json}");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use spawn_core::coord::{
        Acceptance, AttestationKind, AttestationStatement, ChainViolation, ContextRef,
        FileLockLease, HandoffPacket, LeaseMode, LeasePath, Outcome, RepoPath,
        ReviewAttestationStatement, TaskContract, TrustPolicy, attestation_statement_bytes,
        merkle_changes_digest, review_attestation_statement_bytes, verify_chain,
    };
    use spawn_core::id::CommitId;
    use spawn_node_proto::SigningKey;
    use spawn_postgres::HeldContract;

    use super::*;
    use crate::coord_store::keys::verify_ed25519_raw;

    fn test_signing_key(seed_byte: u8) -> SigningKey {
        SigningKey::from_seed(&[seed_byte; 32]).expect("signing key")
    }

    fn sign_link_statement(
        key: &SigningKey,
        ev: &TaskChainEvidence,
        merkle: &[MerkleFileChange],
        signer: &str,
        kind: AttestationKind,
    ) -> String {
        let stmt = AttestationStatement {
            contract: ev.held.digest,
            handoff: ev.handoff_digest,
            producer: Text::new(&ev.producer).expect("producer"),
            result: BaseRef {
                commit: ev.result_commit.clone(),
                snapshot: ev.result_snapshot,
            },
            result_merge: merge_binding_for(ev).expect("merge binding"),
            acceptance: ev.held.contract.acceptance.clone(),
            merkle_changes_digest: merkle_changes_digest(merkle),
            signer: Text::new(signer).expect("signer"),
            kind,
        };
        let msg = attestation_statement_bytes(&stmt).expect("statement bytes");
        key.sign_b64u(&msg)
    }

    fn sample_evidence(
        task: i64,
        base_hex: &str,
        result_hex: &str,
        base_snap: Sha256,
        result_snap: Sha256,
        producer: &str,
        acceptance: NonEmpty<Vec<Acceptance>>,
    ) -> TaskChainEvidence {
        let target = RepoPath::new("crates/demo/lib.rs").expect("path");
        let contract = TaskContract {
            task,
            revision: 1,
            mission: 1,
            source: Text::new("spawn").expect("source"),
            base: BaseRef {
                commit: CommitId::new(base_hex).expect("base commit"),
                snapshot: base_snap,
            },
            goal: Text::new(format!("task {task}")).expect("goal"),
            non_goals: Vec::new(),
            leases: BTreeSet::from([FileLockLease {
                path: LeasePath::File(target.clone()),
                mode: LeaseMode::Exclusive,
            }]),
            invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
            acceptance,
            context: ContextRef {
                bundle: Sha256::of(b"bundle"),
                through_event: task,
            },
            split_from: None,
        };
        let contract_digest = contract.digest().expect("contract digest");
        let handoff = HandoffPacket {
            task,
            contract: contract_digest,
            commit: CommitId::new(result_hex).expect("result commit"),
            outcome: Outcome::Done {},
            summary: Text::new("done").expect("summary"),
            facts: Vec::new(),
            artifacts: Vec::new(),
            touched: BTreeSet::from([target]),
            open: Vec::new(),
        };
        let handoff_digest = handoff.digest().expect("handoff digest");
        let base_tree = Sha256::of(b"base-tree").to_string();
        TaskChainEvidence {
            held: HeldContract {
                revision: 1,
                digest: contract_digest,
                contract,
                prior_bundle: None,
            },
            base_tree: base_tree.clone(),
            judged_base: BaseRef {
                commit: CommitId::new(base_hex).expect("base commit"),
                snapshot: base_snap,
            },
            judged_base_tree: base_tree,
            producer: producer.to_string(),
            handoff_digest,
            handoff,
            handoff_snapshot: result_snap,
            result_commit: CommitId::new(result_hex).expect("result commit"),
            result_snapshot: result_snap,
            result_tree: Sha256::of(b"tree").to_string(),
            result_parents: vec![base_snap],
            acceptance: TaskAcceptanceEvidence::Unverified,
        }
    }

    #[test]
    fn build_bundle_two_signed_gate_links_verify_cleanly() {
        let gate_key = test_signing_key(7);
        let vd = Sha256::of(b"gate-bin");
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-1", gate_key.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-1", vd);

        let gate_acc = NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").expect("check"),
        }])
        .expect("acceptance");
        let src_bytes = b"pub fn ok() {}\n";
        let merkle = vec![MerkleFileChange::Added {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            result_blob: Sha256::of(src_bytes),
        }];
        let src = vec![ProductionSource {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            content: String::from_utf8_lossy(src_bytes).into_owned(),
        }];

        let mut e1 = sample_evidence(
            1,
            &"1".repeat(40),
            &"2".repeat(40),
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            gate_acc.clone(),
        );
        let ed1 = Sha256::of(b"gate-1");
        let sig1 = sign_link_statement(
            &gate_key,
            &e1,
            &merkle,
            "gate-runner-1",
            AttestationKind::Gate {
                verifier_digest: vd,
                evidence_digest: ed1,
            },
        );
        e1.acceptance = TaskAcceptanceEvidence::Gate {
            verifier: "gate-runner-1".to_string(),
            verifier_digest: vd,
            evidence_digest: ed1,
            signature: sig1,
        };

        let mut e2 = sample_evidence(
            2,
            &"2".repeat(40),
            &"3".repeat(40),
            Sha256::of(b"s1"),
            Sha256::of(b"s2"),
            "worker-2",
            gate_acc,
        );
        let ed2 = Sha256::of(b"gate-2");
        let sig2 = sign_link_statement(
            &gate_key,
            &e2,
            &merkle,
            "gate-runner-1",
            AttestationKind::Gate {
                verifier_digest: vd,
                evidence_digest: ed2,
            },
        );
        e2.acceptance = TaskAcceptanceEvidence::Gate {
            verifier: "gate-runner-1".to_string(),
            verifier_digest: vd,
            evidence_digest: ed2,
            signature: sig2,
        };

        let bundle = build_bundle(
            &[e1, e2],
            &[merkle.clone(), merkle],
            &[src.clone(), src],
            BTreeMap::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("build bundle");
        let receipt =
            verify_chain(&bundle, &trust, verify_ed25519_raw).expect("valid 2-link chain");
        assert_eq!(receipt.link_count, 2);
    }

    #[test]
    fn build_bundle_unaccepted_task_is_unverified_and_refused_by_verify_chain() {
        let e1 = sample_evidence(
            1,
            &"1".repeat(40),
            &"2".repeat(40),
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            NonEmpty::new(vec![Acceptance::Review {}]).expect("acceptance"),
        );
        let merkle = vec![MerkleFileChange::Deleted {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            base_blob: Sha256::of(b"old"),
        }];
        let bundle = build_bundle(
            &[e1],
            &[merkle],
            &[Vec::new()],
            BTreeMap::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("build unverified bundle");
        let violations = verify_chain(&bundle, &TrustPolicy::default(), verify_ed25519_raw)
            .expect_err("verify_chain must refuse Unverified");
        assert!(
            violations.iter().any(|v| matches!(
                v,
                ChainViolation::MissingIndependentVerification { index: 0 }
            )),
            "{violations:?}"
        );
    }

    #[test]
    fn build_bundle_signed_review_attestation_verifies_when_trusted() {
        let review_key = test_signing_key(9);
        let mut trust = TrustPolicy::default();
        trust.insert_review_key("independent-reviewer", review_key.public_key().0);

        let src_bytes = b"pub fn reviewed() {}\n";
        let merkle = vec![MerkleFileChange::Added {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            result_blob: Sha256::of(src_bytes),
        }];
        let src = vec![ProductionSource {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            content: String::from_utf8_lossy(src_bytes).into_owned(),
        }];
        let mut e1 = sample_evidence(
            1,
            &"1".repeat(40),
            &"2".repeat(40),
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            NonEmpty::new(vec![Acceptance::Review {}]).expect("acceptance"),
        );
        let ed = Sha256::of(b"review-1");
        let sig = sign_link_statement(
            &review_key,
            &e1,
            &merkle,
            "independent-reviewer",
            AttestationKind::Review {
                evidence_digest: ed,
            },
        );
        e1.acceptance = TaskAcceptanceEvidence::Review {
            reviewer: "independent-reviewer".to_string(),
            evidence_digest: ed,
            signature: sig,
        };
        let bundle = build_bundle(
            &[e1],
            &[merkle],
            &[src],
            BTreeMap::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("build review bundle");
        let receipt =
            verify_chain(&bundle, &trust, verify_ed25519_raw).expect("independent review verifies");
        assert_eq!(receipt.link_count, 1);
    }

    #[test]
    fn build_bundle_wave_advance_merged_and_rebased_verify() {
        let gate_key = test_signing_key(7);
        let vd = Sha256::of(b"gate-bin");
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-1", gate_key.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-1", vd);
        let acc = NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").expect("check"),
        }])
        .expect("acc");
        let src_bytes = b"pub fn wave() {}\n";
        let merkle = vec![MerkleFileChange::Added {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            result_blob: Sha256::of(src_bytes),
        }];
        let src = vec![ProductionSource {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            content: String::from_utf8_lossy(src_bytes).into_owned(),
        }];
        let m0 = "a".repeat(40);
        let m1 = "b".repeat(40);
        let m2 = "c".repeat(40);
        let h2 = "d".repeat(40);
        let (s0, s1, s2, hs2) = (
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            Sha256::of(b"s2"),
            Sha256::of(b"hs2"),
        );

        let sign_gate = |ev: &mut TaskChainEvidence, tag: &[u8]| {
            let ed = Sha256::of(tag);
            ev.acceptance = TaskAcceptanceEvidence::Gate {
                verifier: "gate-runner-1".to_string(),
                verifier_digest: vd,
                evidence_digest: ed,
                signature: sign_link_statement(
                    &gate_key,
                    ev,
                    &merkle,
                    "gate-runner-1",
                    AttestationKind::Gate {
                        verifier_digest: vd,
                        evidence_digest: ed,
                    },
                ),
            };
        };

        let mut e1 = sample_evidence(1, &m0, &m1, s0, s1, "w1", acc.clone());
        sign_gate(&mut e1, b"g1");
        for merged_path in [true, false] {
            let mut e2 = sample_evidence(2, &m0, &m2, s0, s2, "w2", acc.clone());
            e2.judged_base = BaseRef {
                commit: CommitId::new(m1.clone()).expect("m1"),
                snapshot: s1,
            };
            if merged_path {
                e2.handoff.commit = CommitId::new(h2.clone()).expect("h2");
                e2.handoff_digest = e2.handoff.digest().expect("hd");
                e2.handoff_snapshot = hs2;
                e2.result_parents = vec![s1, hs2];
            }
            sign_gate(&mut e2, if merged_path { b"g2m" } else { b"g2r" });
            let bundle = build_bundle(
                &[e1.clone(), e2],
                &[merkle.clone(), merkle.clone()],
                &[src.clone(), src.clone()],
                BTreeMap::new(),
                Vec::new(),
                Vec::new(),
            )
            .expect("build wave bundle");
            assert_eq!(
                verify_chain(&bundle, &trust, verify_ed25519_raw)
                    .expect("wave bundle verifies")
                    .link_count,
                2
            );
        }
    }

    #[test]
    fn build_bundle_gate_and_review_verifies() {
        let gate_key = test_signing_key(8);
        let review_key = test_signing_key(9);
        let vd = Sha256::of(b"gate-bin");
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-1", gate_key.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-1", vd);
        trust.insert_review_key("reviewer-1", review_key.public_key().0);
        let acc = NonEmpty::new(vec![
            Acceptance::Check {
                name: Text::new("tests").expect("check"),
            },
            Acceptance::Review {},
        ])
        .expect("acc");
        let src_bytes = b"pub fn mixed() {}\n";
        let merkle = vec![MerkleFileChange::Added {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            result_blob: Sha256::of(src_bytes),
        }];
        let src = vec![ProductionSource {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            content: String::from_utf8_lossy(src_bytes).into_owned(),
        }];
        let mut ev = sample_evidence(
            1,
            &"a".repeat(40),
            &"b".repeat(40),
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            acc.clone(),
        );
        let gate_ed = Sha256::of(b"gated-1");
        let gate_sig = sign_link_statement(
            &gate_key,
            &ev,
            &merkle,
            "gate-runner-1",
            AttestationKind::Gate {
                verifier_digest: vd,
                evidence_digest: gate_ed,
            },
        );
        let review_ed = Sha256::of(b"reviewed-1");
        let rev_stmt = ReviewAttestationStatement {
            contract: ev.held.digest,
            handoff: ev.handoff_digest,
            producer: Text::new(&ev.producer).expect("producer"),
            handoff_ref: BaseRef {
                commit: ev.handoff.commit.clone(),
                snapshot: ev.handoff_snapshot,
            },
            acceptance: acc,
            reviewer: Text::new("reviewer-1").expect("reviewer"),
            evidence_digest: review_ed,
        };
        let rev_msg = review_attestation_statement_bytes(&rev_stmt).expect("rev msg");
        let rev_sig = review_key.sign_b64u(&rev_msg);
        ev.acceptance = TaskAcceptanceEvidence::GateAndReview {
            verifier: "gate-runner-1".to_string(),
            verifier_digest: vd,
            gate_evidence_digest: gate_ed,
            gate_signature: gate_sig,
            reviewer: "reviewer-1".to_string(),
            review_evidence_digest: review_ed,
            review_signature: rev_sig,
        };
        let bundle = build_bundle(
            &[ev],
            &[merkle],
            &[src],
            BTreeMap::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("mixed bundle");
        let receipt = verify_chain(&bundle, &trust, verify_ed25519_raw)
            .expect("gate-and-review mixed bundle verifies");
        assert_eq!(receipt.link_count, 1);
    }

    fn sample_signed_gate_bundle(
        task: i64,
        seed_byte: u8,
    ) -> (TaskChainEvidence, ChainBundle, ChainReceipt, TrustPolicy) {
        let gate_key = test_signing_key(seed_byte);
        let vd = Sha256::of(b"gate-bin-persisted");
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-p", gate_key.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-p", vd);
        let acc = NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").expect("check"),
        }])
        .expect("acc");
        let src_bytes = b"pub fn thin_edge() {}\n";
        let merkle = vec![MerkleFileChange::Added {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            result_blob: Sha256::of(src_bytes),
        }];
        let src = vec![ProductionSource {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            content: String::from_utf8_lossy(src_bytes).into_owned(),
        }];
        let mut ev = sample_evidence(
            task,
            &"1".repeat(40),
            &"2".repeat(40),
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-42",
            acc,
        );
        let ed = Sha256::of(b"gate-ev-42");
        let sig = sign_link_statement(
            &gate_key,
            &ev,
            &merkle,
            "gate-runner-p",
            AttestationKind::Gate {
                verifier_digest: vd,
                evidence_digest: ed,
            },
        );
        ev.acceptance = TaskAcceptanceEvidence::Gate {
            verifier: "gate-runner-p".to_string(),
            verifier_digest: vd,
            evidence_digest: ed,
            signature: sig,
        };
        let bundle = build_bundle(
            std::slice::from_ref(&ev),
            &[merkle],
            &[src],
            BTreeMap::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("build bundle");
        let receipt = verify_chain(&bundle, &trust, verify_ed25519_raw).expect("verify bundle");
        (ev, bundle, receipt, trust)
    }

    #[test]
    fn persisted_bundle_cross_binds_against_live_evidence_and_fails_closed() {
        let (ev, bundle, receipt, trust) = sample_signed_gate_bundle(42, 11);
        let digest_str = receipt.chain_digest.to_string();
        let raw_bundle = serde_json::to_value(&bundle).expect("bundle value");

        let (verified_bundle, verified_receipt) = verify_persisted_bundle_against_evidence(
            42,
            &ev,
            &[],
            &[],
            &digest_str,
            &raw_bundle,
            &trust,
        )
        .expect("valid persisted bundle verifies");
        assert_eq!(verified_bundle, bundle);
        assert_eq!(verified_receipt, receipt);

        let mut wrong_producer = ev.clone();
        wrong_producer.producer = "other-worker".to_string();
        let mut wrong_commit = ev.clone();
        wrong_commit.result_commit = CommitId::new("9".repeat(40)).expect("commit");
        let mut tampered_bundle = raw_bundle.clone();
        tampered_bundle["links"][0]["proof"] =
            serde_json::json!(Sha256::of(b"tampered-proof").to_string());
        let mut multi_link = raw_bundle.clone();
        let first_link = multi_link["links"][0].clone();
        multi_link["links"]
            .as_array_mut()
            .expect("links array")
            .push(first_link);

        let wrong_digest = Sha256::of(b"wrong-chain-digest").to_string();
        let malformed = serde_json::json!({"not": "a bundle"});
        for (case_name, task, case_ev, case_digest, case_bundle) in [
            ("malformed", 42, &ev, &digest_str, &malformed),
            ("wrong_digest", 42, &ev, &wrong_digest, &raw_bundle),
            (
                "wrong_producer",
                42,
                &wrong_producer,
                &digest_str,
                &raw_bundle,
            ),
            ("wrong_commit", 42, &wrong_commit, &digest_str, &raw_bundle),
            ("wrong_task", 99, &ev, &digest_str, &raw_bundle),
            ("tampered_proof", 42, &ev, &digest_str, &tampered_bundle),
            ("multi_link", 42, &ev, &digest_str, &multi_link),
        ] {
            let err = verify_persisted_bundle_against_evidence(
                task,
                case_ev,
                &[],
                &[],
                case_digest,
                case_bundle,
                &trust,
            );
            assert!(
                matches!(err, Err(TaskChainVerifyError::Cryptographic(_))),
                "{case_name} must fail closed as Cryptographic, got {err:?}"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn persisted_bundle_cross_binds_split_provenance_fail_closed() {
        use spawn_core::coord::{ContractSplitRef, FileLockLease, LeaseMode, LeasePath};

        let gate_key = test_signing_key(12);
        let vd = Sha256::of(b"gate-bin-split");
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-s", gate_key.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-s", vd);
        let acc = NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").expect("check"),
        }])
        .expect("acc");
        let base_ref = BaseRef {
            commit: CommitId::new("1".repeat(40)).expect("base"),
            snapshot: Sha256::of(b"s0"),
        };
        let lease_dir = |p: &str| FileLockLease {
            path: LeasePath::Dir(RepoPath::new(p).expect("dir")),
            mode: LeaseMode::Exclusive,
        };
        let lease_file = |p: &str| FileLockLease {
            path: LeasePath::File(RepoPath::new(p).expect("file")),
            mode: LeaseMode::Exclusive,
        };
        let mut parent = TaskContract {
            task: 100,
            revision: 1,
            mission: 1,
            source: Text::new("spawn").expect("source"),
            base: base_ref,
            goal: Text::new("parent task").expect("goal"),
            non_goals: Vec::new(),
            leases: BTreeSet::from([lease_dir("crates/demo")]),
            invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
            acceptance: acc.clone(),
            context: ContextRef {
                bundle: Sha256::of(b"bundle"),
                through_event: 1,
            },
            split_from: None,
        };
        let parent_digest = parent.digest().expect("parent digest");

        let mut e1 = sample_evidence(
            101,
            &"1".repeat(40),
            &"2".repeat(40),
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            acc,
        );
        e1.held.contract.leases = BTreeSet::from([lease_file("crates/demo/lib.rs")]);
        e1.held.contract.split_from = Some(ContractSplitRef {
            parent_contract: parent_digest,
            parent_depth: 0,
            parent_budget: 100,
            allocated_budget: 60,
        });
        e1.held.digest = e1.held.contract.digest().expect("c1 digest");
        e1.handoff.contract = e1.held.digest;
        e1.handoff_digest = e1.handoff.digest().expect("h1 digest");

        let mut sibling = parent.clone();
        sibling.task = 102;
        sibling.leases = BTreeSet::from([lease_file("crates/demo/other.rs")]);
        sibling.split_from = Some(ContractSplitRef {
            parent_contract: parent_digest,
            parent_depth: 0,
            parent_budget: 100,
            allocated_budget: 40,
        });
        let sibling_digest = sibling.digest().expect("sibling digest");
        let edge = SplitEdge {
            parent_contract: parent_digest,
            parent_depth: 0,
            parent_budget: 100,
            children: vec![e1.held.digest, sibling_digest],
            child_budgets: vec![60, 40],
        };

        let src_bytes = b"pub fn split_ok() {}\n";
        let merkle = vec![MerkleFileChange::Added {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            result_blob: Sha256::of(src_bytes),
        }];
        let src = vec![ProductionSource {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            content: String::from_utf8_lossy(src_bytes).into_owned(),
        }];
        let ed = Sha256::of(b"gate-ev-split");
        let sig = sign_link_statement(
            &gate_key,
            &e1,
            &merkle,
            "gate-runner-s",
            AttestationKind::Gate {
                verifier_digest: vd,
                evidence_digest: ed,
            },
        );
        e1.acceptance = TaskAcceptanceEvidence::Gate {
            verifier: "gate-runner-s".to_string(),
            verifier_digest: vd,
            evidence_digest: ed,
            signature: sig,
        };

        let expected_parents = vec![parent.clone(), sibling];
        let expected_splits = vec![edge.clone()];
        let bundle = build_bundle(
            std::slice::from_ref(&e1),
            &[merkle],
            &[src],
            BTreeMap::new(),
            expected_parents.clone(),
            expected_splits.clone(),
        )
        .expect("build split bundle");
        let receipt = verify_chain(&bundle, &trust, verify_ed25519_raw).expect("verify split");
        let digest_str = receipt.chain_digest.to_string();
        let raw_bundle = serde_json::to_value(&bundle).expect("bundle value");

        let (verified_b, verified_r) = verify_persisted_bundle_against_evidence(
            101,
            &e1,
            &expected_parents,
            &expected_splits,
            &digest_str,
            &raw_bundle,
            &trust,
        )
        .expect("matching split provenance verifies");
        assert_eq!((verified_b, verified_r), (bundle, receipt));

        let mut tampered_budget = edge;
        tampered_budget.child_budgets = vec![59, 41];
        parent.goal = Text::new("tampered parent goal").expect("goal");
        let tampered_parents = vec![parent, expected_parents[1].clone()];
        let drop_field = |key: &str| {
            let mut v = raw_bundle.clone();
            v[key] = serde_json::json!([]);
            v
        };
        let chk_bad =
            |lbl: &str, ep: &[TaskContract], es: &[SplitEdge], raw: &serde_json::Value| {
                let err = verify_persisted_bundle_against_evidence(
                    101,
                    &e1,
                    ep,
                    es,
                    &digest_str,
                    raw,
                    &trust,
                );
                assert!(
                    matches!(err, Err(TaskChainVerifyError::Cryptographic(_))),
                    "{lbl} must fail closed, got {err:?}"
                );
            };
        chk_bad("missing_live_split", &expected_parents, &[], &raw_bundle);
        chk_bad(
            "missing_live_parent",
            &expected_parents[..1],
            &expected_splits,
            &raw_bundle,
        );
        chk_bad(
            "tampered_split_budget",
            &expected_parents,
            &[tampered_budget],
            &raw_bundle,
        );
        chk_bad(
            "tampered_parent_contract",
            &tampered_parents,
            &expected_splits,
            &raw_bundle,
        );
        chk_bad(
            "bundle_dropped_splits",
            &expected_parents,
            &expected_splits,
            &drop_field("splits"),
        );
        chk_bad(
            "bundle_dropped_parents",
            &expected_parents,
            &expected_splits,
            &drop_field("parent_contracts"),
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn verify_mission_chain_classified_covers_full_cas_thin_continuity_and_tampering() {
        use spawn_cas::{Digest, GitOid, Tree, TreeEntry, TreeEntryKind};
        use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath};
        use spawn_host::CasMerkleStore;
        use spawn_postgres::{SplitChildSpec, evidence_record_digest, testing::TestSchema};

        let schema = TestSchema::new("coord_cli_mission_chain");
        let store = schema.store();
        let source = "/tmp/spawn-cli-mission-chain";
        let mission = store
            .mission_add("mission chain", &serde_json::json!([source]), "human")
            .expect("mission");
        store
            .mission_configure(mission, Some("/bin/true"), "gate", None, None)
            .expect("gate");
        let gate_key = test_signing_key(21);
        let vd = Sha256::of(b"gate-bin-mission-chain");
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-mc", gate_key.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-mc", vd);

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let scratch =
            std::env::temp_dir().join(format!("spawn-cli-mc-{}-{nanos:x}", std::process::id()));
        let cas_dir = scratch.join("cas");
        let cas = CasMerkleStore::open(&cas_dir).expect("open cas");

        let put_src_tree = |files: &[(&[u8], &[u8])]| -> Digest {
            let entries = files
                .iter()
                .map(|(name, body)| {
                    let (blob, size) = cas.put_bytes_blob(body).expect("put blob");
                    TreeEntry {
                        kind: TreeEntryKind::File,
                        name: (*name).to_vec(),
                        id: blob.as_bytes(),
                        size,
                    }
                })
                .collect();
            let src_tree = cas
                .put_tree_cached(&Tree::from_entries(entries).expect("src"))
                .expect("src");
            let root = TreeEntry {
                kind: TreeEntryKind::Dir,
                name: b"src".to_vec(),
                id: src_tree.as_bytes(),
                size: 0,
            };
            cas.put_tree_cached(&Tree::from_entries(vec![root]).expect("root"))
                .expect("put root")
        };
        let record_snap = |label: &str, hex: &str, tree: &Digest, parents: &[&Digest]| -> Sha256 {
            let snap_id = Sha256::of(label.as_bytes());
            let parent_strs: Vec<String> = parents.iter().copied().map(Digest::to_string).collect();
            let oid = GitOid::parse_hex(hex).expect("git oid");
            store
                .record_snapshot(
                    &snap_id.to_string(),
                    &oid.to_hex(),
                    &tree.to_string(),
                    &parent_strs,
                    source,
                    1000,
                )
                .expect("snap");
            snap_id
        };

        let (a_bytes, b_bytes) = (b"pub fn a() -> u32 { 1 }\n", b"pub fn b() -> u32 { 2 }\n");
        let (m0, m1, h2, m2) = (
            "1".repeat(40),
            "2".repeat(40),
            "3".repeat(40),
            "4".repeat(40),
        );
        let keep = b"pub fn keep() {}\n";
        let t0 = put_src_tree(&[(b"keep.rs", keep)]);
        let t1 = put_src_tree(&[(b"a.rs", a_bytes), (b"keep.rs", keep)]);
        let th2 = put_src_tree(&[(b"b.rs", b_bytes), (b"keep.rs", keep)]);
        let t2 = put_src_tree(&[(b"a.rs", a_bytes), (b"b.rs", b_bytes), (b"keep.rs", keep)]);
        let dig = |s: &str| Digest::parse(&Sha256::of(s.as_bytes()).to_string()).expect("d");
        let (s0_dig, s1_dig, sh2_dig) = (dig("mc-s0"), dig("mc-s1"), dig("mc-sh2"));
        let s0 = record_snap("mc-s0", &m0, &t0, &[]);
        let s1 = record_snap("mc-s1", &m1, &t1, &[&s0_dig]);
        let sh2 = record_snap("mc-sh2", &h2, &th2, &[&s0_dig]);
        let s2 = record_snap("mc-s2", &m2, &t2, &[&s1_dig, &sh2_dig]);

        let acc = NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").expect("ok"),
        }])
        .expect("acc");
        let parent_task = store
            .task_assign(mission, "ephemeral", "parent", "parent", "default")
            .expect("p");
        let parent_contract = TaskContract {
            task: parent_task,
            revision: 1,
            mission,
            source: Text::new(source).expect("src"),
            base: BaseRef {
                commit: CommitId::new(&m0).expect("m0"),
                snapshot: s0,
            },
            goal: Text::new("split parent").expect("goal"),
            non_goals: Vec::new(),
            leases: BTreeSet::from([FileLockLease {
                path: LeasePath::Dir(RepoPath::new("src").expect("dir")),
                mode: LeaseMode::Exclusive,
            }]),
            invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
            acceptance: acc.clone(),
            context: ContextRef {
                bundle: Sha256::of(b"bundle"),
                through_event: 1,
            },
            split_from: None,
        };
        store
            .task_contract(&parent_contract)
            .expect("record parent contract");
        let parent_digest = parent_contract.digest().expect("parent digest");

        let mk_child = |name: &str, file: &str| SplitChildSpec {
            worker: name.to_string(),
            brief: format!("deliver {file}"),
            model: "default".to_string(),
            goal: Text::new(format!("deliver {file}")).expect("goal"),
            non_goals: Vec::new(),
            leases: BTreeSet::from([FileLockLease {
                path: LeasePath::File(RepoPath::new(file).expect("file")),
                mode: LeaseMode::Exclusive,
            }]),
            invariants: parent_contract.invariants.clone(),
            acceptance: acc.clone(),
            context: parent_contract.context.clone(),
            budget: 50,
        };
        let split = store
            .task_split_contracted(
                parent_task,
                100,
                &[mk_child("w1", "src/a.rs"), mk_child("w2", "src/b.rs")],
            )
            .expect("split parent");
        let (c1, c2) = (&split.children[0], &split.children[1]);

        let seal_and_gate = |child: &spawn_postgres::SplitChildRecorded,
                             commits: (&str, &str, &str),
                             result_snap: Sha256,
                             touched_path: &str,
                             merkle: &[MerkleFileChange],
                             result_merge: ResultMerge| {
            let (handoff_commit, judged_base, result_commit) = commits;
            store.task_delivered(child.task, 1).expect("deliver");
            let handoff = HandoffPacket {
                task: child.task,
                contract: child.digest,
                commit: CommitId::new(handoff_commit).expect("hc"),
                outcome: Outcome::Done {},
                summary: Text::new("done").expect("summary"),
                facts: Vec::new(),
                artifacts: Vec::new(),
                touched: BTreeSet::from([RepoPath::new(touched_path).expect("path")]),
                open: Vec::new(),
            };
            let handoff_digest = handoff.digest().expect("hd");
            assert!(store.task_reported_handoff(&handoff).expect("report"));
            let ctx = store
                .task_signing_context(child.task)
                .expect("ctx")
                .expect("ctx");
            let mut gated = serde_json::json!({
                "type": "task.gated", "id": child.task, "verdict": "accepted", "revision": ctx.revisions,
                "handoff_digest": handoff_digest.to_string(), "handoff_commit": handoff_commit,
                "base": judged_base, "candidate": result_commit,
                "verifier": "gate-runner-mc", "verifier_digest": vd.to_string(), "log": "ok",
            });
            let ev_digest = evidence_record_digest("task.gated", &gated).expect("ev digest");
            let stmt = AttestationStatement {
                contract: child.digest,
                handoff: handoff_digest,
                producer: Text::new(&ctx.producer).expect("p"),
                result: BaseRef {
                    commit: CommitId::new(result_commit).expect("rc"),
                    snapshot: result_snap,
                },
                result_merge,
                acceptance: acc.clone(),
                merkle_changes_digest: merkle_changes_digest(merkle),
                signer: Text::new("gate-runner-mc").expect("signer"),
                kind: AttestationKind::Gate {
                    verifier_digest: vd,
                    evidence_digest: ev_digest,
                },
            };
            let sig = gate_key.sign_b64u(&attestation_statement_bytes(&stmt).expect("stmt"));
            gated["attestation_signature"] = serde_json::json!(sig);
            store.integrator_record(&gated).expect("record task.gated");
        };

        let chg = |p: &str, bytes: &[u8]| {
            vec![MerkleFileChange::Added {
                path: RepoPath::new(p).expect("p"),
                result_blob: Sha256::of(bytes),
            }]
        };
        let (m_a, m_b) = (chg("src/a.rs", a_bytes), chg("src/b.rs", b_bytes));
        let merged = ResultMerge::Merged(MergeCandidateBinding {
            base_snapshot: s0,
            judged_base: BaseRef {
                commit: CommitId::new(&m1).expect("m1"),
                snapshot: s1,
            },
            handoff_commit: CommitId::new(&h2).expect("h2"),
            handoff_snapshot: sh2,
            result_parents: NonEmpty::new(vec![s1, sh2]).expect("parents"),
        });
        seal_and_gate(
            c1,
            (&m1, &m0, &m1),
            s1,
            "src/a.rs",
            &m_a,
            ResultMerge::Direct {},
        );
        seal_and_gate(c2, (&h2, &m1, &m2), s2, "src/b.rs", &m_b, merged);

        let run_mc = |cas: Option<&std::path::Path>, ids: &[i64]| {
            verify_mission_chain_classified(&store, cas, ids, &trust)
        };
        let chk_crypto = |res: Result<(ChainBundle, ChainReceipt), TaskChainVerifyError>| {
            assert!(matches!(res, Err(TaskChainVerifyError::Cryptographic(_))));
        };
        let (b1, r1) =
            verify_task_chain_classified(&store, Some(&cas_dir), c1.task, Some(&m1), &trust)
                .expect("c1");
        assert_eq!(b1.splits, vec![split.split_edge.clone()]);
        assert_eq!(b1.parent_contracts.len(), 2);
        let (full_b, full_r) = run_mc(Some(&cas_dir), &[c1.task, c2.task]).expect("full 2");
        assert_eq!(full_r.link_count, 2);
        assert_eq!((full_b.splits.len(), full_b.parent_contracts.len()), (1, 1));
        chk_crypto(run_mc(Some(&cas_dir), &[c2.task, c1.task]));

        persist_verified_chain_bundle(&store, c1.task, &b1, &r1).expect("persist c1");
        let mut c2_b = b1.clone();
        c2_b.links = NonEmpty::new(vec![full_b.links[1].clone()]).expect("c2 link");
        c2_b.parent_contracts = vec![parent_contract, c1.contract.clone()];
        let c2_val = serde_json::to_value(&c2_b).expect("c2 json");
        store
            .save_chain_bundle(c2.task, &Sha256::of(b"c2-p").to_string(), &c2_val)
            .expect("c2");

        verify_task_chain_classified(&store, None, c1.task, Some(&m1), &trust).expect("thin c1");
        let (thin_b, thin_r) = run_mc(None, &[c1.task, c2.task]).expect("thin 2");
        assert_eq!(
            (thin_r.link_count, thin_b.splits),
            (2, vec![split.split_edge])
        );
        chk_crypto(run_mc(None, &[c2.task, c1.task]));

        let mut tampered = serde_json::to_value(&b1).expect("b1 json");
        tampered["splits"] = serde_json::json!([]);
        store
            .save_chain_bundle(c1.task, &r1.chain_digest.to_string(), &tampered)
            .expect("tamper");
        chk_crypto(run_mc(None, &[c1.task, c2.task]));

        let mut adm = postgres::Client::connect(schema.url(), postgres::NoTls).expect("admin");
        adm.batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("sp");
        let pd = parent_digest.to_string();
        adm.execute(
            "delete from coord_splits where parent_contract = $1",
            &[&pd],
        )
        .expect("del");
        chk_crypto(run_mc(Some(&cas_dir), &[c1.task, c2.task]));
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
