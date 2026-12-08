//! `spawn context export-chain --tasks <id1[,id2,...]> [--cas-dir <dir>]`:
//! assemble a verifiable [`ChainBundle`] JSON directly from persisted
//! PostgreSQL coordination records (`coord_contracts`, `spawn_events`,
//! `spawn_snapshots`) and D6 CAS trees for consumption by
//! `spawn context verify-chain --trust-anchors <file> -`.

use std::collections::{BTreeMap, HashSet};

use spawn_core::coord::{
    BaseRef, Canonical, ChainAttestation, ChainBundle, ChainLink, ChainReceipt, ChainViolation,
    Invariant, MergeCandidateBinding, MerkleFileChange, NonEmpty, ProductionSource, ProofInputs,
    ProtectedList, ResultMerge, Sha256, Text, TrustPolicy, compute_proof_digest,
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
/// base-to-result Merkle diffs, D6 production source snapshots, and digest-verified
/// protected-path lists.
pub(crate) fn build_bundle(
    evidences: &[TaskChainEvidence],
    merkle_by_task: &[Vec<MerkleFileChange>],
    sources_by_task: &[Vec<ProductionSource>],
    protected_lists: BTreeMap<Sha256, String>,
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
        // Persistent PG storage does not yet record fission split edges or
        // non-leaf parent contracts; exported chains verify leaf provenance
        // and contracts directly.
        parent_contracts: Vec::new(),
        splits: Vec::new(),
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

fn cross_bind_persisted_bundle(
    task_id: i64,
    evidence: &TaskChainEvidence,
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

fn verify_persisted_bundle_against_evidence(
    task_id: i64,
    evidence: &TaskChainEvidence,
    persisted_digest: &str,
    raw_bundle: &serde_json::Value,
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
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
    let bundle: ChainBundle = serde_json::from_slice(&raw_bytes).map_err(|error| {
        crypto_refuse(task_id, format!("malformed persisted ChainBundle: {error}"))
    })?;
    cross_bind_persisted_bundle(task_id, evidence, &bundle)?;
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
    let maybe_evidences = store.task_chain_evidences(&[task_id]).map_err(|error| {
        TaskChainVerifyError::Transient(format!(
            "chain evidence query for task #{task_id}: {error}"
        ))
    })?;
    let evidence = maybe_evidences
        .into_iter()
        .next()
        .flatten()
        .ok_or_else(|| {
            TaskChainVerifyError::Transient(format!(
                "task #{task_id} has no contract or sealed handoff"
            ))
        })?;
    if let Some(cand) = expected_candidate
        && evidence.result_commit.as_str() != cand
    {
        return Err(crypto_refuse(
            task_id,
            format!(
                "chain result commit {} does not match landing candidate {cand}",
                evidence.result_commit.as_str()
            ),
        ));
    }
    if let Some(dir) = cas_dir.filter(|d| d.join(spawn_cas::CAS_MARKER).is_file()) {
        let cas_merkle = open_existing_d6_cas(dir).map_err(TaskChainVerifyError::Transient)?;
        let context_cas = ContextCas::open(dir).map_err(TaskChainVerifyError::Transient)?;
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
        let protected_lists = load_protected_lists(&context_cas, std::slice::from_ref(&evidence))
            .map_err(TaskChainVerifyError::Transient)?;
        let bundle = build_bundle(&[evidence], &[merkle_changes], &[sources], protected_lists)
            .map_err(TaskChainVerifyError::Transient)?;
        let receipt = verify_bundle_against_trust(task_id, &bundle, trust)?;
        Ok((bundle, receipt))
    } else {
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
        verify_persisted_bundle_against_evidence(
            task_id,
            &evidence,
            &persisted_digest,
            &raw_bundle,
            trust,
        )
    }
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
    let bundle = build_bundle(
        &evidences,
        &merkle_by_task,
        &sources_by_task,
        protected_lists,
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
        let bundle = build_bundle(&[e1], &[merkle], &[Vec::new()], BTreeMap::new())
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
        let bundle =
            build_bundle(&[e1], &[merkle], &[src], BTreeMap::new()).expect("build review bundle");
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
        let bundle = build_bundle(&[ev], &[merkle], &[src], BTreeMap::new()).expect("mixed bundle");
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

        let (verified_bundle, verified_receipt) =
            verify_persisted_bundle_against_evidence(42, &ev, &digest_str, &raw_bundle, &trust)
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
}
