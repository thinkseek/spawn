//! Cross-model portable handoff contracts, data-boundary authorization checks,

use serde::{Deserialize, Serialize};

use super::{cas_sync, grant};
use crate::redact::redact;

/// Default unsynced window (5 minutes) beyond which an active task with
pub const UNSYNCED_ELEVATED_WINDOW_MS: i64 = 5 * 60 * 1000;

/// Closed data-boundary security classification level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "level", rename_all = "snake_case")]
pub enum DataClassification {
    /// Standard internal workspace data.
    Internal {},
    /// Confidential project data requiring matching isolation labels.
    Confidential {},
    /// Strictly restricted boundary; cannot move to lower-tier targets.
    Restricted {},
}

/// Explicit data-boundary descriptor attached to a task and its handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataBoundary {
    /// Fleet cell identifier; handoffs may never cross cells.
    pub cell_id: String,
    /// Project identifier; handoffs may never cross projects.
    pub project: String,
    /// Security classification tier.
    pub classification: DataClassification,
    /// Mandatory node capability/isolation labels required on destination hosts.
    #[serde(default)]
    pub required_labels: Vec<String>,
}

/// Closed reason why engine-native session resume cannot be used and execution
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum NativeIncompatReason {
    /// Execution switched to a different agent engine (e.g. claude -> codex).
    EngineChanged {},
    /// Execution switched to a different model.
    ModelChanged {},
    /// Execution migrated to a different host node.
    HostChanged {},
    /// Unattended execution enforces fresh oneshot turns from durable context.
    UnattendedMode {},
    /// Native session archive could not be verified on the host.
    ArchiveUnverified {},
    /// Checkpoint recorded no native session identifier.
    SessionMissing {},
}

/// Closed native-session compatibility verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NativeSessionDisposition {
    /// Same host, same engine, same model, attended mode, and verified archive.
    CompatibleSameHostResume {
        /// Verified engine-native session id.
        session_id: String,
    },
    /// Native session is incompatible; continue seamlessly via portable handoff + CAS checkpoint.
    PortableHandoffRequired {
        /// Primary incompatibility reason.
        reason: NativeIncompatReason,
    },
}

/// Closed execution attendance and archive state for native-session evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeResumeEligibility {
    /// Unattended execution never reuses native sessions.
    Unattended {},
    /// Operator-attended execution, noting whether the host verified the archive.
    Attended {
        /// True only when the native session archive passed verification on the host.
        archive_verified: bool,
    },
}

/// Input parameters for [`evaluate_native_session_compat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSessionCompatInput<'a> {
    /// Source node identifier.
    pub source_node_id: &'a str,
    /// Destination node identifier.
    pub target_node_id: &'a str,
    /// Source engine name.
    pub source_engine: &'a str,
    /// Destination engine name.
    pub target_engine: &'a str,
    /// Source model identifier.
    pub source_model: &'a str,
    /// Destination model identifier.
    pub target_model: &'a str,
    /// Attendance and archive verification state.
    pub resume_eligibility: NativeResumeEligibility,
    /// Native session identifier recorded by the checkpoint, if any.
    pub native_session_id: Option<&'a str>,
}

/// Deterministically decide whether native session resume is safe or whether
pub fn evaluate_native_session_compat(
    input: &NativeSessionCompatInput<'_>,
) -> NativeSessionDisposition {
    let handoff = |reason| NativeSessionDisposition::PortableHandoffRequired { reason };
    let NativeResumeEligibility::Attended { archive_verified } = input.resume_eligibility else {
        return handoff(NativeIncompatReason::UnattendedMode {});
    };
    if input.source_node_id != input.target_node_id {
        return handoff(NativeIncompatReason::HostChanged {});
    }
    if input.source_engine != input.target_engine {
        return handoff(NativeIncompatReason::EngineChanged {});
    }
    if input.source_model != input.target_model {
        return handoff(NativeIncompatReason::ModelChanged {});
    }
    let Some(session_id) = input.native_session_id.filter(|id| !id.trim().is_empty()) else {
        return handoff(NativeIncompatReason::SessionMissing {});
    };
    if !archive_verified {
        return handoff(NativeIncompatReason::ArchiveUnverified {});
    }
    NativeSessionDisposition::CompatibleSameHostResume {
        session_id: session_id.to_string(),
    }
}

