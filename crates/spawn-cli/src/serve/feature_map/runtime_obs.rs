//! Signature time TTL policy, bounded rollback grace handling, attributable
//! per-feature online runtime observation, and separated release-evidence
//! payload assembly for `GET /api/features` (issue #754).
//!
//! Trust invariants:
//! - FeatureMap never self-signs, never mints timestamps, and never relaxes
//!   cryptographic trust.
//! - A hotfix deploy is never exempt from signature TTL.
//! - A rollback deploy grants only a bounded grace window for a cryptographically
//!   valid baseline already signed for the exact rolled-back commit with a
//!   verifier-authored `issued_at_ms`.
//! - Absence or expiry of online runtime observations always yields `unknown`,
//!   never a synthetic health score or feature failure; healthy runtime probes
//!   never promote `unproven` to `verified` or `live`.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use spawn_core::coord::BaselineAttestationStatement;
use spawn_core::feature_coverage::FeatureCheck;

use super::chain_proof::{
    EvidenceGap, FeatureTruth, LiveAnchor, OwnProof, SingleTruthContext, SingleTruthSummary,
    VerifiedBaseline, VerifyClock, short_commit,
};
use super::model::Spec;

/// Maximum tolerated verifier/probe clock skew ahead of the reader's clock (5 min).
pub(super) const MAX_FUTURE_CLOCK_SKEW_MS: i64 = 5 * 60 * 1_000;

/// Configured signature time-TTL and rollback-grace policy (all durations in milliseconds).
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
            max_future_skew: MAX_FUTURE_CLOCK_SKEW_MS,
        }
    }
}

impl BaselineTtlPolicy {
    pub(super) fn from_env() -> Self {
        Self {
            ttl: crate::config::feature_baseline_ttl_ms(),
            rollback_grace: crate::config::feature_rollback_grace_ms(),
            max_future_skew: MAX_FUTURE_CLOCK_SKEW_MS,
        }
    }
}

/// Closed TTL state for a verified (or stale) baseline attestation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BaselineTtlState {
    Fresh,
    RollbackGrace { grace_until_ms: i64 },
    Expired,
    MissingTimestamp,
}

impl BaselineTtlState {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::RollbackGrace { .. } => "rollback_grace",
            Self::Expired => "expired",
            Self::MissingTimestamp => "missing_timestamp",
        }
    }

    pub(super) fn rollback_grace_until_ms(self) -> Option<i64> {
        match self {
            Self::RollbackGrace { grace_until_ms } => Some(grace_until_ms),
            _ => None,
        }
    }
}

/// A cryptographically valid baseline that cannot prove freshness under the TTL rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StaleBaseline {
    pub(super) commit: String,
    pub(super) issued_at_ms: Option<i64>,
    pub(super) expires_at_ms: Option<i64>,
    pub(super) at_ms: Option<i64>,
    pub(super) ttl_state: BaselineTtlState,
    pub(super) reason: String,
}

/// Outcome of evaluating a cryptographically valid baseline against `BaselineTtlPolicy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BaselineTtlOutcome {
    Valid {
        ttl_state: BaselineTtlState,
        expires_at_ms: i64,
    },
    Stale(StaleBaseline),
    Rejected(String),
}

/// Whether `anchor` is an explicit rollback deploy (`deploy/self-upgrade.sh` and
/// `deploy/upgrade-watchdog.sh` record `reason: "rollback <from> -> <prev>"`).
/// Hotfix deploys (`"hotfix ..."`) and forward upgrades are never treated as rollbacks.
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

