//! Backup payloads of [`ControlRecord`](super::ControlRecord): dumps,
//! bundles, verifications and stores. The restore drills
//! (`backup.drilled.*`) are in `backup_drill_records`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::vocab::BackupArea;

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