/// Closed evidence item carried across model/host handoffs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HandoffEvidence {
    /// Content-addressed workspace file artifact.
    Blob {
        /// Repository-relative path.
        path: String,
        /// Verified `sha256:` content digest.
        digest: String,
    },
    /// Test suite execution evidence.
    Test {
        /// Test or suite identifier.
        name: String,
        /// True when the test passed.
        passed: bool,
        /// Optional `sha256:` digest of captured test log.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<String>,
    },
    /// Policy, lint, or acceptance gate evidence.
    Check {
        /// Check identifier.
        name: String,
        /// True when the check passed.
        passed: bool,
        /// Concise factual summary.
        summary: String,
    },
}

/// Confirmed checkpoint progress carried in a portable handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffProgress {
    /// Confirmed checkpoint turn sequence.
    pub checkpoint_turn_seq: u64,
    /// Lease epoch that confirmed the checkpoint.
    pub checkpoint_lease_epoch: u64,
    /// Confirmed `spawn-snapshot-v1` / `spawn-commit-v2` digest (`sha256:...`).
    pub snapshot_digest: String,
    /// Confirmed `spawn-tree-v1` digest (`sha256:...`).
    pub tree_digest: String,
    /// Optional verified context bundle digest (`sha256:...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_bundle_digest: Option<String>,
    /// Short factual progress summary.
    pub summary: String,
    /// Completed milestones verified prior to handoff.
    #[serde(default)]
    pub completed_items: Vec<String>,
    /// Remaining open items for the successor executor.
    #[serde(default)]
    pub pending_items: Vec<String>,
}

/// Task and cost attribution preserved across every model or host handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffAttribution {
    /// Task identifier (`mission_tasks.id`), preserved across successors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<i64>,
    /// Mission identifier, preserved across successors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<String>,
    /// Root job ID at the start of the recovery chain.
    pub lineage_root_job_id: String,
    /// Immediate predecessor job ID being handed off.
    pub predecessor_job_id: String,
    /// Source engine name.
    pub source_engine: String,
    /// Source model name.
    pub source_model: String,
    /// Destination engine name.
    pub target_engine: String,
    /// Destination model name.
    pub target_model: String,
}

/// Verifiable portable handoff envelope carrying goal, constraints, confirmed
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossModelHandoff {
    /// Envelope schema version (`1`).
    pub version: u32,
    /// Primary task goal.
    pub goal: String,
    /// Invariants, non-goals, and lease constraints.
    #[serde(default)]
    pub constraints: Vec<String>,
    /// Origin data boundary enforced against the destination.
    pub data_boundary: DataBoundary,
    /// Confirmed checkpoint progress and remaining items.
    pub progress: HandoffProgress,
    /// Verified evidence collected so far.
    #[serde(default)]
    pub evidence: Vec<HandoffEvidence>,
    /// Native-session compatibility verdict.
    pub native_session: NativeSessionDisposition,
    /// Task and cost attribution lineage.
    pub attribution: HandoffAttribution,
}

/// Destination execution authorization context checked before admitting a handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetExecutionAuth {
    /// Requested destination engine.
    pub engine: String,
    /// Requested destination model.
    pub model: String,
    /// Explicitly authorized models for the destination engine on this project/node.
    pub authorized_models: Vec<String>,
    /// Destination node/project data boundary.
    pub boundary: DataBoundary,
    /// Labels advertised by the destination node.
    pub node_labels: Vec<String>,
}

