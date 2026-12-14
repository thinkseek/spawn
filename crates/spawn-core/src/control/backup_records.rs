//! Backup payloads of [`ControlRecord`](super::ControlRecord).

use serde_json::Value;

use super::vocab::BackupArea;

record_struct! {
    /// Payload for `backup.dumped`.
    pub struct BackupDumpedRecord {
        vec keys: String,
        opt tiers: Vec<String>,
        opt skipped: Vec<Value>,
        opt sha256: String,
        opt bytes: u64,
        opt stored_bytes: u64,
        opt events: u64,
        opt sealed_with: String,
    }
}

record_struct! {
    /// Payload for `backup.bundled`.
    pub struct BackupBundledRecord {
        opt kind: String,
        opt base_event_id: i64,
        vec keys: String,
        opt tiers: Vec<String>,
        opt skipped: Vec<Value>,
        opt sha256: String,
        opt bytes: u64,
        opt stored_bytes: u64,
        opt sealed_with: String,
    }
}

record_struct! {
    /// Payload for `backup.verified`.
    pub struct BackupVerifiedRecord {
        ok: bool,
        opt reason: String,
        opt key: String,
        opt sha256: String,
        opt duration_ms: u64,
    }
}

record_struct! {
    /// Payload for `backup.stored`.
    pub struct BackupStoredRecord {
        area: BackupArea,
        host: String,
        account: String,
        manifest: String,
        files: u64,
        unchanged: u64,
        grown: u64,
        whole: u64,
        segments_written: u64,
        segments_found: u64,
        bytes_written: u64,
        opt sealed_with: String,
    }
}
