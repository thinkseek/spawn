//! The deterministic friction analyst (objective 680, slice C): the

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{FrictionBucket, FrictionBucketTotal, FrictionSummary};

/// The friction analyst's guardrails (objective 680, slice C): what a
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrictionAnalystConfig {
    /// The fewest incidents in the window that justify an issue.
    pub min_incidents: u64,
    /// The fewest wasted seconds in the window that justify an issue.
    pub min_wasted_secs: u64,
    /// How far back the summary is read, in hours.
    pub window_hours: u64,
    /// How long after an issue's last update the analyst leaves it alone.
    pub cooldown_hours: u64,
}

impl Default for FrictionAnalystConfig {
    fn default() -> Self {
        Self {
            min_incidents: 3,
            min_wasted_secs: 600,
            window_hours: 24,
            cooldown_hours: 24,
        }
    }
}

/// Whether a tracked friction issue is still open: the closed pair the
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum IssueLifecycle {
    /// The issue is open.
    Open {},
    /// The issue is closed.
    Closed {},
}

/// One issue the analyst tracks: the GitHub issue labelled
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedFrictionIssue {
    /// The issue's number.
    pub number: u64,
    /// The issue's title, as GitHub holds it.
    pub title: String,
    /// The fingerprint its body carries ([`extract_friction_fingerprint`]).
    pub fingerprint: String,
    /// Whether it is open or closed.
    pub state: IssueLifecycle,
    /// When it was last updated, in epoch seconds.
    pub updated_at_epoch_secs: i64,
}

/// Why the analyst left a bucket alone this pass: the threshold gate or
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum FrictionSkipReason {
    /// The bucket did not reach `min_incidents` or `min_wasted_secs`.
    BelowThreshold {},
    /// The matching issue was updated inside the cooldown.
    InCooldown {},
}

/// What the analyst decided for one bucket in one pass. The first three
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum FrictionAnalystAction {
    /// Open a new issue for a bucket with no open one.
    CreateIssue {
        /// The friction's closed class.
        bucket: FrictionBucket,
        /// The issue's fingerprint marker.
        fingerprint: String,
        /// The issue's title.
        title: String,
        /// The issue's body, marker included.
        body: String,
        /// Incidents in the window.
        incidents: u64,
        /// Wasted seconds in the window.
        wasted_secs: u64,
        /// The system-friction tax, in thousandths.
        tax_milli: u64,
    },
    /// Add a recurrence comment to the open issue for a bucket.
    CommentIssue {
        /// The open issue's number.
        number: u64,
        /// The friction's closed class.
        bucket: FrictionBucket,
        /// The issue's fingerprint marker.
        fingerprint: String,
        /// The comment's body.
        body: String,
        /// Incidents in the window.
        incidents: u64,
        /// Wasted seconds in the window.
        wasted_secs: u64,
        /// The system-friction tax, in thousandths.
        tax_milli: u64,
    },
    /// Close an open issue whose bucket met no incident in the window.
    CloseResolved {
        /// The open issue's number.
        number: u64,
        /// The friction's closed class.
        bucket: FrictionBucket,
        /// The issue's fingerprint marker.
        fingerprint: String,
        /// The closing comment.
        comment: String,
    },
    /// Change nothing, for the recorded reason.
    Skip {
        /// The friction's closed class.
        bucket: FrictionBucket,
        /// The issue's fingerprint marker.
        fingerprint: String,
        /// Why nothing changed.
        reason: FrictionSkipReason,
    },
}

impl FrictionAnalystAction {
    /// The bucket this action is about.
    pub fn bucket(&self) -> FrictionBucket {
        match self {
            Self::CreateIssue { bucket, .. }
            | Self::CommentIssue { bucket, .. }
            | Self::CloseResolved { bucket, .. }
            | Self::Skip { bucket, .. } => *bucket,
        }
    }

    /// The fingerprint this action is about.
    pub fn fingerprint(&self) -> &str {
        match self {
            Self::CreateIssue { fingerprint, .. }
            | Self::CommentIssue { fingerprint, .. }
            | Self::CloseResolved { fingerprint, .. }
            | Self::Skip { fingerprint, .. } => fingerprint,
        }
    }

    /// Whether this action changes GitHub: every action but a skip.
    pub fn mutates(&self) -> bool {
        !matches!(self, Self::Skip { .. })
    }
}