/// Evaluate a cryptographically verified baseline statement's freshness at `now_ms`.
/// `rollback_anchor` is supplied only when evaluating the live deploy target (never
/// for older chain re-anchors or non-deploy fallback baselines).
pub(super) fn evaluate_baseline_ttl(
    statement: &BaselineAttestationStatement,
    at_ms: Option<i64>,
    rollback_anchor: Option<&LiveAnchor>,
    now_ms: i64,
    policy: BaselineTtlPolicy,
) -> BaselineTtlOutcome {
    let commit = statement.commit.as_str();
    let short = short_commit(commit);
    let Some(issued_at_ms) = statement.issued_at_ms else {
        return BaselineTtlOutcome::Stale(StaleBaseline {
            commit: commit.to_string(),
            issued_at_ms: None,
            expires_at_ms: None,
            at_ms,
            ttl_state: BaselineTtlState::MissingTimestamp,
            reason: format!(
                "signed baseline at {short} has no verifier-authored issued_at_ms timestamp"
            ),
        });
    };
    if issued_at_ms > now_ms.saturating_add(policy.max_future_skew) {
        return BaselineTtlOutcome::Rejected(format!(
            "signed baseline at {short} has a future-dated issued_at_ms timestamp"
        ));
    }
    let expires_at_ms = issued_at_ms.saturating_add(policy.ttl);
    if now_ms <= expires_at_ms {
        return BaselineTtlOutcome::Valid {
            ttl_state: BaselineTtlState::Fresh,
            expires_at_ms,
        };
    }
    if policy.rollback_grace > 0
        && is_rollback_deploy(rollback_anchor)
        && let Some(anchor) = rollback_anchor
        && anchor.head == commit
        && let Some(deploy_at_ms) = anchor.at_ms
    {
        let grace_until_ms = deploy_at_ms.saturating_add(policy.rollback_grace);
        if now_ms >= deploy_at_ms.saturating_sub(policy.max_future_skew) && now_ms <= grace_until_ms
        {
            return BaselineTtlOutcome::Valid {
                ttl_state: BaselineTtlState::RollbackGrace { grace_until_ms },
                expires_at_ms,
            };
        }
    }
    BaselineTtlOutcome::Stale(StaleBaseline {
        commit: commit.to_string(),
        issued_at_ms: Some(issued_at_ms),
        expires_at_ms: Some(expires_at_ms),
        at_ms,
        ttl_state: BaselineTtlState::Expired,
        reason: format!("signed baseline at {short} expired past its verification TTL"),
    })
}

/// Result of attempting to load a trusted, TTL-valid baseline for a mission target.
#[derive(Default)]
pub(super) struct LoadedBaseline {
    pub(super) valid: Option<VerifiedBaseline>,
    pub(super) stale: Option<StaleBaseline>,
    pub(super) rejected: Option<String>,
}

/// The trusted baseline in force: one at the target when present, else the
/// mission's own carried-forward one. A stale or rejected row is reported only
/// when no valid baseline verified, so an older row can never shadow a good one.
pub(super) fn load_mission_baseline(
    store: &spawn_postgres::PostgresStore,
    missions: &[i64],
    target: Option<&str>,
    fallback: Option<&str>,
    trust: Option<&spawn_core::coord::TrustPolicy>,
    rollback_anchor: Option<&LiveAnchor>,
    clock: VerifyClock,
) -> LoadedBaseline {
    let primary = load_verified_baseline(
        store,
        missions,
        target,
        trust,
        rollback_anchor,
        clock.now_ms,
        clock.ttl_policy,
    );
    if primary.valid.is_some() {
        return LoadedBaseline {
            valid: primary.valid,
            stale: None,
            rejected: None,
        };
    }
    if fallback == target {
        return primary;
    }
    let secondary = load_verified_baseline(
        store,
        missions,
        fallback,
        trust,
        None,
        clock.now_ms,
        clock.ttl_policy,
    );
    if secondary.valid.is_some() {
        LoadedBaseline {
            valid: secondary.valid,
            stale: None,
            rejected: None,
        }
    } else {
        LoadedBaseline {
            valid: None,
            stale: primary.stale.or(secondary.stale),
            rejected: primary.rejected.or(secondary.rejected),
        }
    }
}

/// The first of `missions`' baselines at `target` that names it, verifies as a
/// trusted gate attestation, and satisfies the configured signature TTL policy.
/// A refused or expired statement is never promoted; its diagnosis is retained
/// strictly for `EvidenceGap` reporting.
pub(super) fn load_verified_baseline(
    store: &spawn_postgres::PostgresStore,
    missions: &[i64],
    target: Option<&str>,
    trust: Option<&spawn_core::coord::TrustPolicy>,
    rollback_anchor: Option<&LiveAnchor>,
    now_ms: i64,
    policy: BaselineTtlPolicy,
) -> LoadedBaseline {
    let (Some(target), Some(trust)) = (target, trust) else {
        return LoadedBaseline::default();
    };
    let at = short_commit(target);
    let mut stale: Option<StaleBaseline> = None;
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
        let at_ms = row.get("at_ms").and_then(Value::as_i64);
        match evaluate_baseline_ttl(&statement, at_ms, rollback_anchor, now_ms, policy) {
            BaselineTtlOutcome::Valid {
                ttl_state,
                expires_at_ms,
            } => {
                let digest = spawn_core::coord::Sha256::of(text.as_bytes());
                return LoadedBaseline {
                    valid: Some(VerifiedBaseline {
                        statement,
                        digest,
                        at_ms,
                        ttl_state,
                        expires_at_ms,
                    }),
                    stale: None,
                    rejected: None,
                };
            }
            BaselineTtlOutcome::Stale(expired) => {
                stale.get_or_insert(expired);
            }
            BaselineTtlOutcome::Rejected(reason) => {
                rejected.get_or_insert(reason);
            }
        }
    }
    LoadedBaseline {
        valid: None,
        stale,
        rejected,
    }
}

