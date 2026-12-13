//! Single-truth cryptographic Feature Map verification and bottom-up proof rollup.
//!
//! Verifies each contracted task via [`crate::coord_cli::verify_task_chain_classified`]
//! (backed by a bounded process-local cache keyed on contract/handoff/verifier/gate/
//! trust-policy/CAS digests), folds proofs bottom-up over `parent` containment and
//! `ProductionOnly` `depends_on` edges, and reconciles against `live_anchor`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::coord::{BaselineAttestationStatement, Sha256, TrustPolicy, baseline_check_digest};
use spawn_core::feature_deps::is_test_only_path;
use spawn_postgres::SourceMovedEdge;

use crate::coord_cli::TaskChainVerifyError;

use super::model::Spec;

pub(super) const PROOF_CACHE_CAP: usize = 2048;
pub(super) const PG_BUNDLE_CACHE_SENTINEL: &str = "<pg-bundle>";

fn opt_nonempty_str(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn is_test_only_spec(spec: &Spec) -> bool {
    !spec.files.is_empty() && spec.files.iter().all(|path| is_test_only_path(path))
}

const SINGLE_TRUTH_NODE_DOMAIN: &[u8] = b"spawn-single-truth-node-v1";
const SINGLE_TRUTH_ROOT_DOMAIN: &[u8] = b"spawn-single-truth-mission-root-v1";

/// Why a defined feature is not yet proven. One closed classification per
/// missing-evidence kind, so the card can name the gap and the next step
/// instead of rendering every absence as the same failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum EvidenceGap {
    /// No signed baseline and no verified task chain names this feature.
    MissingSignature,
    /// A trusted baseline exists, but not for the deployed commit and the
    /// verified chain does not carry it there (old signature).
    StaleSignature,
    /// A stored baseline at the deploy commit was refused by the trust policy.
    UntrustedSignature,
    /// A task chain touching this feature was cryptographically rejected.
    ChainBroken,
    /// The trusted baseline ran this feature's check and it did not pass.
    VerificationFailed,
    /// The feature's own proof holds but a dependency or child has none.
    DependencyUnverified,
    /// Chain verification could not run (trust anchors or store read).
    VerificationUnavailable,
}

/// The closed-ADT single-truth verdict attached to each feature node under `"single_truth"`.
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
        /// The kind of evidence that is missing. `None` only for payloads
        /// written before the classification existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<EvidenceGap>,
        /// One actionable sentence naming what proves this feature.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_step: Option<String>,
    },
    /// Candidate commit and all production dependencies/children pass cryptographic `verify_chain`.
    Verified { commit: String, proof_hash: String },
    /// Cryptographically verified commit matches the live deploy anchor head.
    Live {
        commit: String,
        proof_hash: String,
        deploy_event: i64,
    },
    /// A deploy claims this feature without a cryptographic proof: an
    /// observation, never a promotion to `Live`.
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
    pub(super) commit: Option<String>,
    pub(super) reason: String,
}

/// Landed task that lacks a valid cryptographic chain verification proof.
#[derive(Debug, Clone)]
pub(super) struct UnverifiedLandedTask {
    pub(super) task_id: i64,
    pub(super) objective: Option<u32>,
    pub(super) touched_files_set: BTreeSet<String>,
    pub(super) commit: Option<String>,
}

/// A baseline statement verified under the trust policy for the target commit.
#[derive(Debug, Clone)]
pub(super) struct VerifiedBaseline {
    pub(super) statement: BaselineAttestationStatement,
    pub(super) digest: Sha256,
    pub(super) at_ms: Option<i64>,
}

/// Per-mission cryptographic verification context computed from PG + D6 CAS + TrustPolicy.
#[derive(Debug, Clone, Default)]
pub(super) struct SingleTruthContext {
    pub(super) verified_tasks: Vec<VerifiedTaskProof>,
    pub(super) rejected_tasks: Vec<RejectedTaskProof>,
    pub(super) unverified_landed_tasks: Vec<UnverifiedLandedTask>,
    pub(super) verified_chain_head: Option<String>,
    /// The commit the first verified landed chain starts from.
    pub(super) verified_chain_anchor: Option<String>,
    pub(super) verified_chain_commits: BTreeSet<String>,
    pub(super) mission_baseline: Option<String>,
    pub(super) verification_error: Option<String>,
    pub(super) baseline: Option<VerifiedBaseline>,
    /// Why a stored baseline at the target was refused, when one was.
    pub(super) baseline_rejected: Option<String>,
}

/// Where a feature's own proof came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProofSource {
    VerifiedTaskChain,
    SignedBaseline,
}

impl ProofSource {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::VerifiedTaskChain => "verified_task_chain",
            Self::SignedBaseline => "signed_baseline",
        }
    }
}

/// One feature's own proven commit and proof hash, with the evidence source.
#[derive(Debug, Clone)]
pub(super) struct OwnProof {
    pub(super) commit: String,
    pub(super) proof_hash: String,
    pub(super) source: ProofSource,
}

/// Canonical cache key binding a deterministic `verify_chain` outcome to its exact inputs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ProofCacheKey {
    pub(super) task_id: i64,
    pub(super) contract_digest: String,
    pub(super) handoff_digest: String,
    pub(super) verifier_digest: Option<String>,
    pub(super) gate_verdict: Option<String>,
    pub(super) trust_policy_digest: String,
    pub(super) cas_dir: PathBuf,
    pub(super) persisted_chain_digest: Option<String>,
}

/// Cached deterministic verification outcome (`Verified` or cryptographic `Rejected`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CachedTaskOutcome {
    Verified {
        changed_files_set: BTreeSet<String>,
        commit: String,
        proof_hash: String,
    },
    Rejected {
        reason: String,
    },
}

static VERIFIED_TASK_PROOF_CACHE: OnceLock<Mutex<HashMap<ProofCacheKey, CachedTaskOutcome>>> =
    OnceLock::new();

/// Canonical cache key binding a continuous multi-link landed chain verification
/// outcome to its exact task order, per-task contract/handoff/bundle digests,
/// trust policy, CAS directory, and live PG split provenance.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct MissionChainCacheKey {
    pub(super) ordered_task_ids: Vec<i64>,
    pub(super) task_keys: Vec<ProofCacheKey>,
    pub(super) split_provenance_digest: String,
}

/// Verified per-link output cached inside [`CachedMissionChainOutcome`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CachedChainLinkProof {
    pub(super) task_id: i64,
    pub(super) changed_files_set: BTreeSet<String>,
    pub(super) commit: String,
    pub(super) proof_hash: String,
}

/// Deterministic outcome of verifying a contiguous contracted landed sequence:
/// longest unbroken verified prefix plus downstream cryptographic rejections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CachedMissionChainOutcome {
    pub(super) verified_links: Vec<CachedChainLinkProof>,
    pub(super) verified_head: Option<String>,
    /// The chain's anchor, when the whole sequence verified.
    pub(super) verified_anchor: Option<String>,
    pub(super) rejected: Vec<(i64, String)>,
}

