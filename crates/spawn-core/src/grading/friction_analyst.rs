//! The deterministic friction analyst (objective 680, slice C): the
//! guardrails one pass takes over the system friction book, and the actions
//! it plans. Everything here is pure and integer-only, like the rest of
//! `grading`: the caller reads the record and GitHub, and this module
//! decides what to file, comment or close.
//!
//! The pass has four guardrails, in the order
//! [`plan_friction_actions`] applies them: a bucket whose count reached
//! zero closes its open issue; a bucket below the threshold is skipped; a
//! bucket with an open issue is commented on rather than duplicated; and an
//! issue updated inside the cooldown is left alone, so a just-closed bucket
//! does not flap open again.

use serde::{Deserialize, Serialize};

use super::{FrictionBucket, FrictionBucketTotal, FrictionSummary};

/// The friction analyst's guardrails (objective 680, slice C): what a
/// bucket must cost to be filed, over what window it is read, and how long
/// a filed issue is left alone after its last update. The defaults are
/// anti-spam: a bucket must recur at least three times and waste at least
/// ten minutes in a day, and its issue is not touched again for a day.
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
/// record and GitHub both hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum IssueLifecycle {
    /// The issue is open.
    Open {},
    /// The issue is closed.
    Closed {},
}

/// One issue the analyst tracks: the GitHub issue labelled
/// `friction-analyst`, with the fingerprint its body carries.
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
/// the cooldown gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum FrictionSkipReason {
    /// The bucket did not reach `min_incidents` or `min_wasted_secs`.
    BelowThreshold {},
    /// The matching issue was updated inside the cooldown.
    InCooldown {},
}

/// What the analyst decided for one bucket in one pass. The first three
/// change GitHub; [`Self::Skip`] records why nothing did.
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

/// The opening of the HTML marker a friction issue's body carries, so a
/// reader finds the fingerprint without reading prose.
const FRICTION_MARKER_OPEN: &str = "<!-- spawn-friction:";

/// The closing of that marker.
const FRICTION_MARKER_CLOSE: &str = "-->";

/// The fingerprint of one bucket in one repository: the identity an issue
/// is deduplicated by.
pub fn friction_fingerprint(bucket: FrictionBucket, repo: &str) -> String {
    format!("spawn-friction:{}:{}", repo.trim(), bucket.as_str())
}

/// The fingerprint a friction issue's body carries, if it carries one: the
/// text between [`FRICTION_MARKER_OPEN`] and the end of the marker line.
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
/// after the `spawn-friction:` prefix.
pub fn bucket_of_fingerprint(fingerprint: &str) -> Option<FrictionBucket> {
    if !fingerprint.starts_with("spawn-friction:") {
        return None;
    }
    FrictionBucket::ALL
        .into_iter()
        .find(|bucket| fingerprint.ends_with(&format!(":{}", bucket.as_str())))
}

/// The remediation line an issue names for its bucket.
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

/// A system-friction tax in thousandths as a percentage with one decimal
/// (`20` → `2.0%`).
fn tax_percent(tax_milli: u64) -> String {
    format!("{}.{}%", tax_milli / 10, tax_milli % 10)
}

/// The title of a new friction issue: the bucket and what it cost.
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

/// The body of a new friction issue: the marker, the numbers, and the
/// bucket's remediation line.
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

/// The comment a recurring bucket adds to its open issue.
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

/// The comment that closes an issue whose bucket resolved.
fn friction_close_comment(bucket: FrictionBucket, window_hours: u64) -> String {
    format!(
        "No `{}` incidents in the last {window_hours}h: the friction resolved and the analyst is closing this issue. It is filed again only if the bucket crosses the threshold after the cooldown.\n",
        bucket.as_str()
    )
}

/// The actions one pass of the friction analyst takes, deterministic from
/// its inputs: no clock, no store, no network beyond what the caller read.
///
/// Four guardrails, in this order:
///
/// 1. **Auto-close resolved**: an [`IssueLifecycle::Open`] issue whose
///    fingerprint names a known bucket of `repo`, and whose bucket met no
///    incident in `summary`, is closed. `summary` must list every bucket
///    that met an incident (`top_n` at least [`FrictionBucket::ALL`]'s
///    length): a truncated list would read as a resolved bucket.
/// 2. **Threshold**: a bucket below `min_incidents` or below
///    `min_wasted_secs` is skipped, so tiny jitter never opens an issue.
/// 3. **Dedupe**: a bucket with an open issue is commented on, never
///    duplicated.
/// 4. **Cooldown**: an issue updated inside `cooldown_hours` is skipped, so
///    one pass cannot comment twice and a just-closed issue does not
///    flap open again.
///
/// The closings come first, by issue number, then one action per bucket in
/// `summary.top`'s order.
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

