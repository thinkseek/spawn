//! Restore drill payloads of [`ControlRecord`](super::ControlRecord)
//! (`backup.drilled.*`) and their one reading: [`DrillOutcome`] and
//! [`ControllersDrillOutcome`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;
use super::wire::deserialize_present_value;

/// Payload for `backup.drilled.transcripts`, `backup.drilled.missions`, and `backup.drilled.sync`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupDrillRecord {
    /// Whether the restore drill succeeded.
    pub ok: bool,
    /// Optional drill failure reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Drilled backup bundle key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<String>,
    /// Base event ID covered by the drilled bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_event_id: Option<i64>,
    /// Count of state mismatches discovered during the drill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mismatches: Option<u64>,
    /// Drill execution time in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `backup.drilled.controllers`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupDrilledControllersRecord {
    /// Whether the controller parity drill passed.
    pub ok: bool,
    /// Optional failure reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Drilled backup bundle key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<String>,
    /// Base event ID of the drilled bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_event_id: Option<i64>,
    /// Count of controller mismatches found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mismatches: Option<u64>,
    /// Drill duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Drill run identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<i64>,
    /// Controller identifier checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<String>,
    /// Mission IDs replayed during the controller drill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missions: Option<Vec<i64>>,
    /// Source name checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Current controller state snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<Value>,
    /// Previous controller state snapshot for comparison: `Some(Value::Null)`
    /// when the controller has none (`"prev": null`), `None` when the key is
    /// absent (a run that could not restore the backup).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_value"
    )]
    pub prev: Option<Value>,
    /// Fields intentionally excluded from parity comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_out: Option<Vec<String>>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// What a restore drill's verdict on one resource says (`backup.drilled.*`):
/// its `ok` and `reason` read once, so a pass that names a reason, or a
/// failure that names none, has no value.
///
/// The ledger keeps the records' wire fields unchanged (an append-only log
/// is never rewritten); this is the one reading of them. Their only writer,
/// `spawn_backup_record`, has refused from the first drill record on
/// (`4038ddab`) any record whose `reason` is not a string or whose `ok` is
/// not exactly "`reason` is empty"; `spawn_control_record` is granted to no
/// login role.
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

/// What a `backup.drilled.controllers` record says: a controller compared
/// with the restored backup, or a run that could not restore the backup at
/// all, recorded once with the drill record's fields alone.
///
/// A field a variant does not carry (`run`, `missions`, `source`, `current`,
/// `prev`, `left_out`) is read from the record; [`Self::Compared`] means each
/// is present. R3 (PR #525) lets the controller-less unrestorable record
/// carry the run start (`run`) for overlap ordering: the six controller
/// identity/tree fields are the discriminator, so `run` alone still reads as
/// [`Self::Unrestorable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllersDrillOutcome<'a> {
    /// The backup was restored and this controller compared with it.
    Compared {
        /// The controller compared, never empty.
        controller: &'a str,
        /// Its verdict.
        outcome: DrillOutcome<'a>,
    },
    /// The backup could not be restored: a failed record that names no
    /// controller.
    Unrestorable {
        /// Why, never empty.
        reason: &'a str,
    },
}

/// The [`DrillOutcome`] of a drill record of `kind`: refuses an absent
/// `reason`, a pass with a reason and a failure without one.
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
    /// What the record says ([`DrillOutcome`]); the error names the three
    /// kinds this payload is (`transcripts`, `missions`, `sync`).
    pub fn outcome(&self) -> Result<DrillOutcome<'_>, ControlRecordError> {
        drill_outcome(
            "backup.drilled.{transcripts,missions,sync}",
            self.ok,
            self.reason.as_deref(),
        )
    }
}

impl BackupDrilledControllersRecord {
    /// What the record says ([`ControllersDrillOutcome`]). Refuses, besides
    /// what [`DrillOutcome`] refuses, what `spawn_backup_record` never took:
    /// a record with only some of the controller's fields (`controller`,
    /// `missions`, `source`, `current`, `prev`, `left_out`), a passed one
    /// with none of them, an empty `controller`, a `current` that is not an
    /// object, a `prev` that is neither an object nor null. The run start
    /// (`run`) may stand alone on the controller-less unrestorable record
    /// (R3 overlap ordering); a compared controller record carries all
    /// seven fields including `run`.
    pub fn outcome(&self) -> Result<ControllersDrillOutcome<'_>, ControlRecordError> {
        let kind = ControlRecordKind::BackupDrilledControllers.as_str();
        let outcome = drill_outcome(kind, self.ok, self.reason.as_deref())?;
        // The six controller identity/tree fields discriminate the two
        // variants; `run` is shared ordering metadata and may be present on
        // the unrestorable run record alone.
        let controller_fields_present = [
            self.controller.is_some(),
            self.missions.is_some(),
            self.source.is_some(),
            self.current.is_some(),
            self.prev.is_some(),
            self.left_out.is_some(),
        ];
        let all_controller_fields_absent = controller_fields_present.iter().all(|field| !field);
        if all_controller_fields_absent {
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
        let all_seven_present = [
            self.run.is_some(),
            self.controller.is_some(),
            self.missions.is_some(),
            self.source.is_some(),
            self.current.is_some(),
            self.prev.is_some(),
            self.left_out.is_some(),
        ]
        .iter()
        .all(|field| *field);
        if !all_seven_present {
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