static MISSION_CHAIN_PROOF_CACHE: OnceLock<
    Mutex<HashMap<MissionChainCacheKey, CachedMissionChainOutcome>>,
> = OnceLock::new();

fn proof_cache() -> &'static Mutex<HashMap<ProofCacheKey, CachedTaskOutcome>> {
    VERIFIED_TASK_PROOF_CACHE.get_or_init(Mutex::default)
}

fn mission_chain_cache() -> &'static Mutex<HashMap<MissionChainCacheKey, CachedMissionChainOutcome>>
{
    MISSION_CHAIN_PROOF_CACHE.get_or_init(Mutex::default)
}

fn push_len_u64(out: &mut Vec<u8>, len: usize) {
    let n = u64::try_from(len).unwrap_or(u64::MAX);
    out.extend_from_slice(&n.to_be_bytes());
}

fn push_key_map(out: &mut Vec<u8>, keys: &BTreeMap<String, [u8; 32]>) {
    push_len_u64(out, keys.len());
    for (principal, pubkey) in keys {
        push_len_prefixed(out, principal.as_bytes());
        push_len_prefixed(out, pubkey);
    }
}

/// Canonical SHA-256 digest of a [`TrustPolicy`], invalidating cached proof
/// outcomes whenever any trusted gate key, verifier digest, review key, or
/// producer key changes.
pub(super) fn trust_policy_digest(trust: &TrustPolicy) -> String {
    let mut preimage = Vec::new();
    push_len_prefixed(&mut preimage, b"spawn-trust-policy-cache-v1");
    push_key_map(&mut preimage, &trust.gate_keys);
    push_len_u64(&mut preimage, trust.gate_verifier_digests.len());
    for (principal, digests) in &trust.gate_verifier_digests {
        push_len_prefixed(&mut preimage, principal.as_bytes());
        push_len_u64(&mut preimage, digests.len());
        for digest in digests {
            push_len_prefixed(&mut preimage, digest.as_bytes());
        }
    }
    push_key_map(&mut preimage, &trust.review_keys);
    push_key_map(&mut preimage, &trust.producer_keys);
    Sha256::of(&preimage).to_string()
}

fn persisted_bundle_cache_digest(chain_digest: &str, raw_bundle: &Value) -> Option<String> {
    let bytes = serde_json::to_vec(raw_bundle).ok()?;
    let mut preimage = Vec::new();
    push_len_prefixed(&mut preimage, b"spawn-persisted-chain-bundle-v1");
    push_len_prefixed(&mut preimage, chain_digest.as_bytes());
    push_len_prefixed(&mut preimage, &bytes);
    Some(Sha256::of(&preimage).to_string())
}

pub(super) fn build_proof_cache_key(
    task: &Value,
    trust_digest: &str,
    cas_dir: Option<&Path>,
    persisted_chain_digest: Option<String>,
) -> Option<ProofCacheKey> {
    let task_id = task.get("id").and_then(Value::as_i64)?;
    let chain = task.get("chain").and_then(Value::as_object)?;
    let contract_digest = opt_nonempty_str(chain, "contract_digest")?;
    let handoff_digest = opt_nonempty_str(chain, "handoff_digest")?;
    let verifier_digest = opt_nonempty_str(chain, "verifier_digest");
    let gate_verdict = opt_nonempty_str(chain, "gate_verdict");
    Some(ProofCacheKey {
        task_id,
        contract_digest,
        handoff_digest,
        verifier_digest,
        gate_verdict,
        trust_policy_digest: trust_digest.to_string(),
        cas_dir: cas_dir.map_or_else(
            || PathBuf::from(PG_BUNDLE_CACHE_SENTINEL),
            Path::to_path_buf,
        ),
        persisted_chain_digest,
    })
}

fn cache_insert(
    cache: &Mutex<HashMap<ProofCacheKey, CachedTaskOutcome>>,
    key: ProofCacheKey,
    outcome: CachedTaskOutcome,
) {
    let mut guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() >= PROOF_CACHE_CAP && !guard.contains_key(&key) {
        guard.clear();
    }
    guard.insert(key, outcome);
}

pub(super) fn verify_task_with_cache<F>(
    cache: &Mutex<HashMap<ProofCacheKey, CachedTaskOutcome>>,
    key: Option<ProofCacheKey>,
    verify: F,
) -> Result<CachedTaskOutcome, String>
where
    F: FnOnce() -> Result<CachedTaskOutcome, TaskChainVerifyError>,
{
    if let Some(ref cache_key) = key {
        let guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = guard.get(cache_key) {
            return Ok(cached.clone());
        }
    }
    match verify() {
        Ok(outcome) => {
            if let Some(cache_key) = key {
                cache_insert(cache, cache_key, outcome.clone());
            }
            Ok(outcome)
        }
        Err(TaskChainVerifyError::Cryptographic(reason)) => {
            let outcome = CachedTaskOutcome::Rejected { reason };
            if let Some(cache_key) = key {
                cache_insert(cache, cache_key, outcome.clone());
            }
            Ok(outcome)
        }
        Err(TaskChainVerifyError::Transient(err)) => Err(err),
    }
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

fn task_commit(task: &Value) -> Option<String> {
    task.get("candidate")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            task.get("chain")
                .and_then(Value::as_object)
                .and_then(|chain| opt_nonempty_str(chain, "commit"))
        })
}

fn collect_unverified_landed_tasks(tasks: &[Value]) -> Vec<UnverifiedLandedTask> {
    tasks
        .iter()
        .filter(|task| task.get("state").and_then(Value::as_str) == Some("landed"))
        .filter_map(|task| {
            let task_id = task.get("id").and_then(Value::as_i64)?;
            let objective = task
                .get("objective")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok());
            Some(UnverifiedLandedTask {
                task_id,
                objective,
                touched_files_set: task_raw_touched_prod(task),
                commit: task_commit(task),
            })
        })
        .collect()
}

fn resolve_task_cache_key(
    store: &spawn_postgres::PostgresStore,
    task: &Value,
    task_id: i64,
    trust_digest: &str,
    effective_cas_dir: Option<&Path>,
    thin_mode: bool,
) -> Option<ProofCacheKey> {
    if !thin_mode {
        return build_proof_cache_key(task, trust_digest, effective_cas_dir, None);
    }
    match store.get_chain_bundle(task_id) {
        Ok(Some((digest, raw_bundle))) => persisted_bundle_cache_digest(&digest, &raw_bundle)
            .and_then(|fp| build_proof_cache_key(task, trust_digest, effective_cas_dir, Some(fp))),
        Ok(None) => build_proof_cache_key(task, trust_digest, effective_cas_dir, None),
        Err(_) => None,
    }
}

struct VerifyTaskContext<'a> {
    store: &'a spawn_postgres::PostgresStore,
    cas_dir: Option<&'a Path>,
    effective_cas_dir: Option<&'a Path>,
    thin_mode: bool,
    trust: &'a TrustPolicy,
    trust_digest: &'a str,
    cache: &'a Mutex<HashMap<ProofCacheKey, CachedTaskOutcome>>,
}