/// Closed refusal reasons returned by [`validate_cross_model_handoff`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum HandoffRefusal {
    /// Requested destination engine is not recognized or permitted.
    #[error("unauthorized target engine: {engine}")]
    UnauthorizedEngine {
        /// Rejected engine name.
        engine: String,
    },
    /// Requested destination model is not in the authorized model allowlist.
    #[error("unauthorized target model {model} for engine {engine}")]
    UnauthorizedModel {
        /// Target engine name.
        engine: String,
        /// Rejected model name.
        model: String,
    },
    /// Handoff attempted to cross fleet cell boundaries.
    #[error("cross-cell data boundary violation: {source_cell} -> {target_cell}")]
    CrossCellBoundary {
        /// Source cell ID.
        source_cell: String,
        /// Destination cell ID.
        target_cell: String,
    },
    /// Handoff attempted to cross project boundaries.
    #[error("cross-project data boundary violation: {source_project} -> {target_project}")]
    CrossProjectBoundary {
        /// Source project ID.
        source_project: String,
        /// Destination project ID.
        target_project: String,
    },
    /// Destination boundary has a lower security classification than source.
    #[error("data classification downgrade from {from:?} to {target:?}")]
    ClassificationDowngrade {
        /// Source classification.
        from: DataClassification,
        /// Destination classification.
        target: DataClassification,
    },
    /// Destination node lacks a mandatory isolation/boundary label.
    #[error("destination node missing required boundary label: {label}")]
    MissingBoundaryLabel {
        /// Missing label.
        label: String,
    },
    /// Checkpoint digest field failed strict `sha256:<64hex>` validation.
    #[error("invalid checkpoint digest in field: {field}")]
    InvalidCheckpointDigest {
        /// Failing field name.
        field: String,
    },
    /// Task goal was empty.
    #[error("handoff goal must be non-empty")]
    MissingGoal {},
    /// Credential/secret material was detected in handoff text fields.
    #[error("credential material rejected in handoff field: {field}")]
    CredentialLeakDetected {
        /// Offending field name.
        field: String,
    },
    /// Handoff envelope version is not supported (`1` is the only version).
    #[error("unsupported handoff version: {version}")]
    UnsupportedVersion {
        /// Rejected version number.
        version: u32,
    },
    /// Task or job lineage attribution was missing or mismatched.
    #[error("attribution invariant violated: {field}")]
    AttributionLost {
        /// Failing attribution field.
        field: String,
    },
}

