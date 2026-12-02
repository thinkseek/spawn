//! Parsing and strict validation helpers for control records.

use std::collections::BTreeMap;

use serde_json::Value;

use super::error::{ControlRecordError, invariant_err};
use super::host_records::{ExecutionInterruptedRecord, HostJudgeRecord, IntegratorStartedRecord};
use super::record::ControlRecord;
use super::vocab::{HostJudgeState, RecoveryPath};

pub(super) fn extract_record_type(value: &Value) -> Result<&str, ControlRecordError> {
    let map = value.as_object().ok_or(ControlRecordError::NotAnObject)?;
    map.get("type")
        .and_then(Value::as_str)
        .ok_or(ControlRecordError::MissingType)
}

pub(super) fn reject_extra(
    kind: &str,
    extra: &BTreeMap<String, Value>,
) -> Result<(), ControlRecordError> {
    if extra.is_empty() {
        return Ok(());
    }
    Err(ControlRecordError::UnexpectedFields {
        kind: kind.to_string(),
        fields: extra.keys().cloned().collect(),
    })
}

pub(super) fn validate_control_record_strict(
    record: &ControlRecord,
) -> Result<(), ControlRecordError> {
    let kind = record.kind_str();
    match record {
        ControlRecord::TaskAssigned(r) => {
            if r.brief.trim().is_empty() {
                return Err(invariant_err(kind, "`brief` must not be blank"));
            }
            if r.agent_id.is_empty() || r.session_id.is_empty() {
                return Err(invariant_err(kind, "`agent_id` and `session_id` required"));
            }
            r.origin()?;
        }
        ControlRecord::TaskGated(r) => {
            r.outcome()?;
        }
        ControlRecord::TaskReported(r) => {
            r.body()?;
        }
        ControlRecord::TaskContracted(r) => r.check()?,
        ControlRecord::TaskDrifted(r) => r.check()?,
        ControlRecord::DecisionRecorded(r) => r.check()?,
        ControlRecord::TaskReviewed(r)
            if !r.accepted && r.note.as_deref().is_none_or(|n| n.trim().is_empty()) =>
        {
            return Err(invariant_err(
                kind,
                "sending a task back requires a non-blank `note`",
            ));
        }
        ControlRecord::ExecutionInterrupted(r) => validate_execution_interrupted(kind, r)?,
        ControlRecord::HostJudge(r) => validate_host_judge(kind, r)?,
        ControlRecord::DeployFinished(r) => {
            reject_extra(kind, &r.extra)?;
            let valid_hex = r.head.len() == 40
                && r.head
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if !valid_hex {
                return Err(invariant_err(
                    kind,
                    "`head` must be a 40-char lowercase commit",
                ));
            }
        }
        ControlRecord::ObjectiveVerified(r) => reject_extra(kind, &r.extra)?,
        ControlRecord::AlertJudged(r) => reject_extra(kind, &r.extra)?,
        ControlRecord::IntegratorStarted(r) => validate_integrator_started(kind, r)?,
        ControlRecord::BackupStored(r) => reject_extra(kind, &r.extra)?,
        ControlRecord::BackupDrilledTranscripts(r)
        | ControlRecord::BackupDrilledMissions(r)
        | ControlRecord::BackupDrilledSync(r) => {
            reject_extra(kind, &r.extra)?;
            r.outcome()?;
        }
        ControlRecord::BackupDrilledControllers(r) => {
            reject_extra(kind, &r.extra)?;
            r.outcome()?;
        }
        ControlRecord::FollowUpSet(r) => {
            reject_extra(kind, &r.extra)?;
            if r.set_by.trim().is_empty() {
                return Err(invariant_err(kind, "`set_by` must not be blank"));
            }
        }
        ControlRecord::FollowUpCancelled(r) => {
            reject_extra(kind, &r.extra)?;
            if r.by.trim().is_empty() {
                return Err(invariant_err(kind, "`by` must not be blank"));
            }
        }
        ControlRecord::FollowUpTold(r) => {
            reject_extra(kind, &r.extra)?;
            // The SQL writer and the table CHECK both require a positive
            // command id; the strict parser must reject the zero sentinel too
            // so a `follow_up.told` event can never carry a fabricated command.
            if r.command_id.0 == 0 {
                return Err(invariant_err(kind, "`command_id` must be > 0"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_execution_interrupted(
    kind: &str,
    r: &ExecutionInterruptedRecord,
) -> Result<(), ControlRecordError> {
    if r.attempt < 1 {
        return Err(invariant_err(kind, "`attempt` must be >= 1"));
    }
    match (r.path, r.due_ms) {
        (RecoveryPath::Final, Some(_)) => Err(invariant_err(
            kind,
            "`final` recovery must have null `due_ms`",
        )),
        (RecoveryPath::Resume | RecoveryPath::Handoff | RecoveryPath::Wait, None) => Err(
            invariant_err(kind, "non-final recovery path requires `due_ms`"),
        ),
        _ => Ok(()),
    }
}

fn validate_host_judge(kind: &str, r: &HostJudgeRecord) -> Result<(), ControlRecordError> {
    match r.state {
        HostJudgeState::Down if r.error.is_none() || r.first_failed_ms.is_none() => Err(
            invariant_err(kind, "`down` state requires `error` and `first_failed_ms`"),
        ),
        HostJudgeState::Up if r.failed_calls.is_none() => {
            Err(invariant_err(kind, "`up` state requires `failed_calls`"))
        }
        _ => Ok(()),
    }
}

fn validate_integrator_started(
    kind: &str,
    r: &IntegratorStartedRecord,
) -> Result<(), ControlRecordError> {
    reject_extra(kind, &r.extra)?;
    if r.pid < 1 || r.gate.is_empty() || r.root.is_empty() {
        return Err(invariant_err(
            kind,
            "`pid >= 1`, `gate`, and `root` required",
        ));
    }
    Ok(())
}

/// Normalize legacy string-encoded integers/booleans into JSON primitives for
/// [`ControlRecord::from_value_compat`].
pub(super) fn normalize_legacy_json(value: &Value) -> Value {
    const INT_FIELDS: &[&str] = &[
        "id",
        "mission_id",
        "command_id",
        "revision",
        "objective",
        "task",
        "hold",
        "from",
        "reissue_of",
        "continues",
        "reassign_of",
        "duplicate_of",
        "reissued_as",
        "reassigned_as",
        "pause_event",
        "halt",
        "request",
        "bound_s",
        "expires_ms",
        "renews",
        "mission",
    ];
    let Some(map) = value.as_object() else {
        return value.clone();
    };
    let mut out = map.clone();
    for key in INT_FIELDS {
        if let Some(Value::String(s)) = out.get(*key)
            && let Ok(n) = s.trim().parse::<i64>()
        {
            out.insert((*key).to_string(), Value::from(n));
        }
    }
    Value::Object(out)
}