fn task_objective(task: &Value) -> Option<u32> {
    task.get("objective")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

fn is_contracted_task(task: &Value) -> bool {
    task.get("chain").and_then(Value::as_object).is_some()
}

fn split_provenance_cache_digest(
    parents: &[spawn_core::coord::TaskContract],
    splits: &[spawn_core::coord::SplitEdge],
) -> Option<String> {
    let mut preimage = Vec::new();
    push_len_prefixed(&mut preimage, b"spawn-split-provenance-cache-v1");
    push_len_u64(&mut preimage, parents.len());
    for parent in parents {
        let bytes = serde_json::to_vec(parent).ok()?;
        push_len_prefixed(&mut preimage, &bytes);
    }
    push_len_u64(&mut preimage, splits.len());
    for edge in splits {
        let bytes = serde_json::to_vec(edge).ok()?;
        push_len_prefixed(&mut preimage, &bytes);
    }
    Some(Sha256::of(&preimage).to_string())
}

fn build_mission_chain_cache_key(
    ctx_in: &VerifyTaskContext<'_>,
    tasks: &[&Value],
    ordered_ids: &[i64],
) -> Option<MissionChainCacheKey> {
    let mut task_keys = Vec::with_capacity(tasks.len());
    let mut contract_digests = Vec::with_capacity(tasks.len());
    for (task, &task_id) in tasks.iter().zip(ordered_ids) {
        let key = resolve_task_cache_key(
            ctx_in.store,
            task,
            task_id,
            ctx_in.trust_digest,
            ctx_in.effective_cas_dir,
            ctx_in.thin_mode,
        )?;
        contract_digests.push(key.contract_digest.parse::<Sha256>().ok()?);
        task_keys.push(key);
    }
    let (parents, splits) = ctx_in
        .store
        .get_split_provenance_for_contracts(&contract_digests)
        .ok()?;
    let split_provenance_digest = split_provenance_cache_digest(&parents, &splits)?;
    Some(MissionChainCacheKey {
        ordered_task_ids: ordered_ids.to_vec(),
        task_keys,
        split_provenance_digest,
    })
}

fn mission_chain_cache_insert(
    cache: &Mutex<HashMap<MissionChainCacheKey, CachedMissionChainOutcome>>,
    key: MissionChainCacheKey,
    outcome: CachedMissionChainOutcome,
) {
    let mut guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() >= PROOF_CACHE_CAP && !guard.contains_key(&key) {
        guard.clear();
    }
    guard.insert(key, outcome);
}

fn verify_mission_chain_with_cache<F>(
    cache: &Mutex<HashMap<MissionChainCacheKey, CachedMissionChainOutcome>>,
    key: Option<MissionChainCacheKey>,
    verify: F,
) -> Result<CachedMissionChainOutcome, String>
where
    F: FnOnce() -> Result<CachedMissionChainOutcome, TaskChainVerifyError>,
{
    if let Some(ref cache_key) = key {
        let guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = guard.get(cache_key) {
            return Ok(cached.clone());
        }
    }
    let outcome = verify().map_err(TaskChainVerifyError::into_message)?;
    if let Some(cache_key) = key {
        mission_chain_cache_insert(cache, cache_key, outcome.clone());
    }
    Ok(outcome)
}

fn extract_verified_chain_links(
    bundle: &spawn_core::coord::ChainBundle,
    receipt: &spawn_core::coord::ChainReceipt,
) -> (Vec<CachedChainLinkProof>, Option<String>) {
    let proof_hash = receipt.chain_digest.to_string();
    let links = bundle
        .links
        .iter()
        .map(|link| CachedChainLinkProof {
            task_id: link.contract.task,
            changed_files_set: link
                .merkle_changes
                .iter()
                .map(|change| change.path().as_str().to_string())
                .filter(|path| !is_test_only_path(path))
                .collect(),
            commit: link.result.commit.as_str().to_string(),
            proof_hash: proof_hash.clone(),
        })
        .collect();
    (links, Some(receipt.head.commit.as_str().to_string()))
}

fn verify_contiguous_landed_chain(
    ctx_in: &VerifyTaskContext<'_>,
    ordered_ids: &[i64],
) -> Result<CachedMissionChainOutcome, TaskChainVerifyError> {
    match crate::coord_cli::verify_mission_chain_classified(
        ctx_in.store,
        ctx_in.cas_dir,
        ordered_ids,
        ctx_in.trust,
    ) {
        Ok((bundle, receipt)) => {
            let (verified_links, verified_head) = extract_verified_chain_links(&bundle, &receipt);
            Ok(CachedMissionChainOutcome {
                verified_links,
                verified_head,
                verified_anchor: Some(receipt.anchor.commit.as_str().to_string()),
                rejected: Vec::new(),
            })
        }
        Err(TaskChainVerifyError::Transient(err)) => Err(TaskChainVerifyError::Transient(err)),
        Err(TaskChainVerifyError::Cryptographic(full_reason)) => {
            let mut lo = 0usize;
            let mut hi = ordered_ids.len();
            let mut best_prefix = None;
            let mut break_reason = full_reason;
            while lo + 1 < hi {
                let mid = lo + (hi - lo) / 2;
                match crate::coord_cli::verify_mission_chain_classified(
                    ctx_in.store,
                    ctx_in.cas_dir,
                    &ordered_ids[..mid],
                    ctx_in.trust,
                ) {
                    Ok(ok) => {
                        lo = mid;
                        best_prefix = Some(ok);
                    }
                    Err(TaskChainVerifyError::Cryptographic(reason)) => {
                        hi = mid;
                        break_reason = reason;
                    }
                    Err(TaskChainVerifyError::Transient(err)) => {
                        return Err(TaskChainVerifyError::Transient(err));
                    }
                }
            }
            let (verified_links, verified_head) = best_prefix.as_ref().map_or_else(
                || (Vec::new(), None),
                |(b, r)| extract_verified_chain_links(b, r),
            );
            let rejected = ordered_ids[lo..]
                .iter()
                .map(|&task_id| (task_id, break_reason.clone()))
                .collect();
            Ok(CachedMissionChainOutcome {
                verified_links,
                verified_head,
                verified_anchor: None,
                rejected,
            })
        }
    }
}

fn push_rejected_task(out: &mut SingleTruthContext, task: &Value, task_id: i64, reason: String) {
    out.rejected_tasks.push(RejectedTaskProof {
        task_id,
        objective: task_objective(task),
        touched_files_set: task_raw_touched_prod(task),
        commit: task_commit(task),
        reason,
    });
}

/// Whether the recorded moves strictly between `prev` and `next` landing step
/// main, with no gap, from `prev`'s result to the base `next` was judged on.
fn moves_bridge(prev: &Value, next: &Value, moves: &[SourceMovedEdge]) -> bool {
    let seq = |task: &Value| task["landed_seq"].as_i64().unwrap_or(i64::MAX);
    let (range, chain_base) = (seq(prev)..seq(next), next["chain"]["base_commit"].as_str());
    let base = next["base"].as_str().or(chain_base);
    let (start, mut at) = (task_commit(prev), task_commit(prev));
    for edge in moves.iter().filter(|e| range.contains(&e.session_seq)) {
        at = at.filter(|at| *at == edge.from).map(|_| edge.to.clone());
    }
    base.is_some() && start.as_deref() != base && at.as_deref() == base
}

fn verify_landed_sequence(
    landed: &[&Value],
    moves: &[SourceMovedEdge],
    post_gap_contracted: &[(&Value, i64)],
    own_tasks: &[Value],
    verify_ctx: &VerifyTaskContext<'_>,
    verified_ids: &mut BTreeSet<i64>,
    out: &mut SingleTruthContext,
) {
    for contiguous_landed in landed.chunk_by(|prev, next| !moves_bridge(prev, next, moves)) {
        let ordered_ids: Vec<i64> = contiguous_landed
            .iter()
            .filter_map(|task| task.get("id").and_then(Value::as_i64))
            .collect();
        // Own tasks only: a sibling's link proves the shared files, never an objective.
        let by_id: HashMap<i64, &Value> = own_tasks
            .iter()
            .filter_map(|task| task.get("id").and_then(Value::as_i64).map(|id| (id, task)))
            .collect();
        let cache_key = build_mission_chain_cache_key(verify_ctx, contiguous_landed, &ordered_ids);
        match verify_mission_chain_with_cache(mission_chain_cache(), cache_key, || {
            verify_contiguous_landed_chain(verify_ctx, &ordered_ids)
        }) {
            Ok(outcome) => {
                out.verified_chain_head = outcome.verified_head;
                out.verified_chain_anchor =
                    out.verified_chain_anchor.take().or(outcome.verified_anchor);
                for link in outcome.verified_links {
                    verified_ids.insert(link.task_id);
                    out.verified_chain_commits.insert(link.commit.clone());
                    let objective = by_id.get(&link.task_id).and_then(|t| task_objective(t));
                    out.verified_tasks.push(VerifiedTaskProof {
                        task_id: link.task_id,
                        objective,
                        changed_files_set: link.changed_files_set,
                        commit: link.commit,
                        proof_hash: link.proof_hash,
                    });
                }
                for (task_id, reason) in outcome.rejected {
                    if let Some(&task) = by_id.get(&task_id) {
                        push_rejected_task(out, task, task_id, reason);
                    }
                }
            }
            Err(err) => {
                out.verification_error = Some(err);
            }
        }
        if !ordered_ids.iter().all(|id| verified_ids.contains(id)) {
            break;
        }
    }
    for &(task, gap_id) in post_gap_contracted {
        if let Some(task_id) = task.get("id").and_then(Value::as_i64) {
            push_rejected_task(
                out,
                task,
                task_id,
                format!("broken horizontal continuity after uncontracted landed task #{gap_id}"),
            );
        }
    }
}

fn verify_one_contracted_task(
    task: &Value,
    ctx_in: &VerifyTaskContext<'_>,
    verified_ids: &mut BTreeSet<i64>,
    out: &mut SingleTruthContext,
) {
    let Some(task_id) = task.get("id").and_then(Value::as_i64) else {
        return;
    };
    let objective = task
        .get("objective")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    let fallback_touched = task_raw_touched_prod(task);
    let commit = task_commit(task);
    let cache_key = resolve_task_cache_key(
        ctx_in.store,
        task,
        task_id,
        ctx_in.trust_digest,
        ctx_in.effective_cas_dir,
        ctx_in.thin_mode,
    );
    let outcome = verify_task_with_cache(ctx_in.cache, cache_key, || {
        let (bundle, receipt) = crate::coord_cli::verify_task_chain_classified(
            ctx_in.store,
            ctx_in.cas_dir,
            task_id,
            None,
            ctx_in.trust,
        )?;
        let link = &bundle.links.as_slice()[0];
        let changed_files_set: BTreeSet<String> = link
            .merkle_changes
            .iter()
            .map(|change| change.path().as_str().to_string())
            .filter(|path| !is_test_only_path(path))
            .collect();
        Ok(CachedTaskOutcome::Verified {
            changed_files_set,
            commit: link.result.commit.as_str().to_string(),
            proof_hash: receipt.chain_digest.to_string(),
        })
    });
    match outcome {
        Ok(CachedTaskOutcome::Verified {
            changed_files_set,
            commit,
            proof_hash,
        }) => {
            verified_ids.insert(task_id);
            out.verified_tasks.push(VerifiedTaskProof {
                task_id,
                objective,
                changed_files_set,
                commit,
                proof_hash,
            });
        }
        Ok(CachedTaskOutcome::Rejected { reason }) | Err(reason) => {
            out.rejected_tasks.push(RejectedTaskProof {
                task_id,
                objective,
                touched_files_set: fallback_touched,
                commit,
                reason,
            });
        }
    }
}

struct PartitionedTasks<'a> {
    /// Landings before the newest one `reanchor` accepted: behind its signed baseline.
    behind_baseline: Vec<&'a Value>,
    contiguous_landed: Vec<&'a Value>,
    post_gap_contracted: Vec<(&'a Value, i64)>,
    other_contracted: Vec<&'a Value>,
}

fn partition_mission_tasks<'a>(
    tasks: &'a [Value],
    stream: Option<Vec<&'a Value>>,
    mut reanchor: impl FnMut(&Value) -> bool,
) -> PartitionedTasks<'a> {
    let mut landed_tasks: Vec<&Value> = Vec::new();
    let mut other_contracted: Vec<&Value> = Vec::new();
    for task in tasks {
        match task.get("state").and_then(Value::as_str) {
            Some("landed") => landed_tasks.push(task),
            Some("cancelled") => {}
            _ if is_contracted_task(task) => other_contracted.push(task),
            _ => {}
        }
    }
    let mut landed_tasks = stream.unwrap_or(landed_tasks);
    landed_tasks.sort_by_key(|task| {
        (
            task.get("landed_seq")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX),
            task.get("updated_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX),
            task.get("id").and_then(Value::as_i64).unwrap_or(i64::MAX),
        )
    });
    landed_tasks.dedup_by_key(|task| task.get("id").and_then(Value::as_i64));
    let start = landed_tasks
        .iter()
        .rposition(|t| is_contracted_task(t) && reanchor(t));
    let behind_baseline = landed_tasks.drain(..start.unwrap_or(0)).collect();

    let mut seen_contracted = false;
    let mut gap_task_id: Option<i64> = None;
    let mut contiguous_landed: Vec<&Value> = Vec::new();
    let mut post_gap_contracted: Vec<(&Value, i64)> = Vec::new();
    for task in landed_tasks {
        let contracted_task = is_contracted_task(task);
        if !seen_contracted {
            if contracted_task {
                seen_contracted = true;
                contiguous_landed.push(task);
            }
        } else if let Some(gap_id) = gap_task_id {
            if contracted_task && tasks.iter().any(|own| own["id"] == task["id"]) {
                post_gap_contracted.push((task, gap_id));
            }
        } else if contracted_task {
            contiguous_landed.push(task);
        } else {
            gap_task_id = Some(task.get("id").and_then(Value::as_i64).unwrap_or(0));
        }
    }
    PartitionedTasks {
        behind_baseline,
        contiguous_landed,
        post_gap_contracted,
        other_contracted,
    }
}