/// Closed target kind for an attributable online runtime probe.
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

/// Closed status for a stored online runtime probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RuntimeProbeStatus {
    Healthy,
    Red,
}

/// One parsed online runtime probe row from `mission_feature_runtime_probes`.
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

/// One open `mission_source_reds` episode for scenario-level runtime attribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SourceRedEpisode {
    pub(super) scenario: String,
    pub(super) main: String,
    pub(super) red_ms: Option<i64>,
    pub(super) probed_ms: Option<i64>,
    pub(super) failures: Vec<String>,
}

/// Parse stored `mission_feature_runtime_probes` JSON rows, failing closed on malformed rows.
pub(super) fn parse_runtime_probes(raw: &Value) -> Vec<RuntimeProbeObservation> {
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(kind) = item.get("target_kind").and_then(Value::as_str) else {
            continue;
        };
        let Some(target_str) = item
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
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
        let Some(commit) = item
            .get("commit")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let status = match item.get("status").and_then(Value::as_str) {
            Some("healthy") => RuntimeProbeStatus::Healthy,
            Some("red") => RuntimeProbeStatus::Red,
            _ => continue,
        };
        let Some(source) = item
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(observed_at_ms) = item.get("observed_at_ms").and_then(Value::as_i64) else {
            continue;
        };
        let Some(expires_at_ms) = item.get("expires_at_ms").and_then(Value::as_i64) else {
            continue;
        };
        if observed_at_ms <= 0 || expires_at_ms <= observed_at_ms {
            continue;
        }
        let detail = item
            .get("detail")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(RuntimeProbeObservation {
            target,
            commit: commit.to_string(),
            status,
            source: source.to_string(),
            detail,
            observed_at_ms,
            expires_at_ms,
        });
    }
    out
}

/// Parse open `mission_source_reds` JSON rows for one mission source.
pub(super) fn parse_source_reds(raw: &Value, source_filter: Option<&str>) -> Vec<SourceRedEpisode> {
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        if let Some(wanted) = source_filter
            && item.get("source").and_then(Value::as_str) != Some(wanted)
        {
            continue;
        }
        let Some(scenario) = item
            .get("scenario")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(main) = item
            .get("main")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let mut failures = Vec::new();
        if let Some(arr) = item.get("failures").and_then(Value::as_array) {
            for entry in arr {
                let name = entry
                    .as_str()
                    .or_else(|| entry.get("test").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(name) = name
                    && !failures.iter().any(|seen| seen == name)
                {
                    failures.push(name.to_string());
                    if failures.len() >= 5 {
                        break;
                    }
                }
            }
        }
        out.push(SourceRedEpisode {
            scenario: scenario.to_string(),
            main: main.to_string(),
            red_ms: item.get("red_ms").and_then(Value::as_i64),
            probed_ms: item.get("probed_ms").and_then(Value::as_i64),
            failures,
        });
    }
    out
}

/// Normalize a scenario name (`rsi/scenarios/check-web.sh` -> `check-web`).
pub(super) fn canonical_scenario_key(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches("./");
    let stripped = trimmed.strip_prefix("rsi/scenarios/").unwrap_or(trimmed);
    stripped.strip_suffix(".sh").unwrap_or(stripped).to_string()
}