/// Extract a `Vec<String>` from an optional JSON array value, ignoring non-string entries.
pub fn json_string_array(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Resolve the effective authorized-model allowlist for a destination node.
pub fn resolve_authorized_models(
    advertised: Vec<String>,
    source_engine: &str,
    source_model: &str,
    target_engine: &str,
    target_model: &str,
) -> Vec<String> {
    if advertised.is_empty() && target_engine == source_engine && target_model == source_model {
        vec![target_model.to_string()]
    } else {
        advertised
    }
}

/// Strictly validate a [`CrossModelHandoff`] against destination model
pub fn validate_cross_model_handoff(
    handoff: &CrossModelHandoff,
    target: &TargetExecutionAuth,
) -> Result<(), HandoffRefusal> {
    if handoff.version != 1 {
        return Err(HandoffRefusal::UnsupportedVersion {
            version: handoff.version,
        });
    }
    validate_target_auth_and_boundary(handoff, target)?;
    validate_handoff_text_and_digests(handoff)?;
    validate_handoff_attribution(handoff, target)
}

fn validate_target_auth_and_boundary(
    handoff: &CrossModelHandoff,
    target: &TargetExecutionAuth,
) -> Result<(), HandoffRefusal> {
    if !grant::is_engine(&target.engine) {
        return Err(HandoffRefusal::UnauthorizedEngine {
            engine: target.engine.clone(),
        });
    }
    if target.model.trim().is_empty()
        || !target.authorized_models.iter().any(|m| m == &target.model)
    {
        return Err(HandoffRefusal::UnauthorizedModel {
            engine: target.engine.clone(),
            model: target.model.clone(),
        });
    }
    let src = &handoff.data_boundary;
    let dst = &target.boundary;
    if src.cell_id != dst.cell_id {
        return Err(HandoffRefusal::CrossCellBoundary {
            source_cell: src.cell_id.clone(),
            target_cell: dst.cell_id.clone(),
        });
    }
    if src.project != dst.project {
        return Err(HandoffRefusal::CrossProjectBoundary {
            source_project: src.project.clone(),
            target_project: dst.project.clone(),
        });
    }
    if dst.classification < src.classification {
        return Err(HandoffRefusal::ClassificationDowngrade {
            from: src.classification,
            target: dst.classification,
        });
    }
    for label in &src.required_labels {
        if !target.node_labels.iter().any(|l| l == label) {
            return Err(HandoffRefusal::MissingBoundaryLabel {
                label: label.clone(),
            });
        }
    }
    Ok(())
}

fn validate_handoff_boundary_fields(handoff: &CrossModelHandoff) -> Result<(), HandoffRefusal> {
    let check_clean = |field: String, text: &str| {
        (redact(text) == text)
            .then_some(())
            .ok_or(HandoffRefusal::CredentialLeakDetected { field })
    };
    check_clean(
        "data_boundary.cell_id".to_string(),
        &handoff.data_boundary.cell_id,
    )?;
    check_clean(
        "data_boundary.project".to_string(),
        &handoff.data_boundary.project,
    )?;
    for (idx, label) in handoff.data_boundary.required_labels.iter().enumerate() {
        check_clean(format!("data_boundary.required_labels[{idx}]"), label)?;
    }
    if let NativeSessionDisposition::CompatibleSameHostResume { session_id } =
        &handoff.native_session
    {
        check_clean("native_session.session_id".to_string(), session_id)?;
    }
    Ok(())
}

fn validate_handoff_text_and_digests(handoff: &CrossModelHandoff) -> Result<(), HandoffRefusal> {
    if handoff.goal.trim().is_empty() {
        return Err(HandoffRefusal::MissingGoal {});
    }
    validate_handoff_boundary_fields(handoff)?;
    let check_clean = |field: String, text: &str| {
        (redact(text) == text)
            .then_some(())
            .ok_or(HandoffRefusal::CredentialLeakDetected { field })
    };
    check_clean("goal".to_string(), &handoff.goal)?;
    check_clean("progress.summary".to_string(), &handoff.progress.summary)?;
    for (idx, c) in handoff.constraints.iter().enumerate() {
        check_clean(format!("constraints[{idx}]"), c)?;
    }
    for (idx, item) in handoff.progress.completed_items.iter().enumerate() {
        check_clean(format!("progress.completed_items[{idx}]"), item)?;
    }
    for (idx, item) in handoff.progress.pending_items.iter().enumerate() {
        check_clean(format!("progress.pending_items[{idx}]"), item)?;
    }
    for (idx, ev) in handoff.evidence.iter().enumerate() {
        match ev {
            HandoffEvidence::Blob { path, .. } => {
                check_clean(format!("evidence[{idx}].path"), path)?;
            }
            HandoffEvidence::Test { name, .. } => {
                check_clean(format!("evidence[{idx}].name"), name)?;
            }
            HandoffEvidence::Check { name, summary, .. } => {
                check_clean(format!("evidence[{idx}].name"), name)?;
                check_clean(format!("evidence[{idx}].summary"), summary)?;
            }
        }
    }
    if let Some(mission_id) = &handoff.attribution.mission_id {
        check_clean("attribution.mission_id".to_string(), mission_id)?;
    }
    for (field, text) in [
        (
            "attribution.lineage_root_job_id",
            &handoff.attribution.lineage_root_job_id,
        ),
        (
            "attribution.predecessor_job_id",
            &handoff.attribution.predecessor_job_id,
        ),
        (
            "attribution.source_engine",
            &handoff.attribution.source_engine,
        ),
        (
            "attribution.source_model",
            &handoff.attribution.source_model,
        ),
        (
            "attribution.target_engine",
            &handoff.attribution.target_engine,
        ),
        (
            "attribution.target_model",
            &handoff.attribution.target_model,
        ),
    ] {
        check_clean(field.to_string(), text)?;
    }
    let check_digest = |field: String, digest: &str| {
        cas_sync::check_sha256_digest(digest)
            .map_err(|_| HandoffRefusal::InvalidCheckpointDigest { field })
    };
    for (field, digest) in [
        (
            "progress.snapshot_digest",
            Some(handoff.progress.snapshot_digest.as_str()),
        ),
        (
            "progress.tree_digest",
            Some(handoff.progress.tree_digest.as_str()),
        ),
        (
            "progress.context_bundle_digest",
            handoff.progress.context_bundle_digest.as_deref(),
        ),
    ] {
        if let Some(d) = digest {
            check_digest(field.to_string(), d)?;
        }
    }
    for (idx, ev) in handoff.evidence.iter().enumerate() {
        if let HandoffEvidence::Blob { digest, .. }
        | HandoffEvidence::Test {
            digest: Some(digest),
            ..
        } = ev
        {
            check_digest(format!("evidence[{idx}].digest"), digest)?;
        }
    }
    Ok(())
}

fn validate_handoff_attribution(
    handoff: &CrossModelHandoff,
    target: &TargetExecutionAuth,
) -> Result<(), HandoffRefusal> {
    if handoff.attribution.lineage_root_job_id.trim().is_empty() {
        return Err(HandoffRefusal::AttributionLost {
            field: "lineage_root_job_id".to_string(),
        });
    }
    if handoff.attribution.predecessor_job_id.trim().is_empty() {
        return Err(HandoffRefusal::AttributionLost {
            field: "predecessor_job_id".to_string(),
        });
    }
    if handoff.attribution.target_engine != target.engine
        || handoff.attribution.target_model != target.model
    {
        return Err(HandoffRefusal::AttributionLost {
            field: "target_engine_or_model".to_string(),
        });
    }
    Ok(())
}

/// Closed unsynced-work risk level surfaced in API and Web UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "level", rename_all = "snake_case")]
pub enum UnsyncedRisk {
    /// No active unconfirmed work at risk (terminal/settled or freshly synced).
    None {},
    /// Confirmed checkpoint exists and post-checkpoint activity is fresh.
    Low {},
    /// Active edits occurred after the last confirmed checkpoint beyond normal cadence.
    Elevated {},
    /// Node offline/fenced or active work has no confirmed checkpoint yet.
    High {},
    /// Execution failed/lost without any confirmed checkpoint (base commit only).
    Unrecoverable {},
}

impl_str_enum!(UnsyncedRisk, braced_as_str {
    None => "none",
    Low => "low",
    Elevated => "elevated",
    High => "high",
    Unrecoverable => "unrecoverable",
});

/// Closed recoverable scope surfaced to operators so Spawn never pretends full
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecoverableScope {
    /// Confirmed checkpoint protects workspace state up to `turn_seq`.
    ConfirmedCheckpoint {
        /// Confirmed turn sequence.
        turn_seq: u64,
        /// Confirmed snapshot digest (`sha256:...`).
        snapshot_digest: String,
        /// Confirmed tree digest (`sha256:...`).
        tree_digest: String,
        /// True if context bundle digest is attached.
        has_context_bundle: bool,
        /// True if redacted transcript tail digest is attached.
        has_transcript_tail: bool,
        /// True if activity occurred after this checkpoint and may not be protected.
        unconfirmed_edits_at_risk: bool,
    },
    /// No confirmed checkpoint exists; only the base commit is durable.
    BaseCommitOnly {
        /// Base commit 40-hex OID if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_commit: Option<String>,
        /// True when the job ran or failed with unconfirmed work not backed by a checkpoint.
        unconfirmed_edits_lost: bool,
    },
    /// Task has no remote checkpoint lineage yet.
    None {},
}

/// Closed attachment summary for a confirmed checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointAttachments {
    /// Neither context bundle nor transcript tail attached.
    None {},
    /// Verified context bundle attached.
    ContextOnly {},
    /// Redacted transcript tail attached.
    TranscriptOnly {},
    /// Both context bundle and redacted transcript tail attached.
    ContextAndTranscript {},
}