/// Cryptographically verify every contracted task in `mission` using
/// `verify_mission_chain_classified` for the contiguous landed sequence and
/// `verify_task_chain_classified` for non-landed contracted candidates (from PG
/// and D6 CAS when `cas_dir` is available, or from persisted
/// self-authenticating `ChainBundle` on thin control planes) backed by bounded
/// proof caches. Never trusts bare `gate_signed` or `review_signed` booleans;
/// fails closed when `trust` is unavailable.
pub(super) fn verify_mission_tasks_crypto(
    store: &spawn_postgres::PostgresStore,
    mission: &Value,
    stream: Option<(Vec<&Value>, &[SourceMovedEdge], Vec<i64>)>,
    live_anchor: Option<&Value>,
    cas_dir: Option<&Path>,
    trust: Option<&TrustPolicy>,
    config_error: Option<&str>,
) -> SingleTruthContext {
    let mut ctx = SingleTruthContext {
        mission_baseline: mission
            .get("baseline")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        ..SingleTruthContext::default()
    };
    let anchor_head = parse_live_anchor(live_anchor).map(|anchor| anchor.head);
    let target = anchor_head.clone().or_else(|| ctx.mission_baseline.clone());
    let (stream, moves, peers) =
        stream.map_or((None, &[][..], Vec::new()), |(l, m, p)| (Some(l), m, p));
    let own = mission.get("id").and_then(Value::as_i64);
    let missions: Vec<i64> = own
        .into_iter()
        .chain(peers.into_iter().filter(|p| Some(*p) != own))
        .collect();
    let baseline_at = |at: Option<&str>| load_verified_baseline(store, &missions, at, trust);
    let mission_baseline = anchor_head.and(ctx.mission_baseline.clone());
    let (baseline, rejected) = load_mission_baseline(
        store,
        &missions,
        target.as_deref(),
        mission_baseline.as_deref(),
        trust,
    );
    ctx.baseline = baseline;
    ctx.baseline_rejected = rejected;
    let Some(tasks) = mission.get("tasks").and_then(Value::as_array) else {
        return ctx;
    };
    // Without a baseline at the target, the newest landing judged on a signed
    // baseline `B` starts the chain: what landed before it is behind `B`.
    let attested = match (&ctx.baseline, trust) {
        (None, Some(_)) => store
            .feature_attestation_commits(&missions)
            .unwrap_or_default(),
        _ => BTreeSet::new(),
    };
    let mut reanchor = None;
    let partition = partition_mission_tasks(tasks, stream, |task| {
        let base = task["base"]
            .as_str()
            .map(str::trim)
            .filter(|b| !b.is_empty());
        let base = base.or(task["chain"]["base_commit"].as_str());
        reanchor = base
            .filter(|b| attested.contains(*b))
            .and_then(|b| baseline_at(Some(b)).0);
        reanchor.is_some()
    });
    let Some(trust) = begin_verification(&mut ctx, tasks, &partition, config_error, trust) else {
        return ctx;
    };

    let trust_digest = trust_policy_digest(trust);
    let has_local_cas = cas_dir.is_some_and(|d| d.join(spawn_cas::CAS_MARKER).is_file());
    let verify_ctx = VerifyTaskContext {
        store,
        cas_dir,
        effective_cas_dir: has_local_cas.then_some(cas_dir).flatten(),
        thin_mode: !has_local_cas,
        trust,
        trust_digest: &trust_digest,
        cache: proof_cache(),
    };
    let mut verified_ids = BTreeSet::new();
    verify_landed_sequence(
        &partition.contiguous_landed,
        moves,
        &partition.post_gap_contracted,
        tasks,
        &verify_ctx,
        &mut verified_ids,
        &mut ctx,
    );
    for task in partition.other_contracted {
        verify_one_contracted_task(task, &verify_ctx, &mut verified_ids, &mut ctx);
    }
    let behind = |id: i64| partition.behind_baseline.iter().any(|t| t["id"] == id);
    ctx.unverified_landed_tasks = collect_unverified_landed_tasks(tasks)
        .into_iter()
        .filter(|t| !verified_ids.contains(&t.task_id) && !behind(t.task_id))
        .collect();
    ctx.verified_tasks.sort_by_key(|p| p.task_id);
    let unbroken = partition.post_gap_contracted.is_empty();
    if let Some(b) = reanchor.filter(|b| unbroken && carries_forward(&ctx, b, target.as_deref())) {
        let commit = b.statement.commit.as_str().to_string();
        ctx.verified_chain_commits.insert(commit);
        ctx.baseline = Some(b);
    }
    ctx
}