/// Guardrail 1: the open issues whose bucket met no incident in the window,
/// by issue number.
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

/// The action for one bucket that met incidents: guardrails 2 to 4, one
/// action, never none.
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
    if total.incidents < cfg.min_incidents || total.wasted_secs < cfg.min_wasted_secs {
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
    // A bucket with no open issue may have been closed recently: the
    // cooldown keeps it from flapping open at the next pass.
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

    // The friction analyst's plan (objective 680, slice C).

    fn bucket_total(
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

    fn friction_summary(top: Vec<FrictionBucketTotal>, judged_tasks: u64) -> FrictionSummary {
        let incidents = top.iter().map(|total| total.incidents).sum();
        let wasted_secs = top.iter().map(|total| total.wasted_secs).sum();
        let affected_tasks = top.iter().map(|total| total.affected_tasks).sum();
        FrictionSummary {
            incidents,
            affected_tasks,
            judged_affected_tasks: affected_tasks,
            wasted_secs,
            judged_tasks,
            top,
        }
    }

    fn tracked(
        number: u64,
        fingerprint: &str,
        state: IssueLifecycle,
        updated_at_epoch_secs: i64,
    ) -> TrackedFrictionIssue {
        TrackedFrictionIssue {
            number,
            title: format!("spawn-friction {number}"),
            fingerprint: fingerprint.to_string(),
            state,
            updated_at_epoch_secs,
        }
    }

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 86_400;

    fn analyst_config() -> FrictionAnalystConfig {
        FrictionAnalystConfig::default()
    }

    #[test]
    fn the_fingerprint_round_trips_through_the_issue_marker() {
        let fingerprint = friction_fingerprint(FrictionBucket::ControllerHostFault {}, "me/repo");
        assert_eq!(fingerprint, "spawn-friction:me/repo:controller_host_fault");
        let body = friction_issue_body(
            FrictionBucket::ControllerHostFault {},
            &fingerprint,
            4,
            2,
            900,
            250,
            24,
        );
        assert!(
            body.contains("<!-- spawn-friction:spawn-friction:me/repo:controller_host_fault -->")
        );
        assert_eq!(
            extract_friction_fingerprint(&body),
            Some(fingerprint.clone())
        );
        assert_eq!(
            extract_friction_fingerprint(&String::from(
                "intro\n<!-- spawn-friction:spawn-friction:o/r:lease_or_patch_cap -->\nrest"
            )),
            Some("spawn-friction:o/r:lease_or_patch_cap".to_string())
        );
        // An unterminated marker still yields its fingerprint; prose and
        // markers that name no bucket do not.
        assert_eq!(
            extract_friction_fingerprint(
                "<!-- spawn-friction:spawn-friction:o/r:infra_retry_jitter"
            ),
            Some("spawn-friction:o/r:infra_retry_jitter".to_string())
        );
        assert_eq!(extract_friction_fingerprint("no marker here"), None);
        assert_eq!(
            extract_friction_fingerprint("<!-- spawn-friction: -->"),
            None
        );
        assert_eq!(
            bucket_of_fingerprint(&fingerprint),
            Some(FrictionBucket::ControllerHostFault {})
        );
        assert_eq!(
            bucket_of_fingerprint("spawn-friction:me/repo:not_a_bucket"),
            None
        );
        assert_eq!(bucket_of_fingerprint("other"), None);
    }

    #[test]
    fn the_default_guardrails_are_anti_spam() {
        let config = FrictionAnalystConfig::default();
        assert_eq!(config.min_incidents, 3);
        assert_eq!(config.min_wasted_secs, 600);
        assert_eq!(config.window_hours, 24);
        assert_eq!(config.cooldown_hours, 24);
    }

    #[test]
    fn a_bucket_below_either_threshold_is_skipped() {
        let repo = "me/repo";
        let summary = friction_summary(
            vec![
                bucket_total(FrictionBucket::ControllerHostFault {}, 2, 2, 5_000),
                bucket_total(FrictionBucket::LeaseOrPatchCap {}, 9, 3, 59),
                bucket_total(FrictionBucket::InfraRetryJitter {}, 3, 1, 600),
            ],
            10,
        );
        let actions = plan_friction_actions(&summary, repo, &[], NOW, &analyst_config());
        assert_eq!(actions.len(), 3);
        assert!(matches!(
            &actions[0],
            FrictionAnalystAction::Skip {
                reason: FrictionSkipReason::BelowThreshold {},
                ..
            }
        ));
        assert!(matches!(
            &actions[1],
            FrictionAnalystAction::Skip {
                reason: FrictionSkipReason::BelowThreshold {},
                ..
            }
        ));
        // Exactly at both thresholds files: the gate is inclusive.
        match &actions[2] {
            FrictionAnalystAction::CreateIssue {
                bucket,
                incidents,
                wasted_secs,
                ..
            } => {
                assert_eq!(*bucket, FrictionBucket::InfraRetryJitter {});
                assert_eq!(*incidents, 3);
                assert_eq!(*wasted_secs, 600);
            }
            other => panic!("expected a create, got {other:?}"),
        }
    }

    #[test]
    fn a_bucket_with_an_open_issue_is_commented_on_not_duplicated() {
        let repo = "me/repo";
        let bucket = FrictionBucket::PromptSafetyTrip {};
        let fingerprint = friction_fingerprint(bucket, repo);
        let existing = vec![tracked(
            41,
            &fingerprint,
            IssueLifecycle::Open {},
            NOW - 2 * DAY,
        )];
        let summary = friction_summary(vec![bucket_total(bucket, 4, 2, 700)], 8);
        let actions = plan_friction_actions(&summary, repo, &existing, NOW, &analyst_config());
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            FrictionAnalystAction::CommentIssue {
                number,
                bucket: action_bucket,
                body,
                incidents,
                wasted_secs,
                tax_milli,
                ..
            } => {
                assert_eq!(*number, 41);
                assert_eq!(*action_bucket, bucket);
                assert_eq!(*incidents, 4);
                assert_eq!(*wasted_secs, 700);
                assert_eq!(*tax_milli, 250);
                assert!(body.contains("Still recurring in the last 24h"));
                assert!(body.contains("4 `prompt_safety_trip` incidents"));
            }
            other => panic!("expected a comment, got {other:?}"),
        }
    }

    #[test]
    fn an_open_issue_inside_the_cooldown_is_left_alone() {
        let repo = "me/repo";
        let bucket = FrictionBucket::ControllerHostFault {};
        let fingerprint = friction_fingerprint(bucket, repo);
        let existing = vec![tracked(
            7,
            &fingerprint,
            IssueLifecycle::Open {},
            NOW - 3_600,
        )];
        let summary = friction_summary(vec![bucket_total(bucket, 5, 3, 900)], 6);
        let actions = plan_friction_actions(&summary, repo, &existing, NOW, &analyst_config());
        assert_eq!(
            actions,
            vec![FrictionAnalystAction::Skip {
                bucket,
                fingerprint,
                reason: FrictionSkipReason::InCooldown {},
            }]
        );
    }

    #[test]
    fn a_recently_closed_issue_does_not_flap_open() {
        let repo = "me/repo";
        let bucket = FrictionBucket::LeaseOrPatchCap {};
        let fingerprint = friction_fingerprint(bucket, repo);
        let existing = vec![tracked(
            11,
            &fingerprint,
            IssueLifecycle::Closed {},
            NOW - 60,
        )];
        let summary = friction_summary(vec![bucket_total(bucket, 6, 3, 1_200)], 9);
        let actions = plan_friction_actions(&summary, repo, &existing, NOW, &analyst_config());
        assert_eq!(
            actions,
            vec![FrictionAnalystAction::Skip {
                bucket,
                fingerprint,
                reason: FrictionSkipReason::InCooldown {},
            }]
        );
    }

    #[test]
    fn a_bucket_closed_longer_ago_than_the_cooldown_is_filed_again() {
        let repo = "me/repo";
        let bucket = FrictionBucket::LeaseOrPatchCap {};
        let fingerprint = friction_fingerprint(bucket, repo);
        let existing = vec![tracked(
            11,
            &fingerprint,
            IssueLifecycle::Closed {},
            NOW - 2 * DAY,
        )];
        let summary = friction_summary(vec![bucket_total(bucket, 6, 3, 1_200)], 9);
        let actions = plan_friction_actions(&summary, repo, &existing, NOW, &analyst_config());
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            &actions[0],
            FrictionAnalystAction::CreateIssue { incidents: 6, .. }
        ));
    }

    #[test]
    fn a_resolved_bucket_closes_its_open_issue_first() {
        let repo = "me/repo";
        let resolved = friction_fingerprint(FrictionBucket::DataAffinityMiss {}, repo);
        let active = friction_fingerprint(FrictionBucket::ControllerHostFault {}, repo);
        let malformed = "spawn-friction:me/repo:not_a_bucket";
        let other_repo = friction_fingerprint(FrictionBucket::InfraRetryJitter {}, "other/repo");
        let existing = vec![
            tracked(9, &resolved, IssueLifecycle::Open {}, NOW - 2 * DAY),
            tracked(12, &active, IssueLifecycle::Open {}, NOW - 3 * DAY),
            tracked(13, malformed, IssueLifecycle::Open {}, NOW - 2 * DAY),
            tracked(14, &other_repo, IssueLifecycle::Open {}, NOW - 2 * DAY),
        ];
        let summary = friction_summary(
            vec![bucket_total(
                FrictionBucket::ControllerHostFault {},
                4,
                2,
                800,
            )],
            8,
        );
        let actions = plan_friction_actions(&summary, repo, &existing, NOW, &analyst_config());
        // The resolved issue closes; the issue of a bucket still meeting
        // incidents, a malformed marker and another repository's issue do
        // not.
        assert_eq!(actions.len(), 2);
        match &actions[0] {
            FrictionAnalystAction::CloseResolved {
                number,
                bucket,
                fingerprint,
                comment,
            } => {
                assert_eq!(*number, 9);
                assert_eq!(*bucket, FrictionBucket::DataAffinityMiss {});
                assert_eq!(fingerprint, &resolved);
                assert!(comment.contains("No `data_affinity_miss` incidents in the last 24h"));
            }
            other => panic!("expected a close, got {other:?}"),
        }
        assert!(matches!(
            &actions[1],
            FrictionAnalystAction::CommentIssue { number: 12, .. }
        ));
    }

    #[test]
    fn closings_come_by_number_before_the_buckets_in_top_order() {
        let repo = "me/repo";
        let first = friction_fingerprint(FrictionBucket::HandoffSchemaReject {}, repo);
        let second = friction_fingerprint(FrictionBucket::PromptSafetyTrip {}, repo);
        let existing = vec![
            tracked(20, &first, IssueLifecycle::Open {}, NOW - 2 * DAY),
            tracked(8, &second, IssueLifecycle::Open {}, NOW - 2 * DAY),
        ];
        let summary = friction_summary(
            vec![
                bucket_total(FrictionBucket::ControllerHostFault {}, 3, 1, 600),
                bucket_total(FrictionBucket::InfraRetryJitter {}, 3, 1, 600),
            ],
            8,
        );
        let actions = plan_friction_actions(&summary, repo, &existing, NOW, &analyst_config());
        let numbers: Vec<u64> = actions
            .iter()
            .filter_map(|action| match action {
                FrictionAnalystAction::CloseResolved { number, .. } => Some(*number),
                _ => None,
            })
            .collect();
        assert_eq!(numbers, vec![8, 20]);
        let order: Vec<&str> = actions
            .iter()
            .map(FrictionAnalystAction::fingerprint)
            .collect();
        assert_eq!(order[0], second);
        assert_eq!(order[1], first);
        assert_eq!(
            actions[2].fingerprint(),
            friction_fingerprint(FrictionBucket::ControllerHostFault {}, repo)
        );
        assert_eq!(
            actions[3].fingerprint(),
            friction_fingerprint(FrictionBucket::InfraRetryJitter {}, repo)
        );
    }

    #[test]
    fn every_action_serializes_as_a_tagged_object() {
        let repo = "me/repo";
        let bucket = FrictionBucket::ControllerHostFault {};
        let fingerprint = friction_fingerprint(bucket, repo);
        assert_eq!(
            serde_json::to_value(FrictionAnalystAction::Skip {
                bucket,
                fingerprint: fingerprint.clone(),
                reason: FrictionSkipReason::InCooldown {},
            })
            .unwrap(),
            serde_json::json!({
                "action": "skip",
                "bucket": {"bucket": "controller_host_fault"},
                "fingerprint": fingerprint,
                "reason": {"reason": "in_cooldown"},
            })
        );
        assert_eq!(
            serde_json::to_value(IssueLifecycle::Open {}).unwrap(),
            serde_json::json!({"state": "open"})
        );
        assert_eq!(
            serde_json::to_value(IssueLifecycle::Closed {}).unwrap(),
            serde_json::json!({"state": "closed"})
        );
        let create = FrictionAnalystAction::CreateIssue {
            bucket,
            fingerprint,
            title: "t".to_string(),
            body: "b".to_string(),
            incidents: 1,
            wasted_secs: 2,
            tax_milli: 3,
        };
        assert!(create.mutates());
        assert_eq!(create.bucket(), bucket);
    }

    #[test]
    fn an_empty_record_plans_nothing() {
        let summary = friction_summary(Vec::new(), 0);
        assert_eq!(
            plan_friction_actions(&summary, "me/repo", &[], NOW, &analyst_config()),
            Vec::new()
        );
        assert_eq!(summary.tax_milli(), None);
    }
}
