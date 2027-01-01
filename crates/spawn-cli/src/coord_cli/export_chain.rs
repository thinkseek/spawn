//! `spawn context export-chain` and runtime/thin chain verification against Ed25519 trust anchors.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::path::Path;

use serde::Deserialize;

use spawn_core::coord::{
    BaseRef, Canonical, ChainAttestation, ChainBundle, ChainLink, ChainReceipt, ChainViolation,
    MergeCandidateBinding, MerkleFileChange, NonEmpty, ProductionSource, ProofInputs, RepoPath,
    ResultMerge, Sha256, Text, TrustPolicy, compute_proof_digest,
};
use spawn_postgres::{PostgresStore, TaskAcceptanceEvidence, TaskChainEvidence};

use super::MAX_CHAIN_BUNDLE_BYTES;
use crate::coord_store::cas::ContextCas;
use crate::coord_store::keys::{
    compute_d6_merkle_changes, open_existing_d6_cas, read_d6_production_sources,
};

pub(crate) const EXPORT_CHAIN_USAGE: &str =
    "usage: spawn context export-chain --tasks <id1[,id2,...]> [--cas-dir <dir>]
      (assembles a self-contained ChainBundle JSON from persisted PG contracts, sealed
       handoffs, signed acceptance records, D6 Merkle diffs/sources, and protected lists
       for `spawn context verify-chain --trust-anchors <file> -`)";

#[cfg(test)]
pub(crate) fn build_bundle(
    evidences: &[TaskChainEvidence],
    merkle_by_task: &[Vec<MerkleFileChange>],
    sources_by_task: &[Vec<ProductionSource>],
    protected_lists: BTreeMap<Sha256, String>,
) -> Result<ChainBundle, String> {
    build_bundle_owned(
        evidences,
        merkle_by_task.to_vec(),
        sources_by_task.to_vec(),
        protected_lists,
    )
}

fn build_bundle_owned(
    evidences: &[TaskChainEvidence],
    merkle_by_task: Vec<Vec<MerkleFileChange>>,
    sources_by_task: Vec<Vec<ProductionSource>>,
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
    let mut links = Vec::with_capacity(evidences.len());
    for ((evidence, merkle_changes), sources) in
        evidences.iter().zip(merkle_by_task).zip(sources_by_task)
    {
        let task = evidence.held.contract.task;
        let producer = Text::new(&evidence.producer)
            .map_err(|e| format!("task {task} producer {:?}: {e}", evidence.producer))?;
        let attestation = attestation_for(evidence)?;
        let result = BaseRef {
            commit: evidence.result_commit.clone(),
            snapshot: evidence.result_snapshot,
        };
        let result_merge = merge_binding_for(evidence)?;
        let producer_model = evidence
            .producer_model
            .as_deref()
            .map(|raw| {
                Text::new(raw).map_err(|e| format!("task {task} producer model {raw:?}: {e}"))
            })
            .transpose()?;
        let proof = compute_proof_digest(&ProofInputs {
            contract: &evidence.held.digest,
            handoff: &evidence.handoff_digest,
            result: &result,
            result_merge: &result_merge,
            producer: &producer,
            producer_model: producer_model.as_ref(),
            attestation: &attestation,
            merkle_changes: &merkle_changes,
            sources: &sources,
        })
        .map_err(|e| format!("task {task} proof digest: {e}"))?;
        links.push(ChainLink {
            contract: evidence.held.contract.clone(),
            handoff: evidence.handoff.clone(),
            result,
            result_merge,
            producer,
            producer_model,
            attestation,
            proof,
            merkle_changes,
            touched_production_sources: sources,
        });
    }
    let links = NonEmpty::new(links).map_err(|e| format!("chain links: {e}"))?;
    Ok(ChainBundle {
        anchor: links[0].judged_base().clone(),
        links,
        protected_paths: Vec::new(),
        protected_lists,
    })
}

