//! Backup payloads of [`ControlRecord`](super::ControlRecord): dumps,
//! bundles, verifications, stores and restore drills ([`DrillOutcome`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;
use super::vocab::BackupArea;
use super::wire::deserialize_present_value;

/// Payload for `backup.dumped`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupDumpedRecord {
    /// Target key identifiers dumped into backup storage.
    #[serde(default)]
    pub keys: Vec<String>,
    /// Optional backup retention tier labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiers: Option<Vec<String>>,
    /// Optional details of skipped destinations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<Vec<Value>>,
    /// Hex SHA-256 of the dump payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Uncompressed dump size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Stored (possibly encrypted/compressed) dump size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_bytes: Option<u64>,
    /// Number of events captured in the dump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<u64>,
    /// Encryption key fingerprint used to seal the backup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_with: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `backup.bundled`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupBundledRecord {
    /// Bundle kind (`full` or `incremental`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Base event ID for incremental git/wal bundles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_event_id: Option<i64>,
    /// Destination keys written for the bundle.
    #[serde(default)]
    pub keys: Vec<String>,
    /// Retention tiers applied to this bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiers: Option<Vec<String>>,
    /// Optional skipped destination notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<Vec<Value>>,
    /// Hex SHA-256 of the bundle archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Unsealed bundle byte size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Stored bundle byte size after sealing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_bytes: Option<u64>,
    /// Encryption key fingerprint used to seal the bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_with: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `backup.verified`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupVerifiedRecord {
    /// Whether integrity verification passed.
    pub ok: bool,
    /// Optional failure/diagnostic reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Verified remote object key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Observed SHA-256 digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Verification wall-clock duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `backup.stored`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupStoredRecord {
    /// Storage area replicated (`transcripts` or `sessions`).
    pub area: BackupArea,
    /// Remote storage host label.
    pub host: String,
    /// Storage account identifier.
    pub account: String,
    /// Manifest key/identifier written for this pass.
    pub manifest: String,
    /// Total files accounted for in the manifest.
    pub files: u64,
    /// Count of files unchanged since previous pass.
    pub unchanged: u64,
    /// Count of append-grown files incrementally synced.
    pub grown: u64,
    /// Count of files uploaded whole.
    pub whole: u64,
    /// Number of new segments uploaded.
    pub segments_written: u64,
    /// Number of existing segments verified on remote.
    pub segments_found: u64,
    /// Raw payload bytes transferred.
    pub bytes_written: u64,
    /// Encryption key fingerprint used to seal segments/manifests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_with: Option<String>,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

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
/// is present.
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
    /// a record with only some of the controller's fields (`run`,
    /// `controller`, `missions`, `source`, `current`, `prev`, `left_out`),
    /// a passed one with none of them, an empty `controller`, a `current`
    /// that is not an object, a `prev` that is neither an object nor null.
    pub fn outcome(&self) -> Result<ControllersDrillOutcome<'_>, ControlRecordError> {
        let kind = ControlRecordKind::BackupDrilledControllers.as_str();
        let outcome = drill_outcome(kind, self.ok, self.reason.as_deref())?;
        let present = [
            self.run.is_some(),
            self.controller.is_some(),
            self.missions.is_some(),
            self.source.is_some(),
            self.current.is_some(),
            self.prev.is_some(),
            self.left_out.is_some(),
        ];
        if present.iter().all(|field| !field) {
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
        if present.iter().any(|field| !field) {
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