const FRICTION_MARKER_OPEN: &str = "<!-- spawn-friction:";

const FRICTION_MARKER_CLOSE: &str = "-->";

/// The fingerprint of one bucket in one repository: the identity an issue
pub fn friction_fingerprint(bucket: FrictionBucket, repo: &str) -> String {
    format!("spawn-friction:{}:{}", repo.trim(), bucket.as_str())
}

/// The fingerprint a friction issue's body carries, if it carries one: the
pub fn extract_friction_fingerprint(body: &str) -> Option<String> {
    let start = body.find(FRICTION_MARKER_OPEN)? + FRICTION_MARKER_OPEN.len();
    let rest = &body[start..];
    let end = rest
        .find(FRICTION_MARKER_CLOSE)
        .or_else(|| rest.find('\n'))
        .unwrap_or(rest.len());
    let fingerprint = rest[..end].trim();
    (!fingerprint.is_empty()).then(|| fingerprint.to_string())
}

/// The bucket a fingerprint names, if it names one: its `as_str` suffix
pub fn bucket_of_fingerprint(fingerprint: &str) -> Option<FrictionBucket> {
    if !fingerprint.starts_with("spawn-friction:") {
        return None;
    }
    FrictionBucket::ALL
        .into_iter()
        .find(|bucket| fingerprint.ends_with(&format!(":{}", bucket.as_str())))
}

impl FrictionBucket {
    /// What a person should do about a bucket.
    pub fn remediation(self) -> &'static str {
        match self {
            Self::HandoffSchemaReject {} => {
                "Make the handoff draft satisfy the schema before the send-back, so the work reaches judgment."
            }
            Self::DataAffinityMiss {} => {
                "Place the task on a node whose labels match the data it names (issue #678 closed the miss; this bucket stays for the record it was measured over)."
            }
            Self::LeaseOrPatchCap {} => {
                "Serialize the landing lease or split the patch so it fits the cap; a conflict is the system's, not the work's."
            }
            Self::PromptSafetyTrip {} => {
                "Keep prompts on task: a classifier trip is spent on the system's own review, not on the work."
            }
            Self::ControllerHostFault {} => {
                "Repair the controller's host (disk, memory, process limits); the gate never judged the work."
            }
            Self::InfraRetryJitter {} => {
                "Steady the delivery and retry timing, so the system's own jitter stops costing a task."
            }
        }
    }
}

fn tax_percent(tax_milli: u64) -> String {
    format!("{}.{}%", tax_milli / 10, tax_milli % 10)
}

fn friction_issue_title(
    bucket: FrictionBucket,
    incidents: u64,
    wasted_secs: u64,
    window_hours: u64,
) -> String {
    format!(
        "spawn-friction {}: {} incidents, {}s wasted in the last {}h",
        bucket.as_str(),
        incidents,
        wasted_secs,
        window_hours
    )
}

fn friction_issue_body(
    bucket: FrictionBucket,
    fingerprint: &str,
    incidents: u64,
    affected_tasks: u64,
    wasted_secs: u64,
    tax_milli: u64,
    window_hours: u64,
) -> String {
    format!(
        "{FRICTION_MARKER_OPEN}{fingerprint} {FRICTION_MARKER_CLOSE}\n\
         The friction analyst files one issue per bucket and updates it while the bucket keeps recurring; it closes the issue when the bucket stops in the window. Written from the record alone (objective 680, slice C).\n\n\
         - bucket: `{}`\n\
         - incidents in the last {window_hours}h: {incidents}\n\
         - affected tasks: {affected_tasks}\n\
         - wasted: {wasted_secs}s\n\
         - system-friction tax: {} of judged tasks\n\n\
         What to do: {}\n",
        bucket.as_str(),
        tax_percent(tax_milli),
        bucket.remediation()
    )
}

fn friction_comment_body(
    bucket: FrictionBucket,
    incidents: u64,
    wasted_secs: u64,
    tax_milli: u64,
    window_hours: u64,
) -> String {
    format!(
        "Still recurring in the last {window_hours}h: {incidents} `{}` incidents, {wasted_secs}s wasted, system-friction tax {}. The bucket still meets the analyst's threshold; the issue stays open.\n\nWhat to do: {}\n",
        bucket.as_str(),
        tax_percent(tax_milli),
        bucket.remediation()
    )
}

