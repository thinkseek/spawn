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
        anchor: links[0].judged_base().clone(),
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
        anchor: links[0].judged_base().clone(),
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
        ContractSplitRef, FileLockLease, HandoffPacket, LeaseMode, LeasePath, Outcome, RepoPath,
        ReviewAttestationStatement, TaskContract, TrustPolicy, attestation_statement_bytes,
        merkle_changes_digest, review_attestation_statement_bytes, verify_chain,
    };
    use spawn_core::id::CommitId;
    use spawn_node_proto::SigningKey;
    use spawn_postgres::HeldContract;

    use super::*;
    use crate::coord_store::keys::verify_ed25519_raw;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_seed(&[seed; 32]).expect("key")
    }

    fn sign_link(
        k: &SigningKey,
        ev: &TaskChainEvidence,
        merkle: &[MerkleFileChange],
        signer: &str,
        kind: AttestationKind,
    ) -> String {
        let stmt = AttestationStatement {
            contract: ev.held.digest,
            handoff: ev.handoff_digest,
            producer: Text::new(&ev.producer).expect("p"),
            result: BaseRef {
                commit: ev.result_commit.clone(),
                snapshot: ev.result_snapshot,
            },
            result_merge: merge_binding_for(ev).expect("mb"),
            acceptance: ev.held.contract.acceptance.clone(),
            merkle_changes_digest: merkle_changes_digest(merkle),
            signer: Text::new(signer).expect("s"),
            kind,
        };
        k.sign_b64u(&attestation_statement_bytes(&stmt).expect("stmt"))
    }

    fn gate_acc() -> NonEmpty<Vec<Acceptance>> {
        NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").expect("c"),
        }])
        .expect("acc")
    }

    fn added(bytes: &[u8]) -> (Vec<MerkleFileChange>, Vec<ProductionSource>) {
        let p = RepoPath::new("crates/demo/lib.rs").expect("p");
        (
            vec![MerkleFileChange::Added {
                path: p.clone(),
                result_blob: Sha256::of(bytes),
            }],
            vec![ProductionSource {
                path: p,
                content: String::from_utf8_lossy(bytes).into_owned(),
            }],
        )
    }

    fn evidence(
        task: i64,
        base: &str,
        res: &str,
        bsnap: Sha256,
        rsnap: Sha256,
        prod: &str,
        acc: NonEmpty<Vec<Acceptance>>,
    ) -> TaskChainEvidence {
        let target = RepoPath::new("crates/demo/lib.rs").expect("p");
        let contract = TaskContract {
            task,
            revision: 1,
            mission: 1,
            source: Text::new("spawn").expect("s"),
            base: BaseRef {
                commit: CommitId::new(base).expect("b"),
                snapshot: bsnap,
            },
            goal: Text::new(format!("task {task}")).expect("g"),
            non_goals: Vec::new(),
            leases: BTreeSet::from([FileLockLease {
                path: LeasePath::File(target.clone()),
                mode: LeaseMode::Exclusive,
            }]),
            invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
            acceptance: acc,
            context: ContextRef {
                bundle: Sha256::of(b"bundle"),
                through_event: task,
            },
            split_from: None,
        };
        let cdig = contract.digest().expect("cd");
        let handoff = HandoffPacket {
            task,
            contract: cdig,
            commit: CommitId::new(res).expect("r"),
            outcome: Outcome::Done {},
            summary: Text::new("done").expect("s"),
            facts: Vec::new(),
            artifacts: Vec::new(),
            touched: BTreeSet::from([target]),
            open: Vec::new(),
        };
        let hdig = handoff.digest().expect("hd");
        let btree = Sha256::of(b"base-tree").to_string();
        TaskChainEvidence {
            held: HeldContract {
                revision: 1,
                digest: cdig,
                contract,
                prior_bundle: None,
            },
            base_tree: btree.clone(),
            judged_base: BaseRef {
                commit: CommitId::new(base).expect("b"),
                snapshot: bsnap,
            },
            judged_base_tree: btree,
            producer: prod.into(),
            handoff_digest: hdig,
            handoff,
            handoff_snapshot: rsnap,
            result_commit: CommitId::new(res).expect("r"),
            result_snapshot: rsnap,
            result_tree: Sha256::of(b"tree").to_string(),
            result_parents: vec![bsnap],
            acceptance: TaskAcceptanceEvidence::Unverified,
        }
    }

    fn attach_gate(
        ev: &mut TaskChainEvidence,
        k: &SigningKey,
        name: &str,
        vd: Sha256,
        tag: &[u8],
        merkle: &[MerkleFileChange],
    ) {
        let ed = Sha256::of(tag);
        ev.acceptance = TaskAcceptanceEvidence::Gate {
            verifier: name.into(),
            verifier_digest: vd,
            evidence_digest: ed,
            signature: sign_link(
                k,
                ev,
                merkle,
                name,
                AttestationKind::Gate {
                    verifier_digest: vd,
                    evidence_digest: ed,
                },
            ),
        };
    }

    #[test]
    fn build_bundle_attestations_waves_and_unverified_refusal_matrix() {
        let (gk, rk, vd) = (key(7), key(9), Sha256::of(b"gate-bin"));
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-1", gk.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-1", vd);
        trust.insert_review_key("reviewer-1", rk.public_key().0);
        let (m, s) = added(b"pub fn ok() {}\n");
        let (c1, c2, c3, h2) = (
            "1".repeat(40),
            "2".repeat(40),
            "3".repeat(40),
            "d".repeat(40),
        );
        let (s0, s1, s2, hs2) = (
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            Sha256::of(b"s2"),
            Sha256::of(b"hs2"),
        );

        // 1. Two signed gate links verify; wave-advance merged & rebased verify.
        let mut e1 = evidence(1, &c1, &c2, s0, s1, "w1", gate_acc());
        attach_gate(&mut e1, &gk, "gate-runner-1", vd, b"g1", &m);
        let mut e2 = evidence(2, &c2, &c3, s1, s2, "w2", gate_acc());
        attach_gate(&mut e2, &gk, "gate-runner-1", vd, b"g2", &m);
        let b2 = build_bundle(
            &[e1.clone(), e2],
            &[m.clone(), m.clone()],
            &[s.clone(), s.clone()],
            BTreeMap::new(),
            vec![],
            vec![],
        )
        .expect("b");
        assert_eq!(
            verify_chain(&b2, &trust, verify_ed25519_raw)
                .expect("ok")
                .link_count,
            2
        );

        for merged in [true, false] {
            let mut ew = evidence(2, &c1, &c3, s0, s2, "w2", gate_acc());
            ew.judged_base = BaseRef {
                commit: CommitId::new(c2.clone()).expect("c2"),
                snapshot: s1,
            };
            if merged {
                ew.handoff.commit = CommitId::new(h2.clone()).expect("h2");
                ew.handoff_digest = ew.handoff.digest().expect("hd");
                ew.handoff_snapshot = hs2;
                ew.result_parents = vec![s1, hs2];
            }
            attach_gate(
                &mut ew,
                &gk,
                "gate-runner-1",
                vd,
                if merged { b"gm" } else { b"gr" },
                &m,
            );
            let bw = build_bundle(
                &[e1.clone(), ew],
                &[m.clone(), m.clone()],
                &[s.clone(), s.clone()],
                BTreeMap::new(),
                vec![],
                vec![],
            )
            .expect("bw");
            assert_eq!(
                verify_chain(&bw, &trust, verify_ed25519_raw)
                    .expect("wave")
                    .link_count,
                2
            );
        }
    }

    #[test]
    fn build_bundle_unverified_review_and_mixed_contract() {
        let (gk, rk, vd) = (key(7), key(9), Sha256::of(b"gate-bin"));
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-1", gk.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-1", vd);
        trust.insert_review_key("reviewer-1", rk.public_key().0);
        let (m, s) = added(b"pub fn ok() {}\n");
        let (c1, c2) = ("1".repeat(40), "2".repeat(40));
        let (s0, s1) = (Sha256::of(b"s0"), Sha256::of(b"s1"));

        // 2. Unverified refused; signed review verifies; mixed GateAndReview verifies.
        let unv = evidence(
            1,
            &c1,
            &c2,
            s0,
            s1,
            "w1",
            NonEmpty::new(vec![Acceptance::Review {}]).expect("a"),
        );
        let bu = build_bundle(
            std::slice::from_ref(&unv),
            &[vec![MerkleFileChange::Deleted {
                path: RepoPath::new("crates/demo/lib.rs").expect("p"),
                base_blob: Sha256::of(b"old"),
            }]],
            &[vec![]],
            BTreeMap::new(),
            vec![],
            vec![],
        )
        .expect("bu");
        assert!(
            verify_chain(&bu, &TrustPolicy::default(), verify_ed25519_raw)
                .expect_err("unv")
                .iter()
                .any(|v| matches!(
                    v,
                    ChainViolation::MissingIndependentVerification { index: 0 }
                ))
        );

        let mut rev = unv;
        let red = Sha256::of(b"rev-1");
        rev.acceptance = TaskAcceptanceEvidence::Review {
            reviewer: "reviewer-1".into(),
            evidence_digest: red,
            signature: sign_link(
                &rk,
                &rev,
                &m,
                "reviewer-1",
                AttestationKind::Review {
                    evidence_digest: red,
                },
            ),
        };
        let br = build_bundle(
            &[rev],
            std::slice::from_ref(&m),
            std::slice::from_ref(&s),
            BTreeMap::new(),
            vec![],
            vec![],
        )
        .expect("br");
        assert_eq!(
            verify_chain(&br, &trust, verify_ed25519_raw)
                .expect("rev")
                .link_count,
            1
        );
    }

    #[test]
    fn build_bundle_mixed_gate_and_review_contract() {
        let (gk, rk, vd) = (key(7), key(9), Sha256::of(b"gate-bin"));
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-1", gk.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-1", vd);
        trust.insert_review_key("reviewer-1", rk.public_key().0);
        let (m, s) = added(b"pub fn ok() {}\n");
        let (c1, c2) = ("1".repeat(40), "2".repeat(40));
        let (s0, s1) = (Sha256::of(b"s0"), Sha256::of(b"s1"));
        let mixed_acc = NonEmpty::new(vec![
            Acceptance::Check {
                name: Text::new("tests").expect("c"),
            },
            Acceptance::Review {},
        ])
        .expect("a");
        let mut mix = evidence(1, &c1, &c2, s0, s1, "w1", mixed_acc.clone());
        let (ged, red2) = (Sha256::of(b"g-mix"), Sha256::of(b"r-mix"));
        let gsig = sign_link(
            &gk,
            &mix,
            &m,
            "gate-runner-1",
            AttestationKind::Gate {
                verifier_digest: vd,
                evidence_digest: ged,
            },
        );
        let rstmt = ReviewAttestationStatement {
            contract: mix.held.digest,
            handoff: mix.handoff_digest,
            producer: Text::new(&mix.producer).expect("p"),
            handoff_ref: BaseRef {
                commit: mix.handoff.commit.clone(),
                snapshot: mix.handoff_snapshot,
            },
            acceptance: mixed_acc,
            reviewer: Text::new("reviewer-1").expect("r"),
            evidence_digest: red2,
        };
        let rsig = rk.sign_b64u(&review_attestation_statement_bytes(&rstmt).expect("rs"));
        mix.acceptance = TaskAcceptanceEvidence::GateAndReview {
            verifier: "gate-runner-1".into(),
            verifier_digest: vd,
            gate_evidence_digest: ged,
            gate_signature: gsig,
            reviewer: "reviewer-1".into(),
            review_evidence_digest: red2,
            review_signature: rsig,
        };
        let bm = build_bundle(&[mix], &[m], &[s], BTreeMap::new(), vec![], vec![]).expect("bm");
        assert_eq!(
            verify_chain(&bm, &trust, verify_ed25519_raw)
                .expect("mix")
                .link_count,
            1
        );
    }

    #[test]
    fn persisted_bundle_cross_bind_and_split_provenance_fail_closed_matrix() {
        let (gk, vd) = (key(11), Sha256::of(b"gate-bin-p"));
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-p", gk.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-p", vd);
        let (m, s) = added(b"pub fn thin() {}\n");

        // 1. Plain persisted bundle cross-binding + 7 tamper cases.
        let mut ev = evidence(
            42,
            &"1".repeat(40),
            &"2".repeat(40),
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-42",
            gate_acc(),
        );
        attach_gate(&mut ev, &gk, "gate-runner-p", vd, b"ev42", &m);
        let bundle = build_bundle(
            std::slice::from_ref(&ev),
            std::slice::from_ref(&m),
            std::slice::from_ref(&s),
            BTreeMap::new(),
            vec![],
            vec![],
        )
        .expect("b");
        let rcpt = verify_chain(&bundle, &trust, verify_ed25519_raw).expect("v");
        let (dig, raw) = (
            rcpt.chain_digest.to_string(),
            serde_json::to_value(&bundle).expect("j"),
        );
        assert_eq!(
            verify_persisted_bundle_against_evidence(42, &ev, &[], &[], &dig, &raw, &trust)
                .expect("ok"),
            (bundle, rcpt)
        );

        let (mut wp, mut wc, mut tp, mut ml) = (ev.clone(), ev.clone(), raw.clone(), raw.clone());
        wp.producer = "other".into();
        wc.result_commit = CommitId::new("9".repeat(40)).expect("c");
        tp["links"][0]["proof"] = serde_json::json!(Sha256::of(b"bad").to_string());
        let first = ml["links"][0].clone();
        ml["links"].as_array_mut().expect("a").push(first);
        let bad_dig = Sha256::of(b"wrong").to_string();
        let mal = serde_json::json!({"not": "a bundle"});
        for (t, e, d, r) in [
            (42, &ev, &dig, &mal),
            (42, &ev, &bad_dig, &raw),
            (42, &wp, &dig, &raw),
            (42, &wc, &dig, &raw),
            (99, &ev, &dig, &raw),
            (42, &ev, &dig, &tp),
            (42, &ev, &dig, &ml),
        ] {
            assert!(matches!(
                verify_persisted_bundle_against_evidence(t, e, &[], &[], d, r, &trust),
                Err(TaskChainVerifyError::Cryptographic(_))
            ));
        }
    }

    #[test]
    fn persisted_bundle_split_provenance_fail_closed_contract() {
        let (gk, vd) = (key(11), Sha256::of(b"gate-bin-p"));
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-p", gk.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-p", vd);
        let (m, s) = added(b"pub fn thin() {}\n");
        let (c1, c2) = ("1".repeat(40), "2".repeat(40));
        let (s0, s1) = (Sha256::of(b"s0"), Sha256::of(b"s1"));
        let mut parent = evidence(42, &c1, &c2, s0, s1, "worker-42", gate_acc())
            .held
            .contract;
        (parent.task, parent.goal) = (100, Text::new("parent").expect("g"));
        parent.leases = BTreeSet::from([FileLockLease {
            path: LeasePath::Dir(RepoPath::new("crates/demo").expect("d")),
            mode: LeaseMode::Exclusive,
        }]);
        let pdig = parent.digest().expect("pd");
        let mut e1 = evidence(101, &c1, &c2, s0, s1, "w1", gate_acc());
        e1.held.contract.split_from = Some(ContractSplitRef {
            parent_contract: pdig,
            parent_depth: 0,
            parent_budget: 100,
            allocated_budget: 60,
        });
        e1.held.digest = e1.held.contract.digest().expect("d");
        e1.handoff.contract = e1.held.digest;
        e1.handoff_digest = e1.handoff.digest().expect("hd");
        attach_gate(&mut e1, &gk, "gate-runner-p", vd, b"evsp", &m);
        let mut sib = parent.clone();
        (sib.task, sib.leases) = (
            102,
            BTreeSet::from([FileLockLease {
                path: LeasePath::File(RepoPath::new("crates/demo/other.rs").expect("p")),
                mode: LeaseMode::Exclusive,
            }]),
        );
        sib.split_from = Some(ContractSplitRef {
            parent_contract: pdig,
            parent_depth: 0,
            parent_budget: 100,
            allocated_budget: 40,
        });
        let edge = SplitEdge {
            parent_contract: pdig,
            parent_depth: 0,
            parent_budget: 100,
            children: vec![e1.held.digest, sib.digest().expect("sd")],
            child_budgets: vec![60, 40],
        };
        let (ep, es) = (vec![parent.clone(), sib], vec![edge.clone()]);
        let sb = build_bundle(
            std::slice::from_ref(&e1),
            &[m],
            &[s],
            BTreeMap::new(),
            ep.clone(),
            es.clone(),
        )
        .expect("sb");
        let sr = verify_chain(&sb, &trust, verify_ed25519_raw).expect("sr");
        let (sdig, sraw) = (
            sr.chain_digest.to_string(),
            serde_json::to_value(&sb).expect("j"),
        );
        assert_eq!(
            verify_persisted_bundle_against_evidence(101, &e1, &ep, &es, &sdig, &sraw, &trust)
                .expect("sp"),
            (sb, sr)
        );

        let (mut bad_edge, mut bad_p) = (edge, parent);
        bad_edge.child_budgets = vec![59, 41];
        bad_p.goal = Text::new("tampered").expect("g");
        let drop_k = |k: &str| {
            let mut v = sraw.clone();
            v[k] = serde_json::json!([]);
            v
        };
        let cases = [
            (&ep[..], &[][..], &sraw),
            (&ep[..1], &es[..], &sraw),
            (&ep[..], &[bad_edge][..], &sraw),
            (&[bad_p, ep[1].clone()][..], &es[..], &sraw),
            (&ep[..], &es[..], &drop_k("splits")),
            (&ep[..], &es[..], &drop_k("parent_contracts")),
        ];
        assert!(cases.into_iter().all(|(p, sp, raw_v)| matches!(
            verify_persisted_bundle_against_evidence(101, &e1, p, sp, &sdig, raw_v, &trust),
            Err(TaskChainVerifyError::Cryptographic(_))
        )));
    }

    struct MissionChainSeed {
        m0: String,
        m1: String,
        h2: String,
        m2: String,
        s0: Sha256,
        s1: Sha256,
        sh2: Sha256,
        s2: Sha256,
    }

    fn seed_mission_chain_snapshots(
        cas: &spawn_host::CasMerkleStore,
        store: &PostgresStore,
        source: &str,
        [ab, bb, kb]: [&[u8]; 3],
    ) -> MissionChainSeed {
        use spawn_cas::{Digest, GitOid, Tree, TreeEntry, TreeEntryKind};
        let put_tree = |files: &[(&[u8], &[u8])]| -> Digest {
            let es = files
                .iter()
                .map(|(n, b)| {
                    let (id, size) = cas.put_bytes_blob(b).expect("b");
                    TreeEntry {
                        kind: TreeEntryKind::File,
                        name: (*n).to_vec(),
                        id: id.as_bytes(),
                        size,
                    }
                })
                .collect();
            let st = cas
                .put_tree_cached(&Tree::from_entries(es).expect("s"))
                .expect("s");
            cas.put_tree_cached(
                &Tree::from_entries(vec![TreeEntry {
                    kind: TreeEntryKind::Dir,
                    name: b"src".to_vec(),
                    id: st.as_bytes(),
                    size: 0,
                }])
                .expect("r"),
            )
            .expect("r")
        };
        let rec_snap = |lbl: &str, hex: &str, tree: &Digest, ps: &[&Digest]| -> Sha256 {
            let sid = Sha256::of(lbl.as_bytes());
            let pstrs: Vec<_> = ps.iter().copied().map(Digest::to_string).collect();
            store
                .record_snapshot(
                    &sid.to_string(),
                    &GitOid::parse_hex(hex).expect("o").to_hex(),
                    &tree.to_string(),
                    &pstrs,
                    source,
                    1000,
                )
                .expect("s");
            sid
        };
        let (m0, m1, h2, m2) = (
            "1".repeat(40),
            "2".repeat(40),
            "3".repeat(40),
            "4".repeat(40),
        );
        let (t0, t1, th2, t2) = (
            put_tree(&[(b"keep.rs", kb)]),
            put_tree(&[(b"a.rs", ab), (b"keep.rs", kb)]),
            put_tree(&[(b"b.rs", bb), (b"keep.rs", kb)]),
            put_tree(&[(b"a.rs", ab), (b"b.rs", bb), (b"keep.rs", kb)]),
        );
        let dig = |s: &str| Digest::parse(&Sha256::of(s.as_bytes()).to_string()).expect("d");
        let (s0d, s1d, sh2d) = (dig("mc-s0"), dig("mc-s1"), dig("mc-sh2"));
        let (s0, s1, sh2, s2) = (
            rec_snap("mc-s0", &m0, &t0, &[]),
            rec_snap("mc-s1", &m1, &t1, &[&s0d]),
            rec_snap("mc-sh2", &h2, &th2, &[&s0d]),
            rec_snap("mc-s2", &m2, &t2, &[&s1d, &sh2d]),
        );
        MissionChainSeed {
            m0,
            m1,
            h2,
            m2,
            s0,
            s1,
            sh2,
            s2,
        }
    }

    struct GateChildReq<'a> {
        ch: &'a spawn_postgres::SplitChildRecorded,
        commits: [&'a str; 3],
        rs: Sha256,
        path: &'a str,
        bytes: &'a [u8],
        rm: ResultMerge,
    }

    fn record_gated_split_child(
        store: &PostgresStore,
        gk: &SigningKey,
        vd: Sha256,
        acc: &NonEmpty<Vec<Acceptance>>,
        req: GateChildReq<'_>,
    ) {
        let [hc, jb, rc] = req.commits;
        store.task_delivered(req.ch.task, 1).expect("del");
        let ho = HandoffPacket {
            task: req.ch.task,
            contract: req.ch.digest,
            commit: CommitId::new(hc).expect("hc"),
            outcome: Outcome::Done {},
            summary: Text::new("done").expect("s"),
            facts: vec![],
            artifacts: vec![],
            touched: BTreeSet::from([RepoPath::new(req.path).expect("p")]),
            open: vec![],
        };
        let hd = ho.digest().expect("hd");
        assert!(store.task_reported_handoff(&ho).expect("rep"));
        let ctx = store
            .task_signing_context(req.ch.task)
            .expect("c")
            .expect("c");
        let mut g = serde_json::json!({"type":"task.gated","id":req.ch.task,"verdict":"accepted","revision":ctx.revisions,"handoff_digest":hd.to_string(),"handoff_commit":hc,"base":jb,"candidate":rc,"verifier":"gate-runner-mc","verifier_digest":vd.to_string(),"log":"ok"});
        let ed = spawn_postgres::evidence_record_digest("task.gated", &g).expect("ed");
        let merkle = vec![MerkleFileChange::Added {
            path: RepoPath::new(req.path).expect("p"),
            result_blob: Sha256::of(req.bytes),
        }];
        let stmt = AttestationStatement {
            contract: req.ch.digest,
            handoff: hd,
            producer: Text::new(&ctx.producer).expect("p"),
            result: BaseRef {
                commit: CommitId::new(rc).expect("rc"),
                snapshot: req.rs,
            },
            result_merge: req.rm,
            acceptance: acc.clone(),
            merkle_changes_digest: merkle_changes_digest(&merkle),
            signer: Text::new("gate-runner-mc").expect("s"),
            kind: AttestationKind::Gate {
                verifier_digest: vd,
                evidence_digest: ed,
            },
        };
        g["attestation_signature"] =
            serde_json::json!(gk.sign_b64u(&attestation_statement_bytes(&stmt).expect("s")));
        store.integrator_record(&g).expect("rec");
    }

    #[test]
    fn verify_mission_chain_classified_full_cas_thin_and_tamper_e2e() {
        use spawn_host::CasMerkleStore;
        use spawn_postgres::{SplitChildSpec, testing::TestSchema};

        let schema = TestSchema::new("coord_cli_mission_chain");
        let store = schema.store();
        let source = "/tmp/spawn-cli-mission-chain";
        let mission = store
            .mission_add("mission chain", &serde_json::json!([source]), "human")
            .expect("m");
        store
            .mission_configure(mission, Some("/bin/true"), "gate", None, None, &[])
            .expect("g");
        let (gk, vd) = (key(21), Sha256::of(b"gate-bin-mc"));
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-mc", gk.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-mc", vd);
        let scratch = std::env::temp_dir().join(format!(
            "spawn-cli-mc-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let cas_dir = scratch.join("cas");
        let cas = CasMerkleStore::open(&cas_dir).expect("cas");
        let (ab, bb, kb) = (
            b"pub fn a() -> u32 { 1 }\n",
            b"pub fn b() -> u32 { 2 }\n",
            b"pub fn keep() {}\n",
        );
        let mc = seed_mission_chain_snapshots(&cas, &store, source, [ab, bb, kb]);

        let acc = gate_acc();
        let pt = store
            .task_assign(mission, "ephemeral", "parent", "parent", "default")
            .expect("p");
        let pc = TaskContract {
            task: pt,
            revision: 1,
            mission,
            source: Text::new(source).expect("s"),
            base: BaseRef {
                commit: CommitId::new(&mc.m0).expect("m0"),
                snapshot: mc.s0,
            },
            goal: Text::new("split parent").expect("g"),
            non_goals: vec![],
            leases: BTreeSet::from([FileLockLease {
                path: LeasePath::Dir(RepoPath::new("src").expect("d")),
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
        store.task_contract(&pc).expect("pc");
        let pdig = pc.digest().expect("pd");
        let mk_c = |w: &str, f: &str| SplitChildSpec {
            worker: w.into(),
            brief: format!("deliver {f}"),
            model: "default".into(),
            goal: Text::new(format!("deliver {f}")).expect("g"),
            non_goals: vec![],
            leases: BTreeSet::from([FileLockLease {
                path: LeasePath::File(RepoPath::new(f).expect("f")),
                mode: LeaseMode::Exclusive,
            }]),
            invariants: pc.invariants.clone(),
            acceptance: acc.clone(),
            context: pc.context.clone(),
            budget: 50,
        };
        let split = store
            .task_split_contracted(pt, 100, &[mk_c("w1", "src/a.rs"), mk_c("w2", "src/b.rs")])
            .expect("split");
        let (c1, c2) = (&split.children[0], &split.children[1]);
        record_both_split_children(&store, &gk, vd, &acc, &mc, (c1, c2), (ab, bb));

        verify_mission_chain_outputs(
            &schema,
            &store,
            &cas_dir,
            &trust,
            &split,
            pdig,
            (&mc.m1, &mc.m2),
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    fn record_both_split_children(
        store: &PostgresStore,
        gk: &SigningKey,
        vd: Sha256,
        acc: &NonEmpty<Vec<Acceptance>>,
        mc: &MissionChainSeed,
        (c1, c2): (
            &spawn_postgres::SplitChildRecorded,
            &spawn_postgres::SplitChildRecorded,
        ),
        (ab, bb): (&[u8], &[u8]),
    ) {
        record_gated_split_child(
            store,
            gk,
            vd,
            acc,
            GateChildReq {
                ch: c1,
                commits: [&mc.m1, &mc.m0, &mc.m1],
                rs: mc.s1,
                path: "src/a.rs",
                bytes: ab,
                rm: ResultMerge::Direct {},
            },
        );
        record_gated_split_child(
            store,
            gk,
            vd,
            acc,
            GateChildReq {
                ch: c2,
                commits: [&mc.h2, &mc.m1, &mc.m2],
                rs: mc.s2,
                path: "src/b.rs",
                bytes: bb,
                rm: ResultMerge::Merged(MergeCandidateBinding {
                    base_snapshot: mc.s0,
                    judged_base: BaseRef {
                        commit: CommitId::new(&mc.m1).expect("m1"),
                        snapshot: mc.s1,
                    },
                    handoff_commit: CommitId::new(&mc.h2).expect("h2"),
                    handoff_snapshot: mc.sh2,
                    result_parents: NonEmpty::new(vec![mc.s1, mc.sh2]).expect("p"),
                }),
            },
        );
    }

    fn verify_mission_chain_outputs(
        schema: &spawn_postgres::testing::TestSchema,
        store: &PostgresStore,
        cas_dir: &std::path::Path,
        trust: &TrustPolicy,
        split: &spawn_postgres::TaskSplitRecorded,
        pdig: Sha256,
        (m1, m2): (&str, &str),
    ) {
        let (c1, c2) = (&split.children[0], &split.children[1]);
        let (b1, r1) = verify_task_chain_classified(store, Some(cas_dir), c1.task, Some(m1), trust)
            .expect("c1");
        let (b2, r2) = verify_task_chain_classified(store, Some(cas_dir), c2.task, Some(m2), trust)
            .expect("c2");
        let (fb, fr) =
            verify_mission_chain_classified(store, Some(cas_dir), &[c1.task, c2.task], trust)
                .expect("full");
        assert_eq!(
            (fr.link_count, fb.splits.len(), fb.parent_contracts.len()),
            (2, 1, 1)
        );
        assert!(matches!(
            verify_mission_chain_classified(store, Some(cas_dir), &[c2.task, c1.task], trust),
            Err(TaskChainVerifyError::Cryptographic(_))
        ));

        persist_verified_chain_bundle(store, c1.task, &b1, &r1).expect("p1");
        persist_verified_chain_bundle(store, c2.task, &b2, &r2).expect("p2");
        let (tb, tr) =
            verify_mission_chain_classified(store, None, &[c1.task, c2.task], trust).expect("thin");
        assert_eq!(
            (tr.link_count, tb.splits),
            (2, vec![split.split_edge.clone()])
        );
        assert!(matches!(
            verify_mission_chain_classified(store, None, &[c2.task, c1.task], trust),
            Err(TaskChainVerifyError::Cryptographic(_))
        ));

        let mut tampered = serde_json::to_value(&b1).expect("j");
        tampered["splits"] = serde_json::json!([]);
        store
            .save_chain_bundle(c1.task, &r1.chain_digest.to_string(), &tampered)
            .expect("t");
        assert!(matches!(
            verify_mission_chain_classified(store, None, &[c1.task, c2.task], trust),
            Err(TaskChainVerifyError::Cryptographic(_))
        ));

        let mut adm = postgres::Client::connect(schema.url(), postgres::NoTls).expect("adm");
        adm.batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("sp");
        adm.execute(
            "delete from coord_splits where parent_contract = $1",
            &[&pdig.to_string()],
        )
        .expect("del");
        assert!(matches!(
            verify_mission_chain_classified(store, Some(cas_dir), &[c1.task, c2.task], trust),
            Err(TaskChainVerifyError::Cryptographic(_))
        ));
    }
}