/// Normalize an HTTP route path (strip query/fragment and trailing slash).
pub(super) fn canonical_route(raw: &str) -> String {
    let no_query = raw.trim().split(['?', '#']).next().unwrap_or_default();
    let trimmed = no_query.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Owning handler files for Spawn's canonical HTTP routes so route probes
/// attribute deterministically through existing registry `files`.
fn route_owning_files(route: &str) -> &'static [&'static str] {
    const TABLE: &[(&str, &[&str])] = &[
        (
            "/api/features",
            &["crates/spawn-cli/src/serve/feature_map/answer.rs"],
        ),
        ("/api/home", &["crates/spawn-cli/src/serve/home.rs"]),
        (
            "/api/approvals",
            &["crates/spawn-cli/src/serve/approvals.rs"],
        ),
        ("/api/stream", &["crates/spawn-cli/src/serve/stream.rs"]),
        ("/api/sessions", &["crates/spawn-cli/src/serve/attach.rs"]),
        (
            "/api/attention",
            &["crates/spawn-cli/src/serve/attention.rs"],
        ),
        ("/api/alerts", &["crates/spawn-cli/src/alerts/cli.rs"]),
        ("/api/scorecard", &["crates/spawn-cli/src/scorecard.rs"]),
        ("/api/cost", &["crates/spawn-cli/src/scorecard.rs"]),
        ("/api/interventions", &["crates/spawn-cli/src/scorecard.rs"]),
        (
            "/api/core-lines",
            &["crates/spawn-cli/src/serve/core_lines.rs"],
        ),
        (
            "/api/capabilities",
            &["crates/spawn-cli/src/serve/capabilities.rs"],
        ),
        ("/api/hardware", &["crates/spawn-cli/src/serve/hardware.rs"]),
        ("/api/prov", &["crates/spawn-cli/src/serve/prov.rs"]),
        ("/api/fleet", &["crates/spawn-cli/src/serve/workers.rs"]),
        ("/api/nodes", &["crates/spawn-cli/src/serve/workers.rs"]),
    ];
    for &(prefix, files) in TABLE {
        if route == prefix
            || route
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
        {
            return files;
        }
    }
    &[]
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
            let tag_match = spec.tags.iter().any(|tag| {
                tag.strip_prefix("route:").is_some_and(|declared| {
                    let declared = canonical_route(declared);
                    canon == declared
                        || canon
                            .strip_prefix(&declared)
                            .is_some_and(|rest| rest.starts_with('/'))
                })
            });
            if tag_match {
                return true;
            }
            let owners = route_owning_files(&canon);
            !owners.is_empty()
                && spec.files.iter().any(|f| {
                    let norm = f.trim().trim_start_matches("./");
                    owners.contains(&norm)
                })
        }
    }
}

/// Closed per-feature runtime observation verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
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
        detail: Option<String>,
    },
    Red {
        source: String,
        target_kind: String,
        target: String,
        scenario: Option<String>,
        commit: String,
        at_ms: Option<i64>,
        probed_ms: Option<i64>,
        expires_at_ms: Option<i64>,
        detail: Option<String>,
        failures: Vec<String>,
    },
}

/// Last probe for the current commit that has now expired (still renders `state = "unknown"`).
#[derive(Debug, Clone, PartialEq, Eq)]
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
            } => json!({
                "state": "unknown",
                "source": "expired",
                "stale": true,
                "target_kind": stale.target_kind,
                "target": stale.target,
                "commit": stale.commit,
                "at_ms": stale.at_ms,
                "expires_at_ms": stale.expires_at_ms,
            }),
            Self::Healthy {
                source,
                target_kind,
                target,
                commit,
                at_ms,
                expires_at_ms,
                detail,
            } => {
                let mut obj = json!({
                    "state": "healthy",
                    "source": source,
                    "target_kind": target_kind,
                    "target": target,
                    "commit": commit,
                    "at_ms": at_ms,
                    "expires_at_ms": expires_at_ms,
                });
                if let Some(detail) = detail {
                    obj["detail"] = json!(detail);
                }
                obj
            }
            Self::Red {
                source,
                target_kind,
                target,
                scenario,
                commit,
                at_ms,
                probed_ms,
                expires_at_ms,
                detail,
                failures,
            } => {
                let mut obj = json!({
                    "state": "red",
                    "source": source,
                    "target_kind": target_kind,
                    "target": target,
                    "commit": commit,
                    "at_ms": at_ms,
                });
                if let Some(scenario) = scenario {
                    obj["scenario"] = json!(scenario);
                }
                if let Some(probed_ms) = probed_ms {
                    obj["probed_ms"] = json!(probed_ms);
                }
                if let Some(expires_at_ms) = expires_at_ms {
                    obj["expires_at_ms"] = json!(expires_at_ms);
                }
                if let Some(detail) = detail {
                    obj["detail"] = json!(detail);
                }
                if !failures.is_empty() {
                    obj["failures"] = json!(failures);
                }
                obj
            }
        }
    }
}

