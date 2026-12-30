//! Single-truth cryptographic Feature Map verification and bottom-up proof rollup.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::coord::{BaselineAttestationStatement, Sha256, TrustPolicy, baseline_check_digest};
use spawn_core::feature_coverage::EffectProbe;
use spawn_core::feature_deps::is_test_only_path;
use spawn_postgres::SourceMovedEdge;

use crate::coord_cli::TaskChainVerifyError;
use crate::serve::lock::lock;
use crate::serve::trimmed;

use super::feature_truth_rollup_verified::{
    SpawnFeatureTruthRollupLivePolicyMode as LivePolicyMode,
    SpawnFeatureTruthRollupNodeRole as NodeRole, SpawnFeatureTruthRollupTruthState as TruthState,
    spawn_feature_truth_rollup_combine_dep_truth, spawn_feature_truth_rollup_reconcile_live_truth,
    spawn_feature_truth_rollup_rollup_base_truth,
};
use super::model::Spec;
pub(super) use super::runtime_obs::{
    AttestationCache, BaselineLookup, BaselineTtlPolicy, BaselineTtlState, ContentAddressedProof,
    RuntimeProbeObservation, RuntimeSummary, SourceRedEpisode, StaleBaseline,
    cached_attested_commits, compute_runtime_verdicts, feature_release_evidence,
    load_content_addressed_proofs, load_mission_baseline, load_verified_baseline,
    mission_release_evidence, parse_runtime_probes, parse_source_reds, summarize_runtime,
};

pub(super) const PROOF_CACHE_CAP: usize = 2048;
pub(super) const PG_BUNDLE_CACHE_SENTINEL: &str = "<pg-bundle>";

fn opt_nonempty_str(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(trimmed).map(str::to_string)
}

fn is_test_only_spec(spec: &Spec) -> bool {
    !spec.files.is_empty() && spec.files.iter().all(|path| is_test_only_path(path))
}