/// Prepare the verification pass: no contracted work and every gap that
/// leaves nothing to verify return `None` after recording why. Fails closed
/// without a trust policy; never promotes an unverifiable chain.
fn begin_verification<'a>(
    ctx: &mut SingleTruthContext,
    tasks: &[Value],
    partition: &PartitionedTasks<'_>,
    config_error: Option<&str>,
    trust: Option<&'a TrustPolicy>,
) -> Option<&'a TrustPolicy> {
    let empty = partition.contiguous_landed.is_empty()
        && partition.post_gap_contracted.is_empty()
        && partition.other_contracted.is_empty();
    let reason = if empty {
        None
    } else if let Some(err) = config_error {
        Some(err.to_string())
    } else if trust.is_none() {
        Some("SPAWN_TRUST_ANCHORS_FILE is not configured for chain verification".to_string())
    } else {
        return trust;
    };
    ctx.unverified_landed_tasks = collect_unverified_landed_tasks(tasks);
    ctx.verification_error = reason;
    None
}

/// Whether `b` carries forward to `target`: a chain from `b`'s commit itself
/// verified, with nothing rejected or unproven, up to the target.
fn carries_forward(ctx: &SingleTruthContext, b: &VerifiedBaseline, target: Option<&str>) -> bool {
    ctx.rejected_tasks.is_empty()
        && ctx.unverified_landed_tasks.is_empty()
        && ctx.verified_chain_anchor.as_deref() == Some(b.statement.commit.as_str())
        && target.is_some()
        && ctx.verified_chain_head.as_deref() == target
}

/// The trusted baseline in force: one at the target when present, else the
/// mission's own carried-forward one. A rejection is reported only when no
/// baseline verified, so a stale row can never shadow a good one.
fn load_mission_baseline(
    store: &spawn_postgres::PostgresStore,
    missions: &[i64],
    target: Option<&str>,
    fallback: Option<&str>,
    trust: Option<&TrustPolicy>,
) -> (Option<VerifiedBaseline>, Option<String>) {
    let (primary, primary_rejected) = load_verified_baseline(store, missions, target, trust);
    if primary.is_some() {
        return (primary, None);
    }
    if fallback == target {
        return (None, primary_rejected);
    }
    let (fallback, fallback_rejected) = load_verified_baseline(store, missions, fallback, trust);
    if fallback.is_some() {
        (fallback, None)
    } else {
        (None, primary_rejected.or(fallback_rejected))
    }
}