fn merge_binding_for(evidence: &TaskChainEvidence) -> Result<ResultMerge, String> {
    if evidence.result_commit == evidence.handoff.commit {
        return Ok(if evidence.judged_base == evidence.held.contract.base {
            ResultMerge::Direct {}
        } else {
            ResultMerge::Rebased {
                judged_base: evidence.judged_base.clone(),
            }
        });
    }
    let result_parents = NonEmpty::new(evidence.result_parents.clone()).map_err(|e| {
        format!(
            "task {} merge result parents: {e}",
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
    fn txt<const N: usize>(task: i64, val: &str, label: &str) -> Result<Text<N>, String> {
        Text::new(val).map_err(|e| format!("task {task} {label}: {e}"))
    }
    let task = evidence.held.contract.task;
    match &evidence.acceptance {
        TaskAcceptanceEvidence::Unverified => Ok(ChainAttestation::Unverified {}),
        TaskAcceptanceEvidence::Gate {
            verifier,
            verifier_digest,
            evidence_digest,
            signature,
        } => Ok(ChainAttestation::Gate {
            verifier: txt(task, verifier, &format!("verifier {verifier:?}"))?,
            verifier_digest: *verifier_digest,
            evidence_digest: *evidence_digest,
            signature: txt(task, signature, "gate signature")?,
        }),
        TaskAcceptanceEvidence::Review {
            reviewer,
            evidence_digest,
            signature,
        } => Ok(ChainAttestation::Review {
            reviewer: txt(task, reviewer, &format!("reviewer {reviewer:?}"))?,
            evidence_digest: *evidence_digest,
            signature: txt(task, signature, "review signature")?,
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
            verifier: txt(task, verifier, &format!("verifier {verifier:?}"))?,
            verifier_digest: *verifier_digest,
            gate_evidence_digest: *gate_evidence_digest,
            gate_signature: txt(task, gate_signature, "gate signature")?,
            reviewer: txt(task, reviewer, &format!("reviewer {reviewer:?}"))?,
            review_evidence_digest: *review_evidence_digest,
            review_signature: txt(task, review_signature, "review signature")?,
        }),
    }
}

fn parse_tasks(raw: &str) -> Result<Vec<i64>, String> {
    let (mut seen, mut ids) = (HashSet::new(), Vec::new());
    for part in raw.split(',') {
        let id: i64 = part
            .trim()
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

fn assemble_cas_bundle(
    cas_dir: &Path,
    ordered_task_ids: &[i64],
    evidences: &[TaskChainEvidence],
) -> Result<ChainBundle, String> {
    let cas_merkle = open_existing_d6_cas(cas_dir)?;
    let context_cas = ContextCas::open(cas_dir)?;
    let (mut merkle_by_task, mut sources_by_task) = (
        Vec::with_capacity(evidences.len()),
        Vec::with_capacity(evidences.len()),
    );
    for (&task_id, evidence) in ordered_task_ids.iter().zip(evidences) {
        let merkle = compute_d6_merkle_changes(
            &cas_merkle,
            &evidence.judged_base_tree,
            &evidence.result_tree,
        )?;
        let sources =
            read_d6_production_sources(&cas_merkle, task_id, &evidence.result_tree, &merkle)?;
        merkle_by_task.push(merkle);
        sources_by_task.push(sources);
    }
    let protected_lists = crate::coord_store::protected::load_texts_for_contracts(
        &context_cas,
        evidences.iter().map(|e| &e.held.contract),
    )?;
    build_bundle_owned(evidences, merkle_by_task, sources_by_task, protected_lists)
}

#[cfg(test)]
#[derive(Clone)]
enum TestTrustAnchorsEnv {
    Unset,
    Path(String),
}

#[cfg(test)]
std::thread_local! {
    static TEST_TRUST_POLICY: std::cell::RefCell<Option<TrustPolicy>> =
        const { std::cell::RefCell::new(None) };
    static TEST_TRUST_ANCHORS_ENV: std::cell::RefCell<Option<TestTrustAnchorsEnv>> =
        const { std::cell::RefCell::new(None) };
}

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

#[cfg(test)]
pub(crate) fn with_test_trust_anchors_env<T>(raw: Option<&str>, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<TestTrustAnchorsEnv>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_TRUST_ANCHORS_ENV.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let next = match raw {
        Some(path) => TestTrustAnchorsEnv::Path(path.to_string()),
        None => TestTrustAnchorsEnv::Unset,
    };
    let prev = TEST_TRUST_ANCHORS_ENV.with(|slot| slot.borrow_mut().replace(next));
    let _reset = Reset(prev);
    f()
}

#[cfg(test)]
pub(crate) fn test_ed25519_public_key(seed: &[u8; 32]) -> [u8; 32] {
    spawn_node_proto::SigningKey::from_seed(seed)
        .expect("ed25519 seed")
        .public_key()
        .0
}

#[cfg(test)]
pub(crate) fn test_ed25519_sign_b64u(seed: &[u8; 32], msg: &[u8]) -> String {
    spawn_node_proto::SigningKey::from_seed(seed)
        .expect("ed25519 seed")
        .sign_b64u(msg)
}

pub(crate) fn configured_trust_policy() -> Result<Option<TrustPolicy>, String> {
    #[cfg(test)]
    if let Some(trust) = TEST_TRUST_POLICY.with(|slot| slot.borrow().clone()) {
        return Ok(Some(trust));
    }
    #[cfg(test)]
    if let Some(override_env) = TEST_TRUST_ANCHORS_ENV.with(|slot| slot.borrow().clone()) {
        let raw = match override_env {
            TestTrustAnchorsEnv::Unset => Err(std::env::VarError::NotPresent),
            TestTrustAnchorsEnv::Path(p) => Ok(p),
        };
        return configured_trust_policy_from_raw(raw);
    }
    configured_trust_policy_from_raw(crate::config::process_var("SPAWN_TRUST_ANCHORS_FILE"))
}

fn configured_trust_policy_from_raw(
    raw: Result<String, std::env::VarError>,
) -> Result<Option<TrustPolicy>, String> {
    let raw = match raw {
        Ok(val) => val,
        Err(std::env::VarError::NotPresent) => return Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err("SPAWN_TRUST_ANCHORS_FILE is not valid UTF-8".to_string());
        }
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("SPAWN_TRUST_ANCHORS_FILE is set to an empty path".to_string());
    }
    if trimmed == "~" || trimmed.starts_with("~/") {
        return Err(format!(
            "SPAWN_TRUST_ANCHORS_FILE ({trimmed}) uses '~' which is not expanded in service units; set an absolute path"
        ));
    }
    crate::coord_store::keys::load_trust_policy(Path::new(trimmed)).map(Some)
}

fn format_chain_violations(violations: &[ChainViolation]) -> String {
    const MAX_SHOWN: usize = 4;
    let shown: Vec<String> = violations
        .iter()
        .take(MAX_SHOWN)
        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| format!("{v:?}")))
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskChainVerifyError {
    Cryptographic(String),
    UntrustedVerifierDigest {
        verifier: String,
        verifier_digest: String,
        gate_host: Option<String>,
        gate_script_sha256: Option<String>,
        reason: String,
    },
    Transient(String),
}

impl TaskChainVerifyError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::Cryptographic(msg)
            | Self::UntrustedVerifierDigest { reason: msg, .. }
            | Self::Transient(msg) => msg,
        }
    }
}