fn match_source_red_for_spec(
    spec: &Spec,
    reds: &[SourceRedEpisode],
    target_commit: &str,
) -> (Option<FeatureRuntimeVerdict>, i64) {
    let mut best: Option<FeatureRuntimeVerdict> = None;
    let mut best_ts: i64 = i64::MIN;
    for red in reds {
        if red.main != target_commit {
            continue;
        }
        let key = canonical_scenario_key(&red.scenario);
        if !spec_matches_scenario(spec, &key) {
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

/// Evaluate attributable online runtime evidence for one leaf feature `spec`.
/// Missing or expired observations always stay `Unknown`; active `Red` always
/// overrides active `Healthy`.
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
    let mut best_healthy: Option<FeatureRuntimeVerdict> = None;
    let mut best_healthy_ts: i64 = i64::MIN;
    let mut best_expired: Option<ExpiredRuntimeObservation> = None;

    let max_ttl = ctx.runtime_probe_max_ttl_ms;
    for probe in &ctx.runtime_probes {
        if probe.commit != target_commit {
            continue;
        }
        if probe.observed_at_ms <= 0
            || probe.observed_at_ms > now_ms.saturating_add(MAX_FUTURE_CLOCK_SKEW_MS)
            || probe.expires_at_ms <= probe.observed_at_ms
        {
            continue;
        }
        if !spec_matches_target(spec, &probe.target) {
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
            RuntimeProbeStatus::Red => {
                if best_red.is_none() || probe.observed_at_ms > best_red_ts {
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
            }
            RuntimeProbeStatus::Healthy => {
                if best_healthy.is_none() || probe.observed_at_ms > best_healthy_ts {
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
            }
        }
    }

    best_red
        .or(best_healthy)
        .unwrap_or(FeatureRuntimeVerdict::Unknown {
            expired: best_expired,
        })
}

/// Compute per-feature runtime verdicts for every spec in a mission.
/// Domain nodes stay `unknown` unless directly observed or all child features
/// are observed (any `red` child -> `red`; all children `healthy` -> `healthy`;
/// partial coverage stays strictly `unknown`).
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
        let Some(children) = children_by_parent.get(&spec.id) else {
            continue;
        };
        if children.is_empty() {
            continue;
        }
        if let Some(red) = children
            .iter()
            .filter_map(|kid| verdicts.get(kid))
            .find(|v| matches!(v, FeatureRuntimeVerdict::Red { .. }))
            .cloned()
        {
            verdicts.insert(spec.id.clone(), red);
        } else if children.iter().all(|kid| {
            matches!(
                verdicts.get(kid),
                Some(FeatureRuntimeVerdict::Healthy { .. })
            )
        }) && let Some(healthy) = children
            .iter()
            .filter_map(|kid| verdicts.get(kid))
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

/// Aggregated mission-level runtime counts across non-domain features.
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
                if summary.sample_red.is_none() {
                    summary.sample_red = Some(v.clone());
                }
            }
            Some(v @ FeatureRuntimeVerdict::Healthy { .. }) => {
                summary.healthy += 1;
                if summary.sample_healthy.is_none() {
                    summary.sample_healthy = Some(v.clone());
                }
            }
            _ => {
                summary.unknown += 1;
            }
        }
    }
    summary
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

fn baseline_evidence_json(ctx: &SingleTruthContext, mission_baseline: Option<&str>) -> Value {
    if let Some(baseline) = ctx.baseline.as_ref() {
        let mut obj = json!({
            "commit": baseline.statement.commit.as_str(),
            "signed": true,
            "issued_at_ms": baseline.statement.issued_at_ms,
            "expires_at_ms": baseline.expires_at_ms,
            "at_ms": baseline.at_ms,
            "ttl_state": baseline.ttl_state.as_str(),
            "rejected": Value::Null,
        });
        if let Some(until) = baseline.ttl_state.rollback_grace_until_ms() {
            obj["rollback_grace_until_ms"] = json!(until);
        }
        return obj;
    }
    if let Some(stale) = ctx.baseline_stale.as_ref() {
        return json!({
            "commit": stale.commit,
            "signed": true,
            "issued_at_ms": stale.issued_at_ms,
            "expires_at_ms": stale.expires_at_ms,
            "at_ms": stale.at_ms,
            "ttl_state": stale.ttl_state.as_str(),
            "stale_reason": stale.reason,
            "rejected": Value::Null,
        });
    }
    mission_baseline.map_or(Value::Null, |commit| {
        json!({
            "commit": commit,
            "signed": false,
            "at_ms": Value::Null,
            "rejected": ctx.baseline_rejected,
        })
    })
}

/// One feature's release evidence, kept apart by kind: the deploy version,
/// the task-line baseline (with signed TTL metadata), the verification verdict
/// with its source, and the per-feature runtime observation.
pub(super) fn feature_release_evidence(
    ctx: &SingleTruthContext,
    anchor: Option<&LiveAnchor>,
    own: Option<&OwnProof>,
    truth: &FeatureTruth,
    runtime: &FeatureRuntimeVerdict,
) -> Value {
    let deploy = anchor.map_or(
        Value::Null,
        |anchor| json!({"event": anchor.event, "head": anchor.head, "at_ms": anchor.at_ms}),
    );
    let baseline = baseline_evidence_json(ctx, ctx.mission_baseline.as_deref());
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
        "runtime": runtime.to_json(),
    })
}