/// The first of `missions`' baselines at `target` that names it and verifies
/// as a gate attestation, plus why a stored one was refused when none
/// verified. A refused statement is never promoted; the reason is only
/// evidence for the card's diagnosis.
fn load_verified_baseline(
    store: &spawn_postgres::PostgresStore,
    missions: &[i64],
    target: Option<&str>,
    trust: Option<&TrustPolicy>,
) -> (Option<VerifiedBaseline>, Option<String>) {
    let (Some(target), Some(trust)) = (target, trust) else {
        return (None, None);
    };
    let at = short_commit(target);
    let mut rejected = None;
    for &mission in missions {
        let Ok(Some(row)) = store.feature_attestation_get(mission, target) else {
            continue;
        };
        let Some(text) = row.get("statement").and_then(Value::as_str) else {
            rejected.get_or_insert_with(|| format!("stored baseline at {at} has no statement"));
            continue;
        };
        let Ok(statement) = BaselineAttestationStatement::decode(text.as_bytes()) else {
            rejected.get_or_insert_with(|| {
                format!("stored baseline at {at} is not a canonical statement")
            });
            continue;
        };
        let verify = crate::coord_store::keys::verify_ed25519_raw;
        let signature = row
            .get("signature")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !statement.verify_trusted(signature, trust, verify) {
            rejected.get_or_insert_with(|| {
                format!("stored baseline at {at} is not signed by a trusted gate verifier")
            });
            continue;
        }
        if statement.commit.as_str() != target {
            rejected.get_or_insert_with(|| format!("stored baseline at {at} names another commit"));
            continue;
        }
        let digest = Sha256::of(text.as_bytes());
        let at_ms = row.get("at_ms").and_then(Value::as_i64);
        return (
            Some(VerifiedBaseline {
                statement,
                digest,
                at_ms,
            }),
            None,
        );
    }
    (None, rejected)
}

/// `spec`'s result in the trusted baseline: its proof when its check passed
/// there, else why not. The baseline attests the whole tree at its commit, so
/// landings before it never poison it.
fn baseline_result(spec: &Spec, ctx: &SingleTruthContext) -> Option<Result<OwnProof, String>> {
    let baseline = ctx.baseline.as_ref()?;
    let commit = baseline.statement.commit.as_str();
    let (kind, check) = spec.verification.as_ref()?.check.run_parts()?;
    let results = &baseline.statement.results;
    let result = results.iter().find(|r| r.id == spec.id)?;
    let at = short_commit(commit);
    if result.check_digest != baseline_check_digest(kind, check) {
        return Some(Err(format!("baseline at {at} ran another check")));
    }
    if !result.passed {
        let exit = result.exit;
        return Some(Err(format!(
            "baseline check did not pass at {at} (exit {exit})"
        )));
    }
    let (digest, id) = (&baseline.digest, &spec.id);
    let leaf = format!("spawn-single-truth-baseline-leaf-v1\n{digest}\n{id}");
    Some(Ok(OwnProof {
        commit: commit.to_string(),
        proof_hash: Sha256::of(leaf.as_bytes()).to_string(),
        source: ProofSource::SignedBaseline,
    }))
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

fn match_rejected_task_reason(spec: &Spec, ctx: &SingleTruthContext) -> Option<String> {
    let prod_files = spec_prod_files(spec);
    ctx.rejected_tasks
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
        .map(|rej| format!("task #{}: {}", rej.task_id, rej.reason))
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
    own_verified: &BTreeMap<String, OwnProof>,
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
            } else if let Some(own) = own_verified.get(&spec.id) {
                let proof_hash = if children.is_empty() && deps.is_empty() {
                    own.proof_hash.clone()
                } else {
                    compute_single_truth_node_hash(
                        &spec.id,
                        Some(&own.proof_hash),
                        children,
                        deps,
                        &proven,
                    )
                };
                proven.insert(spec.id.clone(), (own.commit.clone(), proof_hash));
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

/// The live deploy anchor: the deploy event that shipped the running source.
#[derive(Debug, Clone)]
pub(super) struct LiveAnchor {
    pub(super) event: i64,
    pub(super) head: String,
    pub(super) at_ms: Option<i64>,
}

fn parse_live_anchor(live_anchor: Option<&Value>) -> Option<LiveAnchor> {
    let anchor = live_anchor?;
    if anchor.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let event = anchor.get("event").and_then(Value::as_i64)?;
    let head = anchor
        .get("head")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|h| !h.is_empty())?
        .to_string();
    Some(LiveAnchor {
        event,
        head,
        at_ms: anchor.get("at_ms").and_then(Value::as_i64),
    })
}

/// The next action that would prove a feature with `gap`, one sentence.
fn gap_next_step(gap: EvidenceGap) -> &'static str {
    match gap {
        EvidenceGap::MissingSignature => {
            "Run the trusted gate verifier on the deployed commit and store its signed baseline."
        }
        EvidenceGap::StaleSignature => {
            "Re-run the trusted gate verifier on the deployed commit; a signature for another commit does not prove it."
        }
        EvidenceGap::UntrustedSignature => {
            "Store a baseline signed by a trusted gate verifier for the deployed commit."
        }
        EvidenceGap::ChainBroken => {
            "Re-verify the rejected task's chain and re-land it with a valid proof."
        }
        EvidenceGap::VerificationFailed => {
            "Fix the failing check, then re-run the trusted verifier and sign a new baseline."
        }
        EvidenceGap::DependencyUnverified => {
            "Prove the named dependencies and children first; this feature inherits their evidence."
        }
        EvidenceGap::VerificationUnavailable => {
            "Configure SPAWN_TRUST_ANCHORS_FILE so cryptographic chain verification can run."
        }
    }
}

fn unproven(
    reason: String,
    cause: EvidenceGap,
    missing_children: Vec<String>,
    unverified_dependencies: Vec<String>,
) -> FeatureTruth {
    FeatureTruth::Unproven {
        reason,
        missing_children,
        unverified_dependencies,
        cause: Some(cause),
        next_step: Some(gap_next_step(cause).to_string()),
    }
}

fn derive_node_base_truth(
    spec: &Spec,
    ctx: &SingleTruthContext,
    own_verified: &BTreeMap<String, OwnProof>,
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
        let cause = if !missing_children.is_empty() || !unverified_dependencies.is_empty() {
            EvidenceGap::DependencyUnverified
        } else if ctx.baseline_rejected.is_some() {
            EvidenceGap::UntrustedSignature
        } else {
            EvidenceGap::MissingSignature
        };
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
        return unproven(reason, cause, missing_children, unverified_dependencies);
    }
    if spec.verification.is_none() {
        return FeatureTruth::Undefined {};
    }
    let baseline_failure = baseline_result(spec, ctx).and_then(Result::err);
    let baseline_failure = baseline_failure.filter(|_| !own_verified.contains_key(&spec.id));
    let task_rejection = match_rejected_task_reason(spec, ctx);
    let rejected = task_rejection
        .clone()
        .or_else(|| ctx.verification_error.clone());
    let own = own_verified.contains_key(&spec.id);
    let cause = if baseline_failure.is_some() {
        EvidenceGap::VerificationFailed
    } else if own {
        EvidenceGap::DependencyUnverified
    } else if ctx.verification_error.is_some() {
        EvidenceGap::VerificationUnavailable
    } else if task_rejection.is_some() {
        EvidenceGap::ChainBroken
    } else if ctx.baseline_rejected.is_some() {
        EvidenceGap::UntrustedSignature
    } else if ctx.baseline.is_some() {
        EvidenceGap::StaleSignature
    } else {
        EvidenceGap::MissingSignature
    };
    let reason = if own {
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
    } else if let Some(rej) = baseline_failure.or(rejected) {
        rej
    } else if ctx.baseline.is_some() {
        "signed baseline does not cover this feature on the deployed commit".to_string()
    } else {
        "no cryptographically verified task for feature".to_string()
    };
    unproven(reason, cause, missing_children, unverified_dependencies)
}

