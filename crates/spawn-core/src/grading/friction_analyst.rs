//! Deterministic patrol friction thresholds and remediation guidance.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{FrictionBucket, FrictionBucketTotal, FrictionSummary};

/// Guardrails for the PG-native patrol friction wake loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrictionAnalystConfig {
    /// The fewest incidents in the window that justify a wake.
    pub min_incidents: u64,
    /// The fewest wasted seconds in the window that justify a wake.
    pub min_wasted_secs: u64,
    /// How far back the summary is read, in hours.
    pub window_hours: u64,
    /// How long after a bucket's last wake the patrol loop leaves it alone.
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

impl FrictionBucket {
    /// What a person should do about a bucket.
    pub fn remediation(self) -> &'static str {
        match self {
            Self::HandoffSchemaReject {} => {
                "Make the handoff draft satisfy the schema before the send-back, so the work reaches judgment."
            }
            Self::LeaseOrPatchCap {} => {
                "Serialize the landing lease or split the patch so it fits the cap; a conflict or landing refusal is the system's, not the work's."
            }
            Self::PromptSafetyTrip {} => {
                "Keep prompts on task: a classifier trip is spent on the system's own review, not on the work."
            }
            Self::ControllerHostFault {} => {
                "Repair the controller's host (disk, memory, process limits); the gate never judged the work."
            }
            Self::DriftAndStall {} => {
                "Rebase or narrow long-running tasks so an advancing base does not drift or stall them."
            }
        }
    }
}

/// Whether `total` crosses the time-weighted or multi-task fast-fail friction threshold.
pub fn bucket_crosses_threshold(total: &FrictionBucketTotal, cfg: &FrictionAnalystConfig) -> bool {
    (total.incidents >= cfg.min_incidents && total.wasted_secs >= cfg.min_wasted_secs)
        || (total.incidents >= cfg.min_incidents.saturating_mul(2).max(2)
            && total.affected_tasks >= 2)
}

/// Buckets crossing threshold and past cooldown for the PG-native patrol RSI wake loop.
pub fn plan_patrol_friction_wakes(
    summary: &FrictionSummary,
    last_woken_secs: &BTreeMap<String, i64>,
    now_epoch_secs: i64,
    cfg: &FrictionAnalystConfig,
) -> Vec<FrictionBucketTotal> {
    let cooldown = i64::try_from(cfg.cooldown_hours.saturating_mul(3600)).unwrap_or(i64::MAX);
    summary
        .top
        .iter()
        .copied()
        .filter(|t| {
            bucket_crosses_threshold(t, cfg)
                && last_woken_secs
                    .get(t.bucket.as_str())
                    .is_none_or(|&at| now_epoch_secs.saturating_sub(at) >= cooldown)
        })
        .collect()
}