fn crypto_refuse(task_id: i64, msg: impl std::fmt::Display) -> TaskChainVerifyError {
    TaskChainVerifyError::Cryptographic(format!("verify_chain refused task #{task_id}: {msg}"))
}

fn with_gate_metadata(
    err: TaskChainVerifyError,
    evidence: &TaskChainEvidence,
) -> TaskChainVerifyError {
    match err {
        TaskChainVerifyError::UntrustedVerifierDigest {
            verifier,
            verifier_digest,
            gate_host,
            gate_script_sha256,
            reason,
        } => TaskChainVerifyError::UntrustedVerifierDigest {
            verifier,
            verifier_digest,
            gate_host: gate_host.or_else(|| evidence.gate_host.clone()),
            gate_script_sha256: gate_script_sha256.or_else(|| evidence.gate_script_sha256.clone()),
            reason,
        },
        other => other,
    }
}

fn verify_bundle_against_trust(
    task_id: i64,
    bundle: &ChainBundle,
    trust: &TrustPolicy,
) -> Result<ChainReceipt, TaskChainVerifyError> {
    spawn_core::coord::verify_chain(bundle, trust, crate::coord_store::keys::verify_ed25519_raw)
        .map_err(|violations| {
            let reason = format!(
                "verify_chain refused task #{task_id}: {}",
                format_chain_violations(&violations)
            );
            if !violations.is_empty()
                && violations
                    .iter()
                    .all(|v| matches!(v, ChainViolation::UntrustedVerifierDigest { .. }))
                && let Some(ChainViolation::UntrustedVerifierDigest {
                    verifier,
                    verifier_digest,
                    ..
                }) = violations.first()
            {
                return TaskChainVerifyError::UntrustedVerifierDigest {
                    verifier: verifier.as_str().to_string(),
                    verifier_digest: verifier_digest.to_string(),
                    gate_host: None,
                    gate_script_sha256: None,
                    reason,
                };
            }
            TaskChainVerifyError::Cryptographic(reason)
        })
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
        .map_err(|e| crypto_refuse(task_id, format!("persisted contract digest: {e}")))?;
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
        .map_err(|e| crypto_refuse(task_id, format!("persisted handoff digest: {e}")))?;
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
    if link.result_merge != merge_binding_for(evidence).map_err(|e| crypto_refuse(task_id, e))? {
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
    if link.producer_model.as_ref().map(Text::as_str) != evidence.producer_model.as_deref() {
        return Err(crypto_refuse(
            task_id,
            format!(
                "persisted producer_model {:?} does not match PG {:?}",
                link.producer_model.as_ref().map(Text::as_str),
                evidence.producer_model.as_deref()
            ),
        ));
    }
    if link.attestation != attestation_for(evidence).map_err(|e| crypto_refuse(task_id, e))? {
        return Err(crypto_refuse(
            task_id,
            "persisted attestation does not match live PG evidence",
        ));
    }
    Ok(())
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
    cross_bind_link(task_id, evidence, link)
}

struct BoundedJsonCounter {
    len: usize,
    cap: usize,
}

impl io::Write for BoundedJsonCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.len = self.len.saturating_add(buf.len());
        if self.len > self.cap {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "json payload exceeds cap",
            ));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn check_json_byte_cap<T: serde::Serialize>(
    value: &T,
    cap: usize,
) -> Result<usize, Result<usize, serde_json::Error>> {
    let mut counter = BoundedJsonCounter { len: 0, cap };
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => Ok(counter.len),
        Err(_) if counter.len > cap => Err(Ok(counter.len)),
        Err(err) => Err(Err(err)),
    }
}