fn friction_close_comment(bucket: FrictionBucket, window_hours: u64) -> String {
    format!(
        "No `{}` incidents in the last {window_hours}h: the friction resolved and the analyst is closing this issue. It is filed again only if the bucket crosses the threshold after the cooldown.\n",
        bucket.as_str()
    )
}

/// Whether `total` crosses the friction analyst's action threshold.
///
/// Fires either when a bucket meets both `min_incidents` and `min_wasted_secs`,
/// or when a fast-failing/zero-duration fault repeats across at least two tasks
/// (`>= 2 * min_incidents`, minimum 2).
pub fn bucket_crosses_threshold(total: &FrictionBucketTotal, cfg: &FrictionAnalystConfig) -> bool {
    if total.incidents >= cfg.min_incidents && total.wasted_secs >= cfg.min_wasted_secs {
        return true;
    }
    let fast_fail_floor = cfg.min_incidents.saturating_mul(2).max(2);
    total.incidents >= fast_fail_floor && total.affected_tasks >= 2
}

/// Buckets that crossed the friction threshold and are past their cooldown for
/// the PG-native patrol-to-supervisor RSI wake loop.
pub fn plan_patrol_friction_wakes(
    summary: &FrictionSummary,
    last_woken_secs: &BTreeMap<String, i64>,
    now_epoch_secs: i64,
    cfg: &FrictionAnalystConfig,
) -> Vec<FrictionBucketTotal> {
    let cooldown_secs = i64::try_from(cfg.cooldown_hours.saturating_mul(3600)).unwrap_or(i64::MAX);
    summary
        .top
        .iter()
        .copied()
        .filter(|total| {
            bucket_crosses_threshold(total, cfg)
                && last_woken_secs
                    .get(total.bucket.as_str())
                    .is_none_or(|&at| now_epoch_secs.saturating_sub(at) >= cooldown_secs)
        })
        .collect()
}

/// The actions one pass of the friction analyst takes, deterministic from
pub fn plan_friction_actions(
    summary: &FrictionSummary,
    repo: &str,
    existing: &[TrackedFrictionIssue],
    now_epoch_secs: i64,
    cfg: &FrictionAnalystConfig,
) -> Vec<FrictionAnalystAction> {
    let cooldown_secs = i64::try_from(cfg.cooldown_hours.saturating_mul(3600)).unwrap_or(i64::MAX);
    let tax_milli = u64::try_from(summary.tax_milli().unwrap_or(0)).unwrap_or(0);
    let mut actions = resolved_closings(summary, repo, existing, cfg);
    for total in &summary.top {
        if total.incidents == 0 {
            continue;
        }
        actions.push(bucket_action(
            total,
            repo,
            existing,
            now_epoch_secs,
            cooldown_secs,
            tax_milli,
            cfg,
        ));
    }
    actions
}

fn resolved_closings(
    summary: &FrictionSummary,
    repo: &str,
    existing: &[TrackedFrictionIssue],
    cfg: &FrictionAnalystConfig,
) -> Vec<FrictionAnalystAction> {
    let mut closings: Vec<(&TrackedFrictionIssue, FrictionBucket)> = existing
        .iter()
        .filter_map(|issue| {
            if !matches!(issue.state, IssueLifecycle::Open {}) {
                return None;
            }
            let bucket = bucket_of_fingerprint(&issue.fingerprint)?;
            (issue.fingerprint == friction_fingerprint(bucket, repo)
                && !summary
                    .top
                    .iter()
                    .any(|total| total.bucket == bucket && total.incidents > 0))
            .then_some((issue, bucket))
        })
        .collect();
    closings.sort_by_key(|(issue, _)| issue.number);
    closings
        .into_iter()
        .map(|(issue, bucket)| FrictionAnalystAction::CloseResolved {
            number: issue.number,
            bucket,
            fingerprint: issue.fingerprint.clone(),
            comment: friction_close_comment(bucket, cfg.window_hours),
        })
        .collect()
}