impl CheckpointAttachments {
    /// Construct from presence flags.
    pub const fn from_presence(has_context: bool, has_transcript: bool) -> Self {
        match (has_context, has_transcript) {
            (false, false) => Self::None {},
            (true, false) => Self::ContextOnly {},
            (false, true) => Self::TranscriptOnly {},
            (true, true) => Self::ContextAndTranscript {},
        }
    }

    const fn has_context(self) -> bool {
        matches!(self, Self::ContextOnly {} | Self::ContextAndTranscript {})
    }

    const fn has_transcript(self) -> bool {
        matches!(
            self,
            Self::TranscriptOnly {} | Self::ContextAndTranscript {}
        )
    }
}

/// Summary of the latest confirmed checkpoint for [`TaskSyncInput`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestConfirmedCheckpoint {
    /// Confirmed turn sequence.
    pub turn_seq: u64,
    /// Confirmed snapshot digest (`sha256:...`).
    pub snapshot_digest: String,
    /// Confirmed tree digest (`sha256:...`).
    pub tree_digest: String,
    /// Confirmation timestamp in Unix ms.
    pub recorded_at_ms: i64,
    /// Attached context bundle / transcript tail state.
    pub attachments: CheckpointAttachments,
}

/// Input facts used by [`assess_task_sync`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSyncInput {
    /// Current ledger timestamp in Unix ms.
    pub now_ms: i64,
    /// Task state (`assigned`, `delivered`, `reported`, `landed`, `cancelled`, ...).
    pub task_state: String,
    /// Latest remote job state (`queued`, `leased`, `result_pending`, `completed`, `dead_letter`, ...), if any.
    pub job_state: Option<String>,
    /// True if the holding node is currently active/online.
    pub node_online: bool,
    /// Base commit of the remote job, if any.
    pub base_commit: Option<String>,
    /// Latest engine/task activity timestamp in Unix ms, if any.
    pub last_activity_at_ms: Option<i64>,
    /// Total confirmed checkpoints recorded across the task's job chain.
    pub checkpoint_count: u64,
    /// Latest confirmed checkpoint, if at least one checkpoint committed.
    pub latest_checkpoint: Option<LatestConfirmedCheckpoint>,
}