const SINGLE_TRUTH_NODE_DOMAIN: &[u8] = b"spawn-single-truth-node-v1";
const SINGLE_TRUTH_ROOT_DOMAIN: &[u8] = b"spawn-single-truth-mission-root-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum EvidenceGap {
    MissingSignature,
    StaleSignature,
    UntrustedSignature,
    ChainBroken,
    VerificationFailed,
    DependencyUnverified,
    VerificationUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum FeatureTruth {
    Undefined {},
    Unproven {
        reason: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        missing_children: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unverified_dependencies: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<EvidenceGap>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_step: Option<String>,
    },
    Verified {
        commit: String,
        proof_hash: String,
    },
    Live {
        commit: String,
        proof_hash: String,
        deploy_event: i64,
    },
    UnverifiedLiveDrift {
        deploy_event: i64,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub(super) struct VerifiedTaskProof {
    pub(super) task_id: i64,
    pub(super) objective: Option<u32>,
    pub(super) changed_files_set: BTreeSet<String>,
    pub(super) commit: String,
    pub(super) proof_hash: String,
}

#[derive(Debug, Clone)]
pub(super) struct RejectedTaskProof {
    pub(super) task_id: i64,
    pub(super) objective: Option<u32>,
    pub(super) touched_files_set: BTreeSet<String>,
    pub(super) commit: Option<String>,
    pub(super) landed_commit: Option<String>,
    pub(super) reason: String,
}

#[derive(Debug, Clone)]
pub(super) struct UnverifiedLandedTask {
    pub(super) task_id: i64,
    pub(super) objective: Option<u32>,
    pub(super) touched_files_set: BTreeSet<String>,
    pub(super) commit: Option<String>,
    pub(super) landed_commit: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct VerifiedBaseline {
    pub(super) statement: BaselineAttestationStatement,
    pub(super) digest: Sha256,
    pub(super) at_ms: Option<i64>,
    pub(super) ttl_state: BaselineTtlState,
    pub(super) expires_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VerifyClock {
    pub(super) now_ms: i64,
    pub(super) ttl_policy: BaselineTtlPolicy,
    pub(super) runtime_probe_max_ttl_ms: i64,
}

impl VerifyClock {
    pub(super) fn from_env(now_ms: i64) -> Self {
        Self {
            now_ms,
            ttl_policy: BaselineTtlPolicy::from_env(),
            runtime_probe_max_ttl_ms: crate::config::feature_runtime_probe_ttl_ms(),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct SingleTruthContext {
    pub(super) verified_tasks: Vec<VerifiedTaskProof>,
    pub(super) rejected_tasks: Vec<RejectedTaskProof>,
    pub(super) unverified_landed_tasks: Vec<UnverifiedLandedTask>,
    pub(super) blocking_task_id: Option<i64>,
    pub(super) verified_chain_head: Option<String>,
    pub(super) verified_chain_anchor: Option<String>,
    pub(super) verified_chain_commits: BTreeSet<String>,
    pub(super) mission_baseline: Option<String>,
    pub(super) verification_error: Option<String>,
    pub(super) baseline: Option<VerifiedBaseline>,
    pub(super) baseline_stale: Option<StaleBaseline>,
    pub(super) baseline_rejected: Option<String>,
    pub(super) content_addressed_proofs: BTreeMap<(String, Sha256), ContentAddressedProof>,
    pub(super) content_addressed_target: Option<String>,
    pub(super) content_addressed_error: Option<String>,
    pub(super) runtime_probes: Vec<RuntimeProbeObservation>,
    pub(super) source_reds: Vec<SourceRedEpisode>,
    pub(super) runtime_probe_max_ttl_ms: i64,
    pub(super) evaluated_at_ms: i64,
}

impl Default for SingleTruthContext {
    fn default() -> Self {
        Self {
            verified_tasks: Vec::new(),
            rejected_tasks: Vec::new(),
            unverified_landed_tasks: Vec::new(),
            blocking_task_id: None,
            verified_chain_head: None,
            verified_chain_anchor: None,
            verified_chain_commits: BTreeSet::new(),
            mission_baseline: None,
            verification_error: None,
            baseline: None,
            baseline_stale: None,
            baseline_rejected: None,
            content_addressed_proofs: BTreeMap::new(),
            content_addressed_target: None,
            content_addressed_error: None,
            runtime_probes: Vec::new(),
            source_reds: Vec::new(),
            runtime_probe_max_ttl_ms: crate::config::DEFAULT_FEATURE_RUNTIME_PROBE_TTL_SECS
                .saturating_mul(1_000)
                .cast_signed(),
            evaluated_at_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProofSource {
    VerifiedTaskChain,
    SignedBaseline,
    ContentAddressedBaseline,
}

impl ProofSource {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::VerifiedTaskChain => "verified_task_chain",
            Self::SignedBaseline => "signed_baseline",
            Self::ContentAddressedBaseline => "content_addressed_baseline",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct OwnProof {
    pub(super) commit: String,
    pub(super) proof_hash: String,
    pub(super) source: ProofSource,
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CachedChainLinkProof {
    pub(super) task_id: i64,
    pub(super) changed_files_set: BTreeSet<String>,
    pub(super) commit: String,
    pub(super) proof_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CachedMissionChainOutcome {
    pub(super) verified_links: Vec<CachedChainLinkProof>,
    pub(super) verified_head: Option<String>,
    pub(super) verified_anchor: Option<String>,
    pub(super) rejected: Vec<(i64, String)>,
}

static MISSION_CHAIN_PROOF_CACHE: OnceLock<
    Mutex<HashMap<Vec<ProofCacheKey>, CachedMissionChainOutcome>>,
> = OnceLock::new();

fn mission_chain_cache() -> &'static Mutex<HashMap<Vec<ProofCacheKey>, CachedMissionChainOutcome>> {
    MISSION_CHAIN_PROOF_CACHE.get_or_init(Mutex::default)
}

pub(super) fn cached_verify<K: Eq + Hash, V: Clone>(
    cache: &Mutex<HashMap<K, V>>,
    key: Option<K>,
    compute: impl FnOnce() -> Result<V, String>,
) -> Result<V, String> {
    if let Some(ref k) = key
        && let Some(cached) = lock(cache).get(k).cloned()
    {
        return Ok(cached);
    }
    let outcome = compute()?;
    if let Some(k) = key {
        let mut guard = lock(cache);
        if guard.len() >= PROOF_CACHE_CAP && !guard.contains_key(&k) {
            let mut to_drop = (PROOF_CACHE_CAP / 4).max(1);
            guard.retain(|_, _| {
                if to_drop > 0 {
                    to_drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
        guard.insert(k, outcome.clone());
    }
    Ok(outcome)
}

struct LenPrefixedHasher(Vec<u8>);

impl LenPrefixedHasher {
    fn new(domain: &[u8]) -> Self {
        let mut h = Self(Vec::new());
        h.bytes(domain);
        h
    }

    fn u64_len(&mut self, len: usize) {
        self.0
            .extend_from_slice(&u64::try_from(len).unwrap_or(u64::MAX).to_be_bytes());
    }

    fn bytes(&mut self, data: &[u8]) {
        self.u64_len(data.len());
        self.0.extend_from_slice(data);
    }

    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }

    fn count_prefixed(&mut self, len: usize) {
        self.bytes(&u64::try_from(len).unwrap_or(u64::MAX).to_be_bytes());
    }

    fn key_map(&mut self, keys: &BTreeMap<String, [u8; 32]>) {
        self.u64_len(keys.len());
        for (principal, pubkey) in keys {
            self.str(principal);
            self.bytes(pubkey);
        }
    }

    fn proven_refs(&mut self, ids: &[String], proven: &BTreeMap<String, (String, String)>) {
        self.count_prefixed(ids.len());
        for id in ids {
            self.str(id);
            if let Some((_, hash)) = proven.get(id) {
                self.str(hash);
            }
        }
    }

    fn finish(self) -> String {
        Sha256::of(&self.0).to_string()
    }
}

pub(super) fn trust_policy_digest(trust: &TrustPolicy) -> String {
    let mut h = LenPrefixedHasher::new(b"spawn-trust-policy-cache-v1");
    h.key_map(&trust.gate_keys);
    h.u64_len(trust.gate_verifier_digests.len());
    for (principal, digests) in &trust.gate_verifier_digests {
        h.str(principal);
        h.u64_len(digests.len());
        for digest in digests {
            h.bytes(digest.as_bytes());
        }
    }
    h.key_map(&trust.review_keys);
    h.key_map(&trust.producer_keys);
    h.finish()
}

fn persisted_bundle_fingerprint_digest(chain_digest: &str, bundle_sha256: &str) -> String {
    let mut h = LenPrefixedHasher::new(b"spawn-persisted-chain-bundle-v2");
    h.str(chain_digest);
    h.str(bundle_sha256);
    h.finish()
}

pub(super) fn build_proof_cache_key(
    task: &Value,
    trust_digest: &str,
    cas_dir: Option<&Path>,
    persisted_chain_digest: Option<String>,
) -> Option<ProofCacheKey> {
    let task_id = task.get("id").and_then(Value::as_i64)?;
    let chain = task.get("chain").and_then(Value::as_object)?;
    Some(ProofCacheKey {
        task_id,
        contract_digest: opt_nonempty_str(chain, "contract_digest")?,
        handoff_digest: opt_nonempty_str(chain, "handoff_digest")?,
        verifier_digest: opt_nonempty_str(chain, "verifier_digest"),
        gate_verdict: opt_nonempty_str(chain, "gate_verdict"),
        trust_policy_digest: trust_digest.to_string(),
        cas_dir: cas_dir.map_or_else(
            || PathBuf::from(PG_BUNDLE_CACHE_SENTINEL),
            Path::to_path_buf,
        ),
        persisted_chain_digest,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SingleTruthSummary {
    pub(super) undefined: usize,
    pub(super) unproven: usize,
    pub(super) verified: usize,
    pub(super) live: usize,
    pub(super) unverified_live_drift: usize,
    pub(super) root_proof_hash: Option<String>,
    pub(super) runtime: RuntimeSummary,
}

fn compute_single_truth_node_hash(
    id: &str,
    own_proof_hash: Option<&str>,
    children: &[String],
    deps: &[String],
    proven: &BTreeMap<String, (String, String)>,
) -> String {
    let mut h = LenPrefixedHasher::new(SINGLE_TRUTH_NODE_DOMAIN);
    h.str(id);
    h.str(own_proof_hash.unwrap_or_default());
    h.proven_refs(children, proven);
    h.proven_refs(deps, proven);
    h.finish()
}

fn compute_single_truth_mission_root_hash(proven_entries: &[(String, String)]) -> Option<String> {
    if proven_entries.is_empty() {
        return None;
    }
    let mut sorted = proven_entries.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h = LenPrefixedHasher::new(SINGLE_TRUTH_ROOT_DOMAIN);
    h.count_prefixed(sorted.len());
    for (id, hash) in &sorted {
        h.str(id);
        h.str(hash);
    }
    Some(h.finish())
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
    trimmed(&task["candidate"]).map(str::to_string).or_else(|| {
        task.get("chain")
            .and_then(Value::as_object)
            .and_then(|chain| opt_nonempty_str(chain, "commit"))
    })
}

fn task_objective(task: &Value) -> Option<u32> {
    task.get("objective")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

fn is_contracted_task(task: &Value) -> bool {
    task.get("chain").and_then(Value::as_object).is_some()
}

fn task_landed_commit(task: &Value) -> Option<String> {
    trimmed(&task["landed_commit"]).map(str::to_string)
}

fn collect_unverified_landed_tasks(tasks: &[Value]) -> Vec<UnverifiedLandedTask> {
    tasks
        .iter()
        .filter(|task| task.get("state").and_then(Value::as_str) == Some("landed"))
        .filter_map(|task| {
            Some(UnverifiedLandedTask {
                task_id: task.get("id").and_then(Value::as_i64)?,
                objective: task_objective(task),
                touched_files_set: task_raw_touched_prod(task),
                commit: task_commit(task),
                landed_commit: task_landed_commit(task),
            })
        })
        .collect()
}

struct VerifyTaskContext<'a> {
    store: &'a spawn_postgres::PostgresStore,
    cas_dir: Option<&'a Path>,
    effective_cas_dir: Option<&'a Path>,
    trust: &'a TrustPolicy,
    trust_digest: &'a str,
}

fn build_mission_chain_cache_key(
    ctx_in: &VerifyTaskContext<'_>,
    tasks: &[&Value],
    ordered_ids: &[i64],
) -> Option<Vec<ProofCacheKey>> {
    let bundles = if ctx_in.effective_cas_dir.is_none() {
        Some(
            ctx_in
                .store
                .get_chain_bundle_fingerprints(ordered_ids)
                .ok()?,
        )
    } else {
        None
    };
    let mut task_keys = Vec::with_capacity(tasks.len());
    for (task, &task_id) in tasks.iter().zip(ordered_ids) {
        let fp = bundles.as_ref().and_then(|map| {
            map.get(&task_id)
                .map(|(d, sha)| persisted_bundle_fingerprint_digest(d, sha))
        });
        task_keys.push(build_proof_cache_key(
            task,
            ctx_in.trust_digest,
            ctx_in.effective_cas_dir,
            fp,
        )?);
    }
    Some(task_keys)
}

fn verify_chain_slice(
    ctx_in: &VerifyTaskContext<'_>,
    tasks: &[&Value],
    ordered_ids: &[i64],
) -> Result<CachedMissionChainOutcome, String> {
    let cache_key = build_mission_chain_cache_key(ctx_in, tasks, ordered_ids);
    cached_verify(mission_chain_cache(), cache_key, || {
        verify_contiguous_landed_chain(ctx_in, ordered_ids)
            .map_err(TaskChainVerifyError::into_message)
    })
}

fn changed_prod_files(link: &spawn_core::coord::ChainLink) -> BTreeSet<String> {
    link.merkle_changes
        .iter()
        .map(|change| change.path().as_str().to_string())
        .filter(|path| !is_test_only_path(path))
        .collect()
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
            changed_files_set: changed_prod_files(link),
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
    let verify = |ids: &[i64]| {
        crate::coord_cli::verify_mission_chain_classified(
            ctx_in.store,
            ctx_in.cas_dir,
            ids,
            ctx_in.trust,
        )
    };
    match verify(ordered_ids) {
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
            let (mut lo, mut hi, mut best_prefix, mut break_reason) =
                (0usize, ordered_ids.len(), None, full_reason);
            while lo + 1 < hi {
                let mid = lo + (hi - lo) / 2;
                match verify(&ordered_ids[..mid]) {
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
            Ok(CachedMissionChainOutcome {
                verified_links,
                verified_head,
                verified_anchor: None,
                rejected: ordered_ids[lo..]
                    .iter()
                    .map(|&id| (id, break_reason.clone()))
                    .collect(),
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
        landed_commit: task_landed_commit(task),
        reason,
    });
}

fn moves_bridge(prev: &Value, next: &Value, moves: &[SourceMovedEdge]) -> bool {
    let seq = |task: &Value| task["landed_seq"].as_i64().unwrap_or(i64::MAX);
    let range = seq(prev)..seq(next);
    let base = next["base"]
        .as_str()
        .or(next["chain"]["base_commit"].as_str());
    let (start, mut at) = (task_commit(prev), task_commit(prev));
    for edge in moves.iter().filter(|e| range.contains(&e.session_seq)) {
        at = at.filter(|at| *at == edge.from).map(|_| edge.to.clone());
    }
    base.is_some() && start.as_deref() != base && at.as_deref() == base
}

fn record_chain_outcome(
    outcome: CachedMissionChainOutcome,
    by_id: &HashMap<i64, &Value>,
    update_chain_head: bool,
    verified_ids: &mut BTreeSet<i64>,
    out: &mut SingleTruthContext,
) {
    if update_chain_head {
        out.verified_chain_head = outcome.verified_head;
        // A recorded source move permits verifying the next segment, but
        // cannot carry a proof across the unsigned change.
        out.verified_chain_anchor = outcome.verified_anchor;
        out.verified_chain_commits.clear();
    }
    for link in outcome.verified_links {
        verified_ids.insert(link.task_id);
        if update_chain_head {
            out.verified_chain_commits.insert(link.commit.clone());
        }
        out.verified_tasks.push(VerifiedTaskProof {
            task_id: link.task_id,
            objective: by_id.get(&link.task_id).and_then(|t| task_objective(t)),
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

struct PartitionedTasks<'a> {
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
    let mut landed_tasks = Vec::new();
    let mut other_contracted = Vec::new();
    for task in tasks {
        match task.get("state").and_then(Value::as_str) {
            Some("landed") => landed_tasks.push(task),
            Some("cancelled") => {}
            _ if is_contracted_task(task) => other_contracted.push(task),
            _ => {}
        }
    }
    let mut landed_tasks = stream.unwrap_or(landed_tasks);
    landed_tasks.sort_by_key(|t| {
        (
            t["landed_seq"].as_i64().unwrap_or(i64::MAX),
            t["updated_at_ms"].as_i64().unwrap_or(i64::MAX),
            t["id"].as_i64().unwrap_or(i64::MAX),
        )
    });
    landed_tasks.dedup_by_key(|t| t["id"].as_i64());
    let start = landed_tasks
        .iter()
        .rposition(|t| is_contracted_task(t) && reanchor(t));
    let behind_baseline = landed_tasks.drain(..start.unwrap_or(0)).collect();
    let (mut seen_contracted, mut gap_task_id) = (false, None);
    let (mut contiguous_landed, mut post_gap_contracted) = (Vec::new(), Vec::new());
    for task in landed_tasks {
        let contracted = is_contracted_task(task);
        if !seen_contracted {
            if contracted {
                seen_contracted = true;
                contiguous_landed.push(task);
            }
        } else if let Some(gap_id) = gap_task_id {
            if contracted && tasks.iter().any(|own| own["id"] == task["id"]) {
                post_gap_contracted.push((task, gap_id));
            }
        } else if contracted {
            contiguous_landed.push(task);
        } else {
            gap_task_id = Some(task["id"].as_i64().unwrap_or(0));
        }
    }
    PartitionedTasks {
        behind_baseline,
        contiguous_landed,
        post_gap_contracted,
        other_contracted,
    }
}

#[derive(Clone, Copy)]
pub(super) struct VerifyEnv<'a> {
    pub(super) cas_dir: Option<&'a Path>,
    pub(super) trust: Option<&'a TrustPolicy>,
    pub(super) trust_digest: Option<&'a str>,
    pub(super) config_error: Option<&'a str>,
    pub(super) clock: VerifyClock,
    pub(super) prefetched_probes: Option<&'a [Value]>,
    pub(super) prefetched_source_reds: Option<&'a Value>,
    pub(super) current_input_digests: Option<&'a BTreeMap<String, Sha256>>,
    pub(super) attestation_cache: Option<&'a AttestationCache>,
}

fn load_runtime_observations(
    store: &spawn_postgres::PostgresStore,
    mission: &Value,
    missions: &[i64],
    env: &VerifyEnv<'_>,
    ctx: &mut SingleTruthContext,
) {
    if !missions.is_empty() {
        if let Some(all_probes) = env.prefetched_probes {
            let filtered: Vec<Value> = all_probes
                .iter()
                .filter(|item| {
                    item["mission_id"]
                        .as_i64()
                        .is_some_and(|mid| missions.contains(&mid))
                })
                .cloned()
                .collect();
            ctx.runtime_probes = parse_runtime_probes(&Value::Array(filtered));
        } else if let Ok(raw_probes) = store.feature_runtime_probes_get(missions) {
            ctx.runtime_probes = parse_runtime_probes(&raw_probes);
        }
    }
    if let Some(first_src) = mission["sources"][0].as_str().filter(|s| !s.is_empty()) {
        if let Some(raw_reds) = env.prefetched_source_reds {
            ctx.source_reds = parse_source_reds(raw_reds, Some(first_src));
        } else if let Ok(raw_reds) = store.feature_source_reds(&[first_src]) {
            ctx.source_reds = parse_source_reds(&raw_reds, Some(first_src));
        }
    }
}

fn run_contracted_verification(
    tasks: &[Value],
    moves: &[SourceMovedEdge],
    partition: PartitionedTasks<'_>,
    verify_ctx: &VerifyTaskContext<'_>,
    ctx: &mut SingleTruthContext,
) {
    let by_id: HashMap<i64, &Value> = tasks
        .iter()
        .filter_map(|task| task.get("id").and_then(Value::as_i64).map(|id| (id, task)))
        .collect();
    let mut verified_ids = BTreeSet::new();
    for chunk in partition
        .contiguous_landed
        .chunk_by(|prev, next| !moves_bridge(prev, next, moves))
    {
        let ordered_ids: Vec<i64> = chunk
            .iter()
            .filter_map(|task| task.get("id").and_then(Value::as_i64))
            .collect();
        match verify_chain_slice(verify_ctx, chunk, &ordered_ids) {
            Ok(outcome) => record_chain_outcome(outcome, &by_id, true, &mut verified_ids, ctx),
            Err(err) => ctx.verification_error = Some(err),
        }
        if !ordered_ids.iter().all(|id| verified_ids.contains(id)) {
            break;
        }
    }
    ctx.blocking_task_id = partition
        .post_gap_contracted
        .first()
        .map(|&(_, gap_id)| gap_id)
        .filter(|&id| id > 0);
    for &(task, gap_id) in &partition.post_gap_contracted {
        if let Some(task_id) = task.get("id").and_then(Value::as_i64) {
            push_rejected_task(
                ctx,
                task,
                task_id,
                format!("broken horizontal continuity after uncontracted landed task #{gap_id}"),
            );
        }
    }
    for task in partition.other_contracted {
        let Some(task_id) = task.get("id").and_then(Value::as_i64) else {
            continue;
        };
        match verify_chain_slice(verify_ctx, &[task], &[task_id]) {
            Ok(outcome) => record_chain_outcome(outcome, &by_id, false, &mut verified_ids, ctx),
            Err(reason) => push_rejected_task(ctx, task, task_id, reason),
        }
    }
    let behind = |id: i64| partition.behind_baseline.iter().any(|t| t["id"] == id);
    ctx.unverified_landed_tasks = collect_unverified_landed_tasks(tasks)
        .into_iter()
        .filter(|t| !verified_ids.contains(&t.task_id) && !behind(t.task_id))
        .collect();
    ctx.verified_tasks.sort_by_key(|p| p.task_id);
}

pub(super) fn verify_mission_tasks_crypto(
    store: &spawn_postgres::PostgresStore,
    mission: &Value,
    stream: Option<(Vec<&Value>, &[SourceMovedEdge], Vec<i64>)>,
    live_anchor: Option<&Value>,
    env: &VerifyEnv<'_>,
) -> SingleTruthContext {
    let VerifyEnv {
        cas_dir,
        trust,
        trust_digest: precomputed_trust_digest,
        config_error,
        clock,
        ..
    } = *env;
    let mut ctx = SingleTruthContext {
        mission_baseline: trimmed(&mission["baseline"]).map(str::to_string),
        runtime_probe_max_ttl_ms: clock.runtime_probe_max_ttl_ms,
        evaluated_at_ms: clock.now_ms,
        ..SingleTruthContext::default()
    };
    let parsed_anchor = parse_live_anchor(live_anchor);
    let anchor_head = parsed_anchor.as_ref().map(|a| a.head.clone());
    let target = anchor_head.clone().or_else(|| ctx.mission_baseline.clone());
    let (stream, moves, peers) =
        stream.map_or((None, &[][..], Vec::new()), |(l, m, p)| (Some(l), m, p));
    let own = mission["id"].as_i64();
    let missions: Vec<i64> = own
        .into_iter()
        .chain(peers.into_iter().filter(|p| Some(*p) != own))
        .collect();
    load_runtime_observations(store, mission, &missions, env, &mut ctx);
    let attested =
        trust.and_then(|_| cached_attested_commits(env.attestation_cache, store, &missions).ok());
    let lookup = BaselineLookup {
        trust,
        clock,
        attested: attested.as_ref(),
        cache: env.attestation_cache,
    };
    let mission_baseline = anchor_head.and(ctx.mission_baseline.clone());
    let loaded = load_mission_baseline(
        store,
        &missions,
        target.as_deref(),
        mission_baseline.as_deref(),
        parsed_anchor.as_ref(),
        lookup,
    );
    ctx.baseline = loaded.valid;
    ctx.baseline_stale = loaded.stale;
    ctx.baseline_rejected = loaded.rejected;
    ctx.content_addressed_target.clone_from(&target);
    match load_content_addressed_proofs(
        store,
        &missions,
        target.as_deref(),
        env.current_input_digests,
        lookup,
    ) {
        Ok(proofs) => ctx.content_addressed_proofs = proofs,
        Err(error) => ctx.content_addressed_error = Some(error),
    }
    let tasks = mission["tasks"].as_array().map_or(&[][..], Vec::as_slice);
    let mut reanchor = None;
    let partition = partition_mission_tasks(tasks, stream, |task| {
        let base = trimmed(&task["base"]).or(task["chain"]["base_commit"].as_str());
        reanchor = base
            .filter(|b| attested.as_ref().is_some_and(|set| set.contains(*b)))
            .and_then(|b| load_verified_baseline(store, &missions, Some(b), None, lookup).valid);
        reanchor.is_some()
    });
    let Some(trust) = begin_verification(&mut ctx, tasks, &partition, config_error, trust) else {
        return ctx;
    };
    let owned_trust_digest;
    let trust_digest = if let Some(d) = precomputed_trust_digest {
        d
    } else {
        owned_trust_digest = trust_policy_digest(trust);
        &owned_trust_digest
    };
    let has_local_cas = cas_dir.is_some_and(|d| d.join(spawn_cas::CAS_MARKER).is_file());
    let verify_ctx = VerifyTaskContext {
        store,
        cas_dir,
        effective_cas_dir: has_local_cas.then_some(cas_dir).flatten(),
        trust,
        trust_digest,
    };
    let unbroken = partition.post_gap_contracted.is_empty();
    run_contracted_verification(tasks, moves, partition, &verify_ctx, &mut ctx);
    if let Some(b) = reanchor.filter(|b| unbroken && carries_forward(&ctx, b, target.as_deref())) {
        ctx.verified_chain_commits
            .insert(b.statement.commit.as_str().to_string());
        if ctx
            .baseline
            .as_ref()
            .map(|cur| cur.statement.commit.as_str())
            != target.as_deref()
        {
            ctx.baseline = Some(b);
        }
    }
    ctx
}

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
    let reason = if let Some(err) = config_error {
        Some(err.to_string())
    } else if trust.is_none() {
        Some("SPAWN_TRUST_ANCHORS_FILE is not configured for chain verification".to_string())
    } else if empty {
        None
    } else {
        return trust;
    };
    ctx.unverified_landed_tasks = collect_unverified_landed_tasks(tasks);
    ctx.verification_error = reason;
    None
}

fn carries_forward(ctx: &SingleTruthContext, b: &VerifiedBaseline, target: Option<&str>) -> bool {
    ctx.rejected_tasks.is_empty()
        && ctx.unverified_landed_tasks.is_empty()
        && ctx.verified_chain_anchor.as_deref() == Some(b.statement.commit.as_str())
        && target.is_some()
        && ctx.verified_chain_head.as_deref() == target
}

/// Structured signed-baseline re-anchor diagnostics surfaced in
/// `release_evidence.reanchor` and `evaluation.proof_chain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ReanchorDiagnostics {
    pub(super) blocking_task_id: Option<i64>,
    pub(super) baseline_signed: bool,
    pub(super) remediation_hint: Option<String>,
}

pub(super) fn reanchor_diagnostics(
    ctx: &SingleTruthContext,
    target_commit: Option<&str>,
) -> ReanchorDiagnostics {
    fn non_empty(opt: Option<&str>) -> Option<&str> {
        opt.map(str::trim).filter(|s| !s.is_empty())
    }
    let target = non_empty(target_commit)
        .or_else(|| non_empty(ctx.content_addressed_target.as_deref()))
        .or_else(|| non_empty(ctx.mission_baseline.as_deref()));
    let signed_baseline_covers = ctx.baseline.as_ref().is_some_and(|b| {
        target.is_none_or(|t| b.statement.commit.as_str() == t) || carries_forward(ctx, b, target)
    });
    let ca_covers = target.is_some()
        && ctx.content_addressed_target.as_deref() == target
        && ctx.blocking_task_id.is_none()
        && ctx.rejected_tasks.is_empty()
        && ctx
            .content_addressed_proofs
            .values()
            .any(|p| p.result.passed);
    let baseline_signed = signed_baseline_covers || ca_covers;
    let blocking_task_id = (!baseline_signed)
        .then(|| {
            ctx.blocking_task_id
                .or_else(|| ctx.unverified_landed_tasks.iter().map(|t| t.task_id).min())
        })
        .flatten();
    let remediation_hint = (!baseline_signed)
        .then(|| target.map(|sha| format!("spawn features verify --commit {sha}")))
        .flatten();
    ReanchorDiagnostics {
        blocking_task_id,
        baseline_signed,
        remediation_hint,
    }
}

fn baseline_result(spec: &Spec, ctx: &SingleTruthContext) -> Option<Result<OwnProof, String>> {
    let baseline = ctx.baseline.as_ref()?;
    let commit = baseline.statement.commit.as_str();
    let (kind, check) = spec.verification.as_ref()?.check.run_parts()?;
    let result = baseline
        .statement
        .results
        .iter()
        .find(|r| r.id == spec.id)?;
    let at = short_commit(commit);
    if result.check_digest != baseline_check_digest(kind, check) {
        return Some(Err(format!("baseline at {at} ran another check")));
    }
    if !result.passed {
        return Some(Err(format!(
            "baseline check did not pass at {at} (exit {})",
            result.exit
        )));
    }
    let leaf = format!(
        "spawn-single-truth-baseline-leaf-v1\n{}\n{}",
        baseline.digest, spec.id
    );
    Some(Ok(OwnProof {
        commit: commit.to_string(),
        proof_hash: Sha256::of(leaf.as_bytes()).to_string(),
        source: ProofSource::SignedBaseline,
    }))
}

fn content_addressed_result(
    spec: &Spec,
    ctx: &SingleTruthContext,
) -> Option<Result<OwnProof, String>> {
    let (kind, check) = spec.verification.as_ref()?.check.run_parts()?;
    let cd = baseline_check_digest(kind, check);
    let proof = ctx.content_addressed_proofs.get(&(spec.id.clone(), cd))?;
    let target = ctx.content_addressed_target.as_deref()?;
    let input_digest = proof.result.input_digest?;
    if !proof.result.passed {
        return Some(Err(format!(
            "content-addressed baseline check failed at {} (exit {})",
            short_commit(&proof.attested_commit),
            proof.result.exit
        )));
    }
    let leaf = format!(
        "spawn-single-truth-ca-baseline-leaf-v1\n{target}\n{}\n{}\n{}\n{input_digest}",
        proof.attested_commit, proof.statement_digest, spec.id
    );
    Some(Ok(OwnProof {
        commit: target.to_string(),
        proof_hash: Sha256::of(leaf.as_bytes()).to_string(),
        source: ProofSource::ContentAddressedBaseline,
    }))
}

fn spec_prod_files(spec: &Spec) -> BTreeSet<&str> {
    spec.files
        .iter()
        .map(String::as_str)
        .filter(|path| !is_test_only_path(path))
        .collect()
}

fn spec_matches_task(
    spec: &Spec,
    prod_files: &BTreeSet<&str>,
    objective: Option<u32>,
    touched_files: &BTreeSet<String>,
) -> bool {
    objective.is_some_and(|obj| spec.objectives.contains(&obj))
        || (!prod_files.is_empty()
            && touched_files
                .iter()
                .any(|touched| prod_files.contains(touched.as_str())))
}

fn match_verified_for_spec<'a>(
    spec: &Spec,
    verified_tasks: &'a [VerifiedTaskProof],
) -> Option<&'a VerifiedTaskProof> {
    let prod_files = spec_prod_files(spec);
    verified_tasks
        .iter()
        .filter(|e| spec_matches_task(spec, &prod_files, e.objective, &e.changed_files_set))
        .max_by_key(|e| e.task_id)
}

fn match_rejected_task_reason(spec: &Spec, ctx: &SingleTruthContext) -> Option<String> {
    let prod_files = spec_prod_files(spec);
    ctx.rejected_tasks
        .iter()
        .filter(|e| spec_matches_task(spec, &prod_files, e.objective, &e.touched_files_set))
        .max_by_key(|e| e.task_id)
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
        if spec.kind == "domain" {
            for rel in &spec.relations {
                if rel.kind == "contains"
                    && known_ids.contains(rel.target.as_str())
                    && rel.target != spec.id
                {
                    children_by_parent
                        .entry(spec.id.clone())
                        .or_default()
                        .push(rel.target.clone());
                }
            }
        }
        let mut deps: Vec<String> = spec
            .relations
            .iter()
            .filter(|rel| {
                rel.kind == "depends_on"
                    && !test_only_ids.contains(spec.id.as_str())
                    && !test_only_ids.contains(rel.target.as_str())
                    && known_ids.contains(rel.target.as_str())
            })
            .map(|rel| rel.target.clone())
            .collect();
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

fn node_role(spec: &Spec, children: &[String]) -> NodeRole {
    let raw = if spec.kind == "domain" {
        if children.is_empty() {
            NodeRole::DomainEmpty
        } else {
            NodeRole::DomainWithChildren
        }
    } else {
        NodeRole::Capability
    };
    NodeRole::from_i32(raw.as_i32()).unwrap_or(NodeRole::Capability)
}

fn combined_refs_truth(
    children: &[String],
    deps: &[String],
    mut state_of: impl FnMut(&str) -> TruthState,
) -> TruthState {
    children
        .iter()
        .chain(deps.iter())
        .fold(TruthState::Live, |acc, id| {
            spawn_feature_truth_rollup_combine_dep_truth(acc, state_of(id.as_str()))
        })
}

fn feature_truth_to_kernel_state(truth: &FeatureTruth) -> TruthState {
    let raw = match truth {
        FeatureTruth::Undefined {} => TruthState::Undefined,
        FeatureTruth::Unproven { .. } => TruthState::Unproven,
        FeatureTruth::Verified { .. } => TruthState::Verified,
        FeatureTruth::Live { .. } => TruthState::Live,
        FeatureTruth::UnverifiedLiveDrift { .. } => TruthState::UnverifiedLiveDrift,
    };
    TruthState::from_i32(raw.as_i32()).unwrap_or(TruthState::Unproven)
}

fn live_deps_truth(
    id: &str,
    graph: &SingleTruthGraph,
    live: &BTreeSet<&str>,
    proven: &BTreeMap<String, (String, String)>,
) -> TruthState {
    let children = graph
        .children_by_parent
        .get(id)
        .map_or(&[][..], Vec::as_slice);
    let deps = graph.prod_deps_by_id.get(id).map_or(&[][..], Vec::as_slice);
    combined_refs_truth(children, deps, |r| {
        if live.contains(r) {
            TruthState::Live
        } else if proven.contains_key(r) {
            TruthState::Verified
        } else {
            TruthState::Unproven
        }
    })
}

fn solve_least_fixed_point(
    specs: &[Spec],
    graph: &SingleTruthGraph,
    own_verified: &BTreeMap<String, OwnProof>,
) -> BTreeMap<String, (String, String)> {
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
            let deps_truth = combined_refs_truth(children, deps, |id| {
                if proven.contains_key(id) {
                    TruthState::Verified
                } else {
                    TruthState::Unproven
                }
            });
            if spawn_feature_truth_rollup_rollup_base_truth(
                node_role(spec, children),
                spec.verification.is_some(),
                own_verified.contains_key(&spec.id),
                deps_truth,
            ) != TruthState::Verified
            {
                continue;
            }
            if spec.kind == "domain" {
                let commit = children
                    .iter()
                    .filter_map(|k| proven.get(k).map(|(c, _)| c.clone()))
                    .max()
                    .unwrap_or_default();
                let proof_hash =
                    compute_single_truth_node_hash(&spec.id, None, children, deps, &proven);
                proven.insert(spec.id.clone(), (commit, proof_hash));
                changed = true;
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
            stack.extend(kids.iter().map(String::as_str));
        }
    }
    false
}

#[derive(Debug, Clone)]
pub(super) struct LiveAnchor {
    pub(super) event: i64,
    pub(super) head: String,
    pub(super) at_ms: Option<i64>,
    pub(super) reason: Option<String>,
}

pub(super) fn parse_live_anchor(live_anchor: Option<&Value>) -> Option<LiveAnchor> {
    let anchor = live_anchor?.as_object()?;
    if anchor.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    Some(LiveAnchor {
        event: anchor.get("event").and_then(Value::as_i64)?,
        head: opt_nonempty_str(anchor, "head")?,
        at_ms: anchor.get("at_ms").and_then(Value::as_i64),
        reason: opt_nonempty_str(anchor, "reason"),
    })
}

fn gap_next_step(gap: EvidenceGap) -> &'static str {
    match gap {
        EvidenceGap::MissingSignature => {
            "Run the trusted gate verifier on the deployed commit and store its signed baseline."
        }
        EvidenceGap::StaleSignature => {
            "Re-run the trusted gate verifier on the deployed commit to issue a fresh signed baseline."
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

fn derive_base_deps_truth(
    spec_id: &str,
    proven: &BTreeMap<String, (String, String)>,
    spec_by_id: &BTreeMap<&str, &Spec>,
    graph: &SingleTruthGraph,
) -> TruthState {
    let children = graph
        .children_by_parent
        .get(spec_id)
        .map_or(&[][..], Vec::as_slice);
    let deps = graph
        .prod_deps_by_id
        .get(spec_id)
        .map_or(&[][..], Vec::as_slice);
    combined_refs_truth(children, deps, |id| {
        if proven.contains_key(id) {
            TruthState::Verified
        } else if spec_by_id.get(id).is_some_and(|s| s.verification.is_none()) {
            TruthState::Undefined
        } else {
            TruthState::Unproven
        }
    })
}

fn derive_domain_unproven(
    ctx: &SingleTruthContext,
    missing_children: Vec<String>,
    unverified_dependencies: Vec<String>,
) -> FeatureTruth {
    let cause = if !missing_children.is_empty() || !unverified_dependencies.is_empty() {
        EvidenceGap::DependencyUnverified
    } else if ctx.baseline_rejected.is_some() {
        EvidenceGap::UntrustedSignature
    } else if ctx.baseline_stale.is_some() {
        EvidenceGap::StaleSignature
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
    unproven(reason, cause, missing_children, unverified_dependencies)
}

fn derive_node_base_truth(
    spec: &Spec,
    ctx: &SingleTruthContext,
    own_verified: &BTreeMap<String, OwnProof>,
    proven: &BTreeMap<String, (String, String)>,
    spec_by_id: &BTreeMap<&str, &Spec>,
    graph: &SingleTruthGraph,
) -> FeatureTruth {
    let children = graph
        .children_by_parent
        .get(&spec.id)
        .map_or(&[][..], Vec::as_slice);
    let deps_truth = derive_base_deps_truth(&spec.id, proven, spec_by_id, graph);
    let has_defined_evidence = if spec.kind == "domain" {
        spec.verification.is_some()
            || has_defined_descendant(&spec.id, spec_by_id, &graph.children_by_parent, proven)
    } else {
        spec.verification.is_some()
    };
    let kernel_base = spawn_feature_truth_rollup_rollup_base_truth(
        node_role(spec, children),
        has_defined_evidence,
        own_verified.contains_key(&spec.id),
        deps_truth,
    );
    match kernel_base {
        TruthState::Verified => {
            if let Some((commit, proof_hash)) = proven.get(&spec.id) {
                return FeatureTruth::Verified {
                    commit: commit.clone(),
                    proof_hash: proof_hash.clone(),
                };
            }
            // Cycle guard: `solve_least_fixed_point` excludes cycles even when `own_verified` holds.
        }
        TruthState::Undefined => return FeatureTruth::Undefined {},
        TruthState::Unproven | TruthState::Live | TruthState::UnverifiedLiveDrift => {}
    }
    let missing = |map: &BTreeMap<String, Vec<String>>| -> Vec<String> {
        map.get(&spec.id)
            .into_iter()
            .flatten()
            .filter(|id| !proven.contains_key(id.as_str()))
            .cloned()
            .collect()
    };
    let missing_children = missing(&graph.children_by_parent);
    let unverified_dependencies = missing(&graph.prod_deps_by_id);
    if spec.kind == "domain" {
        return derive_domain_unproven(ctx, missing_children, unverified_dependencies);
    }
    let own = own_verified.contains_key(&spec.id);
    let baseline_failure = baseline_result(spec, ctx)
        .and_then(Result::err)
        .or_else(|| content_addressed_result(spec, ctx).and_then(Result::err))
        .filter(|_| !own);
    let task_rejection = match_rejected_task_reason(spec, ctx);
    let rejected = ctx
        .verification_error
        .clone()
        .or_else(|| ctx.content_addressed_error.clone())
        .or_else(|| task_rejection.clone())
        .or_else(|| ctx.baseline_rejected.clone());
    let cause = if baseline_failure.is_some() {
        EvidenceGap::VerificationFailed
    } else if own {
        EvidenceGap::DependencyUnverified
    } else if ctx.verification_error.is_some() || ctx.content_addressed_error.is_some() {
        EvidenceGap::VerificationUnavailable
    } else if task_rejection.is_some() {
        EvidenceGap::ChainBroken
    } else if ctx.baseline_rejected.is_some() {
        EvidenceGap::UntrustedSignature
    } else if ctx.baseline_stale.is_some() {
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
    } else if let Some(stale) = ctx.baseline_stale.as_ref() {
        stale.reason.clone()
    } else if ctx.baseline.is_some() {
        "signed baseline does not cover this feature on the deployed commit".to_string()
    } else {
        "no cryptographically verified task for feature".to_string()
    };
    unproven(reason, cause, missing_children, unverified_dependencies)
}

pub(super) fn short_commit(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

fn unverified_live_drift_reason(
    spec: &Spec,
    ctx: &SingleTruthContext,
    anchor_head: &str,
) -> Option<String> {
    let prod_files = spec_prod_files(spec);
    let anchor_attested = ctx
        .baseline
        .as_ref()
        .is_some_and(|b| b.statement.commit.as_str() == anchor_head);
    let baseline_matches = !anchor_attested && ctx.mission_baseline.as_deref() == Some(anchor_head);
    let on_anchor =
        |obj, files: &BTreeSet<String>, commit: Option<&str>, landed_commit: Option<&str>| {
            spec_matches_task(spec, &prod_files, obj, files)
                && (commit == Some(anchor_head)
                    || landed_commit == Some(anchor_head)
                    || baseline_matches)
        };
    let short = short_commit(anchor_head);
    if let Some(rej) = ctx
        .rejected_tasks
        .iter()
        .filter(|e| {
            on_anchor(
                e.objective,
                &e.touched_files_set,
                e.commit.as_deref(),
                e.landed_commit.as_deref(),
            )
        })
        .max_by_key(|e| e.task_id)
    {
        return Some(format!(
            "rejected task #{} on deploy anchor {short}: {}",
            rej.task_id, rej.reason
        ));
    }
    ctx.unverified_landed_tasks
        .iter()
        .filter(|e| {
            on_anchor(
                e.objective,
                &e.touched_files_set,
                e.commit.as_deref(),
                e.landed_commit.as_deref(),
            )
        })
        .max_by_key(|e| e.task_id)
        .map(|landed| {
            if landed.landed_commit.as_deref() == Some(anchor_head)
                && let Some(cand) = landed.commit.as_deref().filter(|c| *c != anchor_head)
            {
                format!(
                    "landed task #{} (squash {short} != candidate {}) on deploy anchor {short} lacks cryptographic chain proof",
                    landed.task_id,
                    short_commit(cand)
                )
            } else {
                format!(
                    "landed task #{} on deploy anchor {short} lacks cryptographic chain proof",
                    landed.task_id
                )
            }
        })
}

// Live requires the entire proven subtree and production dependency closure
// on the deploy anchor. A domain's representative SHA alone cannot show this.
fn live_closure<'a>(
    graph: &SingleTruthGraph,
    proven: &'a BTreeMap<String, (String, String)>,
    ctx: &SingleTruthContext,
    anchor: Option<&LiveAnchor>,
) -> BTreeSet<&'a str> {
    let Some(anchor) = anchor else {
        return BTreeSet::new();
    };
    let mut live: BTreeSet<_> = proven
        .iter()
        .filter_map(|(id, (commit, _))| {
            (anchor.head == *commit
                || (ctx.verified_chain_head.as_deref() == Some(&anchor.head)
                    && ctx.verified_chain_commits.contains(commit)))
            .then_some(id.as_str())
        })
        .collect();
    loop {
        let before = live.len();
        for id in proven.keys() {
            if !live.contains(id.as_str()) {
                continue;
            }
            let deps_truth = live_deps_truth(id, graph, &live, proven);
            if spawn_feature_truth_rollup_reconcile_live_truth(
                TruthState::Verified,
                deps_truth,
                LivePolicyMode::DeployAnchor,
                false,
                true,
                false,
            ) != TruthState::Live
            {
                live.remove(id.as_str());
            }
        }
        if live.len() == before {
            return live;
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum LivePromotionPolicy<A> {
    SpawnDeployAnchor { anchor: Option<A> },
    CrossRepoRuntimeProbe {},
}

impl<A> LivePromotionPolicy<A> {
    pub(super) fn anchor(&self) -> Option<&A> {
        match self {
            Self::SpawnDeployAnchor { anchor } => anchor.as_ref(),
            Self::CrossRepoRuntimeProbe {} => None,
        }
    }
    fn parse(
        self,
        f: impl FnOnce(Option<A>) -> Option<LiveAnchor>,
    ) -> LivePromotionPolicy<LiveAnchor> {
        match self {
            Self::SpawnDeployAnchor { anchor } => {
                LivePromotionPolicy::SpawnDeployAnchor { anchor: f(anchor) }
            }
            Self::CrossRepoRuntimeProbe {} => LivePromotionPolicy::CrossRepoRuntimeProbe {},
        }
    }
}

struct LiveReconcileCtx<'a> {
    single_truth: &'a SingleTruthContext,
    policy: &'a LivePromotionPolicy<LiveAnchor>,
    live: &'a BTreeSet<&'a str>,
    proven: &'a BTreeMap<String, (String, String)>,
    graph: &'a SingleTruthGraph,
}

fn reconcile_with_live_anchor(
    spec: &Spec,
    base_truth: FeatureTruth,
    env: &LiveReconcileCtx<'_>,
    runtime: &super::runtime_obs::FeatureRuntimeVerdict,
) -> FeatureTruth {
    let parked = matches!(
        spec.effect_probe,
        Some(EffectProbe::ParkedUntilConsumer { .. })
    );
    let deps_truth = live_deps_truth(&spec.id, env.graph, env.live, env.proven);
    let (raw_mode, anchor_opt) = match env.policy {
        LivePromotionPolicy::SpawnDeployAnchor { anchor: Some(a) } => {
            (LivePolicyMode::DeployAnchor, Some(a))
        }
        LivePromotionPolicy::SpawnDeployAnchor { anchor: None } => (LivePolicyMode::NoAnchor, None),
        LivePromotionPolicy::CrossRepoRuntimeProbe {} => (LivePolicyMode::RuntimeProbe, None),
    };
    let policy_mode =
        LivePolicyMode::from_i32(raw_mode.as_i32()).unwrap_or(LivePolicyMode::NoAnchor);
    let eligible_for_live = match (&base_truth, policy_mode) {
        (
            FeatureTruth::Verified { .. } | FeatureTruth::Live { .. },
            LivePolicyMode::DeployAnchor,
        ) => env.live.contains(spec.id.as_str()),
        (
            FeatureTruth::Verified { commit, .. } | FeatureTruth::Live { commit, .. },
            LivePolicyMode::RuntimeProbe,
        ) => {
            matches!(runtime, super::runtime_obs::FeatureRuntimeVerdict::Healthy { commit: c, .. } if c == commit)
        }
        _ => false,
    };
    let drift_reason = if policy_mode == LivePolicyMode::DeployAnchor {
        anchor_opt.and_then(|a| unverified_live_drift_reason(spec, env.single_truth, &a.head))
    } else {
        None
    };
    let next_state = spawn_feature_truth_rollup_reconcile_live_truth(
        feature_truth_to_kernel_state(&base_truth),
        deps_truth,
        policy_mode,
        parked,
        eligible_for_live,
        drift_reason.is_some(),
    );
    match next_state {
        TruthState::Live => match base_truth {
            FeatureTruth::Verified { commit, proof_hash }
            | FeatureTruth::Live {
                commit, proof_hash, ..
            } => FeatureTruth::Live {
                commit,
                proof_hash,
                deploy_event: anchor_opt.map_or(0, |a| a.event),
            },
            other => other,
        },
        TruthState::Verified => match base_truth {
            FeatureTruth::Verified { commit, proof_hash }
            | FeatureTruth::Live {
                commit, proof_hash, ..
            } => FeatureTruth::Verified { commit, proof_hash },
            other => other,
        },
        TruthState::UnverifiedLiveDrift => FeatureTruth::UnverifiedLiveDrift {
            deploy_event: anchor_opt.map_or(0, |a| a.event),
            reason: drift_reason
                .unwrap_or_else(|| "unverified live drift on deploy anchor".to_string()),
        },
        TruthState::Undefined => FeatureTruth::Undefined {},
        TruthState::Unproven => match base_truth {
            FeatureTruth::Unproven { .. } => base_truth,
            _ => unproven(
                "unverified dependency prevented promotion".to_string(),
                EvidenceGap::DependencyUnverified,
                Vec::new(),
                Vec::new(),
            ),
        },
    }
}

fn collect_own_verified(
    specs: &[Spec],
    ctx: &SingleTruthContext,
    anchor_head: Option<&str>,
) -> BTreeMap<String, OwnProof> {
    let target_head = anchor_head.or(ctx.mission_baseline.as_deref());
    let direct = ctx
        .baseline
        .as_ref()
        .is_some_and(|b| target_head == Some(b.statement.commit.as_str()));
    specs
        .iter()
        .filter_map(|spec| {
            if spec.kind == "domain" || spec.verification.is_none() {
                return None;
            }
            let task = || {
                match_verified_for_spec(spec, &ctx.verified_tasks).map(|p| OwnProof {
                    commit: p.commit.clone(),
                    proof_hash: p.proof_hash.clone(),
                    source: ProofSource::VerifiedTaskChain,
                })
            };
            let ca = content_addressed_result(spec, ctx);
            let own = match (direct, baseline_result(spec, ctx)) {
                (true, Some(result)) => result.ok(),
                (true, None) => task().or_else(|| ca.and_then(Result::ok)),
                (false, result) => task().or_else(|| match ca {
                    Some(res) => res.ok(),
                    None if ctx.content_addressed_error.is_none() => result.and_then(Result::ok),
                    None => None,
                }),
            }?;
            Some((spec.id.clone(), own))
        })
        .collect()
}

pub(super) fn attach_single_truth(
    specs: &[Spec],
    live_policy: LivePromotionPolicy<&Value>,
    ctx: &SingleTruthContext,
    features: &mut [Value],
) -> SingleTruthSummary {
    let graph = build_single_truth_graph(specs);
    let spec_by_id: BTreeMap<&str, &Spec> = specs.iter().map(|s| (s.id.as_str(), s)).collect();
    let resolved_policy = live_policy.parse(parse_live_anchor);
    let anchor_info = resolved_policy.anchor();
    let eval_now_ms = if ctx.evaluated_at_ms > 0 {
        ctx.evaluated_at_ms
    } else {
        crate::serve::now_ms()
    };
    let runtime_verdicts = compute_runtime_verdicts(
        specs,
        &graph.children_by_parent,
        ctx,
        anchor_info,
        eval_now_ms,
    );
    let own_verified = collect_own_verified(specs, ctx, anchor_info.map(|a| a.head.as_str()));
    let proven = solve_least_fixed_point(specs, &graph, &own_verified);
    let live = live_closure(&graph, &proven, ctx, anchor_info);
    let reconcile_ctx = LiveReconcileCtx {
        single_truth: ctx,
        policy: &resolved_policy,
        live: &live,
        proven: &proven,
        graph: &graph,
    };
    let mut summary = SingleTruthSummary {
        runtime: summarize_runtime(specs, &runtime_verdicts),
        ..SingleTruthSummary::default()
    };
    let mut verified_hashes = Vec::new();
    let fallback_unknown = super::runtime_obs::FeatureRuntimeVerdict::Unknown { expired: None };
    for (spec, row) in specs.iter().zip(features.iter_mut()) {
        let runtime = runtime_verdicts.get(&spec.id).unwrap_or(&fallback_unknown);
        let base_truth =
            derive_node_base_truth(spec, ctx, &own_verified, &proven, &spec_by_id, &graph);
        let final_truth = reconcile_with_live_anchor(spec, base_truth, &reconcile_ctx, runtime);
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
                    anchor_info,
                    own_verified.get(&spec.id),
                    &final_truth,
                    runtime,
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

pub(super) fn merge_single_truth_into_graph(
    mut graph: Value,
    summary: &SingleTruthSummary,
) -> Value {
    if let Some(obj) = graph.as_object_mut() {
        obj.insert(
            "single_truth_counts".to_string(),
            json!({"undefined": summary.undefined, "unproven": summary.unproven, "verified": summary.verified, "live": summary.live, "unverified_live_drift": summary.unverified_live_drift}),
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
        CachedChainLinkProof, CachedMissionChainOutcome, ProofCacheKey, build_proof_cache_key,
        cached_verify, persisted_bundle_fingerprint_digest,
    };

    #[test]
    fn proof_cache_key_differs_when_persisted_chain_digest_changes() {
        let task = json!({"id": 42, "chain": {"contract_digest": "sha256:aaaa", "handoff_digest": "sha256:bbbb", "verifier_digest": "sha256:cccc", "gate_verdict": "accepted"}});
        let key_none = build_proof_cache_key(&task, "tp", None, None).expect("key none");
        let key_v1 = build_proof_cache_key(&task, "tp", None, Some("sha256:1111".into())).unwrap();
        let key_v2 = build_proof_cache_key(&task, "tp", None, Some("sha256:2222".into())).unwrap();
        assert_ne!(key_none, key_v1);
        assert_ne!(key_v1, key_v2);

        let cache: Mutex<HashMap<ProofCacheKey, CachedMissionChainOutcome>> =
            Mutex::new(HashMap::new());
        let calls = Cell::new(0usize);
        let verified = CachedMissionChainOutcome {
            verified_links: vec![CachedChainLinkProof {
                task_id: 42,
                changed_files_set: BTreeSet::new(),
                commit: "a".repeat(40),
                proof_hash: "sha256:proof".into(),
            }],
            verified_head: Some("a".repeat(40)),
            verified_anchor: None,
            rejected: Vec::new(),
        };
        let run = |k, out: CachedMissionChainOutcome| {
            cached_verify(&cache, Some(k), || {
                calls.set(calls.get() + 1);
                Ok(out)
            })
            .unwrap()
        };
        run(key_v1.clone(), verified.clone());
        run(key_v1, verified);
        assert_eq!(calls.get(), 1);
        run(
            key_v2,
            CachedMissionChainOutcome {
                verified_links: Vec::new(),
                verified_head: None,
                verified_anchor: None,
                rejected: vec![(42, "tampered bundle".into())],
            },
        );
        assert_eq!(calls.get(), 2);

        let orig = persisted_bundle_fingerprint_digest("sha256:d1", "aaaa");
        assert_ne!(
            orig,
            persisted_bundle_fingerprint_digest("sha256:d2", "aaaa")
        );
        assert_ne!(
            orig,
            persisted_bundle_fingerprint_digest("sha256:d1", "bbbb")
        );
    }
}