fn decode_persisted_bundle(
    task_id: i64,
    raw_bundle: &serde_json::Value,
) -> Result<ChainBundle, TaskChainVerifyError> {
    if let Err(over_or_err) = check_json_byte_cap(raw_bundle, MAX_CHAIN_BUNDLE_BYTES) {
        return match over_or_err {
            Ok(len) => Err(crypto_refuse(
                task_id,
                format!(
                    "persisted ChainBundle is at least {len} bytes, exceeding the {MAX_CHAIN_BUNDLE_BYTES}-byte limit"
                ),
            )),
            Err(e) => Err(crypto_refuse(
                task_id,
                format!("persisted ChainBundle serialization: {e}"),
            )),
        };
    }
    // Legacy non-split rows in `coord_chain_bundles` carry empty `"parent_contracts": []`
    // and `"splits": []`; strip only those empty arrays so existing rows keep verifying
    // while non-empty or unknown fields still fail closed under `deny_unknown_fields`.
    let has_legacy_empty = raw_bundle.as_object().is_some_and(|obj| {
        obj.get("parent_contracts")
            .and_then(|v| v.as_array())
            .is_some_and(Vec::is_empty)
            || obj
                .get("splits")
                .and_then(|v| v.as_array())
                .is_some_and(Vec::is_empty)
    });
    let normalized;
    let source = if has_legacy_empty {
        normalized = {
            let mut v = raw_bundle.clone();
            if let Some(obj) = v.as_object_mut() {
                for key in ["parent_contracts", "splits"] {
                    if obj
                        .get(key)
                        .and_then(|val| val.as_array())
                        .is_some_and(Vec::is_empty)
                    {
                        obj.remove(key);
                    }
                }
            }
            v
        };
        &normalized
    } else {
        raw_bundle
    };
    ChainBundle::deserialize(source)
        .map_err(|e| crypto_refuse(task_id, format!("malformed persisted ChainBundle: {e}")))
}