fn bucket_action(
    total: &FrictionBucketTotal,
    repo: &str,
    existing: &[TrackedFrictionIssue],
    now_epoch_secs: i64,
    cooldown_secs: i64,
    tax_milli: u64,
    cfg: &FrictionAnalystConfig,
) -> FrictionAnalystAction {
    let bucket = total.bucket;
    let fingerprint = friction_fingerprint(bucket, repo);
    let matching: Vec<&TrackedFrictionIssue> = existing
        .iter()
        .filter(|issue| issue.fingerprint == fingerprint)
        .collect();
    let skip = |reason| FrictionAnalystAction::Skip {
        bucket,
        fingerprint: fingerprint.clone(),
        reason,
    };
    if !bucket_crosses_threshold(total, cfg) {
        return skip(FrictionSkipReason::BelowThreshold {});
    }
    let in_cooldown = |updated: i64| now_epoch_secs.saturating_sub(updated) < cooldown_secs;
    if let Some(issue) = matching
        .iter()
        .find(|issue| matches!(issue.state, IssueLifecycle::Open {}))
    {
        if in_cooldown(issue.updated_at_epoch_secs) {
            return skip(FrictionSkipReason::InCooldown {});
        }
        return FrictionAnalystAction::CommentIssue {
            number: issue.number,
            bucket,
            fingerprint,
            body: friction_comment_body(
                bucket,
                total.incidents,
                total.wasted_secs,
                tax_milli,
                cfg.window_hours,
            ),
            incidents: total.incidents,
            wasted_secs: total.wasted_secs,
            tax_milli,
        };
    }
    let recent_close = matching
        .iter()
        .filter(|issue| matches!(issue.state, IssueLifecycle::Closed {}))
        .map(|issue| issue.updated_at_epoch_secs)
        .max();
    if recent_close.is_some_and(in_cooldown) {
        return skip(FrictionSkipReason::InCooldown {});
    }
    FrictionAnalystAction::CreateIssue {
        bucket,
        fingerprint: fingerprint.clone(),
        title: friction_issue_title(bucket, total.incidents, total.wasted_secs, cfg.window_hours),
        body: friction_issue_body(
            bucket,
            &fingerprint,
            total.incidents,
            total.affected_tasks,
            total.wasted_secs,
            tax_milli,
            cfg.window_hours,
        ),
        incidents: total.incidents,
        wasted_secs: total.wasted_secs,
        tax_milli,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn total(
        bucket: FrictionBucket,
        incidents: u64,
        affected_tasks: u64,
        wasted_secs: u64,
    ) -> FrictionBucketTotal {
        FrictionBucketTotal {
            bucket,
            incidents,
            affected_tasks,
            wasted_secs,
        }
    }

    #[test]
    fn threshold_catches_time_weighted_and_multi_task_fast_fail_only() {
        let cfg = FrictionAnalystConfig::default();
        let hf = FrictionBucket::ControllerHostFault {};
        assert!(bucket_crosses_threshold(&total(hf, 3, 1, 600), &cfg));
        assert!(!bucket_crosses_threshold(&total(hf, 3, 2, 599), &cfg));
        assert!(!bucket_crosses_threshold(&total(hf, 5, 3, 0), &cfg));
        // Single-task burst stays silent to prevent noisy single-task spam.
        assert!(!bucket_crosses_threshold(&total(hf, 6, 1, 0), &cfg));
        // Repeated zero-duration infra faults across >=2 tasks fire.
        assert!(bucket_crosses_threshold(&total(hf, 6, 2, 0), &cfg));
    }

    #[test]
    fn patrol_wakes_enforce_threshold_and_per_bucket_cooldown() {
        let cfg = FrictionAnalystConfig::default();
        let hf = FrictionBucket::ControllerHostFault {};
        let lc = FrictionBucket::LeaseOrPatchCap {};
        let summary = FrictionSummary {
            incidents: 10,
            affected_tasks: 4,
            judged_affected_tasks: 4,
            wasted_secs: 900,
            judged_tasks: 8,
            top: vec![total(hf, 4, 2, 900), total(lc, 6, 2, 0)],
        };
        let now = 200_000;
        let mut last = BTreeMap::new();
        assert_eq!(
            plan_patrol_friction_wakes(&summary, &last, now, &cfg).len(),
            2
        );

        last.insert(hf.as_str().to_string(), now - 3600);
        let after_cool = plan_patrol_friction_wakes(&summary, &last, now, &cfg);
        assert_eq!(after_cool.len(), 1);
        assert_eq!(after_cool[0].bucket, lc);

        last.insert(hf.as_str().to_string(), now - 24 * 3600);
        assert_eq!(
            plan_patrol_friction_wakes(&summary, &last, now, &cfg).len(),
            2
        );
    }
}