/// Deterministic sync freshness, unsynced risk, and recoverable scope summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSyncAssessment {
    /// Last confirmed checkpoint timestamp in Unix ms (`None` if never confirmed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_at_ms: Option<i64>,
    /// Total number of confirmed checkpoints in the task's lineage.
    pub checkpoint_count: u64,
    /// Closed unsynced risk level.
    pub unsynced_risk: UnsyncedRisk,
    /// Explicit human-readable explanation of the unsynced risk.
    pub unsynced_reason: String,
    /// Elapsed milliseconds since last confirmed sync when active (`None` if never synced).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_age_ms: Option<i64>,
    /// Closed recoverable scope guaranteed by confirmed checkpoints only.
    pub recoverable_scope: RecoverableScope,
    /// Always true: only confirmed checkpoints are guaranteed recoverable.
    pub confirmed_only_guarantee: bool,
}

/// Compute honest sync freshness, unsynced risk, and recoverable scope from
pub fn assess_task_sync(input: &TaskSyncInput) -> TaskSyncAssessment {
    let is_terminal = matches!(
        input.task_state.as_str(),
        "landed" | "cancelled" | "accepted" | "reported"
    );
    let job_failed_or_fenced = matches!(
        input.job_state.as_deref(),
        Some("dead_letter" | "fallback_local" | "cancelled")
    );
    if let Some(latest) = input.latest_checkpoint.as_ref() {
        return assess_confirmed_checkpoint_sync(input, is_terminal, job_failed_or_fenced, latest);
    }
    assess_unconfirmed_sync(input, is_terminal, job_failed_or_fenced)
}