fn verify_persisted_bundle_against_evidence(
    task_id: i64,
    evidence: &TaskChainEvidence,
    persisted_digest: &str,
    raw_bundle: &serde_json::Value,
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
    let bundle = decode_persisted_bundle(task_id, raw_bundle)?;
    cross_bind_persisted_bundle(task_id, evidence, &bundle)?;
    let _: Sha256 = persisted_digest.parse().map_err(|e| {
        crypto_refuse(
            task_id,
            format!("invalid persisted chain_digest {persisted_digest:?}: {e}"),
        )
    })?;
    let receipt = verify_bundle_against_trust(task_id, &bundle, trust)
        .map_err(|e| with_gate_metadata(e, evidence))?;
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

pub(crate) fn persist_verified_chain_bundle(
    store: &PostgresStore,
    task_id: i64,
    bundle: &ChainBundle,
    receipt: &ChainReceipt,
) -> Result<(), String> {
    if let Err(over_or_err) = check_json_byte_cap(bundle, MAX_CHAIN_BUNDLE_BYTES) {
        return match over_or_err {
            Ok(len) => Err(format!(
                "chain bundle for task #{task_id} is at least {len} bytes, exceeding the {MAX_CHAIN_BUNDLE_BYTES}-byte limit"
            )),
            Err(e) => Err(format!("serialize chain bundle for task #{task_id}: {e}")),
        };
    }
    let bundle_val = serde_json::to_value(bundle)
        .map_err(|e| format!("encode chain bundle JSON for task #{task_id}: {e}"))?;
    store
        .save_chain_bundle(task_id, &receipt.chain_digest.to_string(), &bundle_val)
        .map_err(|e| format!("persist chain bundle for task #{task_id}: {e}"))
}

fn verify_mission_chain_thin(
    store: &PostgresStore,
    ordered_task_ids: &[i64],
    evidences: &[TaskChainEvidence],
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
    let mut persisted_bundles = store
        .get_chain_bundles(ordered_task_ids)
        .map_err(|e| TaskChainVerifyError::Transient(format!("chain bundle batch query: {e}")))?;

    if ordered_task_ids.len() == 1 {
        let task_id = ordered_task_ids[0];
        let (persisted_digest, raw_bundle) =
            persisted_bundles.remove(&task_id).ok_or_else(|| {
                TaskChainVerifyError::Transient(format!(
                    "task #{task_id} has no persisted ChainBundle for thin control-plane verification"
                ))
            })?;
        return verify_persisted_bundle_against_evidence(
            task_id,
            &evidences[0],
            &persisted_digest,
            &raw_bundle,
            trust,
        );
    }

    let mut links = Vec::with_capacity(ordered_task_ids.len());
    let (mut protected_paths_set, mut protected_lists): (
        BTreeSet<RepoPath>,
        BTreeMap<Sha256, String>,
    ) = (BTreeSet::new(), BTreeMap::new());
    for (&task_id, evidence) in ordered_task_ids.iter().zip(evidences) {
        let (persisted_digest, raw_bundle) =
            persisted_bundles.remove(&task_id).ok_or_else(|| {
                TaskChainVerifyError::Transient(format!(
                    "task #{task_id} has no persisted ChainBundle for thin control-plane verification"
                ))
            })?;
        let (single_bundle, _single_receipt) = verify_persisted_bundle_against_evidence(
            task_id,
            evidence,
            &persisted_digest,
            &raw_bundle,
            trust,
        )?;
        protected_paths_set.extend(single_bundle.protected_paths);
        for (list_digest, list_body) in single_bundle.protected_lists {
            if protected_lists
                .get(&list_digest)
                .is_some_and(|e| e != &list_body)
            {
                return Err(crypto_refuse(
                    task_id,
                    format!("conflicting protected_lists payload for {list_digest}"),
                ));
            }
            protected_lists.insert(list_digest, list_body);
        }
        links.push(
            single_bundle
                .links
                .into_inner()
                .into_iter()
                .next()
                .expect("non-empty"),
        );
    }
    let links = NonEmpty::new(links)
        .map_err(|e| crypto_refuse(ordered_task_ids[0], format!("chain links: {e}")))?;
    let combined = ChainBundle {
        anchor: links[0].judged_base().clone(),
        links,
        protected_paths: protected_paths_set.into_iter().collect(),
        protected_lists,
    };
    let receipt = verify_bundle_against_trust(ordered_task_ids[0], &combined, trust)
        .map_err(|e| with_gate_metadata(e, &evidences[0]))?;
    Ok((combined, receipt))
}

fn verify_mission_chain_inner(
    store: &PostgresStore,
    cas_dir: Option<&Path>,
    ordered_task_ids: &[i64],
    expected_single_candidate: Option<&str>,
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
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
    let maybe_evidences = store
        .task_chain_evidences(ordered_task_ids)
        .map_err(|e| TaskChainVerifyError::Transient(format!("chain evidence query: {e}")))?;
    let evidences: Vec<TaskChainEvidence> = ordered_task_ids
        .iter()
        .zip(maybe_evidences)
        .map(|(&id, ev)| {
            ev.ok_or_else(|| {
                TaskChainVerifyError::Transient(format!(
                    "task #{id} has no contract or sealed handoff"
                ))
            })
        })
        .collect::<Result<_, _>>()?;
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
    if let Some(dir) = cas_dir.filter(|d| d.join(spawn_cas::CAS_MARKER).is_file()) {
        let bundle = assemble_cas_bundle(dir, ordered_task_ids, &evidences)
            .map_err(TaskChainVerifyError::Transient)?;
        let receipt = verify_bundle_against_trust(ordered_task_ids[0], &bundle, trust)
            .map_err(|e| with_gate_metadata(e, &evidences[0]))?;
        return Ok((bundle, receipt));
    }
    verify_mission_chain_thin(store, ordered_task_ids, &evidences, trust)
}

pub(crate) fn verify_mission_chain_classified(
    store: &PostgresStore,
    cas_dir: Option<&Path>,
    ordered_task_ids: &[i64],
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
    verify_mission_chain_inner(store, cas_dir, ordered_task_ids, None, trust)
}

pub(crate) fn verify_task_chain_classified(
    store: &PostgresStore,
    cas_dir: Option<&Path>,
    task_id: i64,
    expected_candidate: Option<&str>,
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), TaskChainVerifyError> {
    verify_mission_chain_inner(store, cas_dir, &[task_id], expected_candidate, trust)
}

pub(crate) fn verify_task_chain(
    store: &PostgresStore,
    cas_dir: Option<&Path>,
    task_id: i64,
    expected_candidate: Option<&str>,
    trust: &TrustPolicy,
) -> Result<(ChainBundle, ChainReceipt), String> {
    verify_task_chain_classified(store, cas_dir, task_id, expected_candidate, trust)
        .map_err(TaskChainVerifyError::into_message)
}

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
    let store = crate::open_store()?;
    let maybe_evidences = store
        .task_chain_evidences(&task_ids)
        .map_err(|e| format!("chain evidence query: {e}"))?;
    let evidences: Vec<TaskChainEvidence> = task_ids
        .iter()
        .zip(maybe_evidences)
        .map(|(&id, ev)| ev.ok_or_else(|| format!("task {id} has no contract or sealed handoff")))
        .collect::<Result<_, _>>()?;
    let bundle = assemble_cas_bundle(&cas_dir, &task_ids, &evidences)?;
    let json = serde_json::to_string_pretty(&bundle).map_err(|e| e.to_string())?;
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
        FileLockLease, HandoffPacket, Invariant, LeaseMode, LeasePath, Outcome, RepoPath,
        ReviewAttestationStatement, TaskContract, TrustPolicy, attestation_statement_bytes,
        merkle_changes_digest, review_attestation_statement_bytes, verify_chain,
    };
    use spawn_core::id::CommitId;
    use spawn_node_proto::SigningKey;
    use spawn_postgres::HeldContract;

    use super::*;
    use crate::coord_store::keys::verify_ed25519_raw;

    include!("export_chain_boundary_tests.rs");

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
            producer_model: ev
                .producer_model
                .as_deref()
                .map(|raw| Text::new(raw).expect("producer model")),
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
            intent: None,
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
            producer_model: None,
            handoff_digest: hdig,
            handoff,
            handoff_snapshot: rsnap,
            result_commit: CommitId::new(res).expect("r"),
            result_snapshot: rsnap,
            result_tree: Sha256::of(b"tree").to_string(),
            result_parents: vec![bsnap],
            acceptance: TaskAcceptanceEvidence::Unverified,
            gate_host: None,
            gate_script_sha256: None,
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

    fn standard_trust(
        gate_seed: u8,
        gate_name: &str,
        vd_tag: &[u8],
        review_seed: Option<u8>,
    ) -> (SigningKey, Option<SigningKey>, Sha256, TrustPolicy) {
        let (gk, vd) = (key(gate_seed), Sha256::of(vd_tag));
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key(gate_name, gk.public_key().0);
        trust.insert_gate_verifier_digest(gate_name, vd);
        let rk = review_seed.map(|seed| {
            let k = key(seed);
            trust.insert_review_key("reviewer-1", k.public_key().0);
            k
        });
        (gk, rk, vd, trust)
    }

    fn plain_bundle(
        ev: &[TaskChainEvidence],
        merkle: &[Vec<MerkleFileChange>],
        snaps: &[Vec<ProductionSource>],
    ) -> ChainBundle {
        build_bundle(ev, merkle, snaps, BTreeMap::new()).expect("bundle")
    }

    #[test]
    fn build_bundle_attestations_waves_and_unverified_refusal_matrix() {
        let (gk, _, vd, trust) = standard_trust(7, "gate-runner-1", b"gate-bin", Some(9));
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
        let b2 = plain_bundle(
            &[e1.clone(), e2],
            &[m.clone(), m.clone()],
            &[s.clone(), s.clone()],
        );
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
            let bw = plain_bundle(
                &[e1.clone(), ew],
                &[m.clone(), m.clone()],
                &[s.clone(), s.clone()],
            );
            assert_eq!(
                verify_chain(&bw, &trust, verify_ed25519_raw)
                    .expect("wave")
                    .link_count,
                2
            );
        }
    }

    #[test]
    fn build_bundle_carries_producer_model_and_binds_it_in_proof() {
        let (gk, _, vd, trust) = standard_trust(7, "gate-runner-1", b"gate-bin", None);
        let (m, s) = added(b"pub fn ok() {}\n");
        let (c1, c2) = ("1".repeat(40), "2".repeat(40));
        let (s0, s1) = (Sha256::of(b"s0"), Sha256::of(b"s1"));
        let mut ev = evidence(1, &c1, &c2, s0, s1, "agent_worker_objective_7", gate_acc());
        ev.producer_model = Some("claude-sonnet-4-5".into());
        attach_gate(&mut ev, &gk, "gate-runner-1", vd, b"pm1", &m);
        let bundle = plain_bundle(
            std::slice::from_ref(&ev),
            std::slice::from_ref(&m),
            std::slice::from_ref(&s),
        );
        let link = &bundle.links.as_slice()[0];
        assert_eq!(
            link.producer_model.as_ref().map(Text::as_str),
            Some("claude-sonnet-4-5")
        );
        verify_chain(&bundle, &trust, verify_ed25519_raw).expect("producer model verifies");
        let tampered = NonEmpty::new(vec![ChainLink {
            producer_model: Some(Text::new("gpt-5").unwrap()),
            ..link.clone()
        }])
        .unwrap();
        let mutated = ChainBundle {
            links: tampered,
            ..bundle
        };
        let violations = verify_chain(&mutated, &trust, verify_ed25519_raw)
            .expect_err("producer model is bound in the proof");
        assert!(
            violations
                .iter()
                .any(|v| matches!(v, ChainViolation::ProofDigestMismatch { index: 0, .. })),
            "got {violations:?}"
        );
    }

    #[test]
    fn build_bundle_unverified_review_and_mixed_contract() {
        let (_, rk, _, trust) = standard_trust(7, "gate-runner-1", b"gate-bin", Some(9));
        let rk = rk.expect("rk");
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
        let bu = plain_bundle(
            std::slice::from_ref(&unv),
            &[vec![MerkleFileChange::Deleted {
                path: RepoPath::new("crates/demo/lib.rs").expect("p"),
                base_blob: Sha256::of(b"old"),
            }]],
            &[vec![]],
        );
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
        let br = plain_bundle(&[rev], std::slice::from_ref(&m), std::slice::from_ref(&s));
        assert_eq!(
            verify_chain(&br, &trust, verify_ed25519_raw)
                .expect("rev")
                .link_count,
            1
        );
    }

    #[test]
    fn build_bundle_mixed_gate_and_review_contract() {
        let (gk, rk, vd, trust) = standard_trust(7, "gate-runner-1", b"gate-bin", Some(9));
        let rk = rk.expect("rk");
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
            producer_model: mix
                .producer_model
                .as_deref()
                .map(|raw| Text::new(raw).expect("producer model")),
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
        let bm = plain_bundle(&[mix], &[m], &[s]);
        assert_eq!(
            verify_chain(&bm, &trust, verify_ed25519_raw)
                .expect("mix")
                .link_count,
            1
        );
    }

    #[test]
    fn persisted_bundle_cross_bind_fail_closed_matrix() {
        let (gk, _, vd, trust) = standard_trust(11, "gate-runner-p", b"gate-bin-p", None);
        let (m, s) = added(b"pub fn thin() {}\n");

        // 1. Plain persisted bundle cross-binding + legacy empty fields + 7 tamper cases.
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
        let bundle = plain_bundle(
            std::slice::from_ref(&ev),
            std::slice::from_ref(&m),
            std::slice::from_ref(&s),
        );
        let rcpt = verify_chain(&bundle, &trust, verify_ed25519_raw).expect("v");
        let (dig, raw) = (
            rcpt.chain_digest.to_string(),
            serde_json::to_value(&bundle).expect("j"),
        );
        assert_eq!(
            verify_persisted_bundle_against_evidence(42, &ev, &dig, &raw, &trust).expect("ok"),
            (bundle.clone(), rcpt.clone())
        );

        let mut legacy = raw.clone();
        legacy["parent_contracts"] = serde_json::json!([]);
        legacy["splits"] = serde_json::json!([]);
        assert_eq!(
            verify_persisted_bundle_against_evidence(42, &ev, &dig, &legacy, &trust)
                .expect("legacy empty fields"),
            (bundle, rcpt)
        );

        let (mut wp, mut wc, mut tp, mut ml) = (ev.clone(), ev.clone(), raw.clone(), raw.clone());
        wp.producer = "other".into();
        wc.result_commit = CommitId::new("9".repeat(40)).expect("c");
        tp["links"][0]["proof"] = serde_json::json!(Sha256::of(b"bad").to_string());
        let first = ml["links"][0].clone();
        ml["links"].as_array_mut().expect("a").push(first);
        let mut non_empty_legacy = raw.clone();
        non_empty_legacy["splits"] = serde_json::json!([{"bad": true}]);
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
            (42, &ev, &dig, &non_empty_legacy),
        ] {
            assert!(matches!(
                verify_persisted_bundle_against_evidence(t, e, d, r, &trust),
                Err(TaskChainVerifyError::Cryptographic(_))
            ));
        }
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

    struct GateTaskReq<'a> {
        task: i64,
        contract_digest: Sha256,
        commits: [&'a str; 3],
        rs: Sha256,
        path: &'a str,
        bytes: &'a [u8],
        rm: ResultMerge,
    }

    fn record_gated_task(
        store: &PostgresStore,
        gk: &SigningKey,
        vd: Sha256,
        acc: &NonEmpty<Vec<Acceptance>>,
        req: GateTaskReq<'_>,
    ) {
        let [hc, jb, rc] = req.commits;
        store.task_delivered(req.task, 1).expect("del");
        let ho = HandoffPacket {
            task: req.task,
            contract: req.contract_digest,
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
        let ctx = store.task_signing_context(req.task).expect("c").expect("c");
        let mut g = serde_json::json!({"type":"task.gated","id":req.task,"verdict":"accepted","revision":ctx.revisions,"handoff_digest":hd.to_string(),"handoff_commit":hc,"base":jb,"candidate":rc,"verifier":"gate-runner-mc","verifier_digest":vd.to_string(),"log":"ok"});
        let ed = spawn_postgres::evidence_record_digest("task.gated", &g).expect("ed");
        let merkle = vec![MerkleFileChange::Added {
            path: RepoPath::new(req.path).expect("p"),
            result_blob: Sha256::of(req.bytes),
        }];
        let stmt = AttestationStatement {
            contract: req.contract_digest,
            handoff: hd,
            producer: Text::new(&ctx.producer).expect("p"),
            producer_model: ctx
                .producer_model
                .as_deref()
                .map(|raw| Text::new(raw).expect("producer model")),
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
        use spawn_postgres::testing::TestSchema;

        let schema = TestSchema::new("coord_cli_mission_chain");
        let store = schema.store();
        let source = "/tmp/spawn-cli-mission-chain";
        let mission = store
            .mission_add("mission chain", &serde_json::json!([source]), "human")
            .expect("m");
        store
            .mission_configure(mission, Some("/bin/true"), "gate", None, None, &[])
            .expect("g");
        let (gk, _, vd, trust) = standard_trust(21, "gate-runner-mc", b"gate-bin-mc", None);
        let scratch = crate::test_scratch::TestScratch::new("cli-mc", "chain");
        let cas_dir = scratch.join("cas");
        let cas = CasMerkleStore::open(&cas_dir).expect("cas");
        let (ab, bb, kb) = (
            b"pub fn a() -> u32 { 1 }\n",
            b"pub fn b() -> u32 { 2 }\n",
            b"pub fn keep() {}\n",
        );
        let mc = seed_mission_chain_snapshots(&cas, &store, source, [ab, bb, kb]);

        let acc = gate_acc();
        let mk_task = |w: &str, f: &str| -> (i64, Sha256) {
            let tid = store
                .task_assign(mission, "ephemeral", w, &format!("deliver {f}"), "default")
                .expect("assign");
            let contract = TaskContract {
                task: tid,
                revision: 1,
                mission,
                source: Text::new(source).expect("s"),
                base: BaseRef {
                    commit: CommitId::new(&mc.m0).expect("m0"),
                    snapshot: mc.s0,
                },
                goal: Text::new(format!("deliver {f}")).expect("g"),
                non_goals: vec![],
                leases: BTreeSet::from([FileLockLease {
                    path: LeasePath::File(RepoPath::new(f).expect("f")),
                    mode: LeaseMode::Exclusive,
                }]),
                invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
                acceptance: acc.clone(),
                context: ContextRef {
                    bundle: Sha256::of(b"bundle"),
                    through_event: 1,
                },
                split_from: None,
                intent: None,
            };
            store.task_contract(&contract).expect("contract");
            (tid, contract.digest().expect("digest"))
        };
        let (t1, d1) = mk_task("w1", "src/a.rs");
        let (t2, d2) = mk_task("w2", "src/b.rs");
        record_both_tasks(&store, &gk, vd, &acc, &mc, ((t1, d1), (t2, d2)), (ab, bb));

        verify_mission_chain_outputs(&store, &cas_dir, &trust, (t1, t2), (&mc.m1, &mc.m2));
    }

    fn record_both_tasks(
        store: &PostgresStore,
        gk: &SigningKey,
        vd: Sha256,
        acc: &NonEmpty<Vec<Acceptance>>,
        mc: &MissionChainSeed,
        ((t1, d1), (t2, d2)): ((i64, Sha256), (i64, Sha256)),
        (ab, bb): (&[u8], &[u8]),
    ) {
        record_gated_task(
            store,
            gk,
            vd,
            acc,
            GateTaskReq {
                task: t1,
                contract_digest: d1,
                commits: [&mc.m1, &mc.m0, &mc.m1],
                rs: mc.s1,
                path: "src/a.rs",
                bytes: ab,
                rm: ResultMerge::Direct {},
            },
        );
        record_gated_task(
            store,
            gk,
            vd,
            acc,
            GateTaskReq {
                task: t2,
                contract_digest: d2,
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
        store: &PostgresStore,
        cas_dir: &std::path::Path,
        trust: &TrustPolicy,
        (t1, t2): (i64, i64),
        (m1, m2): (&str, &str),
    ) {
        let (b1, r1) =
            verify_task_chain_classified(store, Some(cas_dir), t1, Some(m1), trust).expect("t1");
        let (b2, r2) =
            verify_task_chain_classified(store, Some(cas_dir), t2, Some(m2), trust).expect("t2");
        let (_fb, fr) =
            verify_mission_chain_classified(store, Some(cas_dir), &[t1, t2], trust).expect("full");
        assert_eq!(fr.link_count, 2);
        assert!(matches!(
            verify_mission_chain_classified(store, Some(cas_dir), &[t2, t1], trust),
            Err(TaskChainVerifyError::Cryptographic(_))
        ));

        persist_verified_chain_bundle(store, t1, &b1, &r1).expect("p1");
        persist_verified_chain_bundle(store, t2, &b2, &r2).expect("p2");
        let (_tb, tr) =
            verify_mission_chain_classified(store, None, &[t1, t2], trust).expect("thin");
        assert_eq!(tr.link_count, 2);
        assert!(matches!(
            verify_mission_chain_classified(store, None, &[t2, t1], trust),
            Err(TaskChainVerifyError::Cryptographic(_))
        ));

        let mut tampered = serde_json::to_value(&b1).expect("j");
        tampered["links"][0]["attestation"]["signature"] = serde_json::json!("A".repeat(86));
        store
            .save_chain_bundle(t1, &r1.chain_digest.to_string(), &tampered)
            .expect("t");
        assert!(matches!(
            verify_mission_chain_classified(store, None, &[t1, t2], trust),
            Err(TaskChainVerifyError::Cryptographic(_))
        ));
    }

    #[test]
    fn verify_bundle_against_trust_classifies_untrusted_verifier_digest_only_when_sole_violation() {
        let mut trust = TrustPolicy::default();
        let gk = SigningKey::from_seed(&[31u8; 32]).expect("gk");
        let vd = Sha256::of(b"new-gate-script-v2");
        let stale_vd = Sha256::of(b"old-gate-script-v1");
        trust.insert_gate_key("gate-runner-mc", gk.public_key().0);
        trust.insert_gate_verifier_digest("gate-runner-mc", stale_vd);

        let acc = NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("clippy").expect("c"),
        }])
        .expect("a");
        let (merkle, sources) = added(b"pub fn ok() {}\n");
        let mut ev = evidence(
            77,
            &"a".repeat(40),
            &"b".repeat(40),
            Sha256::of(b"bs"),
            Sha256::of(b"rs"),
            "agent-77",
            acc,
        );
        attach_gate(&mut ev, &gk, "gate-runner-mc", vd, b"gate-ev", &merkle);
        let bundle = build_bundle(&[ev], &[merkle], &[sources], BTreeMap::new()).expect("bundle");

        let err = verify_bundle_against_trust(77, &bundle, &trust)
            .expect_err("untrusted digest must fail closed");
        assert!(
            matches!(
                err,
                TaskChainVerifyError::UntrustedVerifierDigest {
                    ref verifier,
                    ref verifier_digest,
                    ..
                } if verifier == "gate-runner-mc" && verifier_digest == &vd.to_string()
            ),
            "expected UntrustedVerifierDigest, got {err:?}"
        );

        let mut tampered_link = bundle.links[0].clone();
        if let ChainAttestation::Gate {
            ref mut signature, ..
        } = tampered_link.attestation
        {
            *signature = Text::new("A".repeat(86)).expect("sig");
        }
        let tampered = ChainBundle {
            links: NonEmpty::new(vec![tampered_link]).expect("links"),
            ..bundle
        };
        let mixed_err = verify_bundle_against_trust(77, &tampered, &trust)
            .expect_err("tampered signature + untrusted digest must fail as Cryptographic");
        assert!(
            matches!(mixed_err, TaskChainVerifyError::Cryptographic(_)),
            "expected Cryptographic when another violation is present, got {mixed_err:?}"
        );
    }
}