fn spec_matches_task(
    spec: &Spec,
    prod_files: &BTreeSet<&str>,
    objective: Option<u32>,
    touched_files: &BTreeSet<String>,
) -> bool {
    let objective_matches = objective.is_some_and(|obj| spec.objectives.contains(&obj));
    let file_matches = !prod_files.is_empty()
        && touched_files
            .iter()
            .any(|touched| prod_files.contains(touched.as_str()));
    objective_matches || file_matches
}

fn short_commit(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

fn unverified_live_drift_reason(
    spec: &Spec,
    ctx: &SingleTruthContext,
    anchor_head: &str,
) -> Option<String> {
    let prod_files = spec_prod_files(spec);
    let baseline_matches = ctx.mission_baseline.as_deref() == Some(anchor_head);
    if let Some(rej) = ctx
        .rejected_tasks
        .iter()
        .filter(|entry| {
            spec_matches_task(spec, &prod_files, entry.objective, &entry.touched_files_set)
                && (entry.commit.as_deref() == Some(anchor_head) || baseline_matches)
        })
        .max_by_key(|entry| entry.task_id)
    {
        return Some(format!(
            "rejected task #{} on deploy anchor {}: {}",
            rej.task_id,
            short_commit(anchor_head),
            rej.reason
        ));
    }
    if let Some(landed) = ctx
        .unverified_landed_tasks
        .iter()
        .filter(|entry| {
            spec_matches_task(spec, &prod_files, entry.objective, &entry.touched_files_set)
                && (entry.commit.as_deref() == Some(anchor_head) || baseline_matches)
        })
        .max_by_key(|entry| entry.task_id)
    {
        return Some(format!(
            "landed task #{} on deploy anchor {} lacks cryptographic chain proof",
            landed.task_id,
            short_commit(anchor_head)
        ));
    }
    None
}

fn reconcile_with_live_anchor(
    spec: &Spec,
    base_truth: FeatureTruth,
    ctx: &SingleTruthContext,
    anchor_info: Option<&LiveAnchor>,
) -> FeatureTruth {
    match base_truth {
        FeatureTruth::Verified { commit, proof_hash } => match anchor_info {
            // Live requires the anchor's exact commit or a verified chain
            // that ends at it: a deploy record alone never proves a feature.
            // A rollback anchor is older than the chain, so its head cannot
            // match a newer verified head and nothing is promoted by it.
            Some(anchor)
                if anchor.head == commit
                    || (ctx.verified_chain_head.as_deref() == Some(anchor.head.as_str())
                        && ctx.verified_chain_commits.contains(&commit)) =>
            {
                FeatureTruth::Live {
                    commit,
                    proof_hash,
                    deploy_event: anchor.event,
                }
            }
            _ => FeatureTruth::Verified { commit, proof_hash },
        },
        other => {
            if let Some(anchor) = anchor_info
                && let Some(reason) = unverified_live_drift_reason(spec, ctx, &anchor.head)
            {
                return FeatureTruth::UnverifiedLiveDrift {
                    deploy_event: anchor.event,
                    reason,
                };
            }
            other
        }
    }
}

/// The verification word for a feature's release evidence: the same verdict
/// as `single_truth`, worded for the separated evidence panel.
fn verification_state(truth: &FeatureTruth) -> &'static str {
    match truth {
        FeatureTruth::Undefined {} => "undefined",
        FeatureTruth::Verified { .. } => "verified",
        FeatureTruth::Live { .. } => "live",
        FeatureTruth::UnverifiedLiveDrift { .. } => "unproven",
        FeatureTruth::Unproven { cause, .. } => match cause {
            Some(EvidenceGap::VerificationFailed) => "failed",
            Some(EvidenceGap::UntrustedSignature) => "untrusted",
            Some(EvidenceGap::StaleSignature) => "stale",
            Some(EvidenceGap::ChainBroken) => "broken",
            Some(EvidenceGap::VerificationUnavailable) => "unavailable",
            _ => "unproven",
        },
    }
}

