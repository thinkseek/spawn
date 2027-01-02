//! Signature TTL, rollback grace, runtime observations, and release-evidence assembly.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::Hash;

use serde::Serialize;
use serde_json::{Value, json};
use spawn_core::coord::{BaselineAttestationStatement, BaselineCheckResult, Sha256};
use spawn_core::feature_coverage::FeatureCheck;

use crate::serve::trimmed;

use super::answer::main_red_failures;
use super::baseline_ttl_fence_verified::{
    SpawnBaselineTtlFenceBaselineTtlState as KernelTtlState,
    SpawnBaselineTtlFenceBaselineTtlVerdict as KernelTtlVerdict,
    spawn_baseline_ttl_fence_apply_rollback_grace as kernel_apply_rollback_grace,
    spawn_baseline_ttl_fence_check_rollback_grace as kernel_check_rollback_grace,
    spawn_baseline_ttl_fence_clamp_future_skew_ms as kernel_clamp_future_skew_ms,
    spawn_baseline_ttl_fence_compute_expires_at_ms as kernel_compute_expires_at_ms,
    spawn_baseline_ttl_fence_compute_rollback_grace_until_ms as kernel_compute_rollback_grace_until_ms,
    spawn_baseline_ttl_fence_decide_baseline_ttl as kernel_decide_baseline_ttl,
    spawn_baseline_ttl_fence_max_future_clock_skew_ms,
    spawn_baseline_ttl_fence_saturating_add_ms as kernel_saturating_add_ms,
    spawn_baseline_ttl_fence_verdict_is_live_eligible as kernel_verdict_is_live_eligible,
};
use super::chain_proof::{
    EvidenceGap, FeatureTruth, OwnProof, SingleTruthContext, SingleTruthSummary, VerifiedBaseline,
    VerifyClock, short_commit,
};
use super::model::Spec;

pub(crate) const MAX_FUTURE_CLOCK_SKEW_MS: i64 = 300_000;

fn opt_trimmed<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item.get(key).and_then(trimmed)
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
        head: anchor.get("head").and_then(trimmed).map(str::to_string)?,
        at_ms: anchor.get("at_ms").and_then(Value::as_i64),
        reason: anchor.get("reason").and_then(trimmed).map(str::to_string),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BaselineTtlPolicy {
    pub(super) ttl: i64,
    pub(super) rollback_grace: i64,
    pub(super) max_future_skew: i64,
}

impl Default for BaselineTtlPolicy {
    fn default() -> Self {
        Self {
            ttl: crate::config::DEFAULT_FEATURE_BASELINE_TTL_SECS
                .saturating_mul(1_000)
                .cast_signed(),
            rollback_grace: crate::config::DEFAULT_FEATURE_ROLLBACK_GRACE_SECS
                .saturating_mul(1_000)
                .cast_signed(),
            max_future_skew: spawn_baseline_ttl_fence_max_future_clock_skew_ms(),
        }
    }
}