/// A mission's release evidence, the four kinds kept apart: deploy version,
/// task-line baseline (with TTL metadata), verification counts and root proof,
/// and runtime observation. Mission runtime stays `unknown` when features lack
/// full healthy coverage and no failure is observed; never invents a score.
pub(super) fn mission_release_evidence(
    mission: &Value,
    live_anchor: Option<&Value>,
    ctx: &SingleTruthContext,
    summary: &SingleTruthSummary,
    blocker: Option<&Value>,
) -> Value {
    let anchor = super::chain_proof::parse_live_anchor(live_anchor);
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
    let baseline = baseline_evidence_json(ctx, mission_baseline);
    let rt = &summary.runtime;
    let observed = rt.healthy + rt.red;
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
            "observed_features": observed,
            "healthy_features": rt.healthy,
            "red_features": rt.red,
            "unobserved_features": rt.unknown,
        }),
        _ if rt.red > 0 => {
            let mut obj = rt.sample_red.as_ref().map_or_else(
                || json!({"state": "red", "source": "runtime_probe"}),
                FeatureRuntimeVerdict::to_json,
            );
            obj["observed_features"] = json!(observed);
            obj["healthy_features"] = json!(rt.healthy);
            obj["red_features"] = json!(rt.red);
            obj["unobserved_features"] = json!(rt.unknown);
            obj
        }
        _ if rt.healthy > 0 && rt.unknown == 0 => {
            let mut obj = rt.sample_healthy.as_ref().map_or_else(
                || json!({"state": "healthy", "source": "runtime_probe"}),
                FeatureRuntimeVerdict::to_json,
            );
            obj["observed_features"] = json!(observed);
            obj["healthy_features"] = json!(rt.healthy);
            obj["red_features"] = json!(0);
            obj["unobserved_features"] = json!(0);
            obj
        }
        _ if observed > 0 => json!({
            "state": "unknown",
            "source": "partial_probes",
            "observed_features": observed,
            "healthy_features": rt.healthy,
            "red_features": rt.red,
            "unobserved_features": rt.unknown,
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

    #[test]
    fn ttl_enforces_fresh_expired_missing_future_hotfix_and_bounded_rollback_grace() {
        let head = "a1".repeat(20);
        let policy = BaselineTtlPolicy {
            ttl: 10_000,
            rollback_grace: 3_000,
            max_future_skew: 500,
        };
        let forward = LiveAnchor {
            event: 1,
            head: head.clone(),
            at_ms: Some(15_000),
            reason: Some("self-upgrade v2".into()),
        };
        let hotfix = LiveAnchor {
            event: 2,
            head: head.clone(),
            at_ms: Some(15_000),
            reason: Some("hotfix urgent-patch".into()),
        };
        let rollback = LiveAnchor {
            event: 3,
            head: head.clone(),
            at_ms: Some(15_000),
            reason: Some("rollback v2 -> v1".into()),
        };

        assert_eq!(
            evaluate_baseline_ttl(
                &stmt(&head, Some(10_000)),
                None,
                Some(&forward),
                20_000,
                policy
            ),
            BaselineTtlOutcome::Valid {
                ttl_state: BaselineTtlState::Fresh,
                expires_at_ms: 20_000,
            }
        );
        // Expired on forward deploy or hotfix -> Stale (no exemption!).
        for anchor in [&forward, &hotfix] {
            assert!(matches!(
                evaluate_baseline_ttl(
                    &stmt(&head, Some(10_000)),
                    None,
                    Some(anchor),
                    20_001,
                    policy
                ),
                BaselineTtlOutcome::Stale(StaleBaseline {
                    ttl_state: BaselineTtlState::Expired,
                    ..
                })
            ));
        }
        // Rollback within bounded grace window -> RollbackGrace (still requires valid signed baseline).
        assert_eq!(
            evaluate_baseline_ttl(
                &stmt(&head, Some(10_000)),
                None,
                Some(&rollback),
                17_500,
                policy
            ),
            BaselineTtlOutcome::Valid {
                ttl_state: BaselineTtlState::Fresh,
                expires_at_ms: 20_000,
            }
        );
        let old_stmt = stmt(&head, Some(1_000)); // expires at 11_000
        assert_eq!(
            evaluate_baseline_ttl(&old_stmt, None, Some(&rollback), 17_500, policy),
            BaselineTtlOutcome::Valid {
                ttl_state: BaselineTtlState::RollbackGrace {
                    grace_until_ms: 18_000,
                },
                expires_at_ms: 11_000,
            }
        );
        // Past rollback grace -> Stale.
        assert!(matches!(
            evaluate_baseline_ttl(&old_stmt, None, Some(&rollback), 18_001, policy),
            BaselineTtlOutcome::Stale(StaleBaseline {
                ttl_state: BaselineTtlState::Expired,
                ..
            })
        ));
        // Missing timestamp -> Stale even on rollback (never relaxes trust).
        assert!(matches!(
            evaluate_baseline_ttl(&stmt(&head, None), None, Some(&rollback), 16_000, policy),
            BaselineTtlOutcome::Stale(StaleBaseline {
                ttl_state: BaselineTtlState::MissingTimestamp,
                ..
            })
        ));
        // Future-dated timestamp beyond clock skew -> Rejected.
        assert!(matches!(
            evaluate_baseline_ttl(
                &stmt(&head, Some(20_501)),
                None,
                Some(&forward),
                20_000,
                policy
            ),
            BaselineTtlOutcome::Rejected(_)
        ));
    }

    #[test]
    fn runtime_attribution_maps_route_file_scenario_enforces_expiry_and_keeps_unobserved_unknown() {
        let head = "b2".repeat(20);
        let old = "c3".repeat(20);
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

        let ctx = SingleTruthContext {
            runtime_probe_max_ttl_ms: 60_000,
            runtime_probes: vec![
                RuntimeProbeObservation {
                    target: RuntimeProbeTarget::Route {
                        route: "/api/features?mission=4".into(),
                    },
                    commit: head.clone(),
                    status: RuntimeProbeStatus::Healthy,
                    source: "http_probe".into(),
                    detail: Some("200 OK".into()),
                    observed_at_ms: 100_000,
                    expires_at_ms: 150_000,
                },
                RuntimeProbeObservation {
                    target: RuntimeProbeTarget::File {
                        path: "crates/a/lib.rs".into(),
                    },
                    commit: head.clone(),
                    status: RuntimeProbeStatus::Healthy,
                    source: "canary".into(),
                    detail: None,
                    observed_at_ms: 100_000,
                    expires_at_ms: 110_000,
                },
                // Old commit probe must never apply to `head`.
                RuntimeProbeObservation {
                    target: RuntimeProbeTarget::File {
                        path: "crates/z/lib.rs".into(),
                    },
                    commit: old,
                    status: RuntimeProbeStatus::Healthy,
                    source: "canary".into(),
                    detail: None,
                    observed_at_ms: 100_000,
                    expires_at_ms: 150_000,
                },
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

        // At 120_000: route probe active -> healthy; scenario main_red -> red; file probe expired -> unknown(stale); unobserved -> unknown(none).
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
        assert_eq!(v_file.to_json()["state"], "unknown");
        assert_eq!(v_file.to_json()["stale"], true);

        let v_unobs = evaluate_feature_runtime(&feat_unobs, &ctx, Some(&head), 120_000);
        assert_eq!(v_unobs, FeatureRuntimeVerdict::Unknown { expired: None });
        assert_eq!(
            v_unobs.to_json(),
            json!({"state": "unknown", "source": "none"})
        );
    }
}