fn assess_confirmed_checkpoint_sync(
    input: &TaskSyncInput,
    is_terminal: bool,
    job_failed_or_fenced: bool,
    latest: &LatestConfirmedCheckpoint,
) -> TaskSyncAssessment {
    let turn_seq = latest.turn_seq;
    let last_sync = latest.recorded_at_ms;
    let sync_age_ms = Some(input.now_ms.saturating_sub(last_sync).max(0));
    let has_post_sync_activity = input.last_activity_at_ms.is_some_and(|act| act > last_sync);

    let (unsynced_risk, unsynced_reason, at_risk) = if is_terminal {
        (
            UnsyncedRisk::None {},
            format!("Confirmed through turn {turn_seq}; task is settled."),
            false,
        )
    } else if !input.node_online || job_failed_or_fenced {
        if has_post_sync_activity {
            (
                UnsyncedRisk::High {},
                format!(
                    "Node offline/fenced after confirmed turn {turn_seq}; edits after last sync are unconfirmed and not recoverable."
                ),
                true,
            )
        } else {
            (
                UnsyncedRisk::Elevated {},
                format!(
                    "Node offline/fenced; workspace is recoverable through confirmed turn {turn_seq} only."
                ),
                false,
            )
        }
    } else if has_post_sync_activity {
        let age = input.now_ms.saturating_sub(last_sync).max(0);
        if age >= UNSYNCED_ELEVATED_WINDOW_MS {
            (
                UnsyncedRisk::Elevated {},
                format!(
                    "Activity occurred after confirmed turn {turn_seq}; latest edits await checkpoint confirmation."
                ),
                true,
            )
        } else {
            (
                UnsyncedRisk::Low {},
                format!(
                    "Confirmed turn {turn_seq} protected; recent edits since last sync await confirmation."
                ),
                true,
            )
        }
    } else {
        (
            UnsyncedRisk::None {},
            format!("Confirmed through turn {turn_seq} with no unconfirmed activity detected."),
            false,
        )
    };

    TaskSyncAssessment {
        last_sync_at_ms: Some(last_sync),
        checkpoint_count: input.checkpoint_count,
        unsynced_risk,
        unsynced_reason,
        sync_age_ms,
        recoverable_scope: RecoverableScope::ConfirmedCheckpoint {
            turn_seq,
            snapshot_digest: latest.snapshot_digest.clone(),
            tree_digest: latest.tree_digest.clone(),
            has_context_bundle: latest.attachments.has_context(),
            has_transcript_tail: latest.attachments.has_transcript(),
            unconfirmed_edits_at_risk: at_risk,
        },
        confirmed_only_guarantee: true,
    }
}

fn assess_unconfirmed_sync(
    input: &TaskSyncInput,
    is_terminal: bool,
    job_failed_or_fenced: bool,
) -> TaskSyncAssessment {
    let base_scope = |unconfirmed_edits_lost| RecoverableScope::BaseCommitOnly {
        base_commit: input.base_commit.clone(),
        unconfirmed_edits_lost,
    };
    let job_active = matches!(
        input.job_state.as_deref(),
        Some("leased" | "result_pending" | "queued")
    );
    let (unsynced_risk, reason, recoverable_scope) = if input.job_state.is_none() {
        (
            UnsyncedRisk::None {},
            "No remote workspace checkpoint lineage yet.",
            RecoverableScope::None {},
        )
    } else if is_terminal {
        (
            UnsyncedRisk::None {},
            "Task settled without remote checkpoints.",
            base_scope(false),
        )
    } else if job_failed_or_fenced || (job_active && !input.node_online) {
        (
            UnsyncedRisk::Unrecoverable {},
            "Node disconnected before any checkpoint was confirmed; only base commit is durable and unconfirmed edits are lost.",
            base_scope(true),
        )
    } else {
        (
            UnsyncedRisk::High {},
            "No confirmed checkpoint yet; in-flight uncommitted edits are not yet protected.",
            base_scope(false),
        )
    };
    TaskSyncAssessment {
        last_sync_at_ms: None,
        checkpoint_count: 0,
        unsynced_risk,
        unsynced_reason: reason.to_string(),
        sync_age_ms: None,
        recoverable_scope,
        confirmed_only_guarantee: true,
    }
}

#[cfg(test)]
#[path = "handoff_tests.rs"]
mod tests;