impl BaselineTtlPolicy {
    pub(super) fn from_env() -> Self {
        Self {
            ttl: crate::config::feature_baseline_ttl_ms(),
            rollback_grace: crate::config::feature_rollback_grace_ms(),
            max_future_skew: spawn_baseline_ttl_fence_max_future_clock_skew_ms(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BaselineTtlState {
    Fresh,
    RollbackGrace { grace_until_ms: i64 },
    Expired,
    MissingTimestamp,
}

impl BaselineTtlState {
    pub(super) fn as_str(self) -> &'static str {
        let raw = match self {
            Self::Fresh => KernelTtlState::Fresh,
            Self::RollbackGrace { .. } => KernelTtlState::RollbackGrace,
            Self::Expired => KernelTtlState::Expired,
            Self::MissingTimestamp => KernelTtlState::MissingTimestamp,
        };
        match KernelTtlState::from_i32(raw.as_i32()).unwrap_or(KernelTtlState::MissingTimestamp) {
            KernelTtlState::Fresh => "fresh",
            KernelTtlState::RollbackGrace => "rollback_grace",
            KernelTtlState::Expired => "expired",
            KernelTtlState::MissingTimestamp => "missing_timestamp",
        }
    }

    pub(super) fn rollback_grace_until_ms(self) -> Option<i64> {
        match self {
            Self::RollbackGrace { grace_until_ms } => Some(grace_until_ms),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StaleBaseline {
    pub(super) commit: String,
    pub(super) issued_at_ms: Option<i64>,
    pub(super) expires_at_ms: Option<i64>,
    pub(super) at_ms: Option<i64>,
    pub(super) ttl_state: BaselineTtlState,
    pub(super) reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BaselineTtlOutcome {
    Valid {
        ttl_state: BaselineTtlState,
        expires_at_ms: i64,
    },
    Stale(StaleBaseline),
    Rejected(String),
}

pub(super) fn is_rollback_deploy(anchor: Option<&LiveAnchor>) -> bool {
    anchor
        .and_then(|a| a.reason.as_deref())
        .map(str::trim)
        .is_some_and(|reason| {
            reason
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("rollback"))
                && (reason.len() == 8 || !reason.as_bytes()[8].is_ascii_alphanumeric())
        })
}

pub(super) fn evaluate_baseline_ttl(
    statement: &BaselineAttestationStatement,
    at_ms: Option<i64>,
    rollback_anchor: Option<&LiveAnchor>,
    now_ms: i64,
    policy: BaselineTtlPolicy,
) -> BaselineTtlOutcome {
    let commit = statement.commit.as_str();
    let short = short_commit(commit);
    let (has_issued, issued_at_ms) = match statement.issued_at_ms {
        Some(ts) => (true, ts),
        None => (false, 0),
    };
    let base_verdict = kernel_decide_baseline_ttl(
        has_issued,
        issued_at_ms,
        now_ms,
        policy.ttl,
        policy.max_future_skew,
    );
    let (rollback_anchor_eligible, deploy_at_ms) = match rollback_anchor {
        Some(anchor) if is_rollback_deploy(rollback_anchor) && anchor.head == commit => {
            (true, anchor.at_ms.unwrap_or(0))
        }
        _ => (false, 0),
    };
    let grace_active = base_verdict == KernelTtlVerdict::Expired
        && kernel_check_rollback_grace(
            now_ms,
            deploy_at_ms,
            policy.rollback_grace,
            policy.max_future_skew,
            rollback_anchor_eligible,
        );
    let verdict = kernel_apply_rollback_grace(base_verdict, grace_active);
    let verdict =
        KernelTtlVerdict::from_i32(verdict.as_i32()).unwrap_or(KernelTtlVerdict::MissingTimestamp);
    let expires_at_ms = kernel_compute_expires_at_ms(issued_at_ms, policy.ttl);
    let live_eligible = kernel_verdict_is_live_eligible(verdict);
    match (live_eligible, verdict) {
        (true, KernelTtlVerdict::Fresh) => BaselineTtlOutcome::Valid {
            ttl_state: BaselineTtlState::Fresh,
            expires_at_ms,
        },
        (true, KernelTtlVerdict::RollbackGrace) => BaselineTtlOutcome::Valid {
            ttl_state: BaselineTtlState::RollbackGrace {
                grace_until_ms: kernel_compute_rollback_grace_until_ms(
                    deploy_at_ms,
                    policy.rollback_grace,
                ),
            },
            expires_at_ms,
        },
        (_, KernelTtlVerdict::MissingTimestamp) => BaselineTtlOutcome::Stale(StaleBaseline {
            commit: commit.to_string(),
            issued_at_ms: None,
            expires_at_ms: None,
            at_ms,
            ttl_state: BaselineTtlState::MissingTimestamp,
            reason: format!(
                "signed baseline at {short} has no verifier-authored issued_at_ms timestamp"
            ),
        }),
        (_, KernelTtlVerdict::RejectFutureSkew) => BaselineTtlOutcome::Rejected(format!(
            "signed baseline at {short} has a future-dated issued_at_ms timestamp"
        )),
        (_, KernelTtlVerdict::RejectNonPositiveTimestamp) => BaselineTtlOutcome::Rejected(format!(
            "signed baseline at {short} has a non-positive timestamp"
        )),
        (_, KernelTtlVerdict::Expired) | (false, _) => BaselineTtlOutcome::Stale(StaleBaseline {
            commit: commit.to_string(),
            issued_at_ms: Some(issued_at_ms),
            expires_at_ms: Some(expires_at_ms),
            at_ms,
            ttl_state: BaselineTtlState::Expired,
            reason: format!("signed baseline at {short} expired past its verification TTL"),
        }),
    }
}

type StoreRes<T> = Result<T, spawn_core::port::StoreError>;

#[derive(Default)]
pub(super) struct AttestationCache {
    lists: RefCell<HashMap<(i64, String), Vec<Value>>>,
    commits: RefCell<HashMap<Vec<i64>, BTreeSet<String>>>,
    ca_rows: RefCell<HashMap<Vec<i64>, Vec<Value>>>,
}

fn group_key(missions: &[i64]) -> Vec<i64> {
    let mut key = missions.to_vec();
    key.sort_unstable();
    key.dedup();
    key
}

fn cached_opt<K: Eq + Hash, V: Clone>(
    cell: Option<&RefCell<HashMap<K, V>>>,
    key: K,
    load: impl FnOnce(&K) -> StoreRes<V>,
) -> StoreRes<V> {
    if let Some(hit) = cell.and_then(|c| c.borrow().get(&key).cloned()) {
        return Ok(hit);
    }
    let value = load(&key)?;
    if let Some(c) = cell {
        c.borrow_mut().insert(key, value.clone());
    }
    Ok(value)
}

pub(super) fn cached_attested_commits(
    cache: Option<&AttestationCache>,
    store: &spawn_postgres::PostgresStore,
    missions: &[i64],
) -> StoreRes<BTreeSet<String>> {
    cached_opt(cache.map(|c| &c.commits), group_key(missions), |k| {
        store.feature_attestation_commits(k)
    })
}

#[derive(Clone, Copy)]
pub(super) struct BaselineLookup<'a> {
    pub(super) trust: Option<&'a spawn_core::coord::TrustPolicy>,
    pub(super) clock: VerifyClock,
    pub(super) attested: Option<&'a BTreeSet<String>>,
    pub(super) cache: Option<&'a AttestationCache>,
}

pub(super) enum LoadedBaseline {
    Verified(VerifiedBaseline),
    Unverified {
        stale: Option<StaleBaseline>,
        rejected: Option<String>,
    },
}

impl LoadedBaseline {
    const fn empty() -> Self {
        Self::Unverified {
            stale: None,
            rejected: None,
        }
    }
}

pub(super) fn load_mission_baseline(
    store: &spawn_postgres::PostgresStore,
    missions: &[i64],
    target: Option<&str>,
    fallback: Option<&str>,
    rollback_anchor: Option<&LiveAnchor>,
    lookup: BaselineLookup<'_>,
) -> LoadedBaseline {
    let primary = load_verified_baseline(store, missions, target, rollback_anchor, lookup);
    let LoadedBaseline::Unverified { stale, rejected } = primary else {
        return primary;
    };
    if fallback == target {
        return LoadedBaseline::Unverified { stale, rejected };
    }
    match load_verified_baseline(store, missions, fallback, None, lookup) {
        verified @ LoadedBaseline::Verified(_) => verified,
        LoadedBaseline::Unverified {
            stale: fallback_stale,
            rejected: fallback_rejected,
        } => LoadedBaseline::Unverified {
            stale: stale.or(fallback_stale),
            rejected: rejected.or(fallback_rejected),
        },
    }
}

struct VerifiedRow {
    baseline: VerifiedBaseline,
    text: String,
}

enum VerifiedRowOutcome {
    Valid(VerifiedRow),
    Stale(StaleBaseline),
    Rejected(String),
}

fn verify_attestation_row(
    row: &Value,
    target: &str,
    at: &str,
    trust: &spawn_core::coord::TrustPolicy,
    rollback_anchor: Option<&LiveAnchor>,
    clock: VerifyClock,
) -> VerifiedRowOutcome {
    let Some(text) = row.get("statement").and_then(Value::as_str) else {
        return VerifiedRowOutcome::Rejected(format!("stored baseline at {at} has no statement"));
    };
    let Ok(statement) = BaselineAttestationStatement::decode(text.as_bytes()) else {
        return VerifiedRowOutcome::Rejected(format!(
            "stored baseline at {at} is not a canonical statement"
        ));
    };
    let sig = row["signature"].as_str().unwrap_or_default();
    if !statement.verify_trusted(sig, trust, crate::coord_store::keys::verify_ed25519_raw) {
        return VerifiedRowOutcome::Rejected(format!(
            "stored baseline at {at} is not signed by a trusted gate verifier"
        ));
    }
    if statement.commit.as_str() != target {
        return VerifiedRowOutcome::Rejected(format!(
            "stored baseline at {at} names another commit"
        ));
    }
    let at_ms = row["at_ms"].as_i64();
    match evaluate_baseline_ttl(
        &statement,
        at_ms,
        rollback_anchor,
        clock.now_ms,
        clock.ttl_policy,
    ) {
        BaselineTtlOutcome::Valid {
            ttl_state,
            expires_at_ms,
        } => VerifiedRowOutcome::Valid(VerifiedRow {
            baseline: VerifiedBaseline {
                statement,
                digest: Sha256::of(text.as_bytes()),
                at_ms,
                ttl_state,
                expires_at_ms,
            },
            text: text.to_string(),
        }),
        BaselineTtlOutcome::Stale(expired) => VerifiedRowOutcome::Stale(expired),
        BaselineTtlOutcome::Rejected(reason) => VerifiedRowOutcome::Rejected(reason),
    }
}

fn merge_verified_rows(rows: Vec<VerifiedRow>, at: &str) -> Result<VerifiedBaseline, String> {
    if rows.len() == 1 {
        return Ok(rows.into_iter().next().expect("checked len == 1").baseline);
    }
    let first_reg = rows[0].baseline.statement.registry_digest;
    if rows
        .iter()
        .any(|r| r.baseline.statement.registry_digest != first_reg)
    {
        return Err(format!(
            "stored baselines at {at} disagree on registry_digest"
        ));
    }
    let mut by_id: BTreeMap<String, BaselineCheckResult> = BTreeMap::new();
    for row in &rows {
        for res in &row.baseline.statement.results {
            by_id
                .entry(res.id.clone())
                .and_modify(|prev| {
                    if prev.passed && !res.passed {
                        *prev = res.clone();
                    }
                })
                .or_insert_with(|| res.clone());
        }
    }
    let issued_at_ms = rows
        .iter()
        .filter_map(|r| r.baseline.statement.issued_at_ms)
        .min();
    let expires_at_ms = rows
        .iter()
        .map(|r| r.baseline.expires_at_ms)
        .min()
        .unwrap_or_default();
    let at_ms = rows.iter().filter_map(|r| r.baseline.at_ms).max();
    let ttl_state = match rows
        .iter()
        .filter_map(|r| r.baseline.ttl_state.rollback_grace_until_ms())
        .min()
    {
        Some(grace_until_ms) => BaselineTtlState::RollbackGrace { grace_until_ms },
        None => BaselineTtlState::Fresh,
    };
    let mut texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
    texts.sort_unstable();
    let mut preimage = Vec::new();
    for (i, t) in texts.iter().enumerate() {
        if i > 0 {
            preimage.push(b'\n');
        }
        preimage.extend_from_slice(t.as_bytes());
    }
    let digest = Sha256::of(&preimage);
    let mut base = rows
        .into_iter()
        .next()
        .expect("checked len > 1")
        .baseline
        .statement;
    base.issued_at_ms = issued_at_ms;
    base.results = by_id.into_values().collect();
    Ok(VerifiedBaseline {
        statement: base,
        digest,
        at_ms,
        ttl_state,
        expires_at_ms,
    })
}

pub(super) fn load_verified_baseline(
    store: &spawn_postgres::PostgresStore,
    missions: &[i64],
    target: Option<&str>,
    rollback_anchor: Option<&LiveAnchor>,
    lookup: BaselineLookup<'_>,
) -> LoadedBaseline {
    let (Some(target), Some(trust)) = (target, lookup.trust) else {
        return LoadedBaseline::empty();
    };
    if lookup.attested.is_some_and(|set| !set.contains(target)) {
        return LoadedBaseline::empty();
    }
    let at = short_commit(target);
    let (mut stale, mut rejected) = (None, None);
    for &mission in missions {
        let Ok(rows) = cached_opt(
            lookup.cache.map(|c| &c.lists),
            (mission, target.to_string()),
            |k| store.feature_attestations_list(k.0, &k.1),
        ) else {
            continue;
        };
        let mut valid_rows = Vec::new();
        for row in &rows {
            match verify_attestation_row(row, target, at, trust, rollback_anchor, lookup.clock) {
                VerifiedRowOutcome::Valid(v) => valid_rows.push(v),
                VerifiedRowOutcome::Stale(expired) => {
                    stale.get_or_insert(expired);
                }
                VerifiedRowOutcome::Rejected(reason) => {
                    rejected.get_or_insert(reason);
                }
            }
        }
        if !valid_rows.is_empty() {
            match merge_verified_rows(valid_rows, at) {
                Ok(baseline) => return LoadedBaseline::Verified(baseline),
                Err(reason) => {
                    rejected.get_or_insert(reason);
                }
            }
        }
    }
    LoadedBaseline::Unverified { stale, rejected }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContentAddressedProof {
    pub(crate) attested_commit: String,
    pub(crate) statement_digest: Sha256,
    pub(crate) issued_at_ms: i64,
    pub(crate) at_ms: Option<i64>,
    pub(crate) result: BaselineCheckResult,
}

#[derive(Default)]
struct CaWinner {
    pass: Option<ContentAddressedProof>,
    fail: Option<ContentAddressedProof>,
    max_fail_issued: Option<i64>,
    max_fail_at: Option<i64>,
}

impl CaWinner {
    fn record(&mut self, p: ContentAddressedProof) {
        let at_key = p.at_ms.unwrap_or(i64::MIN);
        if p.result.passed {
            if self.pass.as_ref().is_none_or(|x| {
                (p.issued_at_ms, at_key) > (x.issued_at_ms, x.at_ms.unwrap_or(i64::MIN))
            }) {
                self.pass = Some(p);
            }
        } else {
            self.max_fail_issued = Some(
                self.max_fail_issued
                    .map_or(p.issued_at_ms, |m| m.max(p.issued_at_ms)),
            );
            if let Some(t) = p.at_ms {
                self.max_fail_at = Some(self.max_fail_at.map_or(t, |m| m.max(t)));
            }
            if self.fail.as_ref().is_none_or(|x| {
                (at_key, p.issued_at_ms) > (x.at_ms.unwrap_or(i64::MIN), x.issued_at_ms)
            }) {
                self.fail = Some(p);
            }
        }
    }

    fn resolve(self) -> Option<ContentAddressedProof> {
        match (self.pass, self.fail) {
            (Some(p), Some(_))
                if self.max_fail_issued.is_none_or(|m| p.issued_at_ms > m)
                    && self
                        .max_fail_at
                        .is_none_or(|m| p.at_ms.is_some_and(|t| t > m)) =>
            {
                Some(p)
            }
            (_, Some(f)) => Some(f),
            (Some(p), None) => Some(p),
            (None, None) => None,
        }
    }
}

pub(crate) fn resolve_ca_proofs(
    rows: &[Value],
    current_input_digests: &BTreeMap<String, Sha256>,
    trust: &spawn_core::coord::TrustPolicy,
    pin_verifier: Option<Sha256>,
    max_issued: i64,
) -> BTreeMap<(String, Sha256), ContentAddressedProof> {
    let mut best: BTreeMap<(String, Sha256), CaWinner> = BTreeMap::new();
    for row in rows {
        let (Some(text), Some(sig), Some(row_commit)) = (
            row.get("statement").and_then(Value::as_str),
            row.get("signature").and_then(Value::as_str),
            row.get("commit").and_then(Value::as_str),
        ) else {
            continue;
        };
        let Ok(statement) = BaselineAttestationStatement::decode(text.as_bytes()) else {
            continue;
        };
        if statement.commit.as_str() != row_commit
            || pin_verifier.is_some_and(|v| statement.verifier_digest != v)
            || !statement.verify_trusted(sig, trust, crate::coord_store::keys::verify_ed25519_raw)
        {
            continue;
        }
        let Some(issued_at_ms) = statement.issued_at_ms.filter(|&ts| ts <= max_issued) else {
            continue;
        };
        let (statement_digest, at_ms) = (Sha256::of(text.as_bytes()), row["at_ms"].as_i64());
        for res in statement.results {
            if res
                .input_digest
                .is_none_or(|d| current_input_digests.get(&res.id) != Some(&d))
            {
                continue;
            }
            best.entry((res.id.clone(), res.check_digest))
                .or_default()
                .record(ContentAddressedProof {
                    attested_commit: statement.commit.as_str().to_string(),
                    statement_digest,
                    issued_at_ms,
                    at_ms,
                    result: res,
                });
        }
    }
    best.into_iter()
        .filter_map(|(k, w)| Some((k, w.resolve()?)))
        .collect()
}

pub(super) fn load_content_addressed_proofs(
    store: &spawn_postgres::PostgresStore,
    missions: &[i64],
    target: Option<&str>,
    current_input_digests: Option<&BTreeMap<String, Sha256>>,
    lookup: BaselineLookup<'_>,
) -> Result<BTreeMap<(String, Sha256), ContentAddressedProof>, String> {
    let (Some(_), Some(digests), Some(trust)) = (
        target.filter(|_| !missions.is_empty()),
        current_input_digests,
        lookup.trust,
    ) else {
        return Ok(BTreeMap::new());
    };
    if lookup.attested.is_some_and(BTreeSet::is_empty) {
        return Ok(BTreeMap::new());
    }
    let rows = cached_opt(lookup.cache.map(|c| &c.ca_rows), group_key(missions), |k| {
        store.feature_attestations_for_missions(k)
    })
    .map_err(|e| format!("load content-addressed attestations: {e}"))?;
    let max_issued = kernel_saturating_add_ms(
        lookup.clock.now_ms,
        kernel_clamp_future_skew_ms(lookup.clock.ttl_policy.max_future_skew),
    );
    Ok(resolve_ca_proofs(&rows, digests, trust, None, max_issued))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RuntimeProbeTarget {
    Scenario { name: String },
    File { path: String },
    Route { route: String },
}

impl RuntimeProbeTarget {
    pub(super) fn kind_str(&self) -> &'static str {
        match self {
            Self::Scenario { .. } => "scenario",
            Self::File { .. } => "file",
            Self::Route { .. } => "route",
        }
    }

    pub(super) fn value(&self) -> &str {
        match self {
            Self::Scenario { name } => name,
            Self::File { path } => path,
            Self::Route { route } => route,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RuntimeProbeStatus {
    Healthy,
    Red,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RuntimeProbeObservation {
    pub(super) target: RuntimeProbeTarget,
    pub(super) commit: String,
    pub(super) status: RuntimeProbeStatus,
    pub(super) source: String,
    pub(super) detail: Option<String>,
    pub(super) observed_at_ms: i64,
    pub(super) expires_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SourceRedEpisode {
    pub(super) scenario: String,
    pub(super) main: String,
    pub(super) red_ms: Option<i64>,
    pub(super) probed_ms: Option<i64>,
    pub(super) failures: Vec<String>,
}

pub(super) fn parse_runtime_probes(raw: &Value) -> Vec<RuntimeProbeObservation> {
    let mut out = Vec::new();
    for item in raw.as_array().into_iter().flatten() {
        let (Some(kind), Some(target_str), Some(commit), Some(source)) = (
            item["target_kind"].as_str(),
            opt_trimmed(item, "target"),
            opt_trimmed(item, "commit"),
            opt_trimmed(item, "source"),
        ) else {
            continue;
        };
        let target = match kind {
            "scenario" => RuntimeProbeTarget::Scenario {
                name: target_str.to_string(),
            },
            "file" => RuntimeProbeTarget::File {
                path: target_str.trim_start_matches("./").to_string(),
            },
            "route" => RuntimeProbeTarget::Route {
                route: canonical_route(target_str),
            },
            _ => continue,
        };
        let status = match item["status"].as_str() {
            Some("healthy") => RuntimeProbeStatus::Healthy,
            Some("red") => RuntimeProbeStatus::Red,
            _ => continue,
        };
        let (Some(observed_at_ms), Some(expires_at_ms)) = (
            item["observed_at_ms"].as_i64(),
            item["expires_at_ms"].as_i64(),
        ) else {
            continue;
        };
        if observed_at_ms <= 0 || expires_at_ms <= observed_at_ms {
            continue;
        }
        out.push(RuntimeProbeObservation {
            target,
            commit: commit.to_string(),
            status,
            source: source.to_string(),
            detail: opt_trimmed(item, "detail").map(str::to_string),
            observed_at_ms,
            expires_at_ms,
        });
    }
    out
}

pub(super) fn parse_source_reds(raw: &Value, source_filter: Option<&str>) -> Vec<SourceRedEpisode> {
    raw.as_array()
        .into_iter()
        .flatten()
        .filter(|item| source_filter.is_none_or(|w| item["source"].as_str() == Some(w)))
        .filter_map(|item| {
            Some(SourceRedEpisode {
                scenario: opt_trimmed(item, "scenario")?.to_string(),
                main: opt_trimmed(item, "main")?.to_string(),
                red_ms: item["red_ms"].as_i64(),
                probed_ms: item["probed_ms"].as_i64(),
                failures: main_red_failures(&item["failures"]).1,
            })
        })
        .collect()
}

pub(super) fn canonical_scenario_key(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches("./");
    let stripped = trimmed.strip_prefix("rsi/scenarios/").unwrap_or(trimmed);
    stripped.strip_suffix(".sh").unwrap_or(stripped).to_string()
}

pub(super) fn canonical_route(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn route_matches_prefix(route: &str, prefix: &str) -> bool {
    route == prefix
        || route
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn route_owning_file(route: &str) -> Option<&'static str> {
    const TABLE: &[(&str, &str)] = &[
        (
            "/api/features/truth",
            "crates/spawn-cli/src/serve/feature_map/truth.rs",
        ),
        (
            "/api/features",
            "crates/spawn-cli/src/serve/feature_map/answer.rs",
        ),
        ("/api/home", "crates/spawn-cli/src/serve/home.rs"),
        ("/api/approvals", "crates/spawn-cli/src/serve/approvals.rs"),
        ("/api/stream", "crates/spawn-cli/src/serve/stream.rs"),
        ("/api/sessions", "crates/spawn-cli/src/serve/attach.rs"),
        ("/api/attention", "crates/spawn-cli/src/serve/attention.rs"),
        ("/api/alerts", "crates/spawn-cli/src/alerts/cli.rs"),
        ("/api/scorecard", "crates/spawn-cli/src/scorecard.rs"),
        ("/api/cost", "crates/spawn-cli/src/scorecard.rs"),
        ("/api/interventions", "crates/spawn-cli/src/scorecard.rs"),
        (
            "/api/core-lines",
            "crates/spawn-cli/src/serve/core_lines.rs",
        ),
        (
            "/api/capabilities",
            "crates/spawn-cli/src/serve/capabilities.rs",
        ),
        ("/api/hardware", "crates/spawn-cli/src/serve/hardware.rs"),
        ("/api/fleet", "crates/spawn-cli/src/serve/workers.rs"),
        ("/api/nodes", "crates/spawn-cli/src/serve/workers.rs"),
    ];
    TABLE
        .iter()
        .find(|&&(prefix, _)| route_matches_prefix(route, prefix))
        .map(|&(_, file)| file)
}

fn spec_matches_scenario(spec: &Spec, scenario_key: &str) -> bool {
    if let Some(ver) = spec.verification.as_ref() {
        let check_key = match &ver.check {
            FeatureCheck::Scenario { name } => Some(canonical_scenario_key(name)),
            FeatureCheck::Check { name } => Some(format!("check-{}", canonical_scenario_key(name))),
            FeatureCheck::Test { .. } | FeatureCheck::Review {} => None,
        };
        if check_key.as_deref() == Some(scenario_key) {
            return true;
        }
    }
    spec.files.iter().any(|path| {
        let norm = path.trim().trim_start_matches("./");
        norm.starts_with("rsi/scenarios/") && canonical_scenario_key(norm) == scenario_key
    })
}

fn spec_matches_target(spec: &Spec, target: &RuntimeProbeTarget) -> bool {
    match target {
        RuntimeProbeTarget::Scenario { name } => {
            spec_matches_scenario(spec, &canonical_scenario_key(name))
        }
        RuntimeProbeTarget::File { path } => {
            let wanted = path.trim().trim_start_matches("./");
            spec.files
                .iter()
                .any(|f| f.trim().trim_start_matches("./") == wanted)
        }
        RuntimeProbeTarget::Route { route } => {
            let canon = canonical_route(route);
            if spec.tags.iter().any(|tag| {
                tag.strip_prefix("route:")
                    .is_some_and(|d| route_matches_prefix(&canon, &canonical_route(d)))
            }) {
                return true;
            }
            route_owning_file(&canon).is_some_and(|owner| {
                spec.files
                    .iter()
                    .any(|f| f.trim().trim_start_matches("./") == owner)
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum FeatureRuntimeVerdict {
    Unknown {
        expired: Option<ExpiredRuntimeObservation>,
    },
    Healthy {
        source: String,
        target_kind: String,
        target: String,
        commit: String,
        at_ms: i64,
        expires_at_ms: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    Red {
        source: String,
        target_kind: String,
        target: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        scenario: Option<String>,
        commit: String,
        at_ms: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        probed_ms: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        expires_at_ms: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        failures: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ExpiredRuntimeObservation {
    pub(super) target_kind: String,
    pub(super) target: String,
    pub(super) commit: String,
    pub(super) at_ms: i64,
    pub(super) expires_at_ms: i64,
}

impl FeatureRuntimeVerdict {
    pub(super) fn to_json(&self) -> Value {
        match self {
            Self::Unknown { expired: None } => json!({"state": "unknown", "source": "none"}),
            Self::Unknown {
                expired: Some(stale),
            } => {
                let mut obj = serde_json::to_value(stale).unwrap_or_default();
                obj["state"] = json!("unknown");
                obj["source"] = json!("expired");
                obj["stale"] = json!(true);
                obj
            }
            Self::Healthy { .. } | Self::Red { .. } => {
                serde_json::to_value(self).unwrap_or_default()
            }
        }
    }
}

fn match_source_red_for_spec(
    spec: &Spec,
    reds: &[SourceRedEpisode],
    target_commit: &str,
) -> (Option<FeatureRuntimeVerdict>, i64) {
    let (mut best, mut best_ts) = (None, i64::MIN);
    for red in reds {
        if red.main != target_commit
            || !spec_matches_scenario(spec, &canonical_scenario_key(&red.scenario))
        {
            continue;
        }
        let ts = red.red_ms.unwrap_or(0);
        if best.is_none() || ts >= best_ts {
            best_ts = ts;
            best = Some(FeatureRuntimeVerdict::Red {
                source: "main_red".to_string(),
                target_kind: "scenario".to_string(),
                target: red.scenario.clone(),
                scenario: Some(red.scenario.clone()),
                commit: red.main.clone(),
                at_ms: red.red_ms,
                probed_ms: red.probed_ms,
                expires_at_ms: None,
                detail: None,
                failures: red.failures.clone(),
            });
        }
    }
    (best, best_ts)
}

pub(super) fn evaluate_feature_runtime(
    spec: &Spec,
    ctx: &SingleTruthContext,
    target_commit: Option<&str>,
    now_ms: i64,
) -> FeatureRuntimeVerdict {
    let Some(target_commit) = target_commit else {
        return FeatureRuntimeVerdict::Unknown { expired: None };
    };
    let (mut best_red, mut best_red_ts) =
        match_source_red_for_spec(spec, &ctx.source_reds, target_commit);
    let (mut best_healthy, mut best_healthy_ts) = (None, i64::MIN);
    let mut best_expired: Option<ExpiredRuntimeObservation> = None;
    let max_ttl = ctx.runtime_probe_max_ttl_ms;
    for probe in &ctx.runtime_probes {
        if probe.commit != target_commit
            || probe.observed_at_ms <= 0
            || probe.observed_at_ms > now_ms.saturating_add(MAX_FUTURE_CLOCK_SKEW_MS)
            || probe.expires_at_ms <= probe.observed_at_ms
            || !spec_matches_target(spec, &probe.target)
        {
            continue;
        }
        let effective_expires = probe
            .expires_at_ms
            .min(probe.observed_at_ms.saturating_add(max_ttl));
        if now_ms > effective_expires {
            if best_expired
                .as_ref()
                .is_none_or(|prev| probe.observed_at_ms > prev.at_ms)
            {
                best_expired = Some(ExpiredRuntimeObservation {
                    target_kind: probe.target.kind_str().to_string(),
                    target: probe.target.value().to_string(),
                    commit: probe.commit.clone(),
                    at_ms: probe.observed_at_ms,
                    expires_at_ms: effective_expires,
                });
            }
            continue;
        }
        match probe.status {
            RuntimeProbeStatus::Red if best_red.is_none() || probe.observed_at_ms > best_red_ts => {
                best_red_ts = probe.observed_at_ms;
                best_red = Some(FeatureRuntimeVerdict::Red {
                    source: probe.source.clone(),
                    target_kind: probe.target.kind_str().to_string(),
                    target: probe.target.value().to_string(),
                    scenario: matches!(probe.target, RuntimeProbeTarget::Scenario { .. })
                        .then(|| probe.target.value().to_string()),
                    commit: probe.commit.clone(),
                    at_ms: Some(probe.observed_at_ms),
                    probed_ms: Some(probe.observed_at_ms),
                    expires_at_ms: Some(effective_expires),
                    detail: probe.detail.clone(),
                    failures: probe.detail.clone().into_iter().collect(),
                });
            }
            RuntimeProbeStatus::Healthy
                if best_healthy.is_none() || probe.observed_at_ms > best_healthy_ts =>
            {
                best_healthy_ts = probe.observed_at_ms;
                best_healthy = Some(FeatureRuntimeVerdict::Healthy {
                    source: probe.source.clone(),
                    target_kind: probe.target.kind_str().to_string(),
                    target: probe.target.value().to_string(),
                    commit: probe.commit.clone(),
                    at_ms: probe.observed_at_ms,
                    expires_at_ms: effective_expires,
                    detail: probe.detail.clone(),
                });
            }
            _ => {}
        }
    }
    best_red
        .or(best_healthy)
        .unwrap_or(FeatureRuntimeVerdict::Unknown {
            expired: best_expired,
        })
}

pub(super) fn compute_runtime_verdicts(
    specs: &[Spec],
    children_by_parent: &BTreeMap<String, Vec<String>>,
    ctx: &SingleTruthContext,
    anchor: Option<&LiveAnchor>,
    now_ms: i64,
) -> BTreeMap<String, FeatureRuntimeVerdict> {
    let target_commit = anchor
        .map(|a| a.head.as_str())
        .or(ctx.mission_baseline.as_deref());
    let mut verdicts: BTreeMap<String, FeatureRuntimeVerdict> = specs
        .iter()
        .map(|spec| {
            (
                spec.id.clone(),
                evaluate_feature_runtime(spec, ctx, target_commit, now_ms),
            )
        })
        .collect();
    for spec in specs.iter().filter(|s| s.kind == "domain") {
        if !matches!(
            verdicts.get(&spec.id),
            Some(FeatureRuntimeVerdict::Unknown { .. })
        ) {
            continue;
        }
        let Some(children) = children_by_parent.get(&spec.id).filter(|c| !c.is_empty()) else {
            continue;
        };
        if let Some(red) = children
            .iter()
            .filter_map(|k| verdicts.get(k))
            .find(|v| matches!(v, FeatureRuntimeVerdict::Red { .. }))
            .cloned()
        {
            verdicts.insert(spec.id.clone(), red);
        } else if children
            .iter()
            .all(|k| matches!(verdicts.get(k), Some(FeatureRuntimeVerdict::Healthy { .. })))
            && let Some(healthy) = children
                .iter()
                .filter_map(|k| verdicts.get(k))
                .max_by_key(|v| match v {
                    FeatureRuntimeVerdict::Healthy { at_ms, .. } => *at_ms,
                    _ => i64::MIN,
                })
                .cloned()
        {
            verdicts.insert(spec.id.clone(), healthy);
        }
    }
    verdicts
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RuntimeSummary {
    pub(super) healthy: usize,
    pub(super) red: usize,
    pub(super) unknown: usize,
    pub(super) sample_red: Option<FeatureRuntimeVerdict>,
    pub(super) sample_healthy: Option<FeatureRuntimeVerdict>,
}

pub(super) fn summarize_runtime(
    specs: &[Spec],
    verdicts: &BTreeMap<String, FeatureRuntimeVerdict>,
) -> RuntimeSummary {
    let mut summary = RuntimeSummary::default();
    for spec in specs.iter().filter(|s| s.kind != "domain") {
        match verdicts.get(&spec.id) {
            Some(v @ FeatureRuntimeVerdict::Red { .. }) => {
                summary.red += 1;
                summary.sample_red.get_or_insert_with(|| v.clone());
            }
            Some(v @ FeatureRuntimeVerdict::Healthy { .. }) => {
                summary.healthy += 1;
                summary.sample_healthy.get_or_insert_with(|| v.clone());
            }
            _ => summary.unknown += 1,
        }
    }
    summary
}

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

fn deploy_json(anchor: Option<&LiveAnchor>) -> Value {
    anchor.map_or(
        Value::Null,
        |a| json!({"event": a.event, "head": a.head, "at_ms": a.at_ms}),
    )
}

fn baseline_evidence_json(
    ctx: &SingleTruthContext,
    mission_baseline: Option<&str>,
    include_ca: bool,
) -> Value {
    let signed = |commit: &str,
                  issued_at_ms: Option<i64>,
                  expires_at_ms: Option<i64>,
                  at_ms: Option<i64>,
                  ttl_state: BaselineTtlState| {
        json!({
            "commit": commit, "signed": true, "issued_at_ms": issued_at_ms,
            "expires_at_ms": expires_at_ms, "at_ms": at_ms,
            "ttl_state": ttl_state.as_str(), "rejected": Value::Null,
        })
    };
    if let Some(b) = ctx.baseline.as_ref() {
        let mut obj = signed(
            b.statement.commit.as_str(),
            b.statement.issued_at_ms,
            Some(b.expires_at_ms),
            b.at_ms,
            b.ttl_state,
        );
        if let Some(until) = b.ttl_state.rollback_grace_until_ms() {
            obj["rollback_grace_until_ms"] = json!(until);
        }
        return obj;
    }
    let passed = || {
        ctx.content_addressed_proofs
            .values()
            .filter(|p| p.result.passed)
    };
    if include_ca
        && let Some(min_issued) = passed().map(|p| p.issued_at_ms).min()
        && let Some(commit) = ctx.content_addressed_target.as_deref().or(mission_baseline)
    {
        return json!({
            "commit": commit, "signed": true, "issued_at_ms": min_issued,
            "expires_at_ms": Value::Null, "at_ms": passed().filter_map(|p| p.at_ms).max(),
            "ttl_state": Value::Null, "rejected": Value::Null,
        });
    }
    if let Some(s) = ctx.baseline_stale.as_ref() {
        let mut obj = signed(
            &s.commit,
            s.issued_at_ms,
            s.expires_at_ms,
            s.at_ms,
            s.ttl_state,
        );
        obj["stale_reason"] = json!(s.reason);
        return obj;
    }
    mission_baseline.map_or(Value::Null, |commit| {
        json!({"commit": commit, "signed": false, "at_ms": Value::Null, "rejected": ctx.baseline_rejected})
    })
}

pub(super) fn feature_release_evidence(
    ctx: &SingleTruthContext,
    anchor: Option<&LiveAnchor>,
    own: Option<&OwnProof>,
    truth: &FeatureTruth,
    runtime: &FeatureRuntimeVerdict,
) -> Value {
    let leaf = match (own, truth) {
        (Some(p), _) => Some((p.commit.as_str(), p.proof_hash.as_str())),
        (
            None,
            FeatureTruth::Verified { commit, proof_hash }
            | FeatureTruth::Live {
                commit, proof_hash, ..
            },
        ) => Some((commit.as_str(), proof_hash.as_str())),
        (None, _) => None,
    };
    let source = match (own, truth) {
        (Some(p), _) => p.source.as_str(),
        (None, FeatureTruth::Verified { .. } | FeatureTruth::Live { .. }) => "domain_rollup",
        (None, _) => "none",
    };
    let include_ca = own
        .is_some_and(|p| p.source == super::chain_proof::ProofSource::ContentAddressedBaseline)
        || (own.is_none()
            && matches!(
                truth,
                FeatureTruth::Verified { .. } | FeatureTruth::Live { .. }
            ));
    json!({
        "deploy": deploy_json(anchor),
        "baseline": baseline_evidence_json(ctx, ctx.mission_baseline.as_deref(), include_ca),
        "verification": {
            "state": verification_state(truth), "commit": leaf.map(|(c, _)| c),
            "proof_hash": leaf.map(|(_, h)| h), "source": source,
        },
        "runtime": runtime.to_json(),
    })
}

fn with_runtime_counts(mut obj: Value, rt: &RuntimeSummary, observed: usize) -> Value {
    obj["observed_features"] = json!(observed);
    obj["healthy_features"] = json!(rt.healthy);
    obj["red_features"] = json!(rt.red);
    obj["unobserved_features"] = json!(rt.unknown);
    obj
}

pub(super) fn mission_release_evidence(
    mission: &Value,
    live_anchor: Option<&Value>,
    ctx: &SingleTruthContext,
    summary: &SingleTruthSummary,
    blocker: Option<&Value>,
) -> Value {
    let anchor = parse_live_anchor(live_anchor);
    let mission_baseline = ctx
        .mission_baseline
        .as_deref()
        .or_else(|| opt_trimmed(mission, "baseline"));
    let target_commit = anchor
        .as_ref()
        .map(|a| a.head.as_str())
        .or(ctx.content_addressed_target.as_deref())
        .or(mission_baseline);
    let reanchor = super::chain_proof::reanchor_diagnostics(ctx, target_commit);
    let rt = &summary.runtime;
    let observed = rt.healthy + rt.red;
    let runtime = match blocker {
        Some(red) if red["kind"] == "main_red" && red["stale"].as_bool() == Some(false) => {
            with_runtime_counts(
                json!({
                    "state": "red", "source": "main_red", "scenario": red["scenario"],
                    "main": red["main"], "current_main": red["current_main"],
                    "at_ms": red["red_ms"], "probed_ms": red["probed_ms"],
                    "failures": red["failures"],
                }),
                rt,
                observed,
            )
        }
        _ if rt.red > 0 => with_runtime_counts(
            rt.sample_red.as_ref().map_or_else(
                || json!({"state": "red", "source": "runtime_probe"}),
                FeatureRuntimeVerdict::to_json,
            ),
            rt,
            observed,
        ),
        _ if rt.healthy > 0 && rt.unknown == 0 => with_runtime_counts(
            rt.sample_healthy.as_ref().map_or_else(
                || json!({"state": "healthy", "source": "runtime_probe"}),
                FeatureRuntimeVerdict::to_json,
            ),
            rt,
            observed,
        ),
        _ if observed > 0 => with_runtime_counts(
            json!({"state": "unknown", "source": "partial_probes"}),
            rt,
            observed,
        ),
        _ => json!({"state": "unknown", "source": "none"}),
    };
    json!({
        "deploy": deploy_json(anchor.as_ref()),
        "baseline": baseline_evidence_json(ctx, mission_baseline, true),
        "reanchor": reanchor,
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
                "undefined": summary.undefined, "unproven": summary.unproven,
                "verified": summary.verified, "live": summary.live,
                "unverified_live_drift": summary.unverified_live_drift,
            },
            "root_proof_hash": summary.root_proof_hash, "source": "single_truth",
        },
        "runtime": runtime,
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

fn verification_unavailable_next_step(ctx: &SingleTruthContext) -> &'static str {
    const MALFORMED_HINTS: [&str; 8] = [
        "malformed JSON",
        "gate_verifier_digests",
        "must configure",
        "invalid ",
        "empty path",
        "uses '~'",
        "not valid UTF-8",
        "read trust anchors",
    ];
    if !ctx.trust_unavailable && ctx.verification_error.is_some() {
        return "Run the trusted gate verifier on the deployed commit to store a signed baseline past legacy tasks, or persist missing task chain bundles.";
    }
    if let Some(err) = ctx.verification_error.as_deref() {
        if err.contains("does not exist") || err.contains("No such file") {
            return "Ensure the SPAWN_TRUST_ANCHORS_FILE path exists on this host and is set on both spawn-core and spawn-serve.";
        }
        if err.contains("is unreadable") || err.contains("Permission denied") {
            return "Grant read permissions on SPAWN_TRUST_ANCHORS_FILE to the service user.";
        }
        if MALFORMED_HINTS.iter().any(|hint| err.contains(hint)) {
            return "Fix SPAWN_TRUST_ANCHORS_FILE so it is a valid trust-anchors JSON file with gate_keys/review_keys and gate_verifier_digests.";
        }
    } else if ctx.content_addressed_error.is_some() {
        return "Check PostgreSQL connectivity so content-addressed baseline attestations can be loaded.";
    }
    gap_next_step(EvidenceGap::VerificationUnavailable)
}

pub(super) fn unproven(
    ctx: Option<&SingleTruthContext>,
    reason: String,
    cause: EvidenceGap,
    [missing_children, unverified_dependencies]: [Vec<String>; 2],
) -> FeatureTruth {
    let next_step = match cause {
        EvidenceGap::VerificationUnavailable => {
            ctx.map_or_else(|| gap_next_step(cause), verification_unavailable_next_step)
        }
        _ => gap_next_step(cause),
    };
    FeatureTruth::Unproven {
        reason,
        missing_children,
        unverified_dependencies,
        cause: Some(cause),
        next_step: Some(next_step.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use spawn_core::coord::{BaselineAttestationStatement, Sha256, Text};
    use spawn_core::feature_coverage::{FeatureCheck, FeatureVerificationSpec};
    use spawn_core::id::CommitId;

    use super::*;

    fn spec(id: &str, files: &[&str], tags: &[&str], check: Option<FeatureCheck>) -> Spec {
        Spec {
            id: id.to_string(),
            title: id.to_string(),
            summary: None,
            parent: None,
            kind: "capability".to_string(),
            tags: tags.iter().map(|s| (*s).to_string()).collect(),
            files: files.iter().map(|s| (*s).to_string()).collect(),
            relations: Vec::new(),
            objectives: Vec::new(),
            sources: Vec::new(),
            verification: check.map(|check| FeatureVerificationSpec {
                check,
                invariants: Vec::new(),
            }),
            derives_from: Vec::new(),
            chain_tier: None,
            effect_probe: None,
        }
    }

    fn stmt(commit: &str, issued_at_ms: Option<i64>) -> BaselineAttestationStatement {
        BaselineAttestationStatement {
            commit: CommitId::new(commit).unwrap(),
            registry_digest: Sha256::of(b"reg"),
            verifier_digest: Sha256::of(b"ver"),
            signer: Text::new("orb-gate").unwrap(),
            issued_at_ms,
            results: Vec::new(),
        }
    }

    fn anchor(event: i64, head: &str, reason: &str) -> LiveAnchor {
        LiveAnchor {
            event,
            head: head.into(),
            at_ms: Some(15_000),
            reason: Some(reason.into()),
        }
    }

    #[test]
    fn ttl_enforces_fresh_expired_missing_future_hotfix_and_bounded_rollback_grace() {
        let head = "a1".repeat(20);
        let policy = BaselineTtlPolicy {
            ttl: 10_000,
            rollback_grace: 3_000,
            max_future_skew: 500,
        };
        let (forward, hotfix, rollback) = (
            anchor(1, &head, "self-upgrade v2"),
            anchor(2, &head, "hotfix urgent-patch"),
            anchor(3, &head, "rollback v2 -> v1"),
        );
        let eval = |issued, anc, now| {
            evaluate_baseline_ttl(&stmt(&head, issued), None, Some(anc), now, policy)
        };
        assert_eq!(
            eval(Some(10_000), &forward, 20_000),
            BaselineTtlOutcome::Valid {
                ttl_state: BaselineTtlState::Fresh,
                expires_at_ms: 20_000,
            }
        );
        for anc in [&forward, &hotfix] {
            assert!(matches!(
                eval(Some(10_000), anc, 20_001),
                BaselineTtlOutcome::Stale(StaleBaseline {
                    ttl_state: BaselineTtlState::Expired,
                    ..
                })
            ));
        }
        assert_eq!(
            eval(Some(10_000), &rollback, 17_500),
            BaselineTtlOutcome::Valid {
                ttl_state: BaselineTtlState::Fresh,
                expires_at_ms: 20_000,
            }
        );
        assert_eq!(
            eval(Some(1_000), &rollback, 17_500),
            BaselineTtlOutcome::Valid {
                ttl_state: BaselineTtlState::RollbackGrace {
                    grace_until_ms: 18_000
                },
                expires_at_ms: 11_000,
            }
        );
        assert!(matches!(
            eval(Some(1_000), &rollback, 18_001),
            BaselineTtlOutcome::Stale(StaleBaseline {
                ttl_state: BaselineTtlState::Expired,
                ..
            })
        ));
        assert!(matches!(
            eval(None, &rollback, 16_000),
            BaselineTtlOutcome::Stale(StaleBaseline {
                ttl_state: BaselineTtlState::MissingTimestamp,
                ..
            })
        ));
        assert!(matches!(
            eval(Some(20_501), &forward, 20_000),
            BaselineTtlOutcome::Rejected(_)
        ));
    }

    #[test]
    fn cairn_baseline_ttl_fence_verdicts_skew_and_non_positive_rejection() {
        use super::super::baseline_ttl_fence_verified::{
            SpawnBaselineTtlFenceBaselineTtlState as KernelState,
            spawn_baseline_ttl_fence_verdict_is_live_eligible as kernel_is_live_eligible,
        };

        assert_eq!(MAX_FUTURE_CLOCK_SKEW_MS, 300_000);
        assert_eq!(
            MAX_FUTURE_CLOCK_SKEW_MS,
            spawn_baseline_ttl_fence_max_future_clock_skew_ms()
        );
        for (input, want) in [
            (-10, 0),
            (0, 0),
            (500, 500),
            (300_000, 300_000),
            (300_001, 300_000),
            (i64::MAX, 300_000),
        ] {
            assert_eq!(kernel_clamp_future_skew_ms(input), want);
        }

        for i in 0..4 {
            assert_eq!(KernelState::from_i32(i).unwrap().as_i32(), i);
        }
        assert!(KernelState::from_i32(4).is_none());
        for i in 0..6 {
            let v = KernelTtlVerdict::from_i32(i).unwrap();
            assert_eq!(v.as_i32(), i);
            assert_eq!(
                kernel_is_live_eligible(v),
                matches!(v, KernelTtlVerdict::Fresh | KernelTtlVerdict::RollbackGrace)
            );
        }
        assert!(KernelTtlVerdict::from_i32(6).is_none());

        for bad in [
            KernelTtlVerdict::MissingTimestamp,
            KernelTtlVerdict::RejectFutureSkew,
            KernelTtlVerdict::RejectNonPositiveTimestamp,
        ] {
            assert_eq!(kernel_apply_rollback_grace(bad, true), bad);
            assert!(!kernel_is_live_eligible(bad));
        }
        assert_eq!(
            kernel_apply_rollback_grace(KernelTtlVerdict::Fresh, true),
            KernelTtlVerdict::Fresh
        );
        assert_eq!(
            kernel_apply_rollback_grace(KernelTtlVerdict::Expired, true),
            KernelTtlVerdict::RollbackGrace
        );
        assert_eq!(
            kernel_apply_rollback_grace(KernelTtlVerdict::Expired, false),
            KernelTtlVerdict::Expired
        );

        let head = "d4".repeat(20);
        let rollback = anchor(1, &head, "rollback v2 -> v1");
        let policy = BaselineTtlPolicy {
            ttl: 600_000,
            rollback_grace: 100_000,
            max_future_skew: i64::MAX,
        };
        let eval = |issued, now, pol, anc| {
            evaluate_baseline_ttl(&stmt(&head, issued), None, anc, now, pol)
        };
        let now = 1_000_000;
        assert_eq!(
            eval(Some(now + 300_000), now, policy, Some(&rollback)),
            BaselineTtlOutcome::Valid {
                ttl_state: BaselineTtlState::Fresh,
                expires_at_ms: now + 900_000,
            }
        );
        assert!(matches!(
            eval(Some(now + 300_001), now, policy, Some(&rollback)),
            BaselineTtlOutcome::Rejected(msg) if msg.contains("future-dated")
        ));
        for bad_issued in [0, -1, i64::MIN] {
            assert!(matches!(
                eval(Some(bad_issued), now, policy, Some(&rollback)),
                BaselineTtlOutcome::Rejected(msg) if msg.contains("non-positive")
            ));
        }
        for bad_now in [0, -1, i64::MIN] {
            assert!(matches!(
                eval(Some(now), bad_now, policy, Some(&rollback)),
                BaselineTtlOutcome::Rejected(msg) if msg.contains("non-positive")
            ));
        }
        let zero_ttl = BaselineTtlPolicy {
            ttl: 0,
            rollback_grace: 0,
            max_future_skew: MAX_FUTURE_CLOCK_SKEW_MS,
        };
        assert!(matches!(
            eval(Some(now), now, zero_ttl, None),
            BaselineTtlOutcome::Stale(StaleBaseline {
                ttl_state: BaselineTtlState::Expired,
                ..
            })
        ));
    }

    #[test]
    fn cairn_baseline_ttl_fence_rollback_grace_and_overflow_safety() {
        use super::super::baseline_ttl_fence_verified::spawn_baseline_ttl_fence_saturating_sub_ms as kernel_saturating_sub_ms;

        let head = "d4".repeat(20);
        let rollback = anchor(1, &head, "rollback v2 -> v1");
        let mut wrong_head = rollback.clone();
        wrong_head.head = "e5".repeat(20);
        let mut zero_deploy = rollback.clone();
        zero_deploy.at_ms = Some(0);
        let mut none_deploy = rollback.clone();
        none_deploy.at_ms = None;
        let grace_pol = BaselineTtlPolicy {
            ttl: 1_000,
            rollback_grace: 5_000,
            max_future_skew: 500,
        };
        let eval = |issued, now, pol, anc| {
            evaluate_baseline_ttl(&stmt(&head, issued), None, anc, now, pol)
        };
        for boundary in [14_500, 20_000] {
            assert_eq!(
                eval(Some(1_000), boundary, grace_pol, Some(&rollback)),
                BaselineTtlOutcome::Valid {
                    ttl_state: BaselineTtlState::RollbackGrace {
                        grace_until_ms: 20_000,
                    },
                    expires_at_ms: 2_000,
                }
            );
        }
        for (t, anc) in [
            (14_499, Some(&rollback)),
            (20_001, Some(&rollback)),
            (15_000, Some(&wrong_head)),
            (15_000, Some(&zero_deploy)),
            (15_000, Some(&none_deploy)),
            (15_000, None),
        ] {
            assert!(matches!(
                eval(Some(1_000), t, grace_pol, anc),
                BaselineTtlOutcome::Stale(StaleBaseline {
                    ttl_state: BaselineTtlState::Expired,
                    ..
                })
            ));
        }

        assert_eq!(kernel_saturating_add_ms(i64::MAX, 1), i64::MAX);
        assert_eq!(kernel_saturating_add_ms(i64::MAX - 10, 100), i64::MAX);
        assert_eq!(kernel_saturating_add_ms(i64::MIN, -1), i64::MIN);
        assert_eq!(kernel_saturating_add_ms(-5, i64::MIN), i64::MIN);
        assert_eq!(kernel_saturating_add_ms(0, i64::MIN), i64::MIN);
        assert_eq!(kernel_saturating_add_ms(1, i64::MIN), i64::MIN + 1);
        assert_eq!(kernel_saturating_sub_ms(i64::MIN, 1), i64::MIN);
        assert_eq!(kernel_saturating_sub_ms(i64::MAX, -1), i64::MAX);
        assert_eq!(kernel_saturating_sub_ms(0, i64::MIN), i64::MAX);
        assert_eq!(kernel_compute_expires_at_ms(i64::MAX - 5, 1_000), i64::MAX);
        assert_eq!(
            kernel_compute_rollback_grace_until_ms(i64::MAX - 5, 1_000),
            i64::MAX
        );
        let max_pol = BaselineTtlPolicy {
            ttl: 600_000,
            rollback_grace: 100_000,
            max_future_skew: i64::MAX,
        };
        assert_eq!(
            eval(Some(i64::MAX - 5), i64::MAX, max_pol, None),
            BaselineTtlOutcome::Valid {
                ttl_state: BaselineTtlState::Fresh,
                expires_at_ms: i64::MAX,
            }
        );
    }

    #[test]
    fn runtime_attribution_maps_route_file_scenario_enforces_expiry_and_keeps_unobserved_unknown() {
        let (head, old) = ("b2".repeat(20), "c3".repeat(20));
        let feat_route = spec(
            "cap-feature-map-status",
            &["crates/spawn-cli/src/serve/feature_map/answer.rs"],
            &[],
            None,
        );
        let feat_scen = spec(
            "cap-web-shell",
            &[],
            &[],
            Some(FeatureCheck::Scenario {
                name: "check-web".into(),
            }),
        );
        let feat_file = spec(
            "cap-custom",
            &["crates/a/lib.rs"],
            &["route:/custom/ping"],
            None,
        );
        let feat_unobs = spec("cap-unobserved", &["crates/z/lib.rs"], &[], None);
        let healthy = |target, commit: &str, source: &str, detail: Option<&str>, expires_at_ms| {
            RuntimeProbeObservation {
                target,
                commit: commit.into(),
                status: RuntimeProbeStatus::Healthy,
                source: source.into(),
                detail: detail.map(str::to_string),
                observed_at_ms: 100_000,
                expires_at_ms,
            }
        };
        let ctx = SingleTruthContext {
            runtime_probe_max_ttl_ms: 60_000,
            runtime_probes: vec![
                healthy(
                    RuntimeProbeTarget::Route {
                        route: "/api/features?mission=4".into(),
                    },
                    &head,
                    "http_probe",
                    Some("200 OK"),
                    150_000,
                ),
                healthy(
                    RuntimeProbeTarget::File {
                        path: "crates/a/lib.rs".into(),
                    },
                    &head,
                    "canary",
                    None,
                    110_000,
                ),
                healthy(
                    RuntimeProbeTarget::File {
                        path: "crates/z/lib.rs".into(),
                    },
                    &old,
                    "canary",
                    None,
                    150_000,
                ),
            ],
            source_reds: vec![SourceRedEpisode {
                scenario: "check-web.sh".into(),
                main: head.clone(),
                red_ms: Some(120_000),
                probed_ms: Some(125_000),
                failures: vec!["web::smoke".into()],
            }],
            ..SingleTruthContext::default()
        };
        let v_route = evaluate_feature_runtime(&feat_route, &ctx, Some(&head), 120_000);
        assert!(
            matches!(v_route, FeatureRuntimeVerdict::Healthy { .. }),
            "{v_route:?}"
        );
        let v_scen = evaluate_feature_runtime(&feat_scen, &ctx, Some(&head), 120_000);
        assert!(
            matches!(v_scen, FeatureRuntimeVerdict::Red { .. }),
            "{v_scen:?}"
        );
        let v_file = evaluate_feature_runtime(&feat_file, &ctx, Some(&head), 120_000);
        assert!(
            matches!(v_file, FeatureRuntimeVerdict::Unknown { expired: Some(_) }),
            "{v_file:?}"
        );
        assert_eq!(
            (&v_file.to_json()["state"], &v_file.to_json()["stale"]),
            (&json!("unknown"), &json!(true))
        );
        let v_unobs = evaluate_feature_runtime(&feat_unobs, &ctx, Some(&head), 120_000);
        assert_eq!(v_unobs, FeatureRuntimeVerdict::Unknown { expired: None });
        assert_eq!(
            v_unobs.to_json(),
            json!({"state": "unknown", "source": "none"})
        );
    }

    #[test]
    fn cached_opt_deduplicates_hits_and_normalizes_mission_group_key() {
        assert_eq!(group_key(&[9, 2, 9, 4, 2]), vec![2, 4, 9]);
        let cell = RefCell::new(HashMap::new());
        let mut loads = 0usize;
        let a = cached_opt(Some(&cell), (7i64, "abc".to_string()), |_| {
            loads += 1;
            Ok(vec![json!({"ok": true})])
        })
        .unwrap();
        let b = cached_opt(Some(&cell), (7i64, "abc".to_string()), |_| {
            loads += 1;
            Ok(vec![json!({"ok": false})])
        })
        .unwrap();
        assert_eq!(
            (loads, a, b),
            (1, vec![json!({"ok": true})], vec![json!({"ok": true})])
        );
        let c = cached_opt(None, (7i64, "abc".to_string()), |_| {
            loads += 1;
            Ok(vec![json!({"fresh": true})])
        })
        .unwrap();
        assert_eq!((loads, c), (2, vec![json!({"fresh": true})]));
    }
}
