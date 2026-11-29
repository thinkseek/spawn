//! Source payloads of [`ControlRecord`](super::ControlRecord): moves, holds,
//! pushes, and main's red and green.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::wire::deserialize_opt_vec_i64;

/// Payload for `source.moved`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceMovedRecord {
    /// Source repository name.
    pub source: String,
    /// Previous `main` commit SHA.
    pub from: String,
    /// New `main` commit SHA.
    pub to: String,
    /// Optional actor moving the source head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// Optional source push request ID fulfilled by this move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<i64>,
    /// Mission IDs notified/updated by this source move.
    #[serde(
        default,
        deserialize_with = "deserialize_opt_vec_i64",
        skip_serializing_if = "Option::is_none"
    )]
    pub missions: Option<Vec<i64>>,
    /// Mission IDs cleared to green by this move.
    #[serde(
        default,
        deserialize_with = "deserialize_opt_vec_i64",
        skip_serializing_if = "Option::is_none"
    )]
    pub clear: Option<Vec<i64>>,
    /// Mission IDs recorded without an active baseline.
    #[serde(
        default,
        deserialize_with = "deserialize_opt_vec_i64",
        skip_serializing_if = "Option::is_none"
    )]
    pub without_baseline: Option<Vec<i64>>,
    /// Optional judging identifier if judge assisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judging: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `source.held`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceHeldRecord {
    /// Source repository name placed on hold.
    pub source: String,
    /// Mainline commit SHA pinned when the hold was taken.
    pub main: String,
    /// Actor holding the source.
    pub by: String,
    /// Hold lease duration in seconds.
    pub bound_s: u64,
    /// Hold expiration timestamp in Unix epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<i64>,
    /// Prior hold ID renewed by this record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renews: Option<i64>,
    /// Optional hold rationale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `source.released`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceReleasedRecord {
    /// Source repository name released from hold.
    pub source: String,
    /// Released hold ID.
    pub hold: i64,
    /// Optional actor releasing the hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `source.hold_expired`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceHoldExpiredRecord {
    /// Source repository whose hold expired.
    pub source: String,
    /// Expired hold ID.
    pub hold: i64,
    /// Expiration timestamp in Unix epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<i64>,
    /// Task IDs unblocked when the hold expired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<Vec<i64>>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `source.push_requested`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourcePushRequestedRecord {
    /// Target source repository name.
    pub source: String,
    /// Candidate commit SHA requested for push.
    pub commit: String,
    /// Target git ref (serialized as `"ref"`).
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// Optional actor requesting the push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// Whether the push goes through integrator gating.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gated: Option<bool>,
    /// Whether the push was flagged urgent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub urgent: Option<bool>,
    /// Optional rationale for the push request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `source.push_refused`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourcePushRefusedRecord {
    /// Push request ID that was refused.
    pub request: i64,
    /// Refusal reason message.
    pub reason: String,
    /// Optional source repository name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Optional commit SHA refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Optional judging identifier if judge assisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judging: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `source.push_no_verdict`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourcePushNoVerdictRecord {
    /// Push request ID left without a verdict.
    pub request: i64,
    /// Optional diagnostic reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional gate/push log path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// Optional judging identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judging: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `source.main_red`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceMainRedRecord {
    /// Source repository whose `main` turned red.
    pub source: String,
    /// Failing `main` commit SHA.
    pub main: String,
    /// Scenario name that failed.
    pub scenario: String,
    /// Structured scenario failure details.
    pub failures: Vec<Value>,
    /// Remediation task ID created for the failure.
    pub task: i64,
    /// Whether an operator alert was raised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert: Option<bool>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `source.main_probe`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceMainProbeRecord {
    /// Source repository probed.
    pub source: String,
    /// Main commit SHA probed.
    pub main: String,
    /// Task ID inspecting the red `main`.
    pub task: i64,
    /// Probe execution timestamp in Unix epoch milliseconds.
    pub probe_ms: i64,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `source.main_green`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceMainGreenRecord {
    /// Source repository whose `main` returned green.
    pub source: String,
    /// Passing scenario name.
    pub scenario: String,
    /// Optional commit SHA that passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    /// Timestamp since `main` became red before turning green (epoch ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    /// Earlier failing `main` commit SHA cleared by this green run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub red_main: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}