/// One feature's release evidence, kept apart by kind: the deploy version,
/// the task-line baseline, the verification verdict with its source, and
/// the runtime observation (unknown unless a live probe names this feature).
fn feature_release_evidence(
    ctx: &SingleTruthContext,
    anchor: Option<&LiveAnchor>,
    own: Option<&OwnProof>,
    truth: &FeatureTruth,
) -> Value {
    let deploy = anchor.map_or(
        Value::Null,
        |anchor| json!({"event": anchor.event, "head": anchor.head, "at_ms": anchor.at_ms}),
    );
    let baseline = ctx.baseline.as_ref().map_or_else(
        || {
            ctx.mission_baseline.as_ref().map_or(
                Value::Null,
                |commit| json!({"commit": commit, "signed": false, "at_ms": Value::Null}),
            )
        },
        |baseline| {
            json!({
                "commit": baseline.statement.commit.as_str(),
                "signed": true,
                "at_ms": baseline.at_ms,
            })
        },
    );
    // A domain's proof is its children's rollup, not one task's leaf.
    let leaf = match (own, truth) {
        (Some(proof), _) => Some((proof.commit.clone(), proof.proof_hash.clone())),
        (
            None,
            FeatureTruth::Verified { commit, proof_hash }
            | FeatureTruth::Live {
                commit, proof_hash, ..
            },
        ) => Some((commit.clone(), proof_hash.clone())),
        (None, _) => None,
    };
    let source = match (own, truth) {
        (Some(proof), _) => proof.source.as_str(),
        (None, FeatureTruth::Verified { .. } | FeatureTruth::Live { .. }) => "domain_rollup",
        (None, _) => "none",
    };
    json!({
        "deploy": deploy,
        "baseline": baseline,
        "verification": {
            "state": verification_state(truth),
            "commit": leaf.as_ref().map(|(commit, _)| commit.clone()),
            "proof_hash": leaf.as_ref().map(|(_, proof_hash)| proof_hash.clone()),
            "source": source,
        },
        // No online probe names a capability yet: absence of a runtime
        // observation is unknown, never a feature failure.
        "runtime": {"state": "unknown", "source": "none"},
    })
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
    let anchor_info = parse_live_anchor(live_anchor);
    let anchor_head = anchor_info.as_ref().map(|anchor| anchor.head.as_str());
    // A baseline at the target binds it; one carried forward from an older
    // commit yields to the landings after it.
    let direct = ctx.baseline.as_ref().is_some_and(|b| {
        let at = Some(b.statement.commit.as_str());
        anchor_head == at || ctx.mission_baseline.as_deref() == at
    });
    let own_verified: BTreeMap<String, OwnProof> = specs
        .iter()
        .filter_map(|spec| {
            if spec.kind == "domain" || spec.verification.is_none() {
                return None;
            }
            let task = || {
                match_verified_for_spec(spec, &ctx.verified_tasks).map(|proof| OwnProof {
                    commit: proof.commit.clone(),
                    proof_hash: proof.proof_hash.clone(),
                    source: ProofSource::VerifiedTaskChain,
                })
            };
            // A direct baseline that ran this check and failed (or ran another
            // check) fails closed: an older task proof never masks it.
            let own = match (direct, baseline_result(spec, ctx)) {
                (true, Some(result)) => result.ok(),
                (true, None) => task(),
                (false, result) => task().or_else(|| result.and_then(Result::ok)),
            }?;
            Some((spec.id.clone(), own))
        })
        .collect();
    let proven = solve_least_fixed_point(specs, &graph, &own_verified);

    let mut summary = SingleTruthSummary::default();
    let mut verified_hashes: Vec<(String, String)> = Vec::new();
    for (spec, row) in specs.iter().zip(features.iter_mut()) {
        let base_truth =
            derive_node_base_truth(spec, ctx, &own_verified, &proven, &spec_by_id, &graph);
        let final_truth = reconcile_with_live_anchor(spec, base_truth, ctx, anchor_info.as_ref());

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
                "release_evidence".to_string(),
                feature_release_evidence(
                    ctx,
                    anchor_info.as_ref(),
                    own_verified.get(&spec.id),
                    &final_truth,
                ),
            );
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

/// A mission's release evidence, the four kinds kept apart: the deploy
/// version, the task-line baseline (signed or not), the verification counts
/// and root proof, and the runtime observation. A main-red episode on the
/// deployed version is a runtime reading; with none, runtime is unknown.
pub(super) fn mission_release_evidence(
    mission: &Value,
    live_anchor: Option<&Value>,
    ctx: &SingleTruthContext,
    summary: &SingleTruthSummary,
    blocker: Option<&Value>,
) -> Value {
    let anchor = parse_live_anchor(live_anchor);
    let deploy = anchor.map_or(
        Value::Null,
        |anchor| json!({"event": anchor.event, "head": anchor.head, "at_ms": anchor.at_ms}),
    );
    let mission_baseline = ctx.mission_baseline.as_deref().or_else(|| {
        mission
            .get("baseline")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|commit| !commit.is_empty())
    });
    let baseline = ctx.baseline.as_ref().map_or_else(
        || {
            mission_baseline.map_or(Value::Null, |commit| {
                json!({
                    "commit": commit,
                    "signed": false,
                    "at_ms": Value::Null,
                    "rejected": ctx.baseline_rejected,
                })
            })
        },
        |baseline| {
            json!({
                "commit": baseline.statement.commit.as_str(),
                "signed": true,
                "at_ms": baseline.at_ms,
                "rejected": Value::Null,
            })
        },
    );
    let runtime = match blocker {
        Some(red) if red["kind"] == "main_red" && red["stale"].as_bool() == Some(false) => json!({
            "state": "red",
            "source": "main_red",
            "scenario": red["scenario"],
            "main": red["main"],
            "current_main": red["current_main"],
            "at_ms": red["red_ms"],
            "probed_ms": red["probed_ms"],
            "failures": red["failures"],
        }),
        _ => json!({"state": "unknown", "source": "none"}),
    };
    json!({
        "deploy": deploy,
        "baseline": baseline,
        "verification": {
            "state": if summary.unproven > 0 || summary.unverified_live_drift > 0 {
                "unproven"
            } else if summary.live > 0 {
                "live"
            } else if summary.verified > 0 {
                "verified"
            } else {
                "undefined"
            },
            "counts": {
                "undefined": summary.undefined,
                "unproven": summary.unproven,
                "verified": summary.verified,
                "live": summary.live,
                "unverified_live_drift": summary.unverified_live_drift,
            },
            "root_proof_hash": summary.root_proof_hash,
            "source": "single_truth",
        },
        "runtime": runtime,
    })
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

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::{BTreeSet, HashMap};
    use std::sync::Mutex;

    use serde_json::json;

    use super::{
        CachedTaskOutcome, ProofCacheKey, build_proof_cache_key, persisted_bundle_cache_digest,
        verify_task_with_cache,
    };

    #[test]
    fn proof_cache_key_differs_when_persisted_chain_digest_changes() {
        let task = json!({
            "id": 42,
            "chain": {
                "contract_digest": "sha256:aaaa",
                "handoff_digest": "sha256:bbbb",
                "verifier_digest": "sha256:cccc",
                "gate_verdict": "accepted"
            }
        });
        let key_none = build_proof_cache_key(&task, "tp", None, None).expect("key none");
        let key_v1 = build_proof_cache_key(&task, "tp", None, Some("sha256:1111".to_string()))
            .expect("key v1");
        let key_v2 = build_proof_cache_key(&task, "tp", None, Some("sha256:2222".to_string()))
            .expect("key v2");

        assert_ne!(key_none, key_v1);
        assert_ne!(key_v1, key_v2);

        let cache: Mutex<HashMap<ProofCacheKey, CachedTaskOutcome>> = Mutex::new(HashMap::new());
        let calls = Cell::new(0usize);
        let verified = CachedTaskOutcome::Verified {
            changed_files_set: BTreeSet::new(),
            commit: "a".repeat(40),
            proof_hash: "sha256:proof".to_string(),
        };

        verify_task_with_cache(&cache, Some(key_v1.clone()), || {
            calls.set(calls.get() + 1);
            Ok(verified.clone())
        })
        .expect("v1 first");
        verify_task_with_cache(&cache, Some(key_v1), || {
            calls.set(calls.get() + 1);
            Ok(verified.clone())
        })
        .expect("v1 hit");
        assert_eq!(calls.get(), 1);

        verify_task_with_cache(&cache, Some(key_v2), || {
            calls.set(calls.get() + 1);
            Ok(CachedTaskOutcome::Rejected {
                reason: "tampered bundle".to_string(),
            })
        })
        .expect("v2 invalidates cache");
        assert_eq!(calls.get(), 2);

        let fp_orig =
            persisted_bundle_cache_digest("sha256:d1", &json!({"links": [{"sig": "ok"}]}))
                .expect("fp orig");
        let fp_digest_changed =
            persisted_bundle_cache_digest("sha256:d2", &json!({"links": [{"sig": "ok"}]}))
                .expect("fp digest changed");
        let fp_tampered_bundle =
            persisted_bundle_cache_digest("sha256:d1", &json!({"links": [{"sig": "bad"}]}))
                .expect("fp tampered bundle");
        assert_ne!(fp_orig, fp_digest_changed);
        assert_ne!(fp_orig, fp_tampered_bundle);
    }
}
