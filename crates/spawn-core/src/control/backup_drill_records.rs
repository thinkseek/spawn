//! Restore drill payloads of [`ControlRecord`](super::ControlRecord).

use serde_json::Value;

use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;
use super::wire::deserialize_present_value;

record_struct! {
    /// Payload for `backup.drilled.transcripts`, `backup.drilled.missions`, and `backup.drilled.sync`.
    pub struct BackupDrillRecord {
        ok: bool,
        opt reason: String,
        opt bundle: String,
        opt bundle_event_id: i64,
        opt mismatches: u64,
        opt duration_ms: u64,
    }
}

record_struct! {
    /// Payload for `backup.drilled.controllers`.
    pub struct BackupDrilledControllersRecord {
        ok: bool,
        opt reason: String,
        opt bundle: String,
        opt bundle_event_id: i64,
        opt mismatches: u64,
        opt duration_ms: u64,
        opt run: i64,
        opt controller: String,
        opt missions: Vec<i64>,
        opt source: String,
        opt failure_category: String,
        opt current: Value,
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_present_value")]
        prev: Option<Value>,
        opt left_out: Vec<String>,
    }
}

/// What a restore drill's verdict on one resource says (`backup.drilled.*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrillOutcome<'a> {
    /// The drill passed: `ok` true, `reason` empty.
    Passed,
    /// The drill failed: `ok` false.
    Failed {
        /// Why, never empty.
        reason: &'a str,
    },
}

/// What a `backup.drilled.controllers` record says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllersDrillOutcome<'a> {
    /// The backup was restored and this controller compared with it.
    Compared {
        /// The controller compared, never empty.
        controller: &'a str,
        /// Its verdict.
        outcome: DrillOutcome<'a>,
    },
    /// The backup could not be restored: failed without naming a controller.
    Unrestorable {
        /// Why, never empty.
        reason: &'a str,
    },
}

fn drill_outcome<'a>(
    kind: &str,
    ok: bool,
    reason: Option<&'a str>,
) -> Result<DrillOutcome<'a>, ControlRecordError> {
    match (ok, reason) {
        (_, None) => Err(invariant_err(
            kind,
            "`reason` is required: empty when the drill passed, why when it failed",
        )),
        (true, Some("")) => Ok(DrillOutcome::Passed),
        (false, Some(reason)) if !reason.is_empty() => Ok(DrillOutcome::Failed { reason }),
        (true, Some(_)) => Err(invariant_err(
            kind,
            "a passed drill (`ok` true) has an empty `reason`",
        )),
        (false, Some(_)) => Err(invariant_err(
            kind,
            "a failed drill (`ok` false) names its `reason`",
        )),
    }
}

impl BackupDrillRecord {
    /// What the record says ([`DrillOutcome`]).
    pub fn outcome(&self) -> Result<DrillOutcome<'_>, ControlRecordError> {
        drill_outcome(
            "backup.drilled.{transcripts,missions,sync}",
            self.ok,
            self.reason.as_deref(),
        )
    }
}

impl BackupDrilledControllersRecord {
    /// What the record says ([`ControllersDrillOutcome`]).
    pub fn outcome(&self) -> Result<ControllersDrillOutcome<'_>, ControlRecordError> {
        let kind = ControlRecordKind::BackupDrilledControllers.as_str();
        let outcome = drill_outcome(kind, self.ok, self.reason.as_deref())?;
        let present = [
            self.controller.is_some(),
            self.missions.is_some(),
            self.source.is_some(),
            self.current.is_some(),
            self.prev.is_some(),
            self.left_out.is_some(),
        ];
        if present.iter().all(|p| !p) {
            return match outcome {
                DrillOutcome::Failed { reason } => {
                    Ok(ControllersDrillOutcome::Unrestorable { reason })
                }
                DrillOutcome::Passed => Err(invariant_err(
                    kind,
                    "a passed controllers drill names its controller and what it compared",
                )),
            };
        }
        if self.run.is_none() || !present.iter().all(|p| *p) {
            return Err(invariant_err(
                kind,
                "a compared controller has every one of `run`, `controller`, `missions`, \
                 `source`, `current`, `prev` and `left_out`",
            ));
        }
        let controller = self.controller.as_deref().unwrap_or_default();
        if controller.is_empty() {
            return Err(invariant_err(kind, "`controller` is never empty"));
        }
        if !self.current.as_ref().is_some_and(Value::is_object) {
            return Err(invariant_err(kind, "`current` is an object"));
        }
        if !self
            .prev
            .as_ref()
            .is_some_and(|prev| prev.is_object() || prev.is_null())
        {
            return Err(invariant_err(kind, "`prev` is an object or null"));
        }
        Ok(ControllersDrillOutcome::Compared {
            controller,
            outcome,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::control::{ControlRecord, ControllersDrillOutcome, DrillOutcome};

    #[test]
    fn controllers_drill_accepts_null_and_string_failure_category_strictly() {
        for (ok, reason, cat) in [
            (true, "", json!(null)),
            (false, "spawn: mismatch", json!("controller_drift")),
        ] {
            let rec = ControlRecord::from_value_strict(&json!({
                "type": "backup.drilled.controllers",
                "ok": ok,
                "reason": reason,
                "bundle": "b.tar.zst.gpg",
                "bundle_event_id": 1,
                "mismatches": u64::from(!ok),
                "duration_ms": 100,
                "run": 1_798_000_000_000_i64,
                "controller": "spawn",
                "missions": [1],
                "source": "spawn.git",
                "failure_category": cat,
                "current": {"ok": ok},
                "prev": null,
                "left_out": [],
            }))
            .expect("backup.drilled.controllers with failure_category parses strictly");
            let ControlRecord::BackupDrilledControllers(payload) = rec else {
                panic!("expected BackupDrilledControllers");
            };
            assert!(payload.extra.is_empty());
            if ok {
                assert_eq!(
                    payload.outcome().unwrap(),
                    ControllersDrillOutcome::Compared {
                        controller: "spawn",
                        outcome: DrillOutcome::Passed,
                    }
                );
                assert_eq!(payload.failure_category, None);
            } else {
                assert_eq!(
                    payload.failure_category.as_deref(),
                    Some("controller_drift")
                );
            }
        }
    }
}
